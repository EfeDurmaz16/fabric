//! The managed authority's journal (ADR 0020): one versioned `SQLite`
//! database, `<state>/managed/journal.sqlite`, that records every managed
//! job, every operation a caller sent and every event the authority
//! accepted.
//!
//! Invariant: one `Journal` is the only writer of its file, and every
//! change is one `BEGIN IMMEDIATE` transaction that deduplicates the
//! operation key, checks the command with `fabric_core::managed`, appends
//! the events chained to the job's last one, writes the projection they
//! fold into and stores the answer under the key. A method returns only
//! after `COMMIT`, so an answer a caller sees is durable, a retry with the
//! same key gets the same bytes, and a crash before `COMMIT` leaves nothing
//! of the change. Events and evidence are append-only, enforced by
//! triggers. The journal never reads or writes a standalone job's files.
//!
//! What restart recovery does is [`Journal::recover`]: an operation left
//! `dispatched` becomes `unknown`, never dispatched again; an attempt left
//! `granted` or `running` changes only on what the caller's probe can
//! verify; an operation left `accepted` is returned for its one dispatch.

mod audit;
mod checkpoint_consumer;
mod crashpoint;
mod facade;
mod history;
mod management;
mod model_gate;
mod project;
mod provider;
mod resources;
mod review_approval;
mod schema;

#[cfg(test)]
mod crash_tests;

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::num::{NonZeroU16, NonZeroU32};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use fabric_core::id::{JobId, NodeId, SnapshotId};
use fabric_core::managed::Command;
use fabric_core::managed::placement::{Exclusion, Verdict};
use fabric_core::managed::{
    AcceptedOperation, Attempt, AttemptId, AttemptStatus, CheckpointAck, CommandKind, CoveredPath,
    CutDigest, DomainError, EffectRequest, Envelope, EventDigest, EventFrame, EventSeq,
    FenceVerdict, Fidelity, GrantToken, ManagedEvent, ManagedState, NewIds, Note, Observation,
    Operation, OperationId, OperationKey, OperationMark, OperationStatus, PackageDigest,
    PlacementDecision, RecoveryBlock, RequestDigest, ResourceRef, StoredPart, StoredResult,
    TaskReceipt, TaskState, Transition, WorkRevision, acknowledge, apply_observation,
    continue_start, fence, mark_operation, record_recovery_block, replay, request_digest,
};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

pub use audit::{
    AttemptRow, AuditKey, AuditRow, EventRow, EvidenceRow, OperationRow, ProviderRow, ProviderTime,
    RunningObservations,
};
pub use checkpoint_consumer::{
    CheckpointConsumerPlan, CheckpointConsumerProvenance, CheckpointConsumerState,
    CheckpointSelection,
};
pub use facade::KeyedRequest;
pub use management::JobFiles;
pub use provider::{
    AbandonApproval, AbandonRefusal, Acknowledged, Blocker, CleanupRefusal, EffectClass,
    LocatorRecord, MAX_ABANDON_REASON, ProviderAnswer, ProviderDispatch, ProviderError,
    ProviderOperation, ProviderStatus, Purpose, Residual, ResourceKey,
};
pub use resources::{ResourceLimits, Usage as ResourceCharge, Workload};
pub use review_approval::{CheckpointReviewApproval, ReviewApprovalRequest};
pub use schema::{APPLICATION_ID, SCHEMA_VERSION};

pub use project::JobRows;
use project::{NewOperation, get_u64, load_state, sql_u64, write_transition};

/// Durable queue positions for one accepted create, in authority event order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CreateSequence {
    /// First event of the accepted command.
    pub accepted: u64,
    /// Sequence of the initial placement committed with its grant, if any.
    pub grant: Option<u64>,
}

/// The file name of the journal inside its directory.
pub const FILE_NAME: &str = "journal.sqlite";

/// The receipts read: one job's receipt and cut events, newest first.
const RECEIPTS_SQL: &str = "SELECT body FROM events
     WHERE job_id = ?1 AND kind IN ('receipts_recorded','checkpoint_cut_recorded')
     ORDER BY seq DESC";

/// An error `SQLite` reported, kept opaque so the binding is not part of this crate's API.
#[derive(Debug, thiserror::Error)]
#[error(transparent)]
pub struct SqliteError(rusqlite::Error);

/// Why a journal did not open or could not be made.
#[derive(Debug, thiserror::Error)]
pub enum OpenError {
    /// The file is not a Fabric journal.
    #[error("{0} is not a Fabric managed journal")]
    NotAJournal(PathBuf),
    /// The journal was written by an unreleased draft of its schema
    /// version (version 2 before ADR 0022 completed it, or version 3 with
    /// codec format 2 frames from before ADR 0028 amended that format);
    /// nothing released wrote one, so it is refused rather than misread.
    #[error(
        "the journal has a draft of schema version {version} that no release wrote; recreate it"
    )]
    DraftSchema {
        /// Its version.
        version: u32,
    },
    /// The file was written by a newer binary; nothing was written to it.
    #[error("the journal has schema version {found}, this binary knows up to {known}")]
    NewerSchema {
        /// The version in the file.
        found: u32,
        /// The newest version this binary knows.
        known: u32,
    },
    /// The file already exists where a new journal was to be made.
    #[error("{0} already exists")]
    Exists(PathBuf),
    /// `SQLite` failed.
    #[error("journal: {0}")]
    Sqlite(SqliteError),
    /// A filesystem call failed.
    #[error("{path}: {source}")]
    Io {
        /// The path.
        path: PathBuf,
        /// The underlying error.
        #[source]
        source: io::Error,
    },
}

impl From<rusqlite::Error> for OpenError {
    fn from(e: rusqlite::Error) -> Self {
        OpenError::Sqlite(SqliteError(e))
    }
}

/// Why a change or a read of the journal failed. A failed change wrote nothing.
#[derive(Debug, thiserror::Error)]
pub enum CommitError {
    /// The domain refused it.
    #[error(transparent)]
    Domain(#[from] DomainError),
    /// One member refused admission. New keys roll back with the group.
    #[error("{reason}")]
    GroupRejected {
        /// Key of the refused member.
        key: OperationKey,
        /// The same domain refusal returned for an individual submission.
        reason: Box<DomainError>,
        /// Whether this refusal was already durable before the group.
        replayed: bool,
    },
    /// `SQLite` failed.
    #[error("journal: {0}")]
    Sqlite(SqliteError),
    /// A value did not encode.
    #[error("a value did not encode: {0}")]
    Encode(String),
    /// A number does not fit a `SQLite` integer.
    #[error("a number does not fit the journal")]
    Overflow,
    /// Stored rows are not what this binary writes.
    #[error("the journal is corrupt{}: {reason}", job.map(|j| format!(" at job {j}")).unwrap_or_default())]
    Corrupt {
        /// The job, when one is to blame.
        job: Option<JobId>,
        /// What is wrong.
        reason: String,
    },
    /// A hand-over of the jobs does not fit this journal.
    #[error("the hand-over was not recorded: {0}")]
    Succession(&'static str),
    /// A checkpoint consumer was submitted without a prior reservation.
    #[error("no checkpoint consumer plan was reserved under {key}")]
    ConsumerUnreserved {
        /// The missing plan's key.
        key: OperationKey,
    },
    /// A selected child checkpoint is no longer eligible.
    #[error("child {job} cannot supply the checkpoint consumer: {reason}")]
    ConsumerInput {
        /// The child whose selection was refused.
        job: JobId,
        /// Why the child cannot supply the input.
        reason: &'static str,
    },
    /// The prepared Git review does not match the expected preview.
    #[error("the verified review does not match the expected candidate")]
    ReviewCandidateMismatch,
    /// The approved review's selected checkpoint is no longer current.
    #[error("job {job} cannot supply the review approval: {reason}")]
    ReviewInput {
        /// The selected child job.
        job: JobId,
        /// Why the child is ineligible.
        reason: &'static str,
    },
    /// A provider operation could not be recorded.
    #[error(transparent)]
    Provider(#[from] ProviderError),
    /// The stored projection of a job is not the replay of its events.
    #[error("the projection of job {job} is not the replay of its events")]
    ProjectionMismatch {
        /// The job.
        job: JobId,
    },
    /// A grant-only placement was filtered down to a park. Nothing committed.
    #[error("placement did not produce a runner grant")]
    NoRunnerGrant,
    /// A configured pinned runner did not return a usable probe before the waiting deadline.
    #[error("placement is waiting for a fresh probe from configured runner {node}")]
    RunnerProbeDeferred {
        /// The configured target.
        node: NodeId,
    },
    /// New grants on a cordoned runner wait until the owner resumes it.
    #[error("managed runner {node} is draining")]
    RunnerDraining {
        /// The cordoned runner.
        node: NodeId,
    },
    /// An authority resource reservation would exceed the configured budget.
    #[error("managed runner {node} cannot fit request: {reason:?}")]
    RunnerResources {
        /// The target runner.
        node: NodeId,
        /// The first insufficient dimension or pool exclusion.
        reason: Box<Exclusion>,
    },
    /// The authority's opt-in managed attempt limit was reached. No write occurred.
    #[error("managed runner {node} reached its limit of {limit} attempt slots")]
    RunnerCapacity {
        /// The configured target.
        node: NodeId,
        /// The authority's limit.
        limit: NonZeroU16,
    },
}

impl From<rusqlite::Error> for CommitError {
    fn from(e: rusqlite::Error) -> Self {
        CommitError::Sqlite(SqliteError(e))
    }
}

/// The answer to a submitted command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answer {
    /// The answer.
    pub result: StoredResult,
    /// Its stored bytes: what every submission under the key gets.
    pub bytes: Vec<u8>,
    /// Whether the key was seen before and nothing new was committed.
    pub replayed: bool,
}

/// One stored event with its place in the journal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredEvent {
    /// Its sequence number.
    pub seq: EventSeq,
    /// The frame.
    pub frame: EventFrame,
}

/// What `verify` checked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VerifyReport {
    /// Managed jobs.
    pub jobs: u64,
    /// Events.
    pub events: u64,
    /// Operations, rejected ones included.
    pub operations: u64,
}

/// What the caller's probe can tell about an attempt the journal holds as
/// `granted` or `running` (replay rule 4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Liveness {
    /// Its process group is verified gone: the attempt is lost.
    Gone,
    /// Its process group is verified running.
    Running,
    /// Nothing can be verified; the attempt stays as it is.
    CannotTell,
}

