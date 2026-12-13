//! Durable leases for an operator's Capsule actuator.
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Mutex;
use std::task::Poll;
use std::time::Duration;

use fabric_core::id::{ChunkId, JobId, NodeId};
use fabric_core::managed::{
    AttemptStatus, Command as ManagedCommand, CommandKind, Envelope, JobState, ManagedState,
    OperationId, OperationKey, OperationStatus, RecoveryPolicy, ResourceRef, StoredResult,
};
use rustix::fs::{Mode, OFlags};
use serde::{Deserialize, Serialize};
use tokio::process::{Child, ChildStdin, Command};
use tokio::time::Instant;

use crate::authority::{Authority, AuthorityError, PendingEffect, request_digest};
use crate::error::NodeError;
use crate::node::lock;

mod forecast;

const RETRY: Duration = Duration::from_secs(5);
const VERIFIED_PROVIDER_STOP_EXIT: i32 = 42;
const DRAIN_TIMEOUT: Duration = Duration::from_secs(90);

/// Separate opt-in for sending checkpoint content to an idle paired spare.
/// This does not alter the provider stop or model fence policy.
#[derive(Debug, Default, Deserialize)]
#[serde(transparent)]
struct CheckpointPrefetch(bool);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    command: Vec<String>,
    ttl_ms: u64,
    checkpoint_before_expiry_ms: Option<u64>,
    #[serde(default)]
    verified_provider_stop: bool,
    #[serde(default)]
    prestop_model_fence: bool,
    #[serde(default)]
    model_gate: bool,
    routes: HashMap<String, String>,
    #[serde(default)]
    prewarmed_replacements: Vec<String>,
    #[serde(default)]
    prefetch_checkpoints: CheckpointPrefetch,
    #[serde(default)]
    overflow: Option<OverflowConfig>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OverflowConfig {
    max_active_routes: Option<usize>,
    #[serde(default)]
    steady_wait_ms: u64,
    burst_at: Option<usize>,
    forecast_file: Option<String>,
    primaries: Vec<String>,
    disk_bytes: u64,
}

#[derive(Debug)]
struct Overflow {
    max_active_routes: usize,
    steady_wait: Duration,
    burst_at: Option<usize>,
    forecast_file: Option<PathBuf>,
    primaries: Vec<NodeId>,
    disk_bytes: u64,
}

