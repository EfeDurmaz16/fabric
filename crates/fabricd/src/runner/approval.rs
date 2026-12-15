//! Owner decisions live in private authority state, outside the attempt.
//! A heartbeat may retry delivery. Only the runner's matching live request
//! can consume the decision, and it stops waiting after one answer.

use std::fs::File;
use std::io::{self, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use fabric_client::api::ManagedJob;
use fabric_core::managed::GrantToken;
use fabric_core::managed::launch::{AgentActivity, AgentDecision};
use rustix::fs::{Mode, OFlags, mkdirat, open, openat};
use rustix::io::Errno;
use serde::{Deserialize, Serialize};

const DIRECTORY: &str = "agent-decisions";
const MAX_AGE_MS: u64 = 60_000;
const MAX_BYTES: u64 = 512;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    binding: String,
    kind: String,
    issued_ms: u64,
    allow: bool,
}

fn now_ms() -> io::Result<u64> {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?;
    u64::try_from(elapsed.as_millis()).map_err(io::Error::other)
}

fn binding(token: GrantToken, request: &str) -> String {
    let mut hash = blake3::Hasher::new_derive_key("fabric.agent-decision.v1");
    hash.update(&token.job.to_bytes());
    hash.update(&token.attempt.to_bytes());
    hash.update(&token.generation.get().to_le_bytes());
    hash.update(request.as_bytes());
    hash.finalize().to_hex().to_string()
}

fn private(file: &File) -> io::Result<()> {
    let meta = file.metadata()?;
    if meta.uid() != rustix::process::geteuid().as_raw() || meta.mode() & 0o077 != 0 {
        return Err(io::Error::other(
            "agent decisions require private owner state",
        ));
    }
    Ok(())
}

// Open relative to verified directories. Neither a peer nor the CLI
// supplies a path component. Reject symlinks even within private state.
fn directory(root: &Path, create: bool) -> io::Result<File> {
    let flags = OFlags::DIRECTORY | OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW;
    let root = File::from(open(root, flags, Mode::empty())?);
    private(&root)?;
    if create {
        match mkdirat(&root, DIRECTORY, Mode::from_raw_mode(0o700)) {
            Ok(()) | Err(Errno::EXIST) => {}
            Err(e) => return Err(e.into()),
        }
    }
    let dir = File::from(openat(&root, DIRECTORY, flags, Mode::empty())?);
    private(&dir)?;
    Ok(dir)
}

/// Record the local owner's choice after a fresh owner-only inspection.
/// This cannot change a previous decision or grant permission by itself.
/// The authority must fence the grant again on delivery.
pub fn record(
    root: &Path,
    job: &ManagedJob,
    token: GrantToken,
    decision: &AgentDecision,
) -> io::Result<()> {
    let pending = job
        .attempts
        .iter()
        .rev()
        .find(|a| a.task == job.primary_task)
        .filter(|a| {
            job.job == token.job
                && job.state == "active"
                && job.generation == token.generation
                && a.attempt == token.attempt
                && a.generation == token.generation
                && a.assigned_runner.is_some()
                && a.status == "running"
        })
        .and_then(|a| a.activity.as_ref())
        .filter(|activity| activity.valid())
        .and_then(|activity| activity.permission.as_ref())
        .filter(|p| p.request == decision.request)
        .ok_or_else(|| {
            io::Error::other("no matching pending permission on the current running grant")
        })?;
    let entry = Record {
        binding: binding(token, &pending.request),
        kind: pending.kind.clone(),
        issued_ms: now_ms()?,
        allow: decision.allow,
    };
    let bytes = serde_json::to_vec(&entry)?;
    let dir = directory(root, true)?;
    // O_CREAT | O_EXCL is create_new, relative to the pinned directory.
    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC | OFlags::NOFOLLOW;
    let fd = openat(
        &dir,
        entry.binding.as_str(),
        flags,
        Mode::from_raw_mode(0o600),
    )
    .map_err(|e| match e {
        Errno::EXIST => io::Error::new(
            io::ErrorKind::AlreadyExists,
            "a decision is already recorded for this request",
        ),
        other => other.into(),
    })?;
    let mut file = File::from(fd);
    file.write_all(&bytes)?;
    file.sync_all()?;
    dir.sync_all()
}

