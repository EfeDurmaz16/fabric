//! Durable file writes.
//!
//! Invariant: a file that reaches its final name through this module holds
//! all of its bytes, and once its parent directory has been flushed the name
//! and the bytes survive a power loss. The cost is split the way git's
//! `core.fsyncMethod=batch` splits it: each file gets a plain `fsync`, which
//! on macOS pushes its pages to the drive without flushing the drive's write
//! cache, and the directory flush at the commit point issues `F_FULLFSYNC`,
//! which flushes the whole device cache once for every file written before
//! it (ADR 0014, Publish). A full flush per object measured 4 ms per file on
//! APFS, which is minutes for a `node_modules`; one per shard directory is
//! at most 256 per publish. A shard is flushed when an object was linked
//! into it in this process, and also when publish names an object that has
//! no catalog row yet, because only a committed row proves that an earlier
//! process flushed the shard after linking the file. Publish re-reads such
//! an object first, since a power loss can keep its name and lose its bytes.

use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Flushes a directory so that renames and links inside it are durable.
pub(crate) fn fsync_dir(path: &Path) -> io::Result<()> {
    let dir = File::open(path)?;
    full_fsync(&dir)
}

/// Flushes a file's data and metadata to the device, through the drive cache on macOS.
pub(crate) fn full_fsync(file: &File) -> io::Result<()> {
    #[cfg(test)]
    flushed::record(file)?;
    #[cfg(target_vendor = "apple")]
    {
        rustix::fs::fcntl_fullfsync(file).map_err(io::Error::from)
    }
    #[cfg(not(target_vendor = "apple"))]
    {
        file.sync_all()
    }
}

/// What `full_fsync` flushed on this thread, for tests: a flush leaves nothing else to see.
#[cfg(test)]
pub(crate) mod flushed {
    use std::cell::RefCell;
    use std::fs::File;
    use std::io;
    use std::os::unix::fs::MetadataExt;

    thread_local! {
        static SEEN: RefCell<Vec<(u64, u64)>> = const { RefCell::new(Vec::new()) };
    }

    /// The inode and the length of `file`, which a later write would change.
    pub(crate) fn id(file: &File) -> io::Result<(u64, u64)> {
        let meta = file.metadata()?;
        Ok((meta.ino(), if meta.is_dir() { 0 } else { meta.len() }))
    }

    pub(super) fn record(file: &File) -> io::Result<()> {
        let id = id(file)?;
        SEEN.with_borrow_mut(|seen| seen.push(id));
        Ok(())
    }

    /// Everything flushed since the last call, in order.
    pub(crate) fn take() -> Vec<(u64, u64)> {
        SEEN.take()
    }
}

static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

/// Returns a path in `dir` that no other call in this process returns.
///
/// The name carries the process id and a counter, so a crashed earlier
/// process and a parallel test cannot collide with it.
pub(crate) fn temp_path(dir: &Path) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    let n = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
    dir.join(format!("{}-{n}-{nanos}.tmp", std::process::id()))
}

/// A scratch file name that is removed, if it exists, when the guard drops.
#[derive(Debug)]
pub(crate) struct TempFile(PathBuf);

impl TempFile {
    /// Picks a fresh name in `dir`; nothing is created yet.
    pub(crate) fn in_dir(dir: &Path) -> TempFile {
        TempFile(temp_path(dir))
    }

    /// The file's path.
    pub(crate) fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        // A missing file is the normal case on an early error.
        let _ = fs::remove_file(&self.0);
    }
}

/// Replaces `path` with `bytes`, durable at return: a new temp file in the
/// same directory, flushed, renamed onto the name, then the directory flushed.
///
/// The temp name holds the process id and a counter (`temp_path`) and is
/// created with `O_EXCL`, so a link planted at a guessable name is never
/// written through, and two processes writing one name never share a temp file.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let dir = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let tmp = TempFile::in_dir(dir);
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(tmp.path())?;
    file.write_all(bytes)?;
    full_fsync(&file)?;
    drop(file);
    fs::rename(tmp.path(), path)?;
    fsync_dir(dir)
}

#[cfg(test)]
thread_local! {
    /// The mtime of every file `flush_file` flushed on this thread, in ns, for tests.
    pub(crate) static MTIMES: std::cell::RefCell<Vec<i64>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// In tests the flush of a file with this mtime fails, as on a drive that lost a write.
#[cfg(test)]
pub(crate) const FAILS: i64 = 1;

/// Flushes a file with a plain `fsync`: on macOS its bytes may still be in
/// the drive's cache, which the next full flush of a directory empties.
pub(crate) fn flush_file(file: &File) -> io::Result<()> {
    #[cfg(test)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = file.metadata()?;
        let mtime = meta.mtime() * 1_000_000_000 + meta.mtime_nsec();
        if mtime == FAILS {
            return Err(io::Error::other("a lost write"));
        }
        flushed::record(file)?;
        MTIMES.with_borrow_mut(|seen| seen.push(mtime));
    }
    Ok(rustix::fs::fsync(file)?)
}

/// What `publish_noclobber` found at the final name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Published {
    /// The temp file became the final file.
    New,
    /// A file already held the final name; the temp file was removed.
    Existed,
}

/// Writes `bytes` to a temp file in `tmp_dir`, flushes it, and links it to
/// `final_path` without replacing an existing file.
///
/// `hard_link` fails with `AlreadyExists` when the name is taken, so two
/// writers of the same object cannot replace each other's bytes, and the
/// temp file is removed either way.
pub(crate) fn publish_noclobber(
    tmp_dir: &Path,
    final_path: &Path,
    bytes: &[u8],
) -> io::Result<Published> {
    let tmp = temp_path(tmp_dir);
    let mut file = File::create(&tmp)?;
    let outcome = (|| {
        file.write_all(bytes)?;
        // Plain fsync(2): std's sync_all is F_FULLFSYNC on macOS, which is the
        // per-file drive flush the module doc rules out.
        rustix::fs::fsync(&file)?;
        drop(file);
        match fs::hard_link(&tmp, final_path) {
            Ok(()) => Ok(Published::New),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(Published::Existed),
            Err(e) => Err(e),
        }
    })();
    // The temp name is ours whatever happened; a leftover only wastes space.
    let _ = fs::remove_file(&tmp);
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A socket cannot be flushed, so an answer without an error means the
    /// kernel was not asked.
    #[test]
    fn a_file_flush_asks_the_kernel_and_reports_its_error() {
        let (socket, _peer) = std::os::unix::net::UnixStream::pair().unwrap();
        let file = File::from(std::os::fd::OwnedFd::from(socket));
        assert!(flush_file(&file).is_err());
    }

    #[test]
    fn second_publish_of_a_name_keeps_the_first_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let tmp = dir.path().join("tmp");
        fs::create_dir(&tmp).unwrap();
        let final_path = dir.path().join("obj");
        assert_eq!(
            publish_noclobber(&tmp, &final_path, b"first").unwrap(),
            Published::New
        );
        assert_eq!(
            publish_noclobber(&tmp, &final_path, b"second").unwrap(),
            Published::Existed
        );
        assert_eq!(fs::read(&final_path).unwrap(), b"first");
        assert_eq!(fs::read_dir(&tmp).unwrap().count(), 0);
    }
}
