//! Two bounded positive version hints. Only initial, unpinned local placement
//! uses them. Nothing else is reused here: no credential, secret resolution
//! or grant. Whether an agent is signed in is not a version, and
//! `readiness.rs` keeps a "yes" to it for a short time of its own.
use std::fs::File;
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rustix::fs::{Access, Mode, OFlags};
use tokio::sync::Mutex;

use super::{
    HarnessKind, HarnessVersion, NodeFacts, Probes, Tool, VersionText, advertised_version,
    find_on_path, name,
};
use crate::tool_env::ToolEnv;

const TTL: Duration = Duration::from_secs(2);

#[derive(PartialEq, Eq)]
struct Identity {
    path: PathBuf,
    target: PathBuf,
    env: ToolEnv,
    dev: u64,
    inode: u64,
    size: u64,
    mode: u32,
    modified: (i64, i64),
    changed: (i64, i64),
}

fn identify(program: &str, env: ToolEnv) -> Option<Identity> {
    let path = find_on_path(program, env.path_var())?;
    let target = path.canonicalize().ok()?;
    rustix::fs::access(&target, Access::EXEC_OK).ok()?;
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let mut file = File::from(rustix::fs::open(&target, flags, Mode::empty()).ok()?);
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.mode() & 0o022 != 0 {
        return None;
    }
    // Never infer the version behind an interpreter script from its metadata.
    let mut magic = [0; 4];
    file.read_exact(&mut magic).ok()?;
    if !matches!(
        magic,
        [0xcf, 0xfa, 0xed, 0xfe] | [0xca, 0xfe, 0xba, 0xbe] | [0x7f, b'E', b'L', b'F']
    ) {
        return None;
    }
    Some(Identity {
        path,
        target,
        env,
        dev: meta.dev(),
        inode: meta.ino(),
        size: meta.len(),
        mode: meta.mode(),
        modified: (meta.mtime(), meta.mtime_nsec()),
        changed: (meta.ctime(), meta.ctime_nsec()),
    })
}

struct Entry {
    key: Identity,
    at: Instant,
    version: VersionText,
}

impl Entry {
    fn matches(&self, key: &Identity, now: Instant) -> bool {
        self.key == *key && now.saturating_duration_since(self.at) < TTL
    }
}

