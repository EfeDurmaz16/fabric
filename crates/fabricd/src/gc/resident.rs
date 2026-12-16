//! The GC path already shares a bridge within one batch. Keep at most one
//! healthy Capsule session between batches of the same job and binding.
//! A lease actuator's exit certifies a provider stop. Never pool those here.
use std::collections::BTreeMap;
use std::fs::{File, Metadata};
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::sync::Arc;
use std::time::Duration;

use fabric_bridge::wire::Locator;
use fabric_bridge::{Bridge, Config};
use fabric_client::api::GcWorker;
use fabric_core::id::JobId;
use rustix::fs::{Mode, OFlags};
use tokio::process::Command;
use tokio::sync::Mutex;
use tokio::time::Instant;

use super::{Node, Provider, Worker};

const IDLE: Duration = Duration::from_secs(5);
const LIFETIME: Duration = Duration::from_mins(1);
const MAX_CONFIG: u64 = 1024 * 1024;

#[derive(Default)]
pub(crate) struct Resident(Arc<Mutex<Option<Idle>>>);

struct Idle {
    key: Key,
    bridge: Bridge,
    expires: Instant,
    retire: Instant,
    timer: tokio::task::AbortHandle,
}

#[derive(PartialEq, Eq)]
struct Stamp {
    dev: u64,
    inode: u64,
    len: u64,
    changed: (i64, i64),
    modified: (i64, i64),
}

fn stamp(meta: &Metadata) -> Option<Stamp> {
    (meta.is_file() && meta.mode() & 0o022 == 0).then(|| Stamp {
        dev: meta.dev(),
        inode: meta.ino(),
        len: meta.len(),
        changed: (meta.ctime(), meta.ctime_nsec()),
        modified: (meta.mtime(), meta.mtime_nsec()),
    })
}

// Neither the environment nor the config (which may contain grants) belongs
// in the cache. Only a fingerprint of what the child received survives.
#[derive(PartialEq, Eq)]
struct Key {
    job: JobId,
    spec: GcWorker,
    program: Stamp,
    config: Stamp,
    digest: blake3::Hash,
    binding: BTreeMap<String, String>,
}

impl Key {
    fn read(job: JobId, spec: GcWorker, mut hash: blake3::Hasher) -> Option<Self> {
        #[derive(serde::Deserialize)]
        struct Bound {
            binding: BTreeMap<String, String>,
        }
        // Docker's implicit current context is mutable outside the child.
        // Require an explicit provider binding even for fixture workers.
        let path = spec.config.as_ref()?.as_path();
        let expected = stamp(&path.symlink_metadata().ok()?)?;
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let file = File::from(rustix::fs::open(path, flags, Mode::empty()).ok()?);
        let config = stamp(&file.metadata().ok()?)?;
        if config != expected || config.len > MAX_CONFIG {
            return None;
        }
        let mut bytes = Vec::new();
        (&file).take(config.len + 1).read_to_end(&mut bytes).ok()?;
        if bytes.len() as u64 != config.len || stamp(&file.metadata().ok()?)? != config {
            return None;
        }
        let Bound { binding } = serde_json::from_slice(&bytes).ok()?;
        let program = stamp(&spec.program.as_path().symlink_metadata().ok()?)?;
        Some(Self {
            job,
            spec,
            program,
            config,
            binding,
            digest: hash.update(&bytes).finalize(),
        })
    }

    fn matches(&self, provider: &Provider) -> bool {
        if provider.label.job != self.job || provider.profile != self.spec.profile {
            return false;
        }
        provider
            .residual
            .locator
            .as_ref()
            .and_then(|l| serde_json::from_str(&l.text).ok())
            .and_then(|v| Locator::from_value(&v).ok())
            .is_some_and(|l| l.provider == self.spec.profile && l.scope == self.binding)
    }
}

/// Builds the worker command with basic process settings and only its provider's
/// credentials. Harness credentials stay with the node.
pub(super) fn command(spec: &GcWorker) -> Command {
    let mut command = Command::new(spec.program.as_path());
    command.env_clear();
    for (name, value) in std::env::vars_os() {
        let keep = name.to_str().is_some_and(|name| match name {
            "PATH" | "HOME" => true,
            "VERCEL_OIDC_TOKEN" | "VERCEL_TOKEN" => spec.profile == "vercel",
            _ => spec.profile == "docker" && name.starts_with("DOCKER_"),
        });
        if keep {
            command.env(name, value);
        }
    }
    command.arg("--profile").arg(&spec.profile);
    if let Some(config) = &spec.config {
        command.arg("--config").arg(config.as_path());
    }
    command
}

async fn identity(spec: &GcWorker, cmd: &Command, job: JobId) -> Option<Key> {
    if spec.config.is_none() || !matches!(spec.profile.as_str(), "fixture" | "docker" | "vercel") {
        return None;
    }
    let mut hash = blake3::Hasher::new();
    for (name, value) in cmd.as_std().get_envs() {
        for part in [name, value?] {
            let bytes = part.as_encoded_bytes();
            hash.update(&(bytes.len() as u64).to_le_bytes())
                .update(bytes);
        }
    }
    hash.update(&[0; 8]); // Empty name terminates the environment.
    let spec = spec.clone();
    tokio::task::spawn_blocking(move || Key::read(job, spec, hash))
        .await
        .ok()
        .flatten()
}