impl OverflowConfig {
    fn validate(
        self,
        path: &Path,
        routes: &HashMap<NodeId, NodeId>,
    ) -> Result<Overflow, NodeError> {
        let mut primaries = Vec::new();
        for raw in &self.primaries {
            let node = canonical_node(path, raw)?;
            if !routes.contains_key(&node) || primaries.contains(&node) {
                return Err(invalid(
                    path,
                    "overflow needs distinct configured primary routes",
                ));
            }
            primaries.push(node);
        }
        if primaries.is_empty() || self.disk_bytes == 0 {
            return Err(invalid(
                path,
                "overflow needs primary routes and positive disk_bytes",
            ));
        }
        let max_active_routes = self.max_active_routes.unwrap_or(primaries.len());
        if !(1..=primaries.len()).contains(&max_active_routes) {
            return Err(invalid(
                path,
                "max_active_routes must be 1 through the number of primaries",
            ));
        }
        if self.steady_wait_ms > 60_000
            || self
                .burst_at
                .is_some_and(|n| n < 2 || self.steady_wait_ms == 0)
        {
            return Err(invalid(
                path,
                "steady_wait_ms cannot exceed 60000 and burst_at needs a positive wait and at least two jobs",
            ));
        }
        Ok(Overflow {
            max_active_routes,
            steady_wait: Duration::from_millis(self.steady_wait_ms),
            burst_at: self.burst_at,
            forecast_file: self
                .forecast_file
                .map(|name| forecast::resolve(path, &name))
                .transpose()?,
            primaries,
            disk_bytes: self.disk_bytes,
        })
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
struct Intent {
    job: JobId,
    operation: OperationId,
    /// Auto placement spends the batch's only start before writing the intent.
    /// A recovered intent must never run another create-capable actuator.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    batch: Option<ChunkId>,
    requested_at_ms: u64,
    ttl_ms: u64,
    closed: bool,
}

impl Intent {
    fn expired(self) -> bool {
        crate::clock::now_ms() >= self.requested_at_ms.saturating_add(self.ttl_ms)
    }

    fn in_window(self, now: u64, lead: u64) -> bool {
        let end = self.requested_at_ms.saturating_add(self.ttl_ms);
        !self.closed && (end.saturating_sub(lead)..end).contains(&now)
    }

    // The journal owns deduplication across restarts and the normal capture
    // verifier owns acknowledgement. This timer never releases a writer.
    async fn request_checkpoint(self, authority: &Authority, node: NodeId, state: &ManagedState) {
        let Ok(key) = OperationKey::parse(&format!("capsule.ttl.{}.{}", self.job, self.operation))
        else {
            return;
        };
        if state.operations.iter().any(|op| op.key == key) {
            return;
        }
        let digest = request_digest(&[key.as_str().as_bytes()]);
        let result = authority
            .submit_derived(key.clone(), digest, self.job, move |current| {
                let attempt = current.live_attempt().ok_or(())?;
                if self.expired()
                    || current.job.state != JobState::Active
                    || current.job.policy.recovery != RecoveryPolicy::RestartFromAcknowledged
                    || !match self.batch {
                        Some(batch) => current
                            .automatic_placement()
                            .is_some_and(|auto| auto.batch == batch && auto.primary == node),
                        None => current.job.policy.placement.pin == Some(node),
                    }
                    || attempt.granted_by != self.operation
                    || attempt.resource != (ResourceRef::Node { node })
                    || attempt.status != AttemptStatus::Running
                    || current.operations.iter().any(|op| {
                        matches!(
                            op.kind,
                            CommandKind::Checkpoint
                                | CommandKind::Continue
                                | CommandKind::CancelJob
                                | CommandKind::CancelTask
                        ) && matches!(
                            op.status,
                            OperationStatus::Accepted | OperationStatus::Dispatched
                        )
                    })
                {
                    return Err(());
                }
                Ok(Envelope {
                    key,
                    job: Some(self.job),
                    expected: None,
                    body: ManagedCommand::Checkpoint {
                        attempt: attempt.id,
                    },
                })
            })
            .await;
        match result {
            Ok(Ok(answer)) => match answer.result {
                StoredResult::Accepted(op) => {
                    tracing::info!(%node, job = %self.job, operation = %op.operation, "requested checkpoint before Capsule lease expiry");
                }
                StoredResult::Rejected(error) => {
                    tracing::warn!(%node, job = %self.job, %error, "Capsule checkpoint refused");
                }
            },
            Ok(Err(())) => (),
            Err(error) => {
                tracing::warn!(%node, job = %self.job, %error, "Capsule checkpoint admission failed");
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LeaseAction {
    Maintain,
    Drain,
    DrainExpiredClaim,
}

#[derive(Debug)]
struct Lease {
    intent: Intent,
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    exit_observed: Option<Instant>,
    draining_since: Option<Instant>,
    retry_at: Instant,
    verified_stop: bool,
    provider_stopped: bool,
}

impl Lease {
    fn usable(&self) -> bool {
        !self.intent.closed
            && !self.intent.expired()
            && self.draining_since.is_none()
            && (self.intent.batch.is_none() || self.child.is_some())
    }

    fn new(intent: Intent) -> Self {
        Self {
            intent,
            child: None,
            stdin: None,
            exit_observed: None,
            draining_since: None,
            retry_at: Instant::now(),
            verified_stop: false,
            provider_stopped: false,
        }
    }
}

#[derive(Debug)]
pub(crate) struct Pool {
    command: Vec<String>,
    ttl_ms: u64,
    checkpoint_before_expiry_ms: Option<u64>,
    verified_provider_stop: bool,
    prestop_model_fence: bool,
    model_gate: bool,
    routes: HashMap<NodeId, NodeId>,
    prewarmed_replacements: HashSet<NodeId>,
    prefetch_checkpoints: CheckpointPrefetch,
    overflow: Option<Overflow>,
    directory: PathBuf,
    leases: Mutex<HashMap<NodeId, Lease>>,
}

impl Pool {
    pub(crate) fn load(path: &Path) -> Result<Option<Self>, NodeError> {
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let fd = match rustix::fs::open(path, flags, Mode::empty()) {
            Ok(fd) => fd,
            Err(rustix::io::Errno::NOENT) => return Ok(None),
            Err(error) => return Err(NodeError::io(path, error.into())),
        };
        let mut file = File::from(fd);
        check_owner(
            path,
            &file
                .metadata()
                .map_err(|error| NodeError::io(path, error))?,
            false,
        )?;
        let mut text = String::new();
        file.read_to_string(&mut text)
            .map_err(|error| NodeError::io(path, error))?;
        let config: Config =
            toml::from_str(&text).map_err(|error| invalid(path, error.to_string()))?;
        if !config
            .command
            .first()
            .is_some_and(|exe| Path::new(exe).is_absolute())
            || !(120_000..=2_700_000).contains(&config.ttl_ms)
            || config.routes.is_empty()
        {
            return Err(invalid(
                path,
                "Capsule pool requires an absolute command, routes, and a TTL of 2 to 45 minutes",
            ));
        }
        if config
            .checkpoint_before_expiry_ms
            .is_some_and(|lead| lead == 0 || lead >= config.ttl_ms)
        {
            return Err(invalid(
                path,
                "checkpoint_before_expiry_ms must be positive and shorter than ttl_ms",
            ));
        }
        let mut nodes = HashSet::new();
        let mut routes = HashMap::new();
        for (primary, replacement) in config.routes {
            let primary = canonical_node(path, &primary)?;
            let replacement = canonical_node(path, &replacement)?;
            if !nodes.insert(primary) || !nodes.insert(replacement) {
                return Err(invalid(
                    path,
                    "each Capsule route needs two distinct and exclusive node IDs",
                ));
            }
            routes.insert(primary, replacement);
        }
        let mut prewarmed_replacements = HashSet::new();
        for raw in &config.prewarmed_replacements {
            let node = canonical_node(path, raw)?;
            if !routes.values().any(|id| *id == node) || !prewarmed_replacements.insert(node) {
                return Err(invalid(
                    path,
                    "prewarmed nodes must be distinct configured replacements",
                ));
            }
        }
        if config.prestop_model_fence
            && (!config.verified_provider_stop || prewarmed_replacements.is_empty())
        {
            return Err(invalid(
                path,
                "prestop_model_fence requires verified_provider_stop and a prewarmed replacement",
            ));
        }
        let overflow = config
            .overflow
            .map(|cfg| cfg.validate(path, &routes))
            .transpose()?;
        let directory = path.with_extension("leases");
        match fs::create_dir(&directory) {
            Ok(()) => crate::durable::sync_dir(path.parent().unwrap_or(Path::new(".")))
                .map_err(|error| NodeError::io(path, error))?,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(NodeError::io(&directory, error)),
        }
        let meta =
            fs::symlink_metadata(&directory).map_err(|error| NodeError::io(&directory, error))?;
        check_owner(&directory, &meta, true)?;
        let leases = load_leases(&directory, nodes, &prewarmed_replacements)?;
        Ok(Some(Self {
            command: config.command,
            ttl_ms: config.ttl_ms,
            checkpoint_before_expiry_ms: config.checkpoint_before_expiry_ms,
            verified_provider_stop: config.verified_provider_stop,
            prefetch_checkpoints: config.prefetch_checkpoints,
            prestop_model_fence: config.prestop_model_fence,
            model_gate: config.model_gate || config.prestop_model_fence,
            routes,
            prewarmed_replacements,
            overflow,
            directory,
            leases: Mutex::new(leases),
        }))
    }

    pub(crate) fn permits_overflow(&self, disk_bytes: u64) -> bool {
        self.overflow
            .as_ref()
            .is_some_and(|policy| policy.disk_bytes >= disk_bytes)
    }

    pub(crate) fn permits_primary_overflow(&self, node: NodeId, disk_bytes: u64) -> bool {
        self.overflow_primary(node) && self.permits_overflow(disk_bytes)
    }

    fn start_receipt(&self, batch: ChunkId) -> PathBuf {
        self.directory.join(format!("{batch}.start"))
    }

    /// Any entry, including a torn write, spends the allowance. Never refund
    /// on release, expiry, actuator failure or an uncertain provider response.
    pub(crate) fn batch_spent(&self, state: &ManagedState) -> bool {
        state.automatic_placement().is_some_and(|auto| {
            auto.max_starts != 1
                || !matches!(fs::symlink_metadata(self.start_receipt(auto.batch)),
                    Err(error) if error.kind() == io::ErrorKind::NotFound)
        })
    }

    /// Exclusive creation is the admission decision, even across pool reloads.
    /// Sync the receipt and its name before publishing a recoverable intent.
    fn spend_start(&self, batch: ChunkId, node: NodeId, intent: Intent) -> io::Result<()> {
        #[derive(Serialize)]
        struct StartReceipt {
            node: NodeId,
            intent: Intent,
        }
        let mut file = File::create_new(self.start_receipt(batch))?;
        file.write_all(&serde_json::to_vec(&StartReceipt { node, intent })?)?;
        crate::durable::full_sync(&file)?;
        crate::durable::sync_dir(&self.directory)
    }

    pub(crate) fn steady_wait(&self) -> Duration {
        self.overflow
            .as_ref()
            .map_or(Duration::ZERO, |o| o.steady_wait)
    }

    pub(crate) fn requires_forecast(&self) -> bool {
        self.overflow
            .as_ref()
            .is_some_and(|o| o.forecast_file.is_some())
    }

    pub(crate) fn burst_at(&self) -> Option<usize> {
        self.overflow.as_ref()?.burst_at
    }

    /// Admission only. A pending create, running job or unconfirmed drain
    /// holds its route until both intents are durably closed. Never interrupt
    /// recovery or existing leases if the operator lowers the limit.
    fn at_route_limit(&self, overflow: &Overflow, leases: &HashMap<NodeId, Lease>) -> bool {
        overflow
            .primaries
            .iter()
            .filter(|&&primary| !self.route_idle(leases, primary))
            .nth(overflow.max_active_routes - 1)
            .is_some()
    }

    pub(crate) fn overflow_primaries(&self) -> &[NodeId] {
        self.overflow
            .as_ref()
            .map_or(&[], |p| p.primaries.as_slice())
    }

    pub(crate) fn overflow_primary(&self, node: NodeId) -> bool {
        self.overflow
            .as_ref()
            .is_some_and(|policy| policy.primaries.contains(&node))
    }

    /// A recovered automatic intent can only drain. Legacy assignments
    /// retain their original route and TTL across restarts.
    pub(crate) fn assigned(&self, job: JobId, operation: OperationId) -> Option<NodeId> {
        lock(&self.leases).iter().find_map(|(&node, lease)| {
            (lease.intent.job == job
                && lease.intent.operation == operation
                && lease.usable()
                && self.overflow_primary(node))
            .then_some(node)
        })
    }

    /// Recheck both the operation and batch under the lease lock after any
    /// journal await. An active assignment can use its own spent start.
    fn prior_admission(
        &self,
        leases: &HashMap<NodeId, Lease>,
        state: &ManagedState,
        operation: OperationId,
    ) -> Option<bool> {
        if let Some(previous) = leases.values().find(|l| l.intent.operation == operation) {
            return Some(previous.intent.job == state.job.id && previous.usable());
        }
        self.batch_spent(state).then_some(false)
    }

    /// Queue until this job owns a route, or until a steady runner frees up.
    /// The lease mutex spans selection, durable intent and actuator launch.
    pub(crate) async fn reserve_overflow(
        &self,
        authority: &Authority,
        effect: &PendingEffect,
        request: &ManagedState,
    ) -> Result<bool, AuthorityError> {
        let Some(overflow) = &self.overflow else {
            return Ok(false);
        };
        let auto = request.automatic_placement();
        let (job, operation) = (effect.job, effect.operation);
        if request.job.id != job
            || auto.is_some_and(|a| {
                a.max_starts != 1
                    || !self.permits_primary_overflow(
                        a.primary,
                        request.job.policy.placement.disk_bytes,
                    )
            })
        {
            return Ok(false);
        }
        let approved = |node| auto.is_none_or(|a| a.primary == node);
        // Count even occupied routes for static fit. A busy fitting route
        // beside an idle undersized one must keep the job pending.
        if overflow
            .primaries
            .iter()
            .all(|&node| !approved(node) || authority.empty_exclusion(node, &request.job).is_some())
        {
            return Ok(false);
        }
        // Skip the journal scan when all routes are occupied. Recheck
        // leases under the lock after any asynchronous journal read.
        let mut candidates: Vec<_> = {
            let leases = lock(&self.leases);
            if let Some(outcome) = self.prior_admission(&leases, request, operation) {
                return Ok(outcome);
            }
            let mut idle: Vec<_> = overflow
                .primaries
                .iter()
                .copied()
                .filter(|&node| self.route_idle(&leases, node))
                .collect();
            if overflow.primaries.len() - idle.len() >= overflow.max_active_routes {
                Vec::new()
            } else {
                idle.retain(|&node| approved(node));
                idle
            }
        };
        if let Some(policy) = &authority.routing {
            policy.order_overflow(&mut candidates);
        }
        for &node in self.routes.keys() {
            if self
                .release_receipt(node, job)
                .try_exists()
                .map_err(|error| AuthorityError::Unavailable(error.to_string()))?
            {
                return Ok(false);
            }
        }
        if candidates.is_empty() {
            return Ok(true);
        }
        let idle = authority
            .read_journal(move |journal| {
                let Some(journal) = journal else {
                    return Ok(Vec::new());
                };
                // The original probe may have taken seconds. Recheck cancellation
                // and any superseded grants before requesting a paid worker.
                let Some(state) = journal.job(job)? else {
                    return Ok(Vec::new());
                };
                if state.job.state != JobState::Active
                    || state.automatic_placement() != auto
                    || !state.operation(operation).is_some_and(|op| {
                        op.kind == CommandKind::CreateJob && op.status == OperationStatus::Accepted
                    })
                {
                    return Ok(Vec::new());
                }
                let eligible = candidates
                    .into_iter()
                    .filter(|node| journal.fits_empty_runner(*node, &state))
                    .collect();
                Ok(journal.idle_runners(eligible)?)
            })
            .await?;
        Ok(self.admit_idle(authority, overflow, request, operation, idle))
    }

    fn admit_idle(
        &self,
        authority: &Authority,
        overflow: &Overflow,
        request: &ManagedState,
        operation: OperationId,
        idle: Vec<NodeId>,
    ) -> bool {
        let job = request.job.id;
        let auto = request.automatic_placement();
        let mut leases = lock(&self.leases);
        if let Some(outcome) = self.prior_admission(&leases, request, operation) {
            return outcome;
        }
        if self.at_route_limit(overflow, &leases) {
            return true;
        }
        let Some(node) = idle
            .into_iter()
            .find(|&node| self.route_idle(&leases, node))
        else {
            return true;
        };
        // Recheck near the durable spending point, after all awaits. This
        // can only veto an otherwise eligible automatic start. A missing
        // forecast cannot fall through to a legacy overflow reservation.
        if let (Some(auto), Some(path)) = (auto, &overflow.forecast_file)
            && !forecast::allows(path, authority, request, auto, self.ttl_ms)
        {
            return true;
        }
        if let Err(error) =
            self.start_lease(&mut leases, node, job, operation, auto.map(|a| a.batch))
        {
            tracing::warn!(%node, %job, %error, "Capsule start reservation failed");
            return auto.is_none();
        }
        true
    }

    fn route_idle(&self, leases: &HashMap<NodeId, Lease>, primary: NodeId) -> bool {
        [primary, self.routes[&primary]]
            .iter()
            .all(|node| leases.get(node).is_none_or(|lease| lease.intent.closed))
    }

    pub(crate) fn has_primary(&self, node: NodeId) -> bool {
        self.routes.contains_key(&node)
    }

    pub(crate) fn contains(&self, node: NodeId) -> bool {
        self.has_primary(node) || self.routes.values().any(|id| *id == node)
    }

    pub(crate) fn replacement(&self, primary: NodeId, lost: NodeId) -> Option<NodeId> {
        self.routes
            .get(&primary)
            .copied()
            .filter(|_| primary == lost)
    }

    pub(crate) fn is_prewarmed(&self, node: NodeId) -> bool {
        self.prewarmed_replacements.contains(&node)
    }

    pub(crate) fn prefetch_checkpoints(&self) -> bool {
        self.prefetch_checkpoints.0
    }

    pub(crate) fn model_gate_enabled(&self) -> bool {
        self.model_gate
    }

    pub(crate) fn prestop_model_fence(&self) -> bool {
        self.prestop_model_fence
    }

    pub(crate) fn model_gate_owner(
        &self,
        node: NodeId,
        job: JobId,
        operation: OperationId,
    ) -> bool {
        self.model_gate_primary(node) && self.owns(node, job, operation)
    }

    /// The trusted actuator attests that this exact guest can reach only
    /// its scoped model gateway. This is separate from provider release.
    pub(crate) fn model_fence_allowed(
        &self,
        node: NodeId,
        job: JobId,
        operation: OperationId,
    ) -> bool {
        self.prestop_model_fence
            && self.model_gate_owner(node, job, operation)
            && model_egress_attested(
                &self
                    .directory
                    .join(format!("{node}.{operation}.model-gateway-only")),
                job,
            )
    }

    fn model_gate_primary(&self, node: NodeId) -> bool {
        self.model_gate
            && self
                .routes
                .get(&node)
                .is_some_and(|spare| self.is_prewarmed(*spare))
    }

    pub(crate) fn has_leases(&self) -> bool {
        lock(&self.leases)
            .values()
            .any(|lease| !lease.intent.closed)
    }

    fn persist(&self, node: NodeId, intent: Intent) -> io::Result<()> {
        crate::durable::write_atomic(
            &self.directory.join(node.to_string()),
            &serde_json::to_vec(&intent)?,
        )
    }

    /// Persist before a provider effect. Wait for verified release before
    /// reusing a slot for another operation.
    pub(crate) fn ensure_for(
        &self,
        node: NodeId,
        state: &ManagedState,
        operation: OperationId,
    ) -> bool {
        // Automatic jobs can only use the original overflow admission. Neither
        // an explicit pin nor recovery may spend a fresh start on their behalf.
        if let Some(auto) = state.automatic_placement() {
            return auto.primary == node
                && auto.max_starts == 1
                && self.owns(node, state.job.id, operation);
        }
        self.ensure(node, state.job.id, operation)
    }

    fn ensure(&self, node: NodeId, job: JobId, operation: OperationId) -> bool {
        if !self.contains(node) || self.is_prewarmed(node) {
            return false;
        }
        let mut leases = lock(&self.leases);
        if let Some(lease) = leases.get_mut(&node) {
            if lease.intent.operation == operation {
                if lease.intent.closed || lease.intent.expired() {
                    return false;
                }
                self.advance(node, lease, LeaseAction::Maintain);
                return true;
            }
            if !lease.intent.closed {
                return true;
            }
        }
        if let Err(error) = self.start_lease(&mut leases, node, job, operation, None) {
            tracing::warn!(%node, %job, %error, "Capsule lease intent could not be persisted");
        }
        true
    }

    fn start_lease(
        &self,
        leases: &mut HashMap<NodeId, Lease>,
        node: NodeId,
        job: JobId,
        operation: OperationId,
        batch: Option<ChunkId>,
    ) -> io::Result<()> {
        let intent = Intent {
            job,
            operation,
            batch,
            requested_at_ms: crate::clock::now_ms(),
            ttl_ms: self.ttl_ms,
            closed: false,
        };
        if let Some(batch) = batch {
            self.spend_start(batch, node, intent)?;
        }
        self.persist(node, intent)?;
        let mut lease = Lease::new(intent);
        if !intent.expired() {
            self.spawn(node, &mut lease, LeaseAction::Maintain);
        }
        leases.insert(node, lease);
        Ok(())
    }

    pub(crate) fn owns(&self, node: NodeId, job: JobId, operation: OperationId) -> bool {
        lock(&self.leases).get(&node).is_some_and(|lease| {
            lease.intent.job == job && lease.intent.operation == operation && lease.usable()
        })
    }

    fn release_receipt(&self, node: NodeId, job: JobId) -> PathBuf {
        self.directory.join(format!("{node}.{job}.released"))
    }

    /// A replacement may only start after verified release of the old VM.
    /// Keep the receipt when the primary slot is assigned to a newer job.
    pub(crate) fn released(&self, node: NodeId, job: JobId) -> bool {
        self.release_receipt(node, job).is_file()
    }

    /// Wait for a child to exit without closing its drain pipe or applying
    /// policy. Tokio caches the status for advance to consume on the next pass.
    pub(crate) async fn wait_for_exit(&self) {
        std::future::poll_fn(|cx| {
            let mut observed = false;
            for (node, lease) in lock(&self.leases).iter_mut() {
                if lease.exit_observed.is_some() {
                    continue;
                }
                let Some(child) = &mut lease.child else {
                    continue;
                };
                match std::pin::pin!(child.wait()).poll(cx) {
                    Poll::Ready(Ok(_)) => {
                        lease.exit_observed = Some(Instant::now());
                        observed = true;
                    }
                    Poll::Ready(Err(error)) => {
                        tracing::warn!(%node, %error, "Capsule actuator wait failed");
                    }
                    Poll::Pending => {}
                }
            }
            if observed {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        })
        .await;
    }

    /// Reconcile children against pending effects and live grants in the
    /// authority journal. A restart uses the original lease parameters.
    pub(crate) async fn reap(&self, authority: &Authority) -> HashSet<JobId> {
        let mut released = HashSet::new();
        let active: Vec<_> = lock(&self.leases)
            .iter()
            .filter(|(_, lease)| !lease.intent.closed)
            .map(|(node, lease)| (*node, lease.intent))
            .collect();
        for (node, intent) in active {
            let state = match authority.job(intent.job).await {
                Ok(state) => state,
                Err(error) => {
                    tracing::warn!(%node, %error, "Capsule lease job could not be read");
                    continue;
                }
            };
            if let (Some(lead), Some(state)) = (self.checkpoint_before_expiry_ms, state.as_ref())
                && self.has_primary(node)
                && intent.in_window(crate::clock::now_ms(), lead)
            {
                intent.request_checkpoint(authority, node, state).await;
            }
            let claimed = state.as_ref().is_some_and(|state| {
                state.attempts.iter().any(|attempt| {
                    attempt.resource == (ResourceRef::Node { node }) && attempt.status.may_run()
                })
            });
            let pending = state.as_ref().is_some_and(|state| {
                state.job.state == JobState::Active
                    && state.operation(intent.operation).is_some_and(|op| {
                        matches!(
                            op.status,
                            OperationStatus::Accepted | OperationStatus::Dispatched
                        )
                    })
            });
            let provider_stopped = {
                let mut leases = lock(&self.leases);
                let Some(lease) = leases
                    .get_mut(&node)
                    .filter(|lease| lease.intent.operation == intent.operation)
                else {
                    continue;
                };
                let abandoned = intent.batch.is_some() && lease.child.is_none();
                // Unknown can remain a live claim forever without a checkpoint.
                // TTL authorizes cleanup of the abandoned VM, never a fence.
                let action = if claimed && abandoned && intent.expired() {
                    LeaseAction::DrainExpiredClaim
                } else if !claimed && (intent.expired() || !pending || abandoned) {
                    LeaseAction::Drain
                } else {
                    LeaseAction::Maintain
                };
                self.advance(node, lease, action);
                if !lease.verified_stop
                    || (claimed && intent.batch.is_some() && !lease.provider_stopped)
                {
                    continue;
                }
                lease.provider_stopped
            };
            // Keep the slot reserved until the authority has made the stop
            // durable. A crash before closing the lease replays the same drain.
            if let Err(error) =
                record_verified_stop(authority, state.as_ref(), intent, node, provider_stopped)
                    .await
            {
                tracing::warn!(%node, %error, "Capsule stop could not be applied");
                continue;
            }
            let mut leases = lock(&self.leases);
            if let Some(lease) = leases
                .get_mut(&node)
                .filter(|lease| lease.intent.operation == intent.operation)
            {
                let closed = Intent {
                    closed: true,
                    ..intent
                };
                let receipt = self.release_receipt(node, intent.job);
                match crate::durable::write_atomic(&receipt, b"released\n")
                    .and_then(|()| self.persist(node, closed))
                {
                    Ok(()) => {
                        lease.intent = closed;
                        released.insert(intent.job);
                    }
                    Err(error) => {
                        tracing::warn!(%node, %error, "Capsule lease release could not be persisted");
                    }
                }
            }
        }
        released
    }

    fn advance(&self, node: NodeId, lease: &mut Lease, action: LeaseAction) {
        if lease.verified_stop {
            return;
        }
        let drain = action != LeaseAction::Maintain;
        let now = Instant::now();
        if let Some(child) = &mut lease.child {
            if drain && lease.draining_since.is_none() {
                drop(lease.stdin.take());
                lease.draining_since = Some(now);
            }
            match child.try_wait() {
                Ok(Some(status)) => {
                    lease.child = None;
                    lease.stdin = None;
                    let observed = lease.exit_observed.take();
                    tracing::info!(%node, job = %lease.intent.job, operation = %lease.intent.operation,
                        code = status.code(), event_driven = observed.is_some(),
                        observed_to_dispatch_us = observed.and_then(|at| u64::try_from(now.duration_since(at).as_micros()).ok()),
                        "Capsule actuator exit collected");
                    if status.success() && lease.draining_since.is_some() {
                        lease.verified_stop = true;
                        return;
                    }
                    if self.verified_provider_stop
                        && status.code() == Some(VERIFIED_PROVIDER_STOP_EXIT)
                    {
                        lease.verified_stop = true;
                        lease.provider_stopped = true;
                        return;
                    }
                    lease.retry_at = now + RETRY;
                }
                Ok(None) => {
                    if lease
                        .draining_since
                        .is_some_and(|since| now.duration_since(since) > DRAIN_TIMEOUT)
                    {
                        let _ = child.start_kill();
                    }
                    return;
                }
                Err(error) => {
                    tracing::warn!(%node, %error, "Capsule actuator status could not be read");
                    return;
                }
            }
        }
        // A lost response or daemon restart cannot distinguish "never sent"
        // from "created". Only the original key's drain may be retried.
        if now < lease.retry_at
            || (!drain && (lease.intent.expired() || lease.intent.batch.is_some()))
        {
            return;
        }
        self.spawn(node, lease, action);
    }

    fn spawn(&self, node: NodeId, lease: &mut Lease, action: LeaseAction) {
        let drain = action != LeaseAction::Maintain;
        let now = Instant::now();
        let mut command = Command::new(&self.command[0]);
        command
            .args(&self.command[1..])
            .args([
                node.to_string(),
                lease.intent.job.to_string(),
                lease.intent.operation.to_string(),
                lease.intent.requested_at_ms.to_string(),
                lease.intent.ttl_ms.to_string(),
            ])
            .env("FABRIC_CAPSULE_DRAIN", if drain { "1" } else { "0" })
            .env(
                "FABRIC_CAPSULE_VERIFIED_STOP",
                if self.verified_provider_stop {
                    "1"
                } else {
                    "0"
                },
            )
            .env_remove(crate::model_gate::SOCKET_ENV)
            .env_remove("FABRIC_CAPSULE_REQUIRE_STOP_PROOF")
            .stdin(Stdio::piped())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit());
        if self.verified_provider_stop && action == LeaseAction::DrainExpiredClaim {
            command.env("FABRIC_CAPSULE_REQUIRE_STOP_PROOF", "1");
        }
        if self.model_gate_primary(node) && !drain {
            let root = self.directory.parent().unwrap_or(Path::new("."));
            command.env(crate::model_gate::SOCKET_ENV, crate::model_gate::path(root));
        }
        match command.spawn() {
            Ok(mut child) => {
                lease.stdin = child.stdin.take();
                if drain {
                    drop(lease.stdin.take());
                }
                lease.draining_since = drain.then_some(now);
                lease.child = Some(child);
            }
            Err(error) => tracing::warn!(%node, %error, "Capsule actuator failed to start"),
        }
        lease.retry_at = now + RETRY;
    }
}

async fn record_verified_stop(
    authority: &Authority,
    state: Option<&ManagedState>,
    intent: Intent,
    node: NodeId,
    provider_stopped: bool,
) -> Result<(), AuthorityError> {
    let Some(attempt) = state.and_then(|state| {
        state.attempts.iter().find(|attempt| {
            attempt.granted_by == intent.operation
                && attempt.resource == (ResourceRef::Node { node })
        })
    }) else {
        return Ok(());
    };
    let id = attempt.id;
    if provider_stopped && attempt.status.may_run() {
        authority
            .provider_stopped(intent.job, id, intent.operation, node)
            .await?;
    } else if matches!(attempt.status, AttemptStatus::Superseded { .. }) {
        authority
            .write_journal(false, move |journal| {
                journal.confirm_runner_release(intent.job, id, intent.operation, node)?;
                Ok(())
            })
            .await?;
    }
    Ok(())
}

fn load_leases(
    directory: &Path,
    nodes: HashSet<NodeId>,
    prewarmed: &HashSet<NodeId>,
) -> Result<HashMap<NodeId, Lease>, NodeError> {
    let mut leases = HashMap::new();
    for node in nodes {
        let path = directory.join(node.to_string());
        match fs::read(&path) {
            Ok(bytes) => {
                let intent = serde_json::from_slice(&bytes)
                    .map_err(|error| invalid(&path, error.to_string()))?;
                let lease = Lease::new(intent);
                if prewarmed.contains(&node) && !lease.intent.closed {
                    return Err(invalid(
                        &path,
                        "prewarmed replacement still has a managed lease",
                    ));
                }
                leases.insert(node, lease);
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(NodeError::io(&path, error)),
        }
    }
    Ok(leases)
}

fn model_egress_attested(path: &Path, job: JobId) -> bool {
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let Ok(fd) = rustix::fs::open(path, flags, Mode::empty()) else {
        return false;
    };
    let file = File::from(fd);
    let expected = format!("{job}\n");
    if !file.metadata().is_ok_and(|meta| {
        meta.is_file()
            && meta.uid() == rustix::process::geteuid().as_raw()
            && meta.mode() & 0o7777 == 0o600
            && meta.len() == expected.len() as u64
    }) {
        return false;
    }
    let mut content = Vec::new();
    file.take(expected.len() as u64 + 1)
        .read_to_end(&mut content)
        .is_ok()
        && content == expected.as_bytes()
}

fn canonical_node(path: &Path, raw: &str) -> Result<NodeId, NodeError> {
    raw.parse::<NodeId>()
        .ok()
        .filter(|id| id.to_string() == raw)
        .ok_or_else(|| invalid(path, "Capsule route IDs must be canonical"))
}

fn check_owner(path: &Path, meta: &fs::Metadata, directory: bool) -> Result<(), NodeError> {
    let right_type = if directory {
        meta.is_dir()
    } else {
        meta.is_file()
    };
    if !right_type || meta.uid() != rustix::process::geteuid().as_raw() || meta.mode() & 0o022 != 0
    {
        return Err(invalid(
            path,
            "Capsule pool paths must be owner-controlled regular files or directories",
        ));
    }
    Ok(())
}

fn invalid(path: &Path, reason: impl Into<String>) -> NodeError {
    NodeError::io(
        path,
        io::Error::new(io::ErrorKind::InvalidData, reason.into()),
    )
}

#[cfg(test)]
mod automatic_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_gateway_attestation_requires_the_exact_private_regular_file() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("attestation");
        let link = dir.path().join("link");
        let job = JobId::from_bytes([1; 16]);
        let other = JobId::from_bytes([2; 16]);
        assert!(!model_egress_attested(&file, job));
        fs::write(&file, format!("{job}\n")).unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(!model_egress_attested(&file, job));
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(model_egress_attested(&file, job));
        assert!(!model_egress_attested(&file, other));
        symlink(&file, &link).unwrap();
        assert!(!model_egress_attested(&link, job));
        fs::write(&file, format!("{job}\nextra")).unwrap();
        assert!(!model_egress_attested(&file, job));
    }

    #[tokio::test]
    async fn provider_stop_exit_code_requires_owner_opt_in() {
        let primary = NodeId::from_bytes([1; 32]);
        let replacement = NodeId::from_bytes([2; 32]);
        let job = JobId::from_bytes([3; 16]);
        let operation = OperationId::from_bytes([4; 16]);
        for enabled in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let config = dir.path().join("pool.toml");
            fs::write(
                &config,
                format!(
                    "command = ['/bin/sh', '-c', 'exit 42']\nttl_ms = 120000\nverified_provider_stop = {enabled}\n[routes]\n'{primary}' = '{replacement}'\n"
                ),
            )
            .unwrap();
            let pool = Pool::load(&config).unwrap().unwrap();
            assert!(pool.ensure(primary, job, operation));
            tokio::time::timeout(Duration::from_secs(2), pool.wait_for_exit())
                .await
                .unwrap();
            let mut leases = lock(&pool.leases);
            let lease = leases.get_mut(&primary).unwrap();
            assert!(lease.exit_observed.is_some());
            pool.advance(primary, lease, LeaseAction::Maintain);
            assert_eq!(lease.verified_stop, enabled);
            assert_eq!(lease.provider_stopped, enabled);
        }
    }

    #[tokio::test]
    async fn waiting_for_exit_keeps_stdin_open_until_drain() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("pool.toml");
        let primary = NodeId::from_bytes([1; 32]);
        let replacement = NodeId::from_bytes([2; 32]);
        let job = JobId::from_bytes([3; 16]);
        let operation = OperationId::from_bytes([4; 16]);
        fs::write(
            &config,
            format!(
                "command = ['/bin/sh', '-c', 'cat >/dev/null']\nttl_ms = 120000\n[routes]\n'{primary}' = '{replacement}'\n",
            ),
        )
        .unwrap();
        let pool = Pool::load(&config).unwrap().unwrap();
        assert!(pool.ensure(primary, job, operation));
        assert!(
            tokio::time::timeout(Duration::from_millis(40), pool.wait_for_exit())
                .await
                .is_err()
        );
        {
            let mut leases = lock(&pool.leases);
            let lease = leases.get_mut(&primary).unwrap();
            assert!(lease.stdin.is_some());
            pool.advance(primary, lease, LeaseAction::Drain);
        }
        tokio::time::timeout(Duration::from_secs(2), pool.wait_for_exit())
            .await
            .unwrap();
        let mut leases = lock(&pool.leases);
        let lease = leases.get_mut(&primary).unwrap();
        pool.advance(primary, lease, LeaseAction::Drain);
        assert!(lease.verified_stop);
        assert!(!lease.provider_stopped);
    }

    #[tokio::test]
    async fn primary_requests_one_checkpoint_across_pool_reload_and_waits_for_ack() {
        use crate::launch::fixture::{OTHER, REMOTE, World};
        use fabric_core::managed::{CheckpointAck, JobPolicy, OperationMark, RestartPolicy};

        let world = World::new();
        let mut policy = JobPolicy::m2_defaults(RestartPolicy::ExplicitOnly);
        policy.recovery = RecoveryPolicy::RestartFromAcknowledged;
        policy.placement.pin = Some(REMOTE);
        let job = world.created_with_policy("burst", policy).await;
        let attempt = world.granted(job, REMOTE).await;
        let state = world.state(job).await;
        let grant = state.attempt(attempt).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("pool.toml");
        let write = |lead: &str| {
            fs::write(&config, format!(
                "command = ['/usr/bin/true']\nttl_ms = 120000\n{lead}\n[routes]\n'{REMOTE}' = '{OTHER}'\n"
            )).unwrap();
        };
        write("checkpoint_before_expiry_ms = 120000");
        assert!(Pool::load(&config).is_err());
        write("");
        let pool = Pool::load(&config).unwrap().unwrap();
        let start = crate::clock::now_ms() - 70_000;
        let intent = Intent {
            job,
            operation: grant.granted_by,
            batch: None,
            requested_at_ms: start,
            ttl_ms: 120_000,
            closed: false,
        };
        assert!(!intent.in_window(start + 59_999, 60_000));
        assert!(intent.in_window(start + 60_000, 60_000));
        assert!(!intent.in_window(start + 120_000, 60_000));
        pool.persist(REMOTE, intent).unwrap();
        let tick = || async {
            let pool = Pool::load(&config).unwrap().unwrap();
            pool.reap(&world.authority).await;
        };
        tick().await;
        assert_eq!(world.state(job).await.operations, state.operations);
        write("checkpoint_before_expiry_ms = 60000");
        tick().await;
        assert_eq!(world.state(job).await.operations, state.operations);
        world.started(job, attempt).await;
        let running = world.state(job).await;
        intent
            .request_checkpoint(&world.authority, OTHER, &running)
            .await;
        let old_lease = Intent {
            operation: OperationId::from_bytes([0; 16]),
            ..intent
        };
        old_lease
            .request_checkpoint(&world.authority, REMOTE, &running)
            .await;
        assert_eq!(world.state(job).await.operations, running.operations);
        tick().await;
        tick().await;
        let requested = world.state(job).await;
        assert_eq!(requested.operations.len(), state.operations.len() + 1);
        let operation = requested.operations.last().unwrap();
        assert_eq!(operation.kind, CommandKind::Checkpoint);
        world
            .authority
            .mark_authority(job, operation.id, OperationMark::Dispatched)
            .await
            .unwrap();
        let snapshot = world.cut(job, attempt, REMOTE).await;
        let captured = world.state(job).await;
        assert!(captured.acknowledged().is_empty());
        assert_eq!(captured.live_attempt().unwrap().id, attempt);
        world
            .authority
            .acknowledge(
                job,
                CheckpointAck {
                    attempt,
                    generation: grant.generation,
                    snapshot,
                    cut: captured.checkpoint(snapshot).unwrap().cut,
                    manifests: 1,
                    chunks: 1,
                    bytes: 1,
                    fetched_from: REMOTE,
                },
            )
            .await
            .unwrap();
        tick().await;
        let verified = world.state(job).await;
        assert_eq!(verified.acknowledged()[0].snapshot, snapshot);
        assert_eq!(verified.operations.len(), requested.operations.len());
    }

    #[tokio::test]
    async fn retry_keeps_the_original_intent_and_reserves_the_slot() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("pool.toml");
        let primary = NodeId::from_bytes([1; 32]);
        let replacement = NodeId::from_bytes([2; 32]);
        fs::write(&config, format!(
            "command = [\"/bin/sh\", \"-c\", \"cat >/dev/null\", \"capsule-test\"]\nttl_ms = 120000\n[routes]\n\"{primary}\" = \"{replacement}\"\n"
        )).unwrap();
        let pool = Pool::load(&config).unwrap().unwrap();
        let job = JobId::from_bytes([3; 16]);
        let operation = OperationId::from_bytes([4; 16]);
        let other = OperationId::from_bytes([5; 16]);
        let record = pool.directory.join(primary.to_string());
        assert!(pool.ensure(primary, job, operation));
        let original = fs::read(&record).unwrap();
        assert!(pool.ensure(primary, job, operation));
        assert!(pool.ensure(primary, job, other));
        assert!(!pool.owns(primary, job, other));
        assert_eq!(fs::read(&record).unwrap(), original);
        assert_eq!(pool.replacement(primary, primary), Some(replacement));
        assert_eq!(pool.replacement(primary, replacement), None);
        assert!(!pool.released(primary, job));
        let restored = Pool::load(&config).unwrap().unwrap();
        assert!(restored.owns(primary, job, operation));
    }

    #[tokio::test]
    async fn prewarmed_replacement_never_starts_an_actuator_lease() {
        let directory = tempfile::tempdir().unwrap();
        let config = directory.path().join("pool.toml");
        let primary = NodeId::from_bytes([1; 32]);
        let spare = NodeId::from_bytes([2; 32]);
        let configure = |warm| {
            fs::write(
                &config,
                format!(
                    r#"command = ["/bin/sh", "-c", "cat >/dev/null", "capsule-test"]
ttl_ms = 120000
prewarmed_replacements = ["{warm}"]
[routes]
"{primary}" = "{spare}"
"#,
                ),
            )
            .unwrap();
        };
        configure(spare);
        let pool = Pool::load(&config).unwrap().unwrap();
        let job = JobId::from_bytes([3; 16]);
        let operation = OperationId::from_bytes([4; 16]);
        assert!(pool.contains(spare));
        assert!(pool.is_prewarmed(spare));
        assert!(!pool.ensure(spare, job, operation));
        assert!(!pool.owns(spare, job, operation));
        assert!(!pool.released(primary, job));
        configure(primary);
        assert!(Pool::load(&config).is_err());
    }

    #[test]
    fn configured_route_cannot_repeat_an_identity() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("pool.toml");
        let node = NodeId::from_bytes([1; 32]);
        fs::write(
            &config,
            format!(
                "command = [\"/bin/sh\", \"-c\", \"cat >/dev/null\", \"capsule-test\"]\nttl_ms = 120000\n[routes]\n\"{node}\" = \"{node}\"\n"
            ),
        )
        .unwrap();
        assert!(Pool::load(&config).is_err());
    }
}