/// What an advert lists, and how fresh its versions must be.
#[derive(Clone, Copy)]
pub(super) enum Listing<'a> {
    /// The asked harness, whose version may be a recent hint.
    Hinted(&'a HarnessKind),
    /// The asked harness, measured now: a placement reads no other one.
    Asked(&'a HarnessKind),
    /// Every harness, measured now.
    All,
}

#[derive(Default)]
pub(super) struct Versions {
    codex: Mutex<Option<Entry>>,
    claude: Mutex<Option<Entry>>,
}

impl Versions {
    pub(super) async fn inventory(
        &self,
        home: &Path,
        env: &ToolEnv,
        listing: Listing<'_>,
    ) -> Vec<(HarnessKind, VersionText)> {
        let (kind, slot, program, label, tool) = match listing {
            Listing::Asked(HarnessKind::ClaudeCode) => {
                return measured(home, env, &[CLAUDE]).await;
            }
            Listing::Asked(HarnessKind::Codex) => return measured(home, env, &[CODEX]).await,
            Listing::All => return measured(home, env, &[CLAUDE, CODEX]).await,
            Listing::Hinted(HarnessKind::Codex) => (
                HarnessKind::Codex,
                &self.codex,
                "codex",
                name::CODEX,
                Tool::Codex,
            ),
            Listing::Hinted(HarnessKind::ClaudeCode) => (
                HarnessKind::ClaudeCode,
                &self.claude,
                "claude",
                name::CLAUDE,
                Tool::Claude,
            ),
            // The caller checks a requested ACP program on PATH every time,
            // and no other harness is advertised.
            Listing::Hinted(_) | Listing::Asked(_) => return Vec::new(),
        };
        let measure = async || {
            let facts = NodeFacts::measure(home, env, Probes::NONE.with(tool)).await;
            HarnessVersion::from_output(facts.get(label)?).ok()
        };
        probe(slot, program, env, measure)
            .await
            .into_iter()
            .map(|v| (kind.clone(), v))
            .collect()
    }
}

type Listed = (HarnessKind, Tool, &'static str);
const CLAUDE: Listed = (HarnessKind::ClaudeCode, Tool::Claude, name::CLAUDE);
const CODEX: Listed = (HarnessKind::Codex, Tool::Codex, name::CODEX);

async fn measured(
    home: &Path,
    env: &ToolEnv,
    listed: &[Listed],
) -> Vec<(HarnessKind, VersionText)> {
    let probes = listed
        .iter()
        .fold(Probes::NONE, |probes, (_, tool, _)| probes.with(*tool));
    let facts = NodeFacts::measure(home, env, probes).await;
    listed
        .iter()
        .filter_map(|(kind, _, key)| {
            facts
                .get(key)
                .map(|v| (kind.clone(), advertised_version(v)))
        })
        .collect()
}

async fn probe(
    slot: &Mutex<Option<Entry>>,
    program: &'static str,
    env: &ToolEnv,
    measure: impl AsyncFnOnce() -> Option<HarnessVersion>,
) -> Option<VersionText> {
    let key = async || {
        let env = env.clone();
        tokio::task::spawn_blocking(move || identify(program, env))
            .await
            .ok()
            .flatten()
    };
    // Serialize concurrent misses only within one node and one harness.
    let mut cached = slot.lock().await;
    let before = key().await;
    let now = Instant::now();
    if let (Some(entry), Some(identity)) = (&*cached, &before)
        && entry.matches(identity, now)
    {
        return Some(entry.version.clone());
    }
    *cached = None;
    let version = VersionText::truncated(&measure().await?.to_string());
    if let Some(identity) = before {
        // Do not serve a result from an executable replaced during the probe.
        if key().await.as_ref() != Some(&identity) {
            return None;
        }
        if now.elapsed() < TTL {
            *cached = Some(Entry {
                key: identity,
                at: now,
                version: version.clone(),
            });
        }
    }
    Some(version)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn env(root: &Path) -> ToolEnv {
        ToolEnv::from_vars(|k| (k == "PATH").then(|| root.as_os_str().to_owned()))
    }

    // The injected version measurement never executes this identity fixture.
    fn binary(path: &Path) {
        fs::write(path, b"\x7fELFfixture").unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[tokio::test]
    async fn shared_probe_revalidates_expiry_replacement_and_environment() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("codex");
        binary(&path);
        let slot = Mutex::new(None);
        let base = env(dir.path());
        let calls = AtomicUsize::new(0);
        let measure = async || {
            calls.fetch_add(1, Ordering::Relaxed);
            HarnessVersion::parse("1.2.3").ok()
        };
        let run = async || probe(&slot, "codex", &base, measure).await.unwrap();
        let (a, b) = tokio::join!(run(), run());
        assert_eq!(a.as_str(), b.as_str());
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        slot.lock().await.as_mut().unwrap().at -= TTL;
        run().await;
        assert_eq!(calls.load(Ordering::Relaxed), 2);
        binary(&dir.path().join("new"));
        fs::rename(dir.path().join("new"), &path).unwrap();
        run().await;
        assert_eq!(calls.load(Ordering::Relaxed), 3);
        let changed = ToolEnv::from_vars(|k| {
            if k == "PATH" {
                Some(dir.path().as_os_str().to_owned())
            } else {
                Some("/different-root".into())
            }
        });
        probe(&slot, "codex", &changed, measure).await.unwrap();
        assert_eq!(calls.load(Ordering::Relaxed), 4);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(
            probe(&slot, "codex", &changed, async || None)
                .await
                .is_none()
        );
        assert!(slot.lock().await.is_none());
    }

    #[tokio::test]
    async fn rejects_retarget_during_measurement_and_retries_failures() {
        let dir = tempfile::tempdir().unwrap();
        let base = env(dir.path());
        let path = dir.path().join("codex");
        binary(&dir.path().join("a"));
        binary(&dir.path().join("b"));
        symlink("a", &path).unwrap();
        let slot = Mutex::new(None);
        let result = probe(&slot, "codex", &base, async || {
            fs::remove_file(&path).unwrap();
            symlink("b", &path).unwrap();
            HarnessVersion::parse("1.0.0").ok()
        })
        .await;
        assert!(result.is_none());
        assert!(probe(&slot, "codex", &base, async || None).await.is_none());
        assert!(slot.lock().await.is_none());
        let version = probe(&slot, "codex", &base, async || {
            HarnessVersion::parse("2.0.0").ok()
        })
        .await
        .unwrap();
        assert_eq!(version.as_str(), "2.0.0");
    }

    #[tokio::test]
    async fn interpreter_shims_and_full_inventory_are_always_measured() {
        let dir = tempfile::tempdir().unwrap();
        let base = env(dir.path());
        let path = dir.path().join("codex");
        let cache = Versions::default();
        let value = dir.path().join("value");
        fs::write(
            &path,
            b"#!/bin/sh\nread -r version < \"$0.value\"\necho \"codex-cli $version\"\n",
        )
        .unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        for expected in ["1.0.0", "2.0.0"] {
            fs::write(&value, format!("{expected}\n")).unwrap();
            fs::rename(&value, dir.path().join("codex.value")).unwrap();
            let got = cache
                .inventory(dir.path(), &base, Listing::Hinted(&HarnessKind::Codex))
                .await;
            assert_eq!(got[0].1.as_str(), expected);
            assert!(cache.codex.lock().await.is_none());
        }
        fs::remove_file(&path).unwrap();
        assert!(
            cache
                .inventory(dir.path(), &base, Listing::All)
                .await
                .is_empty()
        );
    }
}