impl Resident {
    fn expire(&self, expires: Instant) -> tokio::task::AbortHandle {
        let weak = Arc::downgrade(&self.0);
        tokio::spawn(async move {
            tokio::time::sleep_until(expires).await;
            let Some(slot) = weak.upgrade() else { return };
            // Await even a queued checkout: if it is cancelled before taking
            // the child this timer must still retire it.
            let mut slot = slot.lock().await;
            if let Some(idle) = slot.take_if(|entry| entry.expires <= Instant::now()) {
                idle.bridge.close().await;
            }
        })
        .abort_handle()
    }
}

impl Node {
    pub(super) async fn gc_cleanup(
        &self,
        worker: Worker,
        providers: &[Provider],
        approved: &[(usize, String)],
    ) -> Vec<Result<(), String>> {
        // Only provider cleanup waits for this lock. Authority/journal access
        // and reporting stay independent. Take before awaiting so cancellation
        // always drops the child, even in the middle of a request.
        let mut slot = self.gc_worker.0.lock().await;
        let previous = slot.take();
        if let Some(idle) = &previous {
            idle.timer.abort();
        }
        let (bridge, key, retire) = match worker {
            Worker::Spawn(spec) => {
                let cmd = command(&spec);
                let job = providers[approved[0].0].label.job;
                let key = if previous.is_some() || providers.len() > approved.len() {
                    identity(&spec, &cmd, job)
                        .await
                        .filter(|key| approved.iter().all(|(at, _)| key.matches(&providers[*at])))
                } else {
                    None
                };
                let now = Instant::now();
                if let Some(idle) = previous.filter(|idle| {
                    Some(&idle.key) == key.as_ref()
                        && now < idle.expires
                        && idle.bridge.lost().is_none()
                }) {
                    (idle.bridge, key, idle.retire)
                } else {
                    match Bridge::spawn(cmd, Config::new(&spec.profile)).await {
                        Ok(bridge) => {
                            // A rotation during the handshake must not leave
                            // a child indexed under a different set of grants.
                            if key.is_some() && key != identity(&spec, &command(&spec), job).await {
                                bridge.close().await;
                                return approved
                                    .iter()
                                    .map(|_| Err("worker inputs changed during startup".to_owned()))
                                    .collect();
                            }
                            (bridge, key, now + LIFETIME)
                        }
                        Err(e) => {
                            let why = format!("the worker did not start: {e}");
                            return approved.iter().map(|_| Err(why.clone())).collect();
                        }
                    }
                }
            }
            #[cfg(test)]
            Worker::Ready(bridge) => (*bridge, None, Instant::now()),
        };

        let mut outcomes = Vec::with_capacity(approved.len());
        for (at, approval) in approved {
            outcomes.push(
                self.gc_destroy(&bridge, &providers[*at], approval.clone())
                    .await,
            );
        }
        // No speculative spawn, retries or cached approvals. Retain the child
        // only when another residual in its exact scope could use it.
        let now = Instant::now();
        if let Some(key) = key
            && now < retire
            && outcomes.iter().all(Result::is_ok)
            && bridge.lost().is_none()
            && bridge.worker().starts_with("capsule-worker/")
            && providers
                .iter()
                .filter(|p| key.matches(p))
                .nth(approved.len())
                .is_some()
        {
            let expires = (now + IDLE).min(retire);
            *slot = Some(Idle {
                key,
                bridge,
                expires,
                retire,
                timer: self.gc_worker.expire(expires),
            });
        } else {
            bridge.close().await;
        }
        outcomes
    }
}

#[cfg(test)]
impl Resident {
    pub(super) async fn retirement(&self) -> Option<Instant> {
        self.0.lock().await.as_ref().map(|idle| idle.retire)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fabric_client::api::SystemPath;

    #[tokio::test]
    async fn a_changed_credential_job_program_or_unbound_config_cannot_reuse_a_worker() {
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("worker");
        let path = dir.path().join("config.json");
        std::fs::write(&program, "first").unwrap();
        std::fs::write(&path, r#"{"binding":{"account":"a","project":"p"}}"#).unwrap();
        let spec = GcWorker {
            program: SystemPath::parse(program.to_str().unwrap()).unwrap(),
            config: Some(SystemPath::parse(path.to_str().unwrap()).unwrap()),
            profile: "vercel".into(),
        };
        let job = JobId::from_bytes([1; 16]);
        let mut cmd = command(&spec);
        cmd.env("VERCEL_TOKEN", "first");
        let key = identity(&spec, &cmd, job).await;
        assert!(key.is_some());
        assert!(key == identity(&spec, &cmd, job).await);
        assert!(key != identity(&spec, &cmd, JobId::from_bytes([2; 16])).await);
        cmd.env("VERCEL_TOKEN", "second");
        assert!(key != identity(&spec, &cmd, job).await);
        cmd.env("VERCEL_TOKEN", "first");
        std::fs::write(&program, "replacement").unwrap();
        assert!(key != identity(&spec, &cmd, job).await);
        std::fs::write(path, "{}").unwrap();
        assert!(identity(&spec, &cmd, job).await.is_none());
    }
}
