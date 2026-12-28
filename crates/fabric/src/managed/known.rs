//! What the last run found in the `HEAD` of a repository, so that the next
//! one copies only the files it has not seen (docs/managed-jobs.md).
//!
//! Invariant: only what a blob ID alone decides is remembered, the digest of
//! its bytes. Names, modes, exclusions and secret patterns are judged on
//! every run by the code that copies `HEAD`. Whatever is uncertain copies
//! every file, as if nothing were remembered, and says why at debug level.

use std::collections::HashMap;
use std::fs::{self, DirBuilder, File};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context, Result, anyhow, ensure};
use data_encoding::HEXLOWER;
use fabric_client::Client;
use fabric_client::api::{Reply, Request};
use fabric_core::id::{ChunkId, SnapshotId};
use fabric_store::capture::listed::write_list;
use fabric_store::objects::ChunkParams;
use fabric_store::policy::FABRICIGNORE;
use fabric_store::restore::Head;

use super::batch;
use super::scope::Scope;
use super::source::{self, Staged};

/// How many repositories are remembered, and of how many files at most.
const MAX_REPOSITORIES: usize = 32;
const MAX_FILES: usize = 1 << 17;

/// Blob ID to the blake3 of its bytes, for files that are one object in every store.
type Digests = HashMap<Vec<u8>, ChunkId>;

/// A `HEAD` of which only the files not remembered were copied.
pub(crate) struct Known {
    head: Head,
    pub(super) entries: Vec<(String, bool, String)>,
    digests: Digests,
    memory: PathBuf,
    base: Option<SnapshotId>,
    /// Whether a file was left out of the copy.
    partial: bool,
    /// Whether a digest is not in the memory yet.
    learned: bool,
}

/// As [`source::stage`], without the files of `HEAD` whose digest is remembered.
pub(super) fn stage(root: &Path, include: &[PathBuf]) -> Result<Staged> {
    if !include.is_empty() {
        return source::stage(root, include);
    }
    let state = crate::state_dir(&crate::home()?)?;
    stage_head(root, &state.root().join("sources"))
}

/// `staged`, with every file in it when a scope takes each goal's files out of it.
pub(super) fn for_scope(staged: Staged, scope: Option<&Scope>) -> Result<Staged> {
    match &staged.known {
        Some(known) if scope.is_some() && known.partial => whole(&known.head),
        _ => Ok(staged),
    }
}

fn stage_head(root: &Path, memories: &Path) -> Result<Staged> {
    let head = Head::read(root)?;
    if let Err(reason) = usable(&head) {
        tracing::debug!(%reason, "every file of HEAD is copied");
        return whole(&head);
    }
    let name = ChunkId::of(root.as_os_str().as_encoded_bytes()).to_string();
    let memory = memories.join(name);
    let (base, last) = match load(&memory) {
        Ok((base, last)) => (Some(base), last),
        Err(reason) => {
            tracing::debug!(%reason, "nothing is remembered of this repository");
            (None, Digests::new())
        }
    };
    let blobs: Vec<Vec<u8>> = head
        .files()
        .map(|(.., oid)| HEXLOWER.decode(oid.as_str().as_bytes()))
        .collect::<Result<_, _>>()?;
    // The node judges the files by this copy of the exclusions.
    let copied: Vec<bool> = head
        .files()
        .zip(&blobs)
        .map(|((path, ..), blob)| path == FABRICIGNORE || !last.contains_key(blob))
        .collect();
    let scratch = source::scratch()?;
    head.copy(scratch.path(), |at| copied[at])?;

    let mut known = Known {
        entries: Vec::with_capacity(blobs.len()),
        digests: Digests::with_capacity(blobs.len()),
        memory,
        base,
        partial: copied.contains(&false),
        learned: false,
        head,
    };
    for ((path, executable, _), blob) in known.head.files().zip(blobs) {
        let digest = if let Some(digest) = last.get(&blob) {
            known.digests.insert(blob, *digest);
            *digest
        } else {
            let bytes = fs::read(scratch.path().join(path))?;
            let digest = ChunkId::of(&bytes);
            if bytes.len() as u64 <= u64::from(ChunkParams::DELTA.whole_file_limit()) {
                known.digests.insert(blob, digest);
                known.learned = true;
            }
            digest
        };
        known
            .entries
            .push((path.to_owned(), executable, digest.to_string()));
    }
    known.entries.sort_unstable();
    let files = known.entries.iter().map(|(name, ..)| name.clone());
    Staged::new(scratch, files.collect(), Some(known))
}

