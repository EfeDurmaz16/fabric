//! A file writer that cannot leave the directory it was opened on.
//!
//! Invariant: every path is resolved component by component from a directory
//! handle with `O_NOFOLLOW`, never from a string joined to the root, so a
//! symlink that already exists in the tree, whether from an earlier entry or
//! an earlier snapshot, is never followed, and a name that already exists is
//! a collision, never an overwrite. `RelPath` has already refused `..` and
//! `.git`; this module defends against what a path string cannot say.

use std::fs::File;
use std::io;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};

use fabric_core::path::RelPath;
use fabric_core::snapshot::{Mode as EntryMode, PathMeta};
use rustix::fs::{self, AtFlags, FileType, Mode, OFlags, RawMode, Timespec, Timestamps};
use rustix::io::Errno;

/// Why a write into the tree was refused.
#[derive(Debug, thiserror::Error)]
pub enum WriteError {
    /// A filesystem call failed.
    #[error("{path}: {source}")]
    Io {
        /// The path, relative to the tree root.
        path: PathBuf,
        /// The underlying error.
        #[source]
        source: io::Error,
    },
    /// A component on the way to the path is a symlink or not a directory.
    #[error("{path}: a component is a symlink or not a directory")]
    ThroughSymlink {
        /// The path, relative to the tree root.
        path: PathBuf,
    },
    /// The path is a FIFO, socket, device or directory where a regular file was expected.
    #[error("{path}: not a regular file")]
    NotRegular {
        /// The path, relative to the tree root.
        path: PathBuf,
    },
    /// The name already exists; on a case-folding volume this is also how two names that fold together show up.
    #[error("{path}: already exists")]
    Collision {
        /// The path, relative to the tree root.
        path: PathBuf,
    },
}

const DIR_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

fn mode(entry: EntryMode) -> Mode {
    Mode::from_raw_mode(RawMode::from(entry.bits()))
}

fn map(errno: Errno, path: &Path) -> WriteError {
    match errno {
        Errno::LOOP | Errno::NOTDIR => WriteError::ThroughSymlink {
            path: path.to_owned(),
        },
        Errno::EXIST => WriteError::Collision {
            path: path.to_owned(),
        },
        other => WriteError::Io {
            path: path.to_owned(),
            source: io::Error::from(other),
        },
    }
}

/// Access and modification times both set to `mtime_ns` after the epoch.
fn timestamps(mtime_ns: u64) -> Timestamps {
    let stamp = Timespec {
        tv_sec: i64::try_from(mtime_ns / 1_000_000_000).unwrap_or(i64::MAX),
        tv_nsec: (mtime_ns % 1_000_000_000).try_into().unwrap_or(0),
    };
    Timestamps {
        last_access: stamp,
        last_modification: stamp,
    }
}

/// A writer bound to one root directory.
#[derive(Debug)]
pub(crate) struct TreeWriter {
    root: OwnedFd,
}

/// Creates files like [`TreeWriter::create_file`] and keeps the directory of
/// the last one open, so neighbors in path order do not walk to it again.
///
/// The kept handle was resolved component by component like any other, so a
/// link put in its place later is not followed either.
pub(crate) struct FileMaker<'t, 'e> {
    tree: &'t TreeWriter,
    dir: Option<(&'e str, OwnedFd)>,
}

impl<'e> FileMaker<'_, 'e> {
    /// Creates a new file with `bits` and returns it open for writing.
    pub fn create_file(&mut self, rel: &'e RelPath, bits: EntryMode) -> Result<File, WriteError> {
        let (parent, name) = rel.as_str().rsplit_once('/').unwrap_or(("", rel.as_str()));
        let dir = match self.dir.take() {
            Some((held, dir)) if held == parent => dir,
            _ => self.tree.parent_of(rel, true)?.0,
        };
        let (_, dir) = self.dir.insert((parent, dir));
        TreeWriter::create_in(dir, name, rel, bits)
    }
}

impl TreeWriter {
    /// Opens `root`, which must be a directory and not a symlink to one.
    pub fn open(root: &Path) -> Result<TreeWriter, WriteError> {
        let fd = fs::openat(fs::CWD, root, DIR_FLAGS, Mode::empty()).map_err(|e| map(e, root))?;
        Ok(TreeWriter { root: fd })
    }