/// What restart recovery did and what it leaves to the caller.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Recovery {
    /// Operations that were `dispatched` and are now `unknown` (rule 3).
    pub unknown: Vec<(JobId, OperationId)>,
    /// Provider operations that were `dispatched` and are now `unknown`:
    /// their request may have reached the worker, and nothing sends it
    /// again (ADR 0021).
    pub provider_unknown: Vec<(JobId, OperationId)>,
    /// Attempts now `lost` because their group is gone (rule 4).
    pub lost: Vec<(JobId, AttemptId)>,
    /// Attempts now `running` because their group runs.
    pub running: Vec<(JobId, AttemptId)>,
    /// Grants still `accepted` whose attempt is still `granted` at the
    /// job's current generation: one dispatch each is the caller's next step (rule 2).
    pub to_dispatch: Vec<(JobId, OperationId)>,
    /// M5 commands still `accepted`: a create awaiting its initial
    /// placement, or a cancel, checkpoint or continue whose effect was not
    /// asked for yet. The request each was asked with is in the job's
    /// state (`ManagedState::request`); one dispatch each is the caller's.
    pub to_effect: Vec<(JobId, OperationId, CommandKind)>,
}

/// The journal: one connection, owned by one writer.
pub struct Journal {
    conn: Connection,
    path: PathBuf,
    /// The authority's opt-in limits. Occupancy is derived from attempts.
    runner_limits: Option<Arc<HashMap<NodeId, NonZeroU16>>>,
    adaptive_load_milli: Option<Arc<HashMap<NodeId, NonZeroU32>>>,
    resources: Option<Arc<ResourceLimits>>,
    /// The last refusal recorded per attempt and covered path while this
    /// journal is open, so a runner that keeps writing under a grant it
    /// lost grows the job's history by one event per verdict, not one per
    /// write (ADR 0028). In memory: after a reopen the first repeat is
    /// recorded once more.
    refused: HashMap<(AttemptId, CoveredPath), FenceVerdict>,
}

impl std::fmt::Debug for Journal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Journal({})", self.path.display())
    }
}

fn draining(conn: &Connection, node: NodeId) -> Result<bool, CommitError> {
    Ok(conn
        .prepare_cached("SELECT EXISTS(SELECT 1 FROM runner_drains WHERE node = ?1)")?
        .query_row([node.to_bytes()], |row| row.get(0))?)
}

/// Runs inside the same immediate transaction that would insert the grants.
fn check_runner_capacity(
    tx: &rusqlite::Transaction<'_>,
    limits: Option<&HashMap<NodeId, NonZeroU16>>,
    transition: &Transition,
) -> Result<(), CommitError> {
    let mut occupied = HashMap::<NodeId, u64>::new();
    for event in &transition.events {
        let ManagedEvent::AttemptGranted {
            resource: ResourceRef::Node { node },
            ..
        } = event
        else {
            continue;
        };
        if draining(tx, *node)? {
            return Err(CommitError::RunnerDraining { node: *node });
        }
        if limits.is_some_and(|limits| limits.contains_key(node)) {
            *occupied.entry(*node).or_default() += 1;
        }
    }
    let Some(limits) = limits else {
        return Ok(());
    };
    if occupied.is_empty() {
        return Ok(());
    }
    add_runner_usage(tx, &mut occupied)?;
    for (node, count) in occupied {
        if let Some(&limit) = limits.get(&node)
            && count > u64::from(limit.get())
        {
            return Err(CommitError::RunnerCapacity { node, limit });
        }
    }
    Ok(())
}

/// Add occupied slots for the requested runner identities.
fn add_runner_usage(
    tx: &Connection,
    occupied: &mut HashMap<NodeId, u64>,
) -> Result<(), CommitError> {
    // Supersession fences writes. It cannot prove the old process stopped.
    count_resources(
        tx,
        "SELECT resource, count(*) FROM runner_claims GROUP BY resource",
        occupied,
    )
}

/// Adds the rows of `sql`, a resource and its count, to the nodes asked for.
fn count_resources(
    tx: &Connection,
    sql: &str,
    occupied: &mut HashMap<NodeId, u64>,
) -> Result<(), CommitError> {
    // Group stored bytes, then decode. Older journal formats can encode
    // the same runner with a different prefix.
    let mut stmt = tx.prepare_cached(sql)?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let bytes: Vec<u8> = row.get(0)?;
        let ResourceRef::Node { node } =
            ResourceRef::from_stored(&bytes).map_err(|e| CommitError::Corrupt {
                job: None,
                reason: format!("attempt resource: {e}"),
            })?;
        if let Some(count) = occupied.get_mut(&node) {
            *count = count.saturating_add(project::get_u64(row, 1)?);
        }
    }
    Ok(())
}

/// Recheck a probe round under the write lock. A drain that committed while
/// probes were outstanding must win even on an otherwise unlimited runner.
fn exclude_draining(
    tx: &rusqlite::Transaction<'_>,
    decision: &PlacementDecision,
) -> Result<Option<PlacementDecision>, CommitError> {
    let mut adjusted = None;
    let mut drains = tx.prepare_cached("SELECT node FROM runner_drains")?;
    let nodes = drains
        .query_map([], |row| row.get::<_, [u8; 32]>(0).map(NodeId::from_bytes))?
        .collect::<Result<HashSet<_>, _>>()?;
    if nodes.is_empty() {
        return Ok(None);
    }
    for (i, candidate) in decision.candidates.iter().enumerate() {
        if matches!(candidate.verdict, Verdict::Eligible { .. }) && nodes.contains(&candidate.node)
        {
            let next = adjusted.get_or_insert_with(|| decision.clone());
            next.candidates[i].verdict = Verdict::Excluded {
                reasons: vec![Exclusion::RunnerDraining],
            };
        }
    }
    if let Some(next) = &mut adjusted {
        next.candidates
            .sort_by_key(|c| matches!(c.verdict, Verdict::Excluded { .. }));
        next.chosen = next
            .candidates
            .first()
            .filter(|c| matches!(c.verdict, Verdict::Eligible { .. }))
            .map(|c| c.node);
        if next.chosen.is_none()
            && let Some(node) = decision.chosen
        {
            return Err(CommitError::RunnerDraining { node });
        }
    }
    Ok(adjusted)
}

/// Applies current slot usage to the already-verified candidates in rank order.
fn admit_ranked_placement(
    tx: &rusqlite::Transaction<'_>,
    limits: &HashMap<NodeId, NonZeroU16>,
    decision: &PlacementDecision,
) -> Result<Option<PlacementDecision>, CommitError> {
    let mut occupied: HashMap<_, _> = decision
        .candidates
        .iter()
        .filter_map(|candidate| {
            (matches!(candidate.verdict, Verdict::Eligible { .. })
                && limits.contains_key(&candidate.node))
            .then_some((candidate.node, 0))
        })
        .collect();
    if occupied.is_empty() {
        return Ok(None);
    }
    add_runner_usage(tx, &mut occupied)?;
    let full: HashMap<_, _> = occupied
        .into_iter()
        .filter_map(|(node, occupied)| {
            let limit = *limits.get(&node)?;
            (occupied >= u64::from(limit.get())).then_some((node, (limit, occupied)))
        })
        .collect();
    if full.is_empty() {
        return Ok(None);
    }
    let mut adjusted = decision.clone();
    for candidate in &mut adjusted.candidates {
        if matches!(candidate.verdict, Verdict::Eligible { .. })
            && let Some(&(limit, occupied)) = full.get(&candidate.node)
        {
            candidate.verdict = Verdict::Excluded {
                reasons: vec![Exclusion::RunnerCapacity {
                    limit: limit.get(),
                    occupied,
                }],
            };
        }
    }
    // Stable partition keeps the original rank of candidates with capacity.
    adjusted
        .candidates
        .sort_by_key(|candidate| matches!(candidate.verdict, Verdict::Excluded { .. }));
    adjusted.chosen = adjusted
        .candidates
        .first()
        .filter(|candidate| matches!(candidate.verdict, Verdict::Eligible { .. }))
        .map(|candidate| candidate.node);
    if adjusted.chosen.is_none()
        && let Some(node) = decision.chosen
        && let Some(&(limit, _)) = full.get(&node)
    {
        // All otherwise eligible nodes are full. The durable effect can still wait.
        return Err(CommitError::RunnerCapacity { node, limit });
    }
    Ok(Some(adjusted))
}

// Bound transient probe waits from the operation's accepted time, even after restart.
const PINNED_PROBE_WAIT_MS: u64 = 60_000;

fn defer_pinned_probe(
    tx: &rusqlite::Transaction<'_>,
    state: &ManagedState,
    operation: OperationId,
    decision: &PlacementDecision,
    limits: &HashMap<NodeId, NonZeroU16>,
    at_ms: u64,
) -> Result<(), CommitError> {
    use fabric_core::managed::placement::{Exclusion, PlacementKind, Verdict};

    let Some(node) = state.job.policy.placement.pin else {
        return Ok(());
    };
    if decision.kind != PlacementKind::Initial
        || decision.chosen.is_some()
        || !limits.contains_key(&node)
        || !state.operation(operation).is_some_and(|op| {
            op.kind == CommandKind::CreateJob && op.status == OperationStatus::Accepted
        })
    {
        return Ok(());
    }
    let temporary = decision.candidates.iter().any(|candidate| {
        candidate.node == node && matches!(&candidate.verdict,
            Verdict::Excluded { reasons } if !reasons.is_empty() &&
                reasons.iter().all(|reason| matches!(reason, Exclusion::NoAnswer { .. } | Exclusion::Stale { .. })))
    });
    if temporary {
        let accepted_ms = tx.query_row(
            "SELECT accepted_ms FROM operations WHERE operation_id = ?1",
            [operation.to_bytes()],
            |row| get_u64(row, 0),
        )?;
        let window = accepted_ms..accepted_ms.saturating_add(PINNED_PROBE_WAIT_MS);
        if window.contains(&at_ms) {
            return Err(CommitError::RunnerProbeDeferred { node });
        }
    }
    Ok(())
}