/// Every file of `head`, copied from the blobs that were listed.
fn whole(head: &Head) -> Result<Staged> {
    let scratch = source::scratch()?;
    head.copy(scratch.path(), |_| true)?;
    let files = head.files().map(|(path, ..)| path.to_owned()).collect();
    Staged::new(scratch, files, None)
}

impl Known {
    /// Imports the selection, from the last snapshot and the copied files
    /// when the node can, and remembers what this run learned.
    pub(super) async fn import(&self, client: &Client, staged: &Staged) -> Result<SnapshotId> {
        let snapshot = if self.partial {
            match self.import_listed(client, staged).await {
                Ok(snapshot) => {
                    tracing::debug!(%snapshot, "imported what changed");
                    snapshot
                }
                Err(reason) => {
                    tracing::debug!(%reason, "every file of HEAD is copied");
                    batch::import_copied(client, &whole(&self.head)?).await?
                }
            }
        } else {
            batch::import_copied(client, staged).await?
        };
        if (self.learned || self.base != Some(snapshot))
            && let Err(reason) = self.save(snapshot)
        {
            tracing::debug!(%reason, "this run is not remembered");
        }
        Ok(snapshot)
    }

    async fn import_listed(&self, client: &Client, staged: &Staged) -> Result<SnapshotId> {
        let base = self.base.context("no snapshot to build on")?;
        let files = self.entries.iter();
        write_list(
            staged.path(),
            files.map(|(p, x, d)| (p.as_str(), *x, d.as_str())),
        )?;
        let request = Request::ManagedImport {
            path: crate::system_path(staged.path())?,
            export_allowlist: Vec::new(),
            known: Some(base),
        };
        match client.call(&request, |_| {}).await? {
            Reply::ManagedImport(imported) => Ok(imported.snapshot),
            _ => Err(anyhow!("the node answered another request")),
        }
    }

    /// Replaces the memory whole. It is not flushed: one a power loss tears
    /// fails its checksum and costs one ordinary run.
    fn save(&self, snapshot: SnapshotId) -> Result<()> {
        let mut body = snapshot.to_bytes().to_vec();
        for (blob, digest) in &self.digests {
            body.push(u8::try_from(blob.len())?);
            body.extend_from_slice(blob);
            body.extend_from_slice(&digest.to_bytes());
        }
        let directory = self.memory.parent().context("no directory")?;
        DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(directory)?;
        make_room(directory, &self.memory)?;
        let mut file = tempfile::NamedTempFile::new_in(directory)?;
        file.write_all(&ChunkId::of(&body).to_bytes())?;
        file.write_all(&body)?;
        file.persist(&self.memory)?;
        Ok(())
    }
}

/// Deletes the memories written longest ago, and what a killed run left,
/// until one more fits.
fn make_room(directory: &Path, memory: &Path) -> Result<()> {
    let mut others: Vec<(SystemTime, PathBuf)> = fs::read_dir(directory)?
        .flatten()
        .filter(|entry| entry.path() != memory)
        .filter_map(|entry| Some((entry.metadata().ok()?.modified().ok()?, entry.path())))
        .collect();
    others.sort_unstable();
    let excess = (others.len() + 1).saturating_sub(MAX_REPOSITORIES);
    for (_, path) in &others[..excess] {
        let _ = fs::remove_file(path);
    }
    Ok(())
}

/// Reads a memory this user wrote whole.
fn load(memory: &Path) -> Result<(SnapshotId, Digests)> {
    // A SHA-256 row: the length of the ID, the ID and the digest.
    const MAX_LEN: u64 = 64 + MAX_FILES as u64 * 65;
    let file = File::options()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .open(memory)?;
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && meta.uid() == rustix::process::geteuid().as_raw(),
        "the memory is not this user's file"
    );
    let mut bytes = Vec::new();
    file.take(MAX_LEN + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() as u64 <= MAX_LEN, "the memory is too long");
    parse(&bytes).ok_or_else(|| anyhow!("the memory is damaged"))
}