    fn child_dir(
        parent: &OwnedFd,
        name: &str,
        so_far: &Path,
        create: bool,
    ) -> Result<OwnedFd, WriteError> {
        match fs::openat(parent, name, DIR_FLAGS, Mode::empty()) {
            Ok(fd) => Ok(fd),
            Err(Errno::NOENT) if create => {
                match fs::mkdirat(parent, name, Mode::from_raw_mode(0o755)) {
                    Ok(()) | Err(Errno::EXIST) => {}
                    Err(e) => return Err(map(e, so_far)),
                }
                fs::openat(parent, name, DIR_FLAGS, Mode::empty()).map_err(|e| map(e, so_far))
            }
            Err(e) => Err(map(e, so_far)),
        }
    }

    /// Walks to the parent of `rel`, creating missing directories when asked,
    /// and returns the parent handle with the final name.
    fn parent_of<'a>(
        &self,
        rel: &'a RelPath,
        create: bool,
    ) -> Result<(OwnedFd, &'a str), WriteError> {
        let path = Path::new(rel.as_str());
        let mut dir = self.root.try_clone().map_err(|e| WriteError::Io {
            path: path.to_owned(),
            source: e,
        })?;
        let mut components: Vec<&str> = rel.as_str().split('/').collect();
        let name = components.pop().unwrap_or_default();
        let mut so_far = PathBuf::new();
        for component in components {
            so_far.push(component);
            dir = Self::child_dir(&dir, component, &so_far, create)?;
        }
        Ok((dir, name))
    }

    /// Creates a directory with `bits`; an existing directory at the path is fine.
    pub fn mkdir(&self, rel: &RelPath, bits: EntryMode) -> Result<(), WriteError> {
        let (parent, name) = self.parent_of(rel, true)?;
        let path = Path::new(rel.as_str());
        match fs::mkdirat(&parent, name, mode(bits)) {
            Ok(()) => {}
            Err(Errno::EXIST) => {
                let stat = fs::statat(&parent, name, AtFlags::SYMLINK_NOFOLLOW)
                    .map_err(|e| map(e, path))?;
                if !FileType::from_raw_mode(stat.st_mode).is_dir() {
                    return Err(WriteError::Collision {
                        path: path.to_owned(),
                    });
                }
            }
            Err(e) => return Err(map(e, path)),
        }
        // mkdir applies the umask; the recorded bits are what the source had.
        let dir = fs::openat(&parent, name, DIR_FLAGS, Mode::empty()).map_err(|e| map(e, path))?;
        fs::fchmod(&dir, mode(bits)).map_err(|e| map(e, path))?;
        Ok(())
    }

    /// Gives the directory at `rel` its mode and mtime, and flushes it when `sync` is set.
    ///
    /// All three go through one handle opened while the directory is still
    /// owner-only, so a recorded mode without read permission cannot stop
    /// the flush, and the flush carries the new mode and mtime. A link at
    /// the name is never followed.
    pub fn finish_dir(
        &self,
        rel: &RelPath,
        bits: EntryMode,
        mtime_ns: u64,
        sync: bool,
    ) -> Result<(), WriteError> {
        let (parent, name) = self.parent_of(rel, false)?;
        let path = Path::new(rel.as_str());
        let dir = fs::openat(&parent, name, DIR_FLAGS, Mode::empty()).map_err(|e| map(e, path))?;
        fs::fchmod(&dir, mode(bits)).map_err(|e| map(e, path))?;
        fs::futimens(&dir, &timestamps(mtime_ns)).map_err(|e| map(e, path))?;
        if sync {
            fs::fsync(&dir).map_err(|e| map(e, path))?;
        }
        Ok(())
    }

    /// Gives the root its recorded mtime, and its recorded mode with the
    /// owner's read, write and search bits, to keep until `settle_root`.
    ///
    /// The root is then renamed into another parent, which rewrites its
    /// `..` entry and needs write permission on it, and the flush of the
    /// staging tree opens it; a root captured without an owner bit would
    /// fail both (M2-05).
    pub fn finish_root(&self, meta: PathMeta) -> Result<(), WriteError> {
        let root = Path::new(".");
        let open = EntryMode::from_masked(u32::from(meta.mode.bits() | 0o700));
        fs::fchmod(&self.root, mode(open)).map_err(|e| map(e, root))?;
        fs::futimens(&self.root, &timestamps(meta.mtime_ns)).map_err(|e| map(e, root))
    }

    /// Once the root is in place, gives it exactly the recorded mode and
    /// mtime where they differ, and flushes that change when `sync` is set.
    ///
    /// They differ when `finish_root` had to add an owner bit, or on a
    /// filesystem whose rename of a directory touched its mtime. In the
    /// usual case, a root with every owner bit on APFS or ext4, this is one
    /// `fstat` and changes nothing.
    pub fn settle_root(&self, meta: PathMeta, sync: bool) -> Result<(), WriteError> {
        use std::os::unix::fs::MetadataExt;
        let root = Path::new(".");
        let io = |source| WriteError::Io {
            path: root.to_owned(),
            source,
        };
        let file = File::from(self.root.try_clone().map_err(io)?);
        let stat = file.metadata().map_err(io)?;
        let mut changed = false;
        if stat.mode() & 0o777 != u32::from(meta.mode.bits()) {
            fs::fchmod(&self.root, mode(meta.mode)).map_err(|e| map(e, root))?;
            changed = true;
        }
        let have = u64::try_from(stat.mtime())
            .ok()
            .zip(u64::try_from(stat.mtime_nsec()).ok())
            .map(|(secs, nanos)| secs.saturating_mul(1_000_000_000).saturating_add(nanos));
        if have != Some(meta.mtime_ns) {
            fs::futimens(&self.root, &timestamps(meta.mtime_ns)).map_err(|e| map(e, root))?;
            changed = true;
        }
        if changed && sync {
            crate::durable::full_fsync(&file).map_err(io)?;
        }
        Ok(())
    }

    /// Creates a new file with `bits` and returns it open for writing.
    pub fn create_file(&self, rel: &RelPath, bits: EntryMode) -> Result<File, WriteError> {
        let (parent, name) = self.parent_of(rel, true)?;
        Self::create_in(&parent, name, rel, bits)
    }

    fn create_in(
        parent: &OwnedFd,
        name: &str,
        rel: &RelPath,
        bits: EntryMode,
    ) -> Result<File, WriteError> {
        let path = Path::new(rel.as_str());
        let flags =
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let fd = fs::openat(parent, name, flags, mode(bits)).map_err(|e| map(e, path))?;
        fs::fchmod(&fd, mode(bits)).map_err(|e| map(e, path))?;
        Ok(File::from(fd))
    }

    /// The device number of the volume that holds the root.
    pub fn volume(&self) -> Result<i128, WriteError> {
        let stat = fs::fstat(&self.root).map_err(|e| map(e, Path::new(".")))?;
        Ok(i128::from(stat.st_dev))
    }

    /// A maker of many files in this tree.
    pub fn maker<'e>(&self) -> FileMaker<'_, 'e> {
        FileMaker {
            tree: self,
            dir: None,
        }
    }

    /// Creates a symlink with the target written verbatim.
    pub fn symlink(&self, rel: &RelPath, target: &str) -> Result<(), WriteError> {
        let (parent, name) = self.parent_of(rel, true)?;
        fs::symlinkat(target, &parent, name).map_err(|e| map(e, Path::new(rel.as_str())))
    }

    /// Sets the modification time of a file, directory or symlink itself.
    pub fn set_mtime(&self, rel: &RelPath, mtime_ns: u64) -> Result<(), WriteError> {
        let (parent, name) = self.parent_of(rel, false)?;
        fs::utimensat(
            &parent,
            name,
            &timestamps(mtime_ns),
            AtFlags::SYMLINK_NOFOLLOW,
        )
        .map_err(|e| map(e, Path::new(rel.as_str())))
    }

    /// Sets the modification time of the open file of `rel`.
    pub fn set_file_mtime(file: &File, rel: &RelPath, mtime_ns: u64) -> Result<(), WriteError> {
        fs::futimens(file, &timestamps(mtime_ns)).map_err(|e| map(e, Path::new(rel.as_str())))
    }

    /// Removes the file at `rel`.
    pub fn remove_file(&self, rel: &RelPath) -> Result<(), WriteError> {
        let (parent, name) = self.parent_of(rel, false)?;
        fs::unlinkat(&parent, name, AtFlags::empty()).map_err(|e| map(e, Path::new(rel.as_str())))
    }

    /// Says whether a directory, not a link to one, is at `rel`.
    pub fn is_dir(&self, rel: &RelPath) -> Result<bool, WriteError> {
        let (parent, name) = self.parent_of(rel, false)?;
        let stat = fs::statat(&parent, name, AtFlags::SYMLINK_NOFOLLOW)
            .map_err(|e| map(e, Path::new(rel.as_str())))?;
        Ok(FileType::from_raw_mode(stat.st_mode).is_dir())
    }

    /// Reads the target of the symlink at `rel` without following it.
    pub fn read_link(&self, rel: &RelPath) -> Result<String, WriteError> {
        let (parent, name) = self.parent_of(rel, false)?;
        let path = Path::new(rel.as_str());
        let target = fs::readlinkat(&parent, name, Vec::new()).map_err(|e| map(e, path))?;
        String::from_utf8(target.into_bytes()).map_err(|e| WriteError::Io {
            path: path.to_owned(),
            source: io::Error::new(io::ErrorKind::InvalidData, e),
        })
    }

    /// Opens an existing regular file for reading without following a link at its name.
    ///
    /// The open does not wait on a FIFO, and the type is read from the open
    /// descriptor, so a file replaced by a FIFO or a device is refused, not read.
    pub fn open_file(&self, rel: &RelPath) -> Result<File, WriteError> {
        let (parent, name) = self.parent_of(rel, false)?;
        let path = Path::new(rel.as_str());
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let fd = fs::openat(&parent, name, flags, Mode::empty()).map_err(|e| map(e, path))?;
        let stat = fs::fstat(&fd).map_err(|e| map(e, path))?;
        if !FileType::from_raw_mode(stat.st_mode).is_file() {
            return Err(WriteError::NotRegular {
                path: path.to_owned(),
            });
        }
        Ok(File::from(fd))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn rel(s: &str) -> RelPath {
        RelPath::parse(s).unwrap()
    }

    #[test]
    fn never_writes_through_a_symlink() {
        let outside = tempfile::tempdir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let writer = TreeWriter::open(dir.path()).unwrap();
        writer
            .symlink(&rel("link"), outside.path().to_str().unwrap())
            .unwrap();
        let err = writer
            .create_file(
                &rel("link/escaped"),
                fabric_core::snapshot::Mode::from_masked(0o644),
            )
            .unwrap_err();
        assert!(matches!(err, WriteError::ThroughSymlink { .. }), "{err}");
        assert!(std::fs::read_dir(outside.path()).unwrap().next().is_none());
        let err = writer
            .mkdir(
                &rel("link/sub"),
                fabric_core::snapshot::Mode::from_masked(0o755),
            )
            .unwrap_err();
        assert!(matches!(err, WriteError::ThroughSymlink { .. }), "{err}");
    }

    #[test]
    fn an_existing_name_is_a_collision_not_an_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        let writer = TreeWriter::open(dir.path()).unwrap();
        writer
            .create_file(&rel("a"), fabric_core::snapshot::Mode::from_masked(0o644))
            .unwrap()
            .write_all(b"first")
            .unwrap();
        let err = writer
            .create_file(&rel("a"), fabric_core::snapshot::Mode::from_masked(0o644))
            .unwrap_err();
        assert!(matches!(err, WriteError::Collision { .. }), "{err}");
        let err = writer.symlink(&rel("a"), "x").unwrap_err();
        assert!(matches!(err, WriteError::Collision { .. }), "{err}");
        let err = writer
            .mkdir(&rel("a"), fabric_core::snapshot::Mode::from_masked(0o755))
            .unwrap_err();
        assert!(matches!(err, WriteError::Collision { .. }), "{err}");
        assert_eq!(std::fs::read(dir.path().join("a")).unwrap(), b"first");
        writer
            .mkdir(&rel("d"), fabric_core::snapshot::Mode::from_masked(0o700))
            .unwrap();
        writer
            .mkdir(&rel("d"), fabric_core::snapshot::Mode::from_masked(0o700))
            .unwrap();
    }

    #[test]
    fn modes_and_mtimes_are_exact() {
        use std::os::unix::fs::MetadataExt;
        let dir = tempfile::tempdir().unwrap();
        let writer = TreeWriter::open(dir.path()).unwrap();
        writer
            .create_file(
                &rel("x/y/exec"),
                fabric_core::snapshot::Mode::from_masked(0o764),
            )
            .unwrap();
        writer
            .set_mtime(&rel("x/y/exec"), 1_700_000_000_123_456_789)
            .unwrap();
        writer.symlink(&rel("x/l"), "y/exec").unwrap();
        writer
            .set_mtime(&rel("x/l"), 1_600_000_000_000_000_000)
            .unwrap();
        let meta = std::fs::symlink_metadata(dir.path().join("x/y/exec")).unwrap();
        assert_eq!(meta.mode() & 0o777, 0o764);
        assert_eq!(meta.mtime(), 1_700_000_000);
        assert_eq!(meta.mtime_nsec(), 123_456_789);
        let link = std::fs::symlink_metadata(dir.path().join("x/l")).unwrap();
        assert!(link.file_type().is_symlink());
        assert_eq!(link.mtime(), 1_600_000_000);
    }
}
