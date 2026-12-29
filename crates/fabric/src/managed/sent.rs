//! The snapshot an earlier run made of the same files, so that a run on a
//! commit already sent copies nothing (docs/managed-jobs.md).
//!
//! What is remembered is found by a digest of every path, mode and blob ID
//! Fabric may send from `HEAD`, so another file, mode, name or exclusion is
//! another digest. The node says whether it still holds the snapshot. Another
//! commit of a repository copies only the files not [`Seen`] in the last one.
//! Whatever is uncertain copies `HEAD` as before.

use std::fs::{self, DirBuilder, File};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use fabric_client::Client;
use fabric_client::api::{Reply, Request};
use fabric_core::id::{ChunkId, SnapshotId};
use fabric_store::capture::listed::write_list;
use fabric_store::policy::FABRICIGNORE;
use fabric_store::restore::Head;

use super::batch;
use super::scope::Scope;
use super::seen::{self, Seen};
use super::source::{self, Staged};
use crate::Refused;

/// How many selections are remembered. A new one takes the place of an old one.
const SLOTS: u8 = 16;

/// A `HEAD` that a snapshot can be remembered for.
pub(super) struct Sent {
    head: Head,
    selection: ChunkId,
    memory: PathBuf,
    /// Path, executable and digest of each file, sorted by path.
    pub(super) entries: Vec<(String, bool, String)>,
    /// The snapshot an earlier run made. Then no file was copied.
    pub(super) snapshot: Option<SnapshotId>,
    /// Where the files of this repository are remembered, and those of `head`.
    repository: PathBuf,
    seen: Seen,
    /// The snapshot that holds the files that were not copied, if any was not.
    pub(super) base: Option<SnapshotId>,
}

/// As [`source::stage`]. With `known`, a `HEAD` that was sent before is not copied.
pub(super) fn stage(root: &Path, include: &[PathBuf], known: bool) -> Result<Staged> {
    if !include.is_empty() {
        return source::stage(root, include);
    }
    let state = crate::state_dir(&crate::home()?)?;
    stage_head(root, &state.root().join("sources"), known)
}

fn stage_head(root: &Path, memories: &Path, known: bool) -> Result<Staged> {
    let head = Head::read(root)?;
    let Some(files) = head.list() else {
        return copy(&head, None);
    };
    // Another version may exclude other files.
    let selection = ChunkId::of(format!("{} {files}", env!("CARGO_PKG_VERSION")).as_bytes());
    let mut sent = Sent {
        memory: memories.join((selection.to_bytes()[0] % SLOTS).to_string()),
        selection,
        entries: (head.files())
            .map(|(path, executable, _)| (path.to_owned(), executable, String::new()))
            .collect(),
        snapshot: None,
        repository: seen::memory(memories, root),
        seen: Seen::default(),
        base: None,
        head,
    };
    sent.entries.sort_unstable();
    if !known {
        return sent.copy();
    }
    if sent.load().is_none() {
        let last = Seen::load(&sent.repository).unwrap_or_default();
        return sent.copy_unseen(&last);
    }
    let files = sent.entries.iter().map(|(path, ..)| path.clone()).collect();
    Staged::new(source::scratch()?, files, Some(sent))
}

/// `staged`, with its files when a scope takes each goal's files out of them.
/// Nothing is remembered then: no goal may get the snapshot of all files.
pub(super) fn for_scope(mut staged: Staged, scope: Option<&Scope>) -> Result<Staged> {
    match staged.sent.take_if(|_| scope.is_some()) {
        Some(sent) if sent.snapshot.is_some() || sent.base.is_some() => copy(&sent.head, None),
        _ => Ok(staged),
    }
}

fn copy(head: &Head, sent: Option<Sent>) -> Result<Staged> {
    let scratch = source::scratch()?;
    head.copy(scratch.path(), |_, _| true)?;
    let files = head.files().map(|(path, ..)| path.to_owned()).collect();
    Staged::new(scratch, files, sent)
}

impl Sent {
    /// Copies every file, as if nothing were remembered.
    pub(super) fn copy(self) -> Result<Staged> {
        self.copy_unseen(&Seen::default())
    }