fn parse(bytes: &[u8]) -> Option<(SnapshotId, Digests)> {
    let (sum, body) = bytes.split_first_chunk::<32>()?;
    if ChunkId::of(body).to_bytes() != *sum {
        return None;
    }
    let (snapshot, mut rows) = body.split_first_chunk::<32>()?;
    let mut digests = Digests::new();
    while let Some((len, rest)) = rows.split_first() {
        let (blob, rest) = rest.split_at_checked(usize::from(*len))?;
        let (digest, rest) = rest.split_first_chunk::<32>()?;
        digests.insert(blob.to_vec(), ChunkId::from_bytes(*digest));
        rows = rest;
    }
    Some((SnapshotId::from_bytes(*snapshot), digests))
}

/// Why a blob ID or a name of `head` does not tell enough to leave files out.
fn usable(head: &Head) -> Result<()> {
    ensure!(!head.replaced(), "git replaces an object");
    ensure!(head.files().len() <= MAX_FILES, "HEAD has too many files");
    ensure!(
        distinct(head.files().map(|(path, ..)| path)),
        "a file system may refuse a name or take two for one"
    );
    Ok(())
}

/// Whether every file system can hold all these files side by side. Copying
/// finds out where one cannot, and a file that is not copied would hide it.
/// Beyond ASCII the rules differ too much to tell.
fn distinct<'a>(paths: impl Iterator<Item = &'a str>) -> bool {
    let mut seen: HashMap<String, &str> = HashMap::new();
    for mut path in paths {
        if !path.is_ascii() || path.split('/').any(|name| name.len() > 255) {
            return false;
        }
        loop {
            match seen.insert(path.to_ascii_lowercase(), path) {
                Some(other) if other != path => return false,
                // The directories above were seen with the other file.
                Some(_) => break,
                None => {}
            }
            let Some((parent, _)) = path.rsplit_once('/') else {
                break;
            };
            path = parent;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::process::Command;

    use super::*;

    const SNAPSHOT: SnapshotId = SnapshotId::from_bytes([7; 32]);

    struct Repository {
        dir: tempfile::TempDir,
    }

    impl Repository {
        fn new() -> Result<Self> {
            let new = Self {
                dir: tempfile::tempdir()?,
            };
            fs::create_dir(new.root())?;
            new.git(&["init", "-q"])?;
            Ok(new)
        }

        fn root(&self) -> PathBuf {
            self.dir.path().join("repository")
        }

        fn memories(&self) -> PathBuf {
            self.dir.path().join("sources")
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

        fn write(&self, name: &str, text: &str) -> Result<()> {
            let path = self.root().join(name);
            fs::create_dir_all(path.parent().context("no directory")?)?;
            Ok(fs::write(path, text)?)
        }

        /// Commits everything, then stages it as the next run would. Returns
        /// the files that run copied.
        fn next_run(&self) -> Result<Vec<String>> {
            self.git(&["add", "-A", "-f", "."])?;
            self.git(&["commit", "-qm", "test", "--allow-empty"])?;
            self.stage()
        }

        /// Stages `HEAD` and remembers it. The result must be the one a copy
        /// of every file gives.
        fn stage(&self) -> Result<Vec<String>> {
            let staged = stage_head(&self.root(), &self.memories())?;
            let whole = source::stage(&self.root(), &[])?;
            assert_eq!(staged.files, whole.files);
            assert_eq!(batch::entries(&staged)?, batch::entries(&whole)?);
            if let Some(known) = &staged.known {
                known.save(SNAPSHOT)?;
            }
            let copied = |name: &&String| staged.path().join(name).exists();
            Ok(staged.files.iter().filter(copied).cloned().collect())
        }
    }

    #[test]
    fn only_bytes_not_seen_before_are_copied_and_the_entries_stay_the_same() -> Result<()> {
        let repository = Repository::new()?;
        for name in ["a/one", "a/two", "b", "c"] {
            repository.write(name, name)?;
        }
        assert_eq!(repository.next_run()?, ["a/one", "a/two", "b", "c"]);
        assert!(repository.next_run()?.is_empty());

        repository.write("b", "edited")?;
        repository.git(&["mv", "a/one", "moved"])?;
        fs::remove_file(repository.root().join("a/two"))?;
        fs::set_permissions(
            repository.root().join("c"),
            fs::Permissions::from_mode(0o755),
        )?;
        assert_eq!(repository.next_run()?, ["b"]);

        // Names are judged again although their bytes are known, by HEAD's
        // exclusions and by the other ones of the checkout.
        repository.git(&["mv", "moved", ".env"])?;
        repository.write(".fabricignore", "b\n")?;
        assert_eq!(repository.next_run()?, [".fabricignore"]);
        // The node needs the exclusions each time.
        assert_eq!(repository.stage()?, [".fabricignore"]);
        let selected = || anyhow::Ok(stage_head(&repository.root(), &repository.memories())?.files);
        repository.write(".fabricignore", "c\n")?;
        assert_eq!(selected()?, [".fabricignore"]);
        fs::remove_file(repository.root().join(".fabricignore"))?;
        assert_eq!(selected()?, [".fabricignore", "c"]);
        Ok(())
    }

    /// The store cuts a longer file into objects, so no digest names it there.
    #[test]
    fn a_file_of_more_than_one_object_is_copied_every_time() -> Result<()> {
        let repository = Repository::new()?;
        let limit = usize::try_from(ChunkParams::DELTA.whole_file_limit())?;
        repository.write("fits", &"x".repeat(limit))?;
        repository.write("longer", &"x".repeat(limit + 1))?;
        assert_eq!(repository.next_run()?, ["fits", "longer"]);
        assert_eq!(repository.next_run()?, ["longer"]);
        Ok(())
    }

    #[test]
    fn a_memory_that_is_not_whole_or_not_ours_copies_every_file() -> Result<()> {
        let repository = Repository::new()?;
        repository.write("a", "a")?;
        repository.next_run()?;
        let memory = fs::read_dir(repository.memories())?
            .next()
            .context("no memory")??
            .path();
        assert_eq!(memory.metadata()?.permissions().mode() & 0o777, 0o600);
        let good = fs::read(&memory)?;
        assert!(!good.windows(4).any(|part| part == b"repo"));
        for at in 0..good.len() {
            let mut bad = good.clone();
            bad[at] ^= 1;
            assert!(parse(&bad).is_none(), "byte {at}");
            assert!(parse(&good[..at]).is_none(), "cut at {at}");
        }
        fs::write(&memory, &good[1..])?;
        assert_eq!(repository.stage()?, ["a"]);
        assert!(repository.stage()?.is_empty());

        let aside = repository.dir.path().join("aside");
        fs::rename(&memory, &aside)?;
        symlink(&aside, &memory)?;
        assert_eq!(repository.stage()?, ["a"]);
        Ok(())
    }

    #[test]
    fn memories_are_bounded_and_the_oldest_go_first() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let at = |n: usize| dir.path().join(n.to_string());
        for n in 0..MAX_REPOSITORIES + 2 {
            let age = std::time::Duration::from_secs(1000 - n as u64);
            fs::File::create(at(n))?.set_modified(SystemTime::now() - age)?;
        }
        make_room(dir.path(), &dir.path().join("new"))?;
        assert_eq!(fs::read_dir(dir.path())?.count(), MAX_REPOSITORIES - 1);
        assert!(!at(2).exists() && at(3).exists());
        make_room(dir.path(), &at(3))?;
        assert!(at(3).exists());
        Ok(())
    }

    #[test]
    fn names_a_file_system_could_confuse_are_not_distinct() {
        let long = "x".repeat(256);
        for names in [
            &["README", "readme"][..],
            &["src/a", "Src/b"],
            &["a/b/c", "a/B/d"],
            &["caf\u{e9}"],
            &["\u{212a}", "k"],
            &["a", &long],
        ] {
            assert!(!distinct(names.iter().copied()), "{names:?}");
        }
        assert!(distinct(["a/b/c", "a/b/d", "a/c", "b/c", "c"].into_iter()));
    }
}