fn choose_placement(
    tx: &rusqlite::Transaction<'_>,
    state: &ManagedState,
    observation: &Observation,
    limits: Option<&HashMap<NodeId, NonZeroU16>>,
    at_ms: u64,
) -> Result<Transition, CommitError> {
    let transition = apply_observation(state, observation)?;
    let empty = HashMap::new();
    let limits = limits.unwrap_or(&empty);
    if let Observation::Placed {
        operation,
        task,
        decision,
    } = observation
    {
        if decision.kind == fabric_core::managed::PlacementKind::Initial
            && let Some(node) = state.job.policy.placement.pin
            && draining(tx, node)?
        {
            return Err(CommitError::RunnerDraining { node });
        }
        defer_pinned_probe(tx, state, *operation, decision, limits, at_ms)?;
        let pin = match state.request(*operation) {
            Some(
                EffectRequest::Continue { pin: Some(pin), .. }
                | EffectRequest::ContinueWithHarness { pin: Some(pin), .. },
            ) => Some(*pin),
            _ => state.job.policy.placement.pin,
        };
        let first_eligible = decision
            .candidates
            .iter()
            .find(|candidate| matches!(candidate.verdict, Verdict::Eligible { .. }))
            .map(|candidate| candidate.node);
        if pin.is_none() && decision.chosen.is_some() && decision.chosen == first_eligible {
            let available = exclude_draining(tx, decision)?;
            let ranked = available.as_ref().unwrap_or(decision);
            if let Some(decision) = admit_ranked_placement(tx, limits, ranked)?.or(available) {
                return Ok(apply_observation(
                    state,
                    &Observation::Placed {
                        operation: *operation,
                        task: *task,
                        decision,
                    },
                )?);
            }
            return Ok(transition);
        }
    }
    // A pin must wait for its own slot. The guard also covers callers
    // without a ranked candidate list.
    check_runner_capacity(tx, Some(limits), &transition)?;
    Ok(transition)
}

fn connect(path: &Path) -> Result<Connection, rusqlite::Error> {
    let conn = Connection::open(path)?;
    conn.execute_batch(schema::CONNECTION_PRAGMAS)?;
    // Without this, SQLite may plan a query by its bound values, and then
    // compiles the cached statement again on each reuse. The price: a query
    // that needs an index made `WHERE settled = 0` writes the 0, not binds it.
    conn.set_db_config(
        rusqlite::config::DbConfig::SQLITE_DBCONFIG_ENABLE_QPSG,
        true,
    )?;
    Ok(conn)
}

fn io_error(path: &Path) -> impl FnOnce(io::Error) -> OpenError + '_ {
    move |source| OpenError::Io {
        path: path.to_owned(),
        source,
    }
}

fn fsync_dir(dir: &Path) -> io::Result<()> {
    fs::File::open(dir)?.sync_all()
}

/// Fails when any row violates a foreign key, as `PRAGMA foreign_key_check` reports.
fn foreign_keys_hold(conn: &Connection) -> Result<(), rusqlite::Error> {
    let mut stmt = conn.prepare("PRAGMA foreign_key_check")?;
    let mut rows = stmt.query([])?;
    if rows.next()?.is_some() {
        return Err(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CONSTRAINT_FOREIGNKEY),
            Some("a foreign key does not hold after the migration".into()),
        ));
    }
    Ok(())
}

/// Copies the journal to `<name>.v<version>` before a migration changes it.
/// An earlier release does not open what a later one migrated, so without
/// this copy nothing could go back. It takes the place of one from an update
/// before: who went back and updates again has newer jobs in this one.
fn keep_as_it_was(conn: &Connection, path: &Path, version: u32) -> Result<(), OpenError> {
    let copy = beside(path, &format!(".v{version}"));
    let tmp = beside(path, &format!(".v{version}.tmp"));
    remove_if_present(&tmp)?;
    let Some(text) = tmp.to_str() else {
        return Err(io_error(&tmp)(io::Error::other("the path is not UTF-8")));
    };
    conn.execute("VACUUM INTO ?1", [text])?;
    fs::File::open(&tmp)
        .and_then(|file| file.sync_all())
        .map_err(io_error(&tmp))?;
    fs::rename(&tmp, &copy).map_err(io_error(&copy))?;
    if let Some(parent) = path.parent() {
        fsync_dir(parent).map_err(io_error(parent))?;
    }
    Ok(())
}

/// `path` with `suffix` after its name.
fn beside(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

/// Removes a database and what `SQLite` keeps next to it.
fn clear(path: &Path) -> Result<(), OpenError> {
    for suffix in ["", "-wal", "-shm", "-journal"] {
        remove_if_present(&beside(path, suffix))?;
    }
    Ok(())
}

fn remove_if_present(path: &Path) -> Result<(), OpenError> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(io_error(path)(e)),
    }
}

impl Journal {
    /// Makes a new journal at `path` for the authority `authority`.
    ///
    /// The database is built as `<path>.tmp`, its schema and `meta` rows
    /// committed, closed, then renamed into place and the directory synced,
    /// so a journal file that exists is always whole.
    pub fn create(path: &Path, authority: NodeId, at_ms: u64) -> Result<Journal, OpenError> {
        if path.exists() {
            return Err(OpenError::Exists(path.to_owned()));
        }
        let tmp = beside(path, ".tmp");
        clear(&tmp)?;
        {
            let mut conn = connect(&tmp)?;
            // A migration rebuilds tables with foreign keys off; see `open`.
            conn.pragma_update(None, "foreign_keys", false)?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute_batch(schema::V1)?;
            for step in schema::MIGRATIONS {
                tx.execute_batch(step)?;
            }
            foreign_keys_hold(&tx)?;
            tx.pragma_update(None, "application_id", APPLICATION_ID)?;
            tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
            for (key, value) in [
                ("authority_node", authority.to_string()),
                ("created_at_ms", at_ms.to_string()),
                (
                    "codec_format",
                    fabric_core::managed::MANAGED_FORMAT.to_string(),
                ),
            ] {
                tx.execute(
                    "INSERT INTO meta (key, value) VALUES (?1, ?2)",
                    params![key, value],
                )?;
            }
            tx.commit()?;
            conn.close().map_err(|(_, e)| e)?;
        }
        crashpoint::reached("create.before_rename");
        fs::rename(&tmp, path).map_err(io_error(path))?;
        if let Some(parent) = path.parent() {
            fsync_dir(parent).map_err(io_error(parent))?;
        }
        Journal::open(path)
    }