    /// Copies the files whose bytes `last` does not know.
    fn copy_unseen(mut self, last: &Seen) -> Result<Staged> {
        let distinct = seen::distinct(self.head.files().map(|(path, ..)| path));
        // The node judges the files by this copy of the exclusions.
        let known = |path: &str, blob: &str| {
            let known = last.digest(blob).filter(|_| distinct);
            known.filter(|_| path != FABRICIGNORE)
        };
        let scratch = source::scratch()?;
        (self.head).copy(scratch.path(), |path, blob| known(path, blob).is_none())?;
        (self.snapshot, self.base, self.seen) = (None, None, Seen::default());
        self.entries.clear();
        for (path, executable, blob) in self.head.files() {
            let digest = if let Some(digest) = known(path, blob) {
                self.base = last.snapshot;
                self.seen.insert(blob, digest, 0);
                digest
            } else {
                let bytes = fs::read(scratch.path().join(path))?;
                let digest = ChunkId::of(&bytes);
                self.seen.insert(blob, digest, bytes.len());
                digest
            };
            (self.entries).push((path.to_owned(), executable, digest.to_string()));
        }
        self.entries.sort_unstable();
        let files = self.entries.iter().map(|(path, ..)| path.clone()).collect();
        Staged::new(scratch, files, Some(self))
    }

    /// Imports the copied files on top of [`Sent::base`], or a copy of every
    /// file when the node cannot.
    pub(super) async fn import(&self, client: &Client, staged: &Staged) -> Result<SnapshotId> {
        match self.import_listed(client, staged).await {
            Ok(snapshot) => {
                tracing::debug!(%snapshot, "imported what changed");
                Ok(snapshot)
            }
            Err(reason) => {
                tracing::debug!(%reason, "every file of HEAD is copied");
                batch::import_copied(client, &copy(&self.head, None)?).await
            }
        }
    }

    async fn import_listed(&self, client: &Client, staged: &Staged) -> Result<SnapshotId> {
        let files = self.entries.iter();
        let files = files.map(|(path, executable, digest)| (&**path, *executable, &**digest));
        write_list(staged.path(), files)?;
        let request = Request::ManagedImport {
            path: crate::system_path(&staged.path().canonicalize()?)?,
            export_allowlist: Vec::new(),
            known: self.base,
        };
        match client.call(&request, |_| {}).await? {
            Reply::ManagedImport(imported) => Ok(imported.snapshot),
            _ => bail!("the node answered another request"),
        }
    }

    /// Fills in what an earlier run learned of the same selection.
    fn load(&mut self) -> Option<()> {
        let bytes = fs::read(&self.memory).ok()?;
        let (sum, body) = bytes.split_first_chunk::<32>()?;
        let (selection, body) = body.split_first_chunk::<32>()?;
        let (snapshot, digests) = body.split_first_chunk::<32>()?;
        let (digests, rest) = digests.as_chunks::<32>();
        let whole = ChunkId::of(&bytes[32..]).to_bytes() == *sum
            && *selection == self.selection.to_bytes()
            && digests.len() == self.entries.len()
            && rest.is_empty();
        if !whole {
            return None;
        }
        for (entry, digest) in self.entries.iter_mut().zip(digests) {
            entry.2 = ChunkId::from_bytes(*digest).to_string();
        }
        self.snapshot = Some(SnapshotId::from_bytes(*snapshot));
        Some(())
    }

    /// Remembers `snapshot`. The file is written in place and not flushed: one
    /// that a crash or another run tears fails its checksum and costs one
    /// ordinary run.
    pub(super) fn save(&self, snapshot: SnapshotId) -> Result<()> {
        let mut body = [self.selection.to_bytes(), snapshot.to_bytes()].concat();
        for (.., digest) in &self.entries {
            body.extend_from_slice(&digest.parse::<ChunkId>()?.to_bytes());
        }
        write(&self.memory, &body)?;
        self.seen.save(&self.repository, snapshot)
    }
}

/// Writes a memory: a checksum, then `body`.
pub(super) fn write(memory: &Path, body: &[u8]) -> Result<()> {
    let directory = memory.parent().context("no directory")?;
    DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(directory)?;
    let mut file = File::options()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(memory)?;
    file.write_all(&ChunkId::of(body).to_bytes())?;
    file.write_all(body)?;
    Ok(())
}

