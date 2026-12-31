//! The digests of the files the last run in a repository sent, so that a run
//! after another commit copies only the files it has not seen.
//!
//! Invariant: only what a blob ID alone decides is remembered, the digest of
//! its bytes. Names, modes, exclusions and secret patterns are judged on
//! every run by the code that lists `HEAD`.

use std::collections::HashMap;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use fabric_core::id::{ChunkId, SnapshotId};
use fabric_store::objects::ChunkParams;

use super::sent;

/// How many repositories are remembered.
const MAX_REPOSITORIES: usize = 16;

#[derive(Default)]
pub(super) struct Seen {
    /// The snapshot that holds every file below. Set when loaded.
    pub(super) snapshot: Option<SnapshotId>,
    /// The blake3 of a blob ID to that of the blob's bytes.
    digests: HashMap<ChunkId, ChunkId>,
}

/// Where the files of the repository at `root` are remembered.
pub(super) fn memory(memories: &Path, root: &Path) -> PathBuf {
    let name = ChunkId::of(root.as_os_str().as_bytes()).to_string();
    memories.join("seen").join(name)
}

impl Seen {
    pub(super) fn load(memory: &Path) -> Option<Seen> {
        let bytes = fs::read(memory).ok()?;
        let (sum, body) = bytes.split_first_chunk::<32>()?;
        let (snapshot, rows) = body.split_first_chunk::<32>()?;
        let (rows, rest) = rows.as_chunks::<64>();
        if ChunkId::of(body).to_bytes() != *sum || !rest.is_empty() {
            return None;
        }
        let digests = rows.iter().filter_map(|row| {
            let (blob, digest) = row.split_first_chunk::<32>()?;
            let digest = digest.first_chunk::<32>()?;
            Some((ChunkId::from_bytes(*blob), ChunkId::from_bytes(*digest)))
        });
        Some(Seen {
            snapshot: Some(SnapshotId::from_bytes(*snapshot)),
            digests: digests.collect(),
        })
    }

    pub(super) fn digest(&self, blob: &str) -> Option<ChunkId> {
        self.digests.get(&ChunkId::of(blob.as_bytes())).copied()
    }

    /// Remembers a file of `len` bytes. The store may cut a longer one into
    /// objects, and then no digest names it there.
    pub(super) fn insert(&mut self, blob: &str, digest: ChunkId, len: usize) {
        if len as u64 <= u64::from(ChunkParams::DELTA.whole_file_limit()) {
            self.digests.insert(ChunkId::of(blob.as_bytes()), digest);
        }
    }

    /// Replaces what was remembered of the repository.
    pub(super) fn save(&self, memory: &Path, snapshot: SnapshotId) -> Result<()> {
        let mut body = snapshot.to_bytes().to_vec();
        for (blob, digest) in &self.digests {
            body.extend_from_slice(&blob.to_bytes());
            body.extend_from_slice(&digest.to_bytes());
        }
        sent::write(memory, &body)?;
        // The repositories that were written longest ago make room.
        let mut all = Vec::new();
        for file in fs::read_dir(memory.parent().context("no directory")?)? {
            let file = file?;
            all.push((file.metadata()?.modified()?, file.path()));
        }
        all.sort_unstable();
        for (_, oldest) in all.iter().rev().skip(MAX_REPOSITORIES) {
            fs::remove_file(oldest)?;
        }
        Ok(())
    }
}

/// Whether every file system can hold all these files side by side. Copying
/// finds out where one cannot, and a file that is not copied would hide it.
/// Beyond ASCII the rules differ too much to tell.
pub(super) fn distinct<'a>(paths: impl Iterator<Item = &'a str>) -> bool {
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
    use std::time::{Duration, SystemTime};

    use super::*;

    const SNAPSHOT: SnapshotId = SnapshotId::from_bytes([7; 32]);

    #[test]
    fn a_memory_that_is_not_whole_is_not_used() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let memory = memory(dir.path(), Path::new("/repository"));
        let mut seen = Seen::default();
        let limit = usize::try_from(ChunkParams::DELTA.whole_file_limit())?;
        seen.insert("fits", ChunkId::of(b"a"), limit);
        seen.insert("longer", ChunkId::of(b"b"), limit + 1);
        seen.save(&memory, SNAPSHOT)?;
        let loaded = Seen::load(&memory).context("not loaded")?;
        assert_eq!(loaded.snapshot, Some(SNAPSHOT));
        assert_eq!(loaded.digest("fits"), Some(ChunkId::of(b"a")));
        assert_eq!(loaded.digest("longer"), None);
        let good = fs::read(&memory)?;
        for at in 0..good.len() {
            let mut bad = good.clone();
            bad[at] ^= 1;
            for bad in [&bad, &good[..at]] {
                fs::write(&memory, bad)?;
                assert!(Seen::load(&memory).is_none(), "byte {at}");
            }
        }
        // A whole file with half a row.
        sent::write(&memory, &good[32..good.len() - 32])?;
        assert!(Seen::load(&memory).is_none());
        Ok(())
    }

    #[test]
    fn the_repositories_written_longest_ago_make_room() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let at = |n: usize| memory(dir.path(), Path::new(&n.to_string()));
        for n in 0..=MAX_REPOSITORIES {
            Seen::default().save(&at(n), SNAPSHOT)?;
            let age = Duration::from_secs(1000 - n as u64);
            let file = fs::File::options().write(true).open(at(n))?;
            file.set_modified(SystemTime::now() - age)?;
        }
        assert!(!at(0).exists() && at(1).exists());
        // Writing one again removes none.
        Seen::default().save(&at(1), SNAPSHOT)?;
        assert!((1..=MAX_REPOSITORIES).all(|n| at(n).exists()));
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