    /// Opens an existing journal, running each migration from its version
    /// to this binary's. A file that is not a journal, or one from a newer
    /// binary, is refused before anything is written.
    pub fn open(path: &Path) -> Result<Journal, OpenError> {
        if !path.is_file() {
            return Err(OpenError::NotAJournal(path.to_owned()));
        }
        // Read the header without opening a connection that could write:
        // the application id at byte 68 and the user version at byte 60.
        let mut header = [0u8; 100];
        {
            use std::io::Read;
            let mut file = fs::File::open(path).map_err(io_error(path))?;
            if file.read_exact(&mut header).is_err() || &header[..16] != b"SQLite format 3\0" {
                return Err(OpenError::NotAJournal(path.to_owned()));
            }
        }
        let application = i32::from_be_bytes([header[68], header[69], header[70], header[71]]);
        let version = u32::from_be_bytes([header[60], header[61], header[62], header[63]]);
        if application != APPLICATION_ID || version == 0 {
            return Err(OpenError::NotAJournal(path.to_owned()));
        }
        if version > SCHEMA_VERSION {
            return Err(OpenError::NewerSchema {
                found: version,
                known: SCHEMA_VERSION,
            });
        }
        let mut conn = connect(path)?;
        // The header can lag the WAL; ask SQLite as well.
        let version: u32 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
        if version > SCHEMA_VERSION {
            return Err(OpenError::NewerSchema {
                found: version,
                known: SCHEMA_VERSION,
            });
        }
        // Codec format 2 was amended in place by ADR 0028 before any
        // release (`JobPolicy` gained `recovery`): a version 3 journal that
        // holds a format 2 frame was written by the unreleased M5 build,
        // whose frames this binary cannot decode, and is refused before
        // anything is written. A version 3 journal with format 1 frames
        // only migrates.
        if version == 3 {
            let draft: Option<i64> = conn
                .query_row(
                    "SELECT 1 FROM events WHERE substr(body, 1, 1) = x'02'
                     UNION ALL
                     SELECT 1 FROM operations WHERE substr(result, 1, 1) = x'02'
                     LIMIT 1",
                    [],
                    |r| r.get(0),
                )
                .optional()?;
            if draft.is_some() {
                return Err(OpenError::DraftSchema { version: 3 });
            }
        }
        if version < SCHEMA_VERSION {
            keep_as_it_was(&conn, path, version)?;
        }
        for from in version..SCHEMA_VERSION {
            let Some(step) = usize::try_from(from)
                .ok()
                .and_then(|n| schema::MIGRATIONS.get(n - 1))
            else {
                return Err(OpenError::NotAJournal(path.to_owned()));
            };
            // A migration may rebuild a table other tables reference
            // (version 3 rebuilds `operations`), which SQLite's documented
            // procedure does with foreign keys off; the check after the
            // commit fails the open on any reference the rebuild broke.
            conn.pragma_update(None, "foreign_keys", false)?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute_batch(step)?;
            tx.pragma_update(None, "user_version", from + 1)?;
            tx.commit()?;
            let broken: Option<String> = conn
                .query_row("PRAGMA foreign_key_check", [], |r| r.get(0))
                .optional()?;
            conn.pragma_update(None, "foreign_keys", true)?;
            if let Some(table) = broken {
                return Err(OpenError::Sqlite(SqliteError(
                    rusqlite::Error::SqliteFailure(
                        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CONSTRAINT),
                        Some(format!(
                            "migration to version {} left a dangling reference in {table}",
                            from + 1
                        )),
                    ),
                )));
            }
        }
        // Version 2 was amended in place before any release (ADR 0022): a
        // journal an unreleased build made has the draft table.
        if conn.prepare(schema::V2_COMPLETE).is_err() {
            return Err(OpenError::DraftSchema { version: 2 });
        }
        // Version 3 was amended in place before any release (the launch
        // path's `tasks.program`): a journal an unreleased build made
        // lacks the column, and is refused as M6 refuses its own draft.
        if conn.prepare(schema::V3_COMPLETE).is_err() {
            return Err(OpenError::DraftSchema { version: 3 });
        }
        Ok(Journal {
            conn,
            path: path.to_owned(),
            refused: HashMap::new(),
            runner_limits: None,
            adaptive_load_milli: None,
            resources: None,
        })
    }

    /// The schema version of the open file.
    pub fn schema_version(&self) -> Result<u32, CommitError> {
        Ok(self
            .conn
            .pragma_query_value(None, "user_version", |r| r.get(0))?)
    }

    /// The node this journal's authority runs on.
    pub fn authority(&self) -> Result<NodeId, CommitError> {
        Self::read_owner(&self.conn)
    }

    /// Read the owner of an existing journal before allowing a standby to
    /// migrate or recover it. Observe committed WAL pages without invoking
    /// the normal writable connection setup or creating a missing database.
    pub fn read_authority(path: &Path) -> Result<NodeId, CommitError> {
        use rusqlite::OpenFlags;
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        let application: i32 = conn.pragma_query_value(None, "application_id", |row| row.get(0))?;
        if application != APPLICATION_ID {
            return Err(CommitError::Corrupt {
                job: None,
                reason: "unexpected journal application id".into(),
            });
        }
        Self::read_owner(&conn)
    }

    /// How many jobs of a stopped authority a start could still run: active
    /// jobs that never got an attempt, have a command waiting, or whose
    /// latest attempt of a task did not end. It migrates nothing and
    /// changes no job. It takes the normal connection: after a crash the
    /// close can checkpoint the WAL, which must be as durable as ever.
    pub fn count_unfinished(path: &Path) -> Result<u64, CommitError> {
        Self::unfinished_in(&connect(path)?)
    }

    /// `count_unfinished` of this open journal: none once another machine
    /// manages its jobs.
    pub fn unfinished(&self) -> Result<u64, CommitError> {
        Self::unfinished_in(&self.conn)
    }

    fn unfinished_in(conn: &Connection) -> Result<u64, CommitError> {
        if management::handed_over(conn)? {
            return Ok(0);
        }
        Self::unfinished_of(conn)
    }

    /// How many jobs of this list did not finish, whichever machine manages
    /// them.
    pub fn unfinished_in_list(&self) -> Result<u64, CommitError> {
        Self::unfinished_of(&self.conn)
    }

    fn unfinished_of(conn: &Connection) -> Result<u64, CommitError> {
        // Any job, attempt or command this query does not know as ended counts.
        let count: i64 = conn.query_row(
            "SELECT count(*) FROM jobs j WHERE j.state = 'active' AND (
               NOT EXISTS (SELECT 1 FROM attempts a WHERE a.job_id = j.job_id)
               OR EXISTS (SELECT 1 FROM operations o
                 WHERE o.job_id = j.job_id AND o.status = 'accepted')
               OR EXISTS (SELECT 1 FROM attempts a WHERE a.job_id = j.job_id
                 AND a.status NOT IN ('succeeded','failed','cancelled')
                 AND NOT EXISTS (SELECT 1 FROM attempts later
                   WHERE later.task_id = a.task_id AND later.generation > a.generation)))",
            [],
            |r| r.get(0),
        )?;
        Ok(count.unsigned_abs())
    }

    fn read_owner(conn: &Connection) -> Result<NodeId, CommitError> {
        let text: String = conn.query_row(
            "SELECT value FROM meta WHERE key = 'authority_node'",
            [],
            |r| r.get(0),
        )?;
        text.parse().map_err(|e| CommitError::Corrupt {
            job: None,
            reason: format!("authority_node: {e}"),
        })
    }

    /// The file.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Sets a durable admission barrier without stopping existing attempts.
    pub fn set_runner_draining(&mut self, node: NodeId, enabled: bool) -> Result<(), CommitError> {
        let sql = if enabled {
            "INSERT INTO runner_drains(node) VALUES (?1) ON CONFLICT(node) DO NOTHING"
        } else {
            "DELETE FROM runner_drains WHERE node = ?1"
        };
        self.conn.execute(sql, [node.to_bytes()])?;
        Ok(())
    }

    /// Whether this authority has cordoned the runner.
    pub fn runner_draining(&self, node: NodeId) -> Result<bool, CommitError> {
        draining(&self.conn, node)
    }

    /// Advisory slot check before asking a live attempt to quiesce.
    /// Grant admission repeats this check in its immediate transaction.
    pub fn runner_available(&self, node: NodeId) -> Result<bool, CommitError> {
        if self.runner_draining(node)? {
            return Ok(false);
        }
        let Some(limit) = self.runner_limits.as_ref().and_then(|l| l.get(&node)) else {
            return Ok(true);
        };
        let mut usage = HashMap::from([(node, 0)]);
        add_runner_usage(&self.conn, &mut usage)?;
        Ok(usage
            .get(&node)
            .is_some_and(|n| *n < u64::from(limit.get())))
    }

    /// Advisory capacity check before an owner drain or provisioning request.
    /// Admission is checked again under the grant transaction.
    pub fn runner_available_for(&self, node: NodeId, job: JobId) -> Result<bool, CommitError> {
        if !self.runner_available(node)? {
            return Ok(false);
        }
        let Some(limits) = &self.resources else {
            return Ok(true);
        };
        let Some(state) = self.job(job)? else {
            return Ok(false);
        };
        limits.fits(&self.conn, node, &state)
    }

    /// Whether this workload could ever use an otherwise empty pool runner.
    pub fn fits_empty_runner(&self, node: NodeId, state: &ManagedState) -> bool {
        self.resources
            .as_ref()
            .is_none_or(|limits| limits.empty_exclusion(node, &state.job).is_none())
    }

    /// The trusted actuator has confirmed removal of this exact lease.
    /// An unavailable runner, a stale operation or a different attempt cannot
    /// clear a claim. Keep the superseded attempt in the job's immutable history.
    #[doc(hidden)]
    pub fn confirm_runner_release(
        &mut self,
        job: JobId,
        attempt: AttemptId,
        operation: OperationId,
        node: NodeId,
    ) -> Result<bool, CommitError> {
        let resource = ResourceRef::Node { node }
            .to_stored()
            .map_err(|e| CommitError::Encode(e.to_string()))?;
        let changed = self.conn.execute(
            "INSERT INTO runner_releases (attempt_id, job_id, granted_by, resource)
             SELECT attempt_id, job_id, granted_by, resource FROM attempts
             WHERE attempt_id = ?1 AND job_id = ?2 AND granted_by = ?3
               AND resource = ?4 AND status = 'superseded'
             ON CONFLICT(attempt_id) DO NOTHING",
            params![
                attempt.to_bytes(),
                job.to_bytes(),
                operation.to_bytes(),
                resource
            ],
        )?;
        Ok(changed == 1)
    }

    /// Records an authenticated provider removal and makes the exact live grant
    /// unwritable in the same transaction. An unknown grant remains charged
    /// until recovery supersedes it.
    pub fn record_provider_stop(
        &mut self,
        job: JobId,
        attempt: AttemptId,
        operation: OperationId,
        node: NodeId,
        at_ms: u64,
    ) -> Result<Option<Transition>, CommitError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(state) = load_state(&tx, job)? else {
            return Ok(None);
        };
        let Some(active) = state.live_attempt().filter(|active| {
            active.id == attempt
                && active.granted_by == operation
                && active.resource == (ResourceRef::Node { node })
        }) else {
            return Ok(None);
        };
        let transition = apply_observation(
            &state,
            &Observation::ResourceUnavailable {
                attempt,
                generation: active.generation,
                last_heartbeat_ms: None,
                at_ms,
            },
        )?;
        let resource = active
            .resource
            .to_stored()
            .map_err(|e| CommitError::Encode(e.to_string()))?;
        tx.execute(
            "INSERT INTO runner_releases (attempt_id, job_id, granted_by, resource)
             VALUES (?1, ?2, ?3, ?4) ON CONFLICT(attempt_id) DO NOTHING",
            params![
                attempt.to_bytes(),
                job.to_bytes(),
                operation.to_bytes(),
                resource
            ],
        )?;
        if !transition.events.is_empty() {
            write_transition(&tx, Some(state), &transition, None, at_ms)?;
        }
        tx.commit()?;
        Ok(Some(transition))
    }

    /// Whether the authority durably verified that this attempt's VM was removed.
    pub fn runner_stop_confirmed(&self, attempt: AttemptId) -> Result<bool, CommitError> {
        Ok(self.conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM runner_releases WHERE attempt_id = ?1)",
            [attempt.to_bytes()],
            |row| row.get(0),
        )?)
    }

    /// All claims that can still occupy a runner. A fence alone never proves a stop.
    pub fn runner_blockers(
        &self,
        node: NodeId,
    ) -> Result<Vec<(JobId, AttemptId, String)>, CommitError> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT resource, job_id, attempt_id, status FROM runner_claims ORDER BY attempt_id",
        )?;
        let mut rows = stmt.query([])?;
        let mut result = Vec::new();
        while let Some(row) = rows.next()? {
            let bytes: Vec<u8> = row.get(0)?;
            let resource = ResourceRef::from_stored(&bytes).map_err(|e| CommitError::Corrupt {
                job: None,
                reason: format!("attempt resource: {e}"),
            })?;
            if resource == (ResourceRef::Node { node }) {
                result.push((
                    JobId::from_bytes(row.get(1)?),
                    AttemptId::from_bytes(row.get(2)?),
                    row.get(3)?,
                ));
            }
        }
        Ok(result)
    }

    /// Restrict ranked placements on busy runners to a single slot. A
    /// threshold can only tighten an existing limit in a budgeted pool.
    #[doc(hidden)]
    pub fn set_adaptive_load_milli(
        &mut self,
        thresholds: Option<Arc<HashMap<NodeId, NonZeroU32>>>,
    ) {
        self.adaptive_load_milli = thresholds;
    }

    fn placement_limits(
        &self,
        observation: &Observation,
    ) -> Option<Arc<HashMap<NodeId, NonZeroU16>>> {
        use fabric_core::managed::placement::RankReason;

        let mut slots = self.runner_limits.clone()?;
        let (Some(thresholds), Some(resources), Observation::Placed { decision, .. }) =
            (&self.adaptive_load_milli, &self.resources, observation)
        else {
            return Some(slots);
        };
        // Only narrow this probe round. The transaction still checks live
        // occupancy and all resource reservations before granting a slot.
        for candidate in &decision.candidates {
            let node = candidate.node;
            if let Verdict::Eligible { rank } = &candidate.verdict
                && let Some(threshold) = thresholds.get(&node)
                && resources.runners.contains_key(&node)
                && slots.contains_key(&node)
                && !rank.iter().any(|reason| {
                    matches!(reason, RankReason::Load { milli } if *milli < threshold.get())
                })
            {
                Arc::make_mut(&mut slots).insert(node, NonZeroU16::MIN);
            }
        }
        Some(slots)
    }

    /// Configures private, authority-scoped limits before serving commands.
    #[doc(hidden)]
    pub fn set_runner_limits(&mut self, limits: Option<Arc<HashMap<NodeId, NonZeroU16>>>) {
        self.runner_limits = limits;
    }

    /// Sets authority resource budgets before processing any managed work.
    #[doc(hidden)]
    pub fn set_resource_limits(&mut self, limits: Option<Arc<ResourceLimits>>) {
        self.resources = limits;
    }

    /// Sample slot pressure in one grouped read. This is a ranking hint. The
    /// authority still checks the live grants and adaptive limits at commit.
    #[doc(hidden)]
    pub fn routing_slots(
        &self,
        nodes: Vec<NodeId>,
    ) -> Result<fabric_core::managed::place::SlotUsage, CommitError> {
        let Some(limits) = &self.runner_limits else {
            return Ok(fabric_core::managed::place::SlotUsage::new());
        };
        let mut used: HashMap<_, _> = nodes
            .into_iter()
            .filter(|n| limits.contains_key(n))
            .map(|n| (n, 0))
            .collect();
        if !used.is_empty() {
            add_runner_usage(&self.conn, &mut used)?;
        }
        Ok(used
            .into_iter()
            .map(|(n, count)| (n, (count, limits[&n])))
            .collect())
    }

    /// How many jobs hold a live grant on each of `nodes`, a limit or not. A
    /// ranking hint like `routing_slots`. Unlike a claim, a superseded grant
    /// does not count: a machine that came back would look busy forever.
    #[doc(hidden)]
    pub fn running_jobs(
        &self,
        nodes: Vec<NodeId>,
    ) -> Result<fabric_core::managed::place::Running, CommitError> {
        let mut used: HashMap<_, _> = nodes.into_iter().map(|n| (n, 0)).collect();
        count_resources(
            &self.conn,
            "SELECT resource, count(*) FROM attempts
             WHERE status IN ('granted','running','unknown') GROUP BY resource",
            &mut used,
        )?;
        Ok(used.into_iter().collect())
    }

    /// Check an idle alternative and every heartbeat saturation hint in one
    /// grouped claim read. A released slot or unknown limit requires probing.
    /// This never replaces admission under the write lock.
    #[doc(hidden)]
    pub fn can_defer_probes(
        &self,
        eligible: &[NodeId],
        saturated: &[NodeId],
    ) -> Result<bool, CommitError> {
        let mut usage = eligible
            .iter()
            .chain(saturated)
            .map(|node| (*node, 0))
            .collect();
        add_runner_usage(&self.conn, &mut usage)?;
        for node in saturated {
            let Some(limit) = self
                .runner_limits
                .as_ref()
                .and_then(|limits| limits.get(node))
            else {
                return Ok(false);
            };
            if usage.get(node).is_none_or(|&n| n < u64::from(limit.get())) {
                return Ok(false);
            }
        }
        for &node in eligible {
            if usage.get(&node) == Some(&0) && !self.runner_draining(node)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Keep only dedicated worker identities with no outstanding grants.
    /// Advisory before provisioning; grant admission still checks in its transaction.
    #[doc(hidden)]
    pub fn idle_runners(&self, nodes: Vec<NodeId>) -> Result<Vec<NodeId>, CommitError> {
        let mut usage = nodes.iter().map(|node| (*node, 0)).collect();
        add_runner_usage(&self.conn, &mut usage)?;
        let mut idle = Vec::new();
        for node in nodes {
            if usage.get(&node) == Some(&0) && !self.runner_draining(node)? {
                idle.push(node);
            }
        }
        Ok(idle)
    }

    /// Applies a command once.
    ///
    /// A key seen before with the same command answers with the stored
    /// bytes and commits nothing; with another command it is refused as
    /// `OperationConflict`. A command the domain refuses is stored as
    /// rejected under its key, so a retry gets the same refusal. `ids`
    /// are fresh ids the command may use and the time of the commit.
    pub fn submit(
        &mut self,
        envelope: &Envelope<Command>,
        ids: NewIds,
    ) -> Result<Answer, CommitError> {
        let digest = request_digest(envelope).map_err(|e| CommitError::Encode(e.to_string()))?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let answer = Self::submit_in(
            &tx,
            envelope,
            ids,
            digest,
            self.runner_limits.as_deref(),
            self.resources.as_deref(),
        )?;
        if !answer.replayed {
            Self::commit_submission(tx)?;
        }
        Ok(answer)
    }

    /// Admit an explicit group of ready creates in order, with one durability
    /// barrier. A conflict or refusal rolls back every new key. Earlier committed
    /// keys retain their original answers even across a lost group reply.
    /// Independent calls to [`Self::submit`] never wait for a group.
    pub fn submit_group(
        &mut self,
        group: &[(Envelope<Command>, NewIds)],
    ) -> Result<Vec<Answer>, CommitError> {
        if !(1..=100).contains(&group.len())
            || group.iter().any(|(e, _)| {
                e.job.is_some()
                    || e.expected.is_some()
                    || !matches!(e.body, Command::CreateJob { .. })
            })
        {
            return Err(DomainError::BadEnvelope.into());
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut answers = Vec::with_capacity(group.len());
        for (envelope, ids) in group {
            let digest =
                request_digest(envelope).map_err(|e| CommitError::Encode(e.to_string()))?;
            let answer = Self::submit_in(
                &tx,
                envelope,
                *ids,
                digest,
                self.runner_limits.as_deref(),
                self.resources.as_deref(),
            )?;
            if let StoredResult::Rejected(reason) = answer.result {
                return Err(CommitError::GroupRejected {
                    key: envelope.key.clone(),
                    reason: Box::new(reason),
                    replayed: answer.replayed,
                });
            }
            answers.push(answer);
        }
        if answers.iter().any(|a| !a.replayed) {
            Self::commit_submission(tx)?;
        }
        Ok(answers)
    }

    fn commit_submission(tx: rusqlite::Transaction<'_>) -> Result<(), CommitError> {
        crashpoint::reached("submit.before_commit");
        tx.commit()?;
        crashpoint::reached("submit.after_commit");
        Ok(())
    }

    fn submit_in(
        tx: &rusqlite::Transaction<'_>,
        envelope: &Envelope<Command>,
        ids: NewIds,
        digest: RequestDigest,
        runner_limits: Option<&HashMap<NodeId, NonZeroU16>>,
        resources: Option<&ResourceLimits>,
    ) -> Result<Answer, CommitError> {
        provider::refuse_provider_key(tx, &envelope.key)?;
        checkpoint_consumer::refuse_reserved_key(tx, &envelope.key)?;
        review_approval::refuse_approval_key(tx, &envelope.key)?;
        if let Some((stored_digest, bytes)) = tx
            .query_row(
                "SELECT request_digest, result FROM operations WHERE op_key = ?1",
                [envelope.key.as_str()],
                |r| Ok((r.get::<_, [u8; 32]>(0)?, r.get::<_, Vec<u8>>(1)?)),
            )
            .optional()?
        {
            if RequestDigest::from_bytes(stored_digest) != digest {
                return Err(DomainError::OperationConflict {
                    key: envelope.key.clone(),
                }
                .into());
            }
            let result = StoredResult::decode(&bytes).map_err(|e| CommitError::Corrupt {
                job: envelope.job,
                reason: format!("the answer under {}: {e}", envelope.key),
            })?;
            return Ok(Answer {
                result,
                bytes,
                replayed: true,
            });
        }
        let state = match envelope.job {
            Some(job) => load_state(tx, job)?,
            None => None,
        };
        let kind = envelope.body.kind();
        let accepted = provider::accept(tx, state.as_ref(), envelope, &ids)?;
        let (result, bytes) = match accepted {
            Err(DomainError::Broken { reason }) => {
                return Err(CommitError::Corrupt {
                    job: envelope.job,
                    reason,
                });
            }
            Err(refusal) => {
                let result = StoredResult::Rejected(refusal);
                let bytes = result
                    .encode()
                    .map_err(|e| CommitError::Encode(e.to_string()))?;
                tx.execute(
                    "INSERT INTO operations (operation_id, op_key, request_digest, job_id, kind,
                                             expected_revision, accepted_rev, status, result,
                                             accepted_ms, updated_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL, 'rejected', ?7, ?8, ?8)",
                    params![
                        ids.operation.to_bytes(),
                        envelope.key.as_str(),
                        digest.to_bytes(),
                        state.as_ref().map(|s| s.job.id.to_bytes()),
                        kind.name(),
                        envelope.expected.map(|r| sql_u64(r.get())).transpose()?,
                        bytes,
                        sql_u64(ids.at_ms)?,
                    ],
                )?;
                (result, bytes)
            }
            Ok(transition) => {
                check_runner_capacity(tx, runner_limits, &transition)?;
                if let Some(resources) = resources {
                    resources.check(tx, state.as_ref(), &transition)?;
                }
                write_accepted(tx, envelope, &ids, digest, state, &transition)?
            }
        };
        Ok(Answer {
            result,
            bytes,
            replayed: false,
        })
    }

    /// Records what an executor reports about an attempt or an operation,
    /// behind the fence (ADR 0028): `token` is the grant the executor
    /// acts under and `from` the authenticated peer it reported from,
    /// `None` on the authority's own host. A token the fence refuses
    /// writes `StaleObservationRefused` (when stale) or
    /// `CoveredWriteRefused` and nothing else, and the verdict is
    /// returned. A report that changes nothing writes nothing.
    pub fn observe(
        &mut self,
        token: &GrantToken,
        from: Option<NodeId>,
        observation: &Observation,
        at_ms: u64,
    ) -> Result<Result<Transition, FenceVerdict>, CommitError> {
        self.fenced_change(
            token,
            from,
            CoveredPath::JournalOperation,
            true,
            at_ms,
            |state| apply_observation(state, observation),
        )
    }

    /// Marks an operation on an executor's report, behind the fence.
    pub fn mark(
        &mut self,
        token: &GrantToken,
        from: Option<NodeId>,
        operation: OperationId,
        mark: OperationMark,
        at_ms: u64,
    ) -> Result<Result<Transition, FenceVerdict>, CommitError> {
        self.fenced_change(
            token,
            from,
            CoveredPath::JournalOperation,
            false,
            at_ms,
            |state| mark_operation(state, operation, mark),
        )
    }

    /// Runs the fence for a covered write other than a journal operation
    /// (a ledger append, a bundle publish, a facade outcome), in a
    /// transaction of its own. `Live` returns `Ok(())` and the caller
    /// writes; any other verdict commits `CoveredWriteRefused` and returns
    /// the verdict. Nothing else changes.
    pub fn fence(
        &mut self,
        token: &GrantToken,
        path: CoveredPath,
        from: Option<NodeId>,
        at_ms: u64,
    ) -> Result<Result<(), FenceVerdict>, CommitError> {
        Ok(self
            .fenced_change(token, from, path, false, at_ms, |state| {
                Ok(Transition {
                    revision: state.job.revision,
                    events: Vec::new(),
                })
            })?
            .map(|_| ()))
    }

    /// The authority's own observations (`ResourceUnavailable`,
    /// `ResourceReachable`, and `Lost` from `recover`): no runner presents
    /// a grant, so no fence runs; the M2 generation check still does.
    pub fn observe_authority(
        &mut self,
        job: JobId,
        observation: &Observation,
        at_ms: u64,
    ) -> Result<Transition, CommitError> {
        self.observe_checked(job, observation, at_ms, false)
    }

    /// Try a placement without settling the operation if admission would park it.
    /// A refused grant lets the caller try another route with the same operation.
    pub fn observe_requiring_grant(
        &mut self,
        job: JobId,
        observation: &Observation,
        at_ms: u64,
    ) -> Result<Transition, CommitError> {
        self.observe_checked(job, observation, at_ms, true)
    }

    fn observe_checked(
        &mut self,
        job: JobId,
        observation: &Observation,
        at_ms: u64,
        require_grant: bool,
    ) -> Result<Transition, CommitError> {
        // A placement that grants is a replacement like any grant: the
        // barrier of ADR 0022 applies (docs/managed-jobs.md, M5 rules).
        let placing = matches!(
            observation,
            Observation::Placed {
                decision: PlacementDecision {
                    chosen: Some(_),
                    ..
                },
                ..
            }
        );
        let blocker = if placing {
            self.replacement_blockers(job)?
                .first()
                .map(provider::Blocker::operation)
        } else {
            None
        };
        let limits = self.placement_limits(observation);
        let resources = self.resources.clone();
        let transition = self.change(job, at_ms, |tx, state| {
            if let Some(operation) = blocker {
                return Err(DomainError::ReplacementBlocked { operation }.into());
            }
            let transition = if let Some(resources) = &resources {
                resources.place(tx, state, observation, limits.as_deref(), at_ms)?
            } else {
                choose_placement(tx, state, observation, limits.as_deref(), at_ms)?
            };
            if require_grant
                && !transition
                    .events
                    .iter()
                    .any(|e| matches!(e, ManagedEvent::AttemptGranted { .. }))
            {
                return Err(CommitError::NoRunnerGrant);
            }
            Ok(transition)
        })?;
        if placing {
            crashpoint::reached("placement.after_commit");
        }
        if matches!(observation, Observation::Checkpointed { .. })
            && transition.events.iter().any(|e| {
                matches!(
                    e,
                    ManagedEvent::AttemptObserved {
                        status: AttemptStatus::Checkpointed { .. },
                        ..
                    }
                )
            })
        {
            crashpoint::reached("continue.after_cut");
        }
        Ok(transition)
    }

    /// The authority's own marks: `Dispatched` right before an effect is
    /// asked for, so a crash after this commit can never dispatch it
    /// again, and `Unknown` from `recover`. No fence runs.
    pub fn mark_authority(
        &mut self,
        job: JobId,
        operation: OperationId,
        mark: OperationMark,
        at_ms: u64,
    ) -> Result<Transition, CommitError> {
        let transition = self.change(job, at_ms, |_, state| {
            Ok(mark_operation(state, operation, mark)?)
        })?;
        if mark == OperationMark::Dispatched {
            crashpoint::reached("dispatch.after_commit");
        }
        Ok(transition)
    }

    /// Commits `CheckpointAcknowledged` for `ack` after the core rule
    /// accepted it; the evidence row and the projection column are
    /// written in the same transaction (ADR 0028).
    pub fn acknowledge(
        &mut self,
        job: JobId,
        ack: &CheckpointAck,
        at_ms: u64,
    ) -> Result<Transition, CommitError> {
        self.change(job, at_ms, |tx, state| {
            if model_gate::model_fenced(tx, ack.attempt)?
                && state
                    .checkpoint(ack.snapshot)
                    .is_none_or(|cut| cut.ack.is_none())
            {
                return Err(DomainError::NotLive {
                    attempt: ack.attempt,
                }
                .into());
            }
            Ok(acknowledge(state, ack)?)
        })
    }

    /// Records why an automatic restart of `attempt` did not happen (ADR
    /// 0028); the job stays under `Block`.
    pub fn recovery_blocked(
        &mut self,
        job: JobId,
        attempt: AttemptId,
        reason: RecoveryBlock,
        at_ms: u64,
    ) -> Result<Transition, CommitError> {
        self.change(job, at_ms, |_, state| {
            Ok(record_recovery_block(state, attempt, reason)?)
        })
    }

    /// The job's acknowledged checkpoints, newest first.
    pub fn acknowledged(&self, job: JobId) -> Result<Vec<CheckpointAck>, CommitError> {
        let state = load_state(&self.conn, job)?.ok_or(DomainError::UnknownJob { job })?;
        Ok(state.acknowledged().into_iter().cloned().collect())
    }

    /// One covered write: the fence in the write's own transaction, then
    /// `rule` when the token is live. `report` says a stale token is
    /// recorded as `StaleObservationRefused` (a report) rather than
    /// `CoveredWriteRefused`. A refusal is recorded once per attempt,
    /// path and verdict while the journal is open, and a token that names
    /// no attempt of the job (`UnknownAttempt`) is refused without a
    /// record, as `UnknownJob` is: there is nothing to record it against,
    /// and any peer can make such tokens up at wire speed.
    fn fenced_change(
        &mut self,
        token: &GrantToken,
        from: Option<NodeId>,
        path: CoveredPath,
        report: bool,
        at_ms: u64,
        rule: impl FnOnce(&ManagedState) -> Result<Transition, DomainError>,
    ) -> Result<Result<Transition, FenceVerdict>, CommitError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let state = load_state(&tx, token.job)?;
        let verdict = fence(state.as_ref(), token, from);
        if !verdict.allows() {
            // No job, or no such attempt: nothing to record it against.
            let Some(state) = state else {
                return Ok(Err(verdict));
            };
            if verdict == FenceVerdict::UnknownAttempt {
                return Ok(Err(verdict));
            }
            // The same refusal again: refused, not recorded again.
            if self
                .refused
                .get(&(token.attempt, path))
                .is_some_and(|seen| same_refusal(seen, &verdict))
            {
                return Ok(Err(verdict));
            }
            let event = match verdict {
                FenceVerdict::Stale { current } if report => {
                    ManagedEvent::StaleObservationRefused {
                        attempt: token.attempt,
                        generation: token.generation,
                        current,
                    }
                }
                ref verdict => ManagedEvent::CoveredWriteRefused {
                    path,
                    attempt: token.attempt,
                    generation: token.generation,
                    verdict: verdict.clone(),
                },
            };
            let refused = Transition {
                revision: state.job.revision.next().ok_or(DomainError::Exhausted)?,
                events: vec![event],
            };
            write_transition(&tx, Some(state), &refused, None, at_ms)?;
            tx.commit()?;
            self.refused.insert((token.attempt, path), verdict.clone());
            return Ok(Err(verdict));
        }
        let state = state.ok_or(DomainError::UnknownJob { job: token.job })?;
        let transition = rule(&state)?;
        if transition.events.is_empty() {
            return Ok(Ok(transition));
        }
        check_runner_capacity(&tx, self.runner_limits.as_deref(), &transition)?;
        if let Some(resources) = &self.resources {
            resources.check(&tx, Some(&state), &transition)?;
        }
        write_transition(&tx, Some(state), &transition, None, at_ms)?;
        tx.commit()?;
        Ok(Ok(transition))
    }

    fn change(
        &mut self,
        job: JobId,
        at_ms: u64,
        rule: impl FnOnce(&rusqlite::Transaction<'_>, &ManagedState) -> Result<Transition, CommitError>,
    ) -> Result<Transition, CommitError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let state = load_state(&tx, job)?.ok_or(DomainError::UnknownJob { job })?;
        let transition = rule(&tx, &state)?;
        if transition.events.is_empty() {
            return Ok(transition);
        }
        write_transition(&tx, Some(state), &transition, None, at_ms)?;
        tx.commit()?;
        Ok(transition)
    }

    /// A managed job's state, or `None` when the journal has no such job.
    pub fn job(&self, job: JobId) -> Result<Option<ManagedState>, CommitError> {
        load_state(&self.conn, job)
    }

    /// Whether the journal holds `job`.
    pub fn contains(&self, job: JobId) -> Result<bool, CommitError> {
        Ok(self
            .conn
            .query_row(
                "SELECT 1 FROM jobs WHERE job_id = ?1",
                [job.to_bytes()],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    /// Only jobs that could have a launchable grant, in the same order as
    /// `jobs`: a `granted` attempt, or one made `unknown` by silence before
    /// it was ever seen started, whose runner may never have had the launch.
    /// A grant can still be cancelled or superseded. The authority
    /// validates the operation and generation immediately before sending.
    #[doc(hidden)]
    pub fn jobs_with_grants(&self) -> Result<Vec<JobId>, CommitError> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT j.job_id FROM attempts a JOIN jobs j ON j.job_id = a.job_id
             WHERE a.generation = j.generation AND (a.status = 'granted'
                 OR (a.status = 'unknown' AND a.unavailable_since_ms IS NOT NULL
                     AND EXISTS (SELECT 1 FROM operations o
                         WHERE o.operation_id = a.granted_by AND o.status != 'succeeded')))
             ORDER BY j.created_ms, j.job_id",
        )?;
        let rows = stmt.query_map([], |r| r.get::<_, [u8; 16]>(0))?;
        Ok(rows
            .map(|r| r.map(JobId::from_bytes))
            .collect::<Result<_, _>>()?)
    }

    /// Avoid rebuilding historical projections on an idle dispatch pass.
    #[doc(hidden)]
    pub fn has_accepted_operations(&self) -> Result<bool, CommitError> {
        Ok(self
            .conn
            .prepare_cached("SELECT EXISTS (SELECT 1 FROM operations WHERE status = 'accepted')")?
            .query_row([], |row| row.get(0))?)
    }

    /// The jobs with a command that is not settled, in the order of `jobs`:
    /// only these can change what dispatch takes next. The query names the
    /// settled states, so a state added later counts as open until it is
    /// named here too.
    #[doc(hidden)]
    pub fn jobs_to_dispatch(&self) -> Result<Vec<JobId>, CommitError> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT job_id FROM jobs WHERE job_id IN (
                 SELECT job_id FROM operations WHERE status NOT IN
                 ('succeeded', 'failed', 'cancelled', 'rejected', 'unknown'))
             ORDER BY created_ms, job_id",
        )?;
        let rows = stmt.query_map([], |r| r.get::<_, [u8; 16]>(0))?;
        Ok(rows
            .map(|r| r.map(JobId::from_bytes))
            .collect::<Result<_, _>>()?)
    }

    /// A continue with a grant has already passed handoff placement.
    #[doc(hidden)]
    pub fn has_unplaced_continues(&self) -> Result<bool, CommitError> {
        Ok(self
            .conn
            .prepare_cached(
                "SELECT EXISTS (SELECT 1 FROM operations o
             WHERE o.kind = 'continue' AND o.status = 'dispatched'
             AND NOT EXISTS (SELECT 1 FROM attempts a
                 WHERE a.job_id = o.job_id AND a.granted_by = o.operation_id))",
            )?
            .query_row([], |row| row.get(0))?)
    }

    /// Every managed job, oldest first.
    pub fn jobs(&self) -> Result<Vec<JobId>, CommitError> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT job_id FROM jobs ORDER BY created_ms, job_id")?;
        let rows = stmt.query_map([], |r| r.get::<_, [u8; 16]>(0))?;
        Ok(rows
            .map(|r| r.map(JobId::from_bytes))
            .collect::<Result<_, _>>()?)
    }

    /// Hands `each` every job, one at a time, the highest id first, all of
    /// one state of the journal. An id starts with the time it was made, so
    /// this is newest first unless a clock moved.
    ///
    /// It fails when [`Journal::job`] fails on any job, with the error of
    /// the first such job in the order of [`Journal::jobs`]. The operations
    /// and events that `job` reads are checked for that and not kept.
    pub fn each_job(&self, each: impl FnMut(JobRows)) -> Result<(), CommitError> {
        let state = self.conn.unchecked_transaction()?;
        let read = project::each_job(&state, each);
        if read.is_err() || !project::rest_reads(&state).unwrap_or(false) {
            for job in self.jobs()? {
                self.job(job)?;
            }
        }
        read
    }

    /// Acceptance and optional successful initial placement sequence for each create.
    /// A later continue, child or failover never charges the initial queue.
    /// This read uses committed journal order, independent of wall clock skew.
    pub fn create_sequences(&self) -> Result<HashMap<JobId, CreateSequence>, CommitError> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT o.job_id, o.first_seq, p.seq
             FROM operations o LEFT JOIN placements p
               ON p.job_id = o.job_id AND p.kind = 'initial' AND p.chosen IS NOT NULL
             WHERE o.kind = 'create_job' AND o.accepted_rev IS NOT NULL",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                JobId::from_bytes(r.get(0)?),
                CreateSequence {
                    accepted: get_u64(r, 1)?,
                    grant: match r.get_ref(2)? {
                        rusqlite::types::ValueRef::Null => None,
                        _ => Some(get_u64(r, 2)?),
                    },
                },
            ))
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// The operation stored under `key`, accepted or rejected.
    pub fn operation(&self, key: &OperationKey) -> Result<Option<Operation>, CommitError> {
        let row = self
            .conn
            .query_row(
                "SELECT operation_id, request_digest, job_id, expected_revision, status, result
                 FROM operations WHERE op_key = ?1",
                [key.as_str()],
                |r| {
                    Ok((
                        r.get::<_, [u8; 16]>(0)?,
                        r.get::<_, [u8; 32]>(1)?,
                        r.get::<_, Option<[u8; 16]>>(2)?,
                        r.get::<_, Option<i64>>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, Vec<u8>>(5)?,
                    ))
                },
            )
            .optional()?;
        let Some((id, digest, job, expected, status, result)) = row else {
            return Ok(None);
        };
        let job = job.map(JobId::from_bytes);
        let corrupt = |reason: String| CommitError::Corrupt { job, reason };
        let status = match status.as_str() {
            "rejected" => {
                match StoredResult::decode(&result).map_err(|e| corrupt(e.to_string()))? {
                    StoredResult::Rejected(refusal) => OperationStatus::Rejected { refusal },
                    StoredResult::Accepted(_) => return Err(corrupt("a rejected accept".into())),
                }
            }
            "accepted" => OperationStatus::Accepted,
            "dispatched" => OperationStatus::Dispatched,
            "succeeded" => OperationStatus::Succeeded,
            "failed" => OperationStatus::Failed,
            "cancelled" => OperationStatus::Cancelled,
            "unknown" => OperationStatus::Unknown,
            other => return Err(corrupt(format!("operation status {other}"))),
        };
        Ok(Some(Operation {
            id: OperationId::from_bytes(id),
            key: key.clone(),
            job,
            expected_revision: expected
                .map(|n| {
                    u64::try_from(n)
                        .ok()
                        .and_then(WorkRevision::new)
                        .ok_or_else(|| corrupt(format!("expected revision {n}")))
                })
                .transpose()?,
            digest: RequestDigest::from_bytes(digest),
            status,
        }))
    }

    /// Up to `limit` events of `job` after `after`, in order.
    pub fn events(
        &self,
        job: JobId,
        after: Option<EventSeq>,
        limit: u32,
    ) -> Result<Vec<StoredEvent>, CommitError> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT seq, body FROM events WHERE job_id = ?1 AND seq > ?2 ORDER BY seq LIMIT ?3",
        )?;
        let after = sql_u64(after.map_or(0, EventSeq::get))?;
        let rows = stmt.query_map(params![job.to_bytes(), after, limit], |r| {
            Ok((get_u64(r, 0)?, r.get::<_, Vec<u8>>(1)?))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (seq, body) = row?;
            let corrupt = |reason: String| CommitError::Corrupt {
                job: Some(job),
                reason,
            };
            out.push(StoredEvent {
                seq: EventSeq::new(seq).ok_or_else(|| corrupt("event seq 0".into()))?,
                frame: EventFrame::decode(&body).map_err(|e| corrupt(e.to_string()))?,
            });
        }
        Ok(out)
    }

    /// Checks every job: each event decodes, belongs to its job, carries
    /// its digest and links to the job's previous event; the replay of the
    /// events is the stored projection; the stored answer of every accepted
    /// operation decodes. Repairs nothing (replay rule 1).
    #[allow(
        clippy::too_many_lines,
        reason = "one check per invariant, in the order the tables depend on each other"
    )]
    pub fn verify(&self) -> Result<VerifyReport, CommitError> {
        let mut report = VerifyReport {
            jobs: 0,
            events: 0,
            operations: 0,
        };
        for job in self.jobs()? {
            report.jobs += 1;
            let corrupt = |reason: String| CommitError::Corrupt {
                job: Some(job),
                reason,
            };
            let mut stmt = self.conn.prepare_cached(
                "SELECT seq, revision, body, digest, prev_digest FROM events
                 WHERE job_id = ?1 ORDER BY seq",
            )?;
            let rows = stmt.query_map([job.to_bytes()], |r| {
                Ok((
                    get_u64(r, 0)?,
                    get_u64(r, 1)?,
                    r.get::<_, Vec<u8>>(2)?,
                    r.get::<_, [u8; 32]>(3)?,
                    r.get::<_, Option<[u8; 32]>>(4)?,
                ))
            })?;
            let mut history = Vec::new();
            let mut prev = None;
            let mut last_seq = 0;
            for row in rows {
                let (seq, revision, body, digest, prev_digest) = row?;
                report.events += 1;
                let frame =
                    EventFrame::decode(&body).map_err(|e| corrupt(format!("event {seq}: {e}")))?;
                if EventFrame::digest(&body).to_bytes() != digest {
                    return Err(corrupt(format!("event {seq} does not match its digest")));
                }
                if frame.prev.map(fabric_core::managed::EventDigest::to_bytes) != prev_digest
                    || prev_digest != prev
                {
                    return Err(corrupt(format!(
                        "event {seq} does not link to the one before"
                    )));
                }
                if frame.job != job || frame.revision.get() != revision {
                    return Err(corrupt(format!("event {seq} belongs elsewhere")));
                }
                prev = Some(digest);
                last_seq = seq;
                history.push((frame.revision, frame.event));
            }
            let replayed = replay(job, &history).map_err(|e| corrupt(e.to_string()))?;
            let stored = load_state(&self.conn, job)?;
            if stored.as_ref() != Some(&replayed) {
                return Err(CommitError::ProjectionMismatch { job });
            }
            let head: i64 = self.conn.query_row(
                "SELECT head_seq FROM jobs WHERE job_id = ?1",
                [job.to_bytes()],
                |r| r.get(0),
            )?;
            if u64::try_from(head).ok() != Some(last_seq) {
                return Err(CommitError::ProjectionMismatch { job });
            }
            for (table, kind) in [
                ("placements", "placement_decided"),
                ("continuations", "continuation_recorded"),
            ] {
                let rows: i64 = self.conn.query_row(
                    &format!("SELECT count(*) FROM {table} WHERE seq IN (SELECT seq FROM events WHERE job_id = ?1)"),
                    [job.to_bytes()],
                    |r| r.get(0),
                )?;
                let events: i64 = self.conn.query_row(
                    "SELECT count(*) FROM events WHERE job_id = ?1 AND kind = ?2",
                    params![job.to_bytes(), kind],
                    |r| r.get(0),
                )?;
                if rows != events {
                    return Err(CommitError::ProjectionMismatch { job });
                }
            }
        }
        let mut stmt = self
            .conn
            .prepare_cached("SELECT op_key, kind, status, result FROM operations")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Vec<u8>>(3)?,
            ))
        })?;
        for row in rows {
            let (key, kind, status, result) = row?;
            report.operations += 1;
            let corrupt = |reason: String| CommitError::Corrupt { job: None, reason };
            let answer = StoredResult::decode(&result)
                .map_err(|e| corrupt(format!("the answer under {key}: {e}")))?;
            let rejected = matches!(answer, StoredResult::Rejected(_));
            if rejected != (status == "rejected") || CommandKind::from_name(&kind).is_none() {
                return Err(corrupt(format!(
                    "operation {key} does not match its answer"
                )));
            }
        }
        checkpoint_consumer::verify_bindings(self)?;
        review_approval::verify_approvals(self)?;
        Ok(report)
    }

    /// Restart recovery (docs/managed-jobs.md, replay rules 2 to 4), one
    /// committed change per operation or attempt it touches.
    ///
    /// An operation left `dispatched` becomes `unknown` and is never
    /// dispatched again. With runner admission enabled, a continue with
    /// a valid restart point and no grant can still await placement.
    /// A dispatched provider operation becomes unknown (ADR 0021),
    /// listed in `provider_unknown`. An attempt left `granted` or `running` becomes
    /// `lost` only when `probe` verifies its group is gone, and `running`
    /// only when `probe` verifies it runs; `CannotTell` leaves it as it
    /// is. Nothing is granted. Grants still `accepted` whose attempt is
    /// still `granted` at the job's current generation, read after the
    /// probes, are returned for the caller to dispatch once, each after
    /// `mark(Dispatched)`; a lost or running attempt is never offered.
    pub fn recover(
        &mut self,
        at_ms: u64,
        mut probe: impl FnMut(&Attempt) -> Liveness,
    ) -> Result<Recovery, CommitError> {
        let mut out = Recovery::default();
        for (job, operation) in self.provider_dispatched()? {
            self.provider_record(
                operation,
                ProviderStatus::Unknown,
                &ProviderAnswer::default(),
                None,
                at_ms,
            )?;
            out.provider_unknown.push((job, operation));
        }
        for job in self.jobs()? {
            let Some(state) = self.job(job)? else {
                continue;
            };
            for op in &state.operations {
                if op.status == OperationStatus::Dispatched && state.portable_cut(op.id).is_none() {
                    // An opt-in capacity wait may follow a committed cut.
                    // When no attempt remains live and no grant was written
                    // for this continue, dispatch can place it without
                    // repeating the cut or any runner-side effect.
                    if (self.runner_limits.is_some()
                        || self.resources.is_some()
                        || self.conn.query_row(
                            "SELECT EXISTS(SELECT 1 FROM runner_drains)",
                            [],
                            |row| row.get::<_, bool>(0),
                        )?)
                        && state.live_attempt().is_none()
                        && !state.attempts.iter().any(|a| a.granted_by == op.id)
                        && matches!(
                            state.request(op.id).and_then(EffectRequest::continuation),
                            Some((task, _))
                                if state.task(task).is_some_and(|t| t.state == TaskState::Open)
                                    && continue_start(&state, task).is_ok()
                        )
                    {
                        continue;
                    }
                    self.mark_authority(job, op.id, OperationMark::Unknown, at_ms)?;
                    out.unknown.push((job, op.id));
                }
            }
            let mut observed = false;
            for attempt in state
                .attempts
                .iter()
                .filter(|a| matches!(a.status, AttemptStatus::Granted | AttemptStatus::Running))
            {
                let report = match (probe(attempt), &attempt.status) {
                    (Liveness::Gone, _) => Observation::Lost {
                        attempt: attempt.id,
                        generation: attempt.generation,
                    },
                    (Liveness::Running, AttemptStatus::Granted) => Observation::Started {
                        attempt: attempt.id,
                        generation: attempt.generation,
                    },
                    _ => continue,
                };
                let lost = matches!(report, Observation::Lost { .. });
                self.observe_authority(job, &report, at_ms)?;
                observed = true;
                if lost {
                    out.lost.push((job, attempt.id));
                } else {
                    out.running.push((job, attempt.id));
                }
            }
            let now = if observed {
                match self.job(job)? {
                    Some(now) => now,
                    None => continue,
                }
            } else {
                state
            };
            for op in &now.operations {
                if now.grant_may_dispatch(op.id) {
                    out.to_dispatch.push((job, op.id));
                } else if op.status == OperationStatus::Accepted
                    && op.kind != CommandKind::StartAttempt
                {
                    out.to_effect.push((job, op.id, op.kind));
                }
            }
        }
        Ok(out)
    }

    /// The notes of `job`, each with the revision it was recorded at, in order.
    pub fn notes(&self, job: JobId) -> Result<Vec<(WorkRevision, Note)>, CommitError> {
        let mut out = Vec::new();
        for frame in self.frames_of_kind(job, "note_recorded")? {
            if let ManagedEvent::NoteRecorded { note } = frame.event {
                out.push((frame.revision, note));
            }
        }
        Ok(out)
    }

    /// The placement decisions of `job`, oldest first, each with its event's seq.
    pub fn placements(
        &self,
        job: JobId,
    ) -> Result<Vec<(EventSeq, PlacementDecision)>, CommitError> {
        let mut out = Vec::new();
        for (seq, frame) in self.frames_with_seq(job, "placement_decided")? {
            if let ManagedEvent::PlacementDecided { decision, .. } = frame.event {
                out.push((seq, decision));
            }
        }
        Ok(out)
    }

    /// The continuations of `job`, oldest first: the new attempt, the
    /// attempt it continued, the fidelity achieved and the package used.
    #[allow(
        clippy::type_complexity,
        reason = "the tuple is the contract's row shape (docs/managed-jobs.md, Journal)"
    )]
    pub fn continuations(
        &self,
        job: JobId,
    ) -> Result<Vec<(AttemptId, AttemptId, Fidelity, Option<PackageDigest>)>, CommitError> {
        let mut out = Vec::new();
        for frame in self.frames_of_kind(job, "continuation_recorded")? {
            if let ManagedEvent::ContinuationRecorded {
                attempt,
                from,
                achieved,
                package,
                ..
            } = frame.event
            {
                out.push((attempt, from, achieved, package));
            }
        }
        Ok(out)
    }

    /// The last receipts recorded for `job`'s `attempt`, by a cut or by a
    /// report; empty when none were. The read walks the job's own events
    /// newest first through `events_by_job` and stops at the first match,
    /// so another job's history costs it nothing.
    pub fn receipts(
        &self,
        job: JobId,
        attempt: AttemptId,
    ) -> Result<Vec<TaskReceipt>, CommitError> {
        let mut stmt = self.conn.prepare_cached(RECEIPTS_SQL)?;
        let rows = stmt.query_map([job.to_bytes()], |r| r.get::<_, Vec<u8>>(0))?;
        for row in rows {
            let body = row?;
            let frame = EventFrame::decode(&body).map_err(|e| CommitError::Corrupt {
                job: Some(job),
                reason: e.to_string(),
            })?;
            match frame.event {
                ManagedEvent::ReceiptsRecorded {
                    attempt: a,
                    receipts,
                }
                | ManagedEvent::CheckpointCutRecorded {
                    attempt: a,
                    receipts,
                    ..
                } if a == attempt => return Ok(receipts),
                _ => {}
            }
        }
        Ok(Vec::new())
    }

    /// The digest of `job`'s newest event, the head its next event links
    /// to; `None` for a job with none.
    pub fn head(&self, job: JobId) -> Result<Option<EventDigest>, CommitError> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT digest FROM events WHERE job_id = ?1 ORDER BY seq DESC LIMIT 1",
        )?;
        let digest = stmt
            .query_row([job.to_bytes()], |r| r.get::<_, [u8; 32]>(0))
            .optional()?;
        Ok(digest.map(EventDigest::from_bytes))
    }

    /// The newest cut recorded for `job`'s `attempt`: its snapshot and its
    /// digest; `None` when the attempt was never cut.
    pub fn last_cut(
        &self,
        job: JobId,
        attempt: AttemptId,
    ) -> Result<Option<(SnapshotId, CutDigest)>, CommitError> {
        Ok(self
            .frames_of_kind(job, "checkpoint_cut_recorded")?
            .into_iter()
            .rev()
            .find_map(|frame| match frame.event {
                ManagedEvent::CheckpointCutRecorded {
                    attempt: a,
                    snapshot,
                    cut,
                    ..
                } if a == attempt => Some((snapshot, cut)),
                _ => None,
            }))
    }

    fn frames_of_kind(&self, job: JobId, kind: &str) -> Result<Vec<EventFrame>, CommitError> {
        Ok(self
            .frames_with_seq(job, kind)?
            .into_iter()
            .map(|(_, f)| f)
            .collect())
    }

    fn frames_with_seq(
        &self,
        job: JobId,
        kind: &str,
    ) -> Result<Vec<(EventSeq, EventFrame)>, CommitError> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT seq, body FROM events WHERE job_id = ?1 AND kind = ?2 ORDER BY seq",
        )?;
        let rows = stmt.query_map(params![job.to_bytes(), kind], |r| {
            Ok((get_u64(r, 0)?, r.get::<_, Vec<u8>>(1)?))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (seq, body) = row?;
            let corrupt = |reason: String| CommitError::Corrupt {
                job: Some(job),
                reason,
            };
            out.push((
                EventSeq::new(seq).ok_or_else(|| corrupt("event seq 0".into()))?,
                EventFrame::decode(&body).map_err(|e| corrupt(e.to_string()))?,
            ));
        }
        Ok(out)
    }

    /// Writes a consistent copy of the journal to `target`, which must not exist.
    pub fn backup_to(&self, target: &Path) -> Result<(), CommitError> {
        let text = target.to_str().ok_or_else(|| CommitError::Corrupt {
            job: None,
            reason: "the backup path is not UTF-8".into(),
        })?;
        self.conn.execute("VACUUM INTO ?1", [text])?;
        Ok(())
    }
}