/// Return only a complete, unexpired answer for this exact permission.
/// Missing, corrupt or unsafe state grants nothing.
pub(crate) fn read(
    root: &Path,
    token: GrantToken,
    activity: &AgentActivity,
) -> Option<AgentDecision> {
    let pending = activity.permission.as_ref()?;
    if !activity.valid() {
        return None;
    }
    let key = binding(token, &pending.request);
    let dir = directory(root, false).ok()?;
    let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
    let file = File::from(openat(&dir, key.as_str(), flags, Mode::empty()).ok()?);
    private(&file).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.nlink() != 1 || meta.len() > MAX_BYTES {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 != meta.len() {
        return None;
    }
    let entry: Record = serde_json::from_slice(&bytes).ok()?;
    if entry.binding != key
        || entry.kind != pending.kind
        || now_ms().ok()?.checked_sub(entry.issued_ms)? >= MAX_AGE_MS
    {
        return None;
    }
    Some(AgentDecision {
        request: pending.request.clone(),
        allow: entry.allow,
    })
}

#[cfg(test)]
mod tests {
    use std::fs::{self, Permissions};
    use std::os::unix::fs::{PermissionsExt, symlink};

    use fabric_core::id::{JobId, NodeId};
    use fabric_core::managed::{AttemptId, Generation, TaskId};
    use serde_json::json;

    use super::*;

    fn fixture() -> (tempfile::TempDir, ManagedJob, GrantToken, AgentDecision) {
        let root = tempfile::tempdir().unwrap();
        fs::set_permissions(root.path(), Permissions::from_mode(0o700)).unwrap();
        let token = GrantToken {
            job: JobId::from_bytes([1; 16]),
            attempt: AttemptId::from_bytes([2; 16]),
            generation: Generation::FIRST,
        };
        let task = TaskId::from_bytes([3; 16]).to_string();
        let decision = AgentDecision {
            request: "cd".repeat(16),
            allow: true,
        };
        let job = serde_json::from_value(json!({
            "job":token.job.to_string(), "revision":"3", "generation":"1", "state":"active",
            "goal":"demo", "harness":{"kind":"acp","program":"demo","args":[]},
            "primary_task":task, "tasks":[{"task":task,"state":"open"}],
            "attempts":[{
                "attempt":token.attempt.to_string(), "task":task, "generation":"1",
                "status":"running", "assigned_runner":NodeId::from_bytes([4;32]).to_string(),
                "activity":{"seq":1,"elapsed_ms":25,"state":"waiting_for_permission",
                    "background":0,"children":[],"permission":{"request":decision.request,"kind":"read"}}
            }]
        })).unwrap();
        (root, job, token, decision)
    }

    #[test]
    fn only_the_first_choice_for_the_exact_grant_and_request_can_be_delivered() {
        for allow in [true, false] {
            let (dir, job, token, mut decision) = fixture();
            decision.allow = allow;
            let root = dir.path();
            let mut activity = job.attempts[0].activity.clone().unwrap();
            assert_eq!(read(root, token, &activity), None);
            record(root, &job, token, &decision).unwrap();
            let opposite = AgentDecision {
                allow: !allow,
                ..decision.clone()
            };
            assert_eq!(
                record(root, &job, token, &opposite).unwrap_err().kind(),
                io::ErrorKind::AlreadyExists
            );
            assert_eq!(read(root, token, &activity), Some(decision.clone()));
            let next = GrantToken {
                generation: Generation::new(2).unwrap(),
                ..token
            };
            let folder = root.join(DIRECTORY);
            let path = folder.join(binding(token, &decision.request));
            assert_eq!(fs::metadata(&folder).unwrap().mode() & 0o777, 0o700);
            assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
            fs::copy(path, folder.join(binding(next, &decision.request))).unwrap();
            assert_eq!(read(root, next, &activity), None);
            activity.permission.as_mut().unwrap().kind = "edit".into();
            assert_eq!(read(root, token, &activity), None);
            activity.permission.as_mut().unwrap().kind = "read".into();
            activity.permission.as_mut().unwrap().request = "ab".repeat(16);
            assert_eq!(read(root, token, &activity), None);
        }
    }

    #[test]
    fn stale_or_mismatched_inspection_never_creates_state() {
        let (dir, mut job, token, decision) = fixture();
        let root = dir.path();
        let refused = |job: &ManagedJob, token, decision: &AgentDecision| {
            assert!(record(root, job, token, decision).is_err());
        };
        refused(
            &job,
            GrantToken {
                attempt: AttemptId::from_bytes([9; 16]),
                ..token
            },
            &decision,
        );
        refused(
            &job,
            GrantToken {
                job: JobId::from_bytes([9; 16]),
                ..token
            },
            &decision,
        );
        refused(
            &job,
            token,
            &AgentDecision {
                request: "ab".repeat(16),
                allow: true,
            },
        );
        job.generation = Generation::new(2).unwrap();
        refused(&job, token, &decision);
        job.generation = token.generation;
        job.state = "cancelled".into();
        refused(&job, token, &decision);
        job.state = "active".into();
        job.attempts[0].status = "lost".into();
        refused(&job, token, &decision);
        job.attempts[0].status = "running".into();
        job.attempts[0].activity = None;
        refused(&job, token, &decision);
        assert!(!root.join(DIRECTORY).exists());
    }

    #[test]
    fn unsafe_files_and_corrupt_expired_or_future_answers_fail_closed() {
        let (dir, job, token, decision) = fixture();
        let root = dir.path();
        let activity = job.attempts[0].activity.as_ref().unwrap();
        let refused = || assert_eq!(read(root, token, activity), None);
        let folder = root.join(DIRECTORY);
        symlink(root, &folder).unwrap();
        assert!(record(root, &job, token, &decision).is_err());
        fs::remove_file(&folder).unwrap();
        record(root, &job, token, &decision).unwrap();
        let path = folder.join(binding(token, &decision.request));
        let mut entry: Record = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        fs::set_permissions(&path, Permissions::from_mode(0o644)).unwrap();
        refused();
        fs::set_permissions(&path, Permissions::from_mode(0o600)).unwrap();
        let link = folder.join("linked");
        fs::hard_link(&path, &link).unwrap();
        refused();
        fs::remove_file(&link).unwrap();
        fs::rename(&path, &link).unwrap();
        symlink(&link, &path).unwrap();
        refused();
        fs::rename(&link, &path).unwrap();
        for issued in [now_ms().unwrap() - MAX_AGE_MS, u64::MAX] {
            entry.issued_ms = issued;
            fs::write(&path, serde_json::to_vec(&entry).unwrap()).unwrap();
            refused();
        }
        fs::write(&path, b"{").unwrap();
        refused();
    }
}