/// Whether the node refused a job because its store lost the snapshot.
pub(super) fn lost(error: &anyhow::Error) -> bool {
    error.downcast_ref::<Refused>().is_some_and(|refused| {
        let data = refused.data.as_ref();
        data.is_some_and(|data| data["refusal"] == "source_unavailable")
    })
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;

    use anyhow::ensure;

    use super::*;

    const SNAPSHOT: SnapshotId = SnapshotId::from_bytes([7; 32]);

    struct Repository {
        dir: tempfile::TempDir,
    }

    impl Repository {
        fn new(format: &str) -> Result<Self> {
            let new = Self {
                dir: tempfile::tempdir()?,
            };
            fs::create_dir(new.root())?;
            new.git(&["init", "-q", "--object-format", format])?;
            Ok(new)
        }

        fn root(&self) -> PathBuf {
            self.dir.path().join("repository")
        }

        fn git(&self, args: &[&str]) -> Result<()> {
            let status = Command::new("git")
                .env_clear()
                .env("PATH", std::env::var_os("PATH").context("missing PATH")?)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
                .args(args)
                .current_dir(self.root())
                .status()?;
            ensure!(status.success(), "Git fixture failed");
            Ok(())
        }

        /// Writes a file, or removes it, and commits it alone.
        fn commit(&self, name: &str, text: Option<&str>) -> Result<()> {
            let path = self.root().join(name);
            match text {
                Some(text) => fs::write(path, text)?,
                None => fs::remove_file(path)?,
            }
            self.git(&["add", "-A", "-f", name])?;
            self.git(&["commit", "-qm", "test"])
        }

        fn stage(&self, known: bool) -> Result<Staged> {
            let memories = self.dir.path().join("sources");
            stage_head(&self.root(), &memories, known)
        }

        /// Stages `HEAD`, remembers it, and says whether it was known. The
        /// entries must be the ones a copy of every file gives.
        fn known(&self) -> Result<bool> {
            let staged = self.stage(true)?;
            let whole = source::stage(&self.root(), &[])?;
            assert_eq!(staged.files, whole.files);
            assert_eq!(batch::entries(&staged)?, batch::entries(&whole)?);
            let sent = staged.sent.as_ref().context("git replaces nothing here")?;
            let copied = |name: &&String| staged.path().join(name).exists();
            let count = staged.files.iter().filter(copied).count();
            match (sent.snapshot, sent.base) {
                (Some(_), _) => assert_eq!(count, 0),
                (None, Some(_)) => assert!(count < whole.files.len()),
                (None, None) => assert_eq!(count, whole.files.len()),
            }
            assert!(sent.snapshot.is_none_or(|snapshot| snapshot == SNAPSHOT));
            sent.save(SNAPSHOT)?;
            Ok(sent.snapshot.is_some())
        }
    }

    /// Every step gives another selection, and another commit of the same files does not.
    #[test]
    fn a_snapshot_is_remembered_for_exactly_one_selection() -> Result<()> {
        let repository = Repository::new("sha256")?;
        repository.commit("b", Some("b"))?;
        repository.commit("a", Some("a"))?;
        let changes: [&dyn Fn() -> Result<()>; 6] = [
            &|| repository.commit("a", Some("A")),
            &|| {
                let mode = fs::Permissions::from_mode(0o755);
                fs::set_permissions(repository.root().join("a"), mode)?;
                repository.commit("a", Some("A"))
            },
            &|| {
                repository.git(&["mv", "a", "c"])?;
                repository.git(&["commit", "-qm", "test"])
            },
            // Two files change places.
            &|| {
                repository.git(&["mv", "b", "d"])?;
                repository.git(&["mv", "c", "b"])?;
                repository.git(&["mv", "d", "c"])?;
                repository.git(&["commit", "-qm", "test"])
            },
            // Not committed.
            &|| Ok(fs::write(repository.root().join(".fabricignore"), "c\n")?),
            &|| {
                fs::remove_file(repository.root().join(".fabricignore"))?;
                repository.commit("b", None)
            },
        ];
        assert!(!repository.known()?);
        for (step, change) in changes.iter().enumerate() {
            change()?;
            assert!(!repository.known()?, "step {step}");
            repository.commit("ignored.pem", Some(&step.to_string()))?;
            assert!(repository.known()?, "step {step}, another commit");
        }
        Ok(())
    }

    /// The files that are copied, for a run after each change. `known` checks
    /// that the entries are the ones a copy of every file gives.
    #[test]
    fn another_commit_copies_only_bytes_not_seen_before() -> Result<()> {
        let repository = Repository::new("sha1")?;
        let copied = || -> Result<Vec<String>> {
            let staged = repository.stage(true)?;
            let there = |name: &&String| staged.path().join(name).exists();
            let copied = staged.files.iter().filter(there).cloned().collect();
            assert!(!repository.known()?);
            Ok(copied)
        };
        for name in ["a", "b", "c"] {
            repository.commit(name, Some(name))?;
        }
        assert_eq!(copied()?, ["a", "b", "c"]);
        repository.commit("b", Some("edited"))?;
        repository.git(&["mv", "a", "moved"])?;
        repository.git(&["commit", "-qm", "test"])?;
        assert_eq!(copied()?, ["b"]);
        // Names are judged again although their bytes are known. The node
        // needs the exclusions each time.
        repository.commit(".fabricignore", Some("c\n"))?;
        assert_eq!(copied()?, [".fabricignore"]);
        repository.git(&["mv", "moved", ".env"])?;
        repository.git(&["commit", "-qm", "test"])?;
        assert_eq!(copied()?, [".fabricignore"]);
        assert_eq!(repository.stage(true)?.files, [".fabricignore", "b"]);
        // File systems do not agree on which of these names are the same.
        repository.commit("caf\u{e9}", Some("other"))?;
        assert_eq!(copied()?, [".fabricignore", "b", "caf\u{e9}"]);
        Ok(())
    }

    /// One that is there may give other bytes for a blob ID. One made after the
    /// list was read does not change the bytes that are copied.
    #[test]
    fn a_replaced_object_is_never_remembered() -> Result<()> {
        let repository = Repository::new("sha1")?;
        repository.commit("a", Some("a"))?;
        repository.commit("b", Some("b"))?;
        let listed = Head::read(&repository.root())?;
        repository.git(&["replace", "HEAD:a", "HEAD:b"])?;
        let text = |staged: &Staged| fs::read_to_string(staged.path().join("a"));
        assert_eq!(text(&copy(&listed, None)?)?, "a");
        let staged = repository.stage(true)?;
        assert_eq!(text(&staged)?, "b");
        assert!(staged.sent.is_none());
        Ok(())
    }

    #[test]
    fn a_memory_that_is_damaged_or_of_something_else_copies_every_file() -> Result<()> {
        let repository = Repository::new("sha1")?;
        repository.commit("a", Some("a"))?;
        assert!(!repository.known()?);
        let memories = fs::read_dir(repository.dir.path().join("sources"))?;
        let mut memories = memories.flatten().map(|entry| entry.path());
        let memory = memories.find(|path| path.is_file()).context("no memory")?;
        assert!(!memories.any(|path| path.is_file()));
        assert_eq!(memory.metadata()?.permissions().mode() & 0o777, 0o600);
        let good = fs::read(&memory)?;
        let mut sent = repository.stage(true)?.sent.context("no HEAD")?;
        assert!(sent.load().is_some());
        let mut bad = Vec::new();
        for at in 0..good.len() {
            let mut flipped = good.clone();
            flipped[at] ^= 1;
            bad.extend([flipped, good[..at].to_vec()]);
        }
        // Whole, but of another selection or version, or in another format.
        let body = &good[32..];
        let another = [&[0; 32], &body[32..]].concat();
        for body in [
            &another[..],
            &body[..64],
            &[body, &[0]].concat(),
            &[body, &[0; 32]].concat(),
        ] {
            bad.push([&ChunkId::of(body).to_bytes(), body].concat());
        }
        for (case, bytes) in bad.iter().enumerate() {
            fs::write(&memory, bytes)?;
            assert!(sent.load().is_none(), "case {case}");
        }
        assert!(!repository.known()?);
        assert!(repository.known()?);
        // The node does not say that it checks a snapshot.
        let staged = repository.stage(false)?;
        assert!(staged.path().join("a").exists());
        assert!(staged.sent.context("no HEAD")?.snapshot.is_none());
        Ok(())
    }
}