/// Whether `verdict` repeats the refusal `seen` for one attempt and path.
/// A wrong node is one refusal whichever node sent it: the sender is not
/// part of the job's state, so two peers taking turns would otherwise grow
/// the history at wire speed (ADR 0028). Every other verdict changes only
/// as the job does.
fn same_refusal(seen: &FenceVerdict, verdict: &FenceVerdict) -> bool {
    match (seen, verdict) {
        (
            FenceVerdict::WrongNode { granted: a, .. },
            FenceVerdict::WrongNode { granted: b, .. },
        ) => a == b,
        _ => seen == verdict,
    }
}

#[cfg(test)]
mod tests;

fn write_accepted(
    tx: &Connection,
    envelope: &Envelope<Command>,
    ids: &NewIds,
    digest: RequestDigest,
    state: Option<ManagedState>,
    transition: &Transition,
) -> Result<(StoredResult, Vec<u8>), CommitError> {
    let job = state.as_ref().map_or(ids.job, |s| s.job.id);
    let result = StoredResult::Accepted(AcceptedOperation {
        operation: ids.operation,
        job,
        revision: transition.revision,
        events: transition.events.clone(),
    });
    let bytes = result
        .encode()
        .map_err(|e| CommitError::Encode(e.to_string()))?;
    let op = NewOperation {
        id: ids.operation,
        key: &envelope.key,
        digest,
        kind: envelope.body.kind(),
        expected: envelope.expected,
        result: &bytes,
    };
    write_transition(tx, state, transition, Some(&op), ids.at_ms)?;
    Ok((result, bytes))
}
