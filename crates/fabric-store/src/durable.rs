//! Durable file writes.
//!
//! Invariant: a file that reaches its final name through this module holds
//! all of its bytes, and once its parent directory has been flushed the name
//! and the bytes survive a power loss. The cost is split the way git's
//! `core.fsyncMethod=batch` splits it: each file gets a plain `fsync`, which
//! on macOS pushes its pages to the drive without flushing the drive's write
//! cache, and one `F_FULLFSYNC` at the commit point flushes the whole device
//! cache once for every file and directory written before it (ADR 0014,
//! Publish). A full flush per object measured 4 ms per file on APFS, which is
//! minutes for a `node_modules`. A shard is flushed when an object was named
//! in it in this process, and also when publish names an object that has
//! no catalog row yet, because only a committed row proves that an earlier
//! process flushed the shard after naming the file. Publish re-reads such
//! an object first, since a power loss can keep its name and lose its bytes.

use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use rustix::fs::{CWD, RenameFlags, renameat_with};
use rustix::io::Errno;

/// Flushes a directory's names as far as a plain `fsync` does. On macOS that is
/// not to the disk: they are durable after the next `fsync_dir` on the volume.
pub(crate) fn fsync_dir_plain(path: &Path) -> io::Result<()> {
    rustix::fs::fsync(File::open(path)?).map_err(io::Error::from)
}

/// Flushes a directory so that renames and links inside it are durable.
pub(crate) fn fsync_dir(path: &Path) -> io::Result<()> {
    let dir = File::open(path)?;
    full_fsync(&dir)
}

/// Flushes a file's data and metadata to the device, through the drive cache on macOS.
pub(crate) fn full_fsync(file: &File) -> io::Result<()> {
    #[cfg(target_vendor = "apple")]
    {
        rustix::fs::fcntl_fullfsync(file).map_err(io::Error::from)
    }
    #[cfg(not(target_vendor = "apple"))]
    {
        file.sync_all()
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

/// What `publish_noclobber` found at the final name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Published {
    /// The temp file became the final file.
    New,
    /// A file already held the final name; the temp file was removed.
    Existed,
}

/// Writes `bytes` to a temp file in `tmp_dir`, flushes it, and gives it the
/// name `final_path` without replacing an existing file.
///
/// The kernel refuses a taken name in the step that gives it, so two writers
/// of the same object cannot replace each other's bytes, and no temp file
/// stays either way.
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
        // On APFS a link and an unlink cost more than the write and its flush.
        let renamed = if cfg!(target_vendor = "apple") {
            renameat_with(CWD, &tmp, CWD, final_path, RenameFlags::NOREPLACE)
        } else {
            Err(Errno::NOTSUP)
        };
        named(renamed, &tmp, final_path)
    })();
    if !matches!(outcome, Ok(Published::New)) {
        // The temp name is ours whatever happened; a leftover only wastes space.
        let _ = fs::remove_file(&tmp);
    }
    outcome
}

/// What the exclusive rename of `tmp` to `final_path` came to.
///
/// File systems without such a rename say so in more than one way. A hard
/// link refuses a taken name too, so it has the last word after any other
/// error, and its error is the one a caller sees.
fn named(renamed: rustix::io::Result<()>, tmp: &Path, final_path: &Path) -> io::Result<Published> {
    match renamed {
        Ok(()) => return Ok(Published::New),
        Err(Errno::EXIST) => return Ok(Published::Existed),
        Err(_) => {}
    }
    match fs::hard_link(tmp, final_path) {
        Ok(()) => {
            let _ = fs::remove_file(tmp);
            Ok(Published::New)
        }
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(Published::Existed),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn a_file_system_without_an_exclusive_rename_links_the_name() {
        let dir = tempfile::tempdir().unwrap();
        let (tmp, name) = (dir.path().join("tmp"), dir.path().join("obj"));
        for (bytes, published) in [("first", Published::New), ("second", Published::Existed)] {
            fs::write(&tmp, bytes).unwrap();
            assert_eq!(named(Err(Errno::INVAL), &tmp, &name).unwrap(), published);
            assert_eq!(fs::read(&name).unwrap(), b"first");
            // `publish_noclobber` removes the temp file of a name that was taken.
            assert_eq!(tmp.exists(), published == Published::Existed);
        }
    }

    #[test]
    fn bytes_that_get_no_name_leave_no_temp_file() {
        let dir = tempfile::tempdir().unwrap();
        let refused = publish_noclobber(dir.path(), &dir.path().join("gone/obj"), b"bytes");
        assert_eq!(refused.unwrap_err().kind(), io::ErrorKind::NotFound);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }
}
