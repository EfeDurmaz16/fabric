//! Workspace capture (ADR 0004, What a workspace snapshot contains; as
//! built in ADR 0014, Capture).
//!
//! Invariant: capture reads the workspace and writes only objects into the
//! store, and into the repository two private commits, one snapshot ref
//! under `refs/fabric/` and one ref there per stash entry older than
//! `refs/stash`, and deletes the job's older refs under `refs/fabric/`. Its
//! scratch files (index copies, the bundle) live in the store's `tmp/`,
//! which open and gc clear, never in the user's `.git`. It never touches
//! the real index, the working tree or the user's refs. A path or state
//! that could not be restored faithfully fails here, where the user can
//! act. An untracked secret never becomes an object; a tracked or stashed
//! one, already in the user's object store, is named in the report.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

use fabric_core::git::{
    BranchName, GitConfigKey, GitConfigValue, GitOid, RefName, credential_range,
};
use fabric_core::id::{ChunkId, EnvSpecId, JobId, NodeId, SnapshotId};
use fabric_core::path::{AbsPath, PathError, RelPath};
use fabric_core::snapshot::{
    CacheClass, CacheEntry, CarryKey, CarryState, Entry, EntryKind, GitHead, GitState,
    HarnessState, LeaveReason, LeftBehind, ManifestError, Mode, PathMeta, Platform, Remake,
    SnapshotManifest,
};

use crate::ahead::{self, ahead};
use crate::durable::TempFile;
use crate::git::{Git, GitError};
use crate::objects::{ObjectError, StoredFile};
use crate::policy::{Class, IgnorePolicy, Markers};
use crate::store::{Store, StoreError};

pub mod listed;

/// An untracked, not ignored file above this many bytes stops capture unless the caller allows it.
pub const LARGE_UNTRACKED_LIMIT: u64 = 64 << 20;

/// How many incremental bundles may chain before the next one is full.
pub const MAX_BUNDLE_CHAIN: u32 = 16;

/// What the capturing node knows about each cache path that a target
/// decides it by (ADR 0012): the strings it depends on and what makes it again.
pub trait CarryKeys {
    /// Returns the key for the cache at `path`.
    fn key(&self, class: CacheClass, path: &RelPath) -> CarryKey;

    /// Returns what makes the cache at `path` again on a node that does not write its bytes.
    fn remake(&self, class: CacheClass, path: &RelPath) -> Remake;

    /// Returns the cache paths whose bytes this capture leaves on this
    /// node: each keeps its row, `NotCarried`, whose `remake` says what
    /// makes it again. None by default: a capture carries every cache.
    fn left_out(&self) -> &[RelPath] {
        &[]
    }
}

/// Carry keys for a node that measured nothing: every key is
/// `CarryKey::Unmeasured`, which `CarryKey::matches` never accepts, and
/// nothing is known to make any cache again, so every one is the user's
/// own files.
#[derive(Debug, Clone, Copy, Default)]
pub struct UnmeasuredKeys;

impl CarryKeys for UnmeasuredKeys {
    fn key(&self, _class: CacheClass, _path: &RelPath) -> CarryKey {
        CarryKey::Unmeasured
    }

    fn remake(&self, _class: CacheClass, _path: &RelPath) -> Remake {
        Remake::Nothing
    }
}

/// True when `path` names a native Node addon, which loads only under the
/// ABI it was built for, whether the path is the file or a link to it.
fn is_native_addon(path: &RelPath) -> bool {
    let name = path.as_str().rsplit('/').next().unwrap_or_default();
    name.len() > ".node".len()
        && name
            .get(name.len() - ".node".len()..)
            .is_some_and(|ext| ext.eq_ignore_ascii_case(".node"))
}

/// What to capture and under which policy.
pub struct CaptureRequest<'a> {
    /// The workspace root; absolute, and the top level when it is a repository.
    pub root: &'a Path,
    /// The job the snapshot belongs to.
    pub job_id: JobId,
    /// The node doing the capture.
    pub created_by: NodeId,
    /// Unix milliseconds now.
    pub created_at: u64,
    /// The snapshot this one follows, already in the store.
    pub parent: Option<SnapshotId>,
    /// The ignored-file policy.
    pub policy: &'a IgnorePolicy,
    /// Measures carry keys for cache paths.
    pub carry_keys: &'a dyn CarryKeys,
    /// A directory the harness adapter produced, captured whole.
    pub harness_state: Option<&'a Path>,
    /// The environment spec the job had.
    pub env_spec: Option<EnvSpecId>,
    /// Let untracked files above `LARGE_UNTRACKED_LIMIT` enter the working-tree commit.
    pub allow_large_untracked: bool,
}

/// What kind of bundle the capture produced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BundleKind {
    /// Every object the refs reach.
    Full,
    /// Only objects the parent's refs did not reach.
    Incremental,
    /// The parent's refs already reached every object; nothing to carry.
    Empty,
}

/// An index entry flag that commits `I` and `W` cannot record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexFlag {
    /// `git add -N`: `write-tree` leaves the entry out, so restore would make the file plain untracked.
    IntentToAdd,
    /// Skip-worktree, which sparse checkout sets: `add -A` leaves the path alone, so `W` would hold a file the work tree does not.
    SkipWorktree,
    /// `git update-index --assume-unchanged`: `add -A` skips the file, so `W` would hold the index's copy, not the bytes on disk.
    AssumeUnchanged,
}

impl std::fmt::Display for IndexFlag {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            IndexFlag::IntentToAdd => "intent-to-add (git add -N)",
            IndexFlag::SkipWorktree => "skip-worktree (sparse checkout)",
            IndexFlag::AssumeUnchanged => "assume-unchanged",
        })
    }
}

/// Why a repository cannot be captured right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BusyReason {
    /// A rebase is in progress.
    Rebase,
    /// A merge is in progress.
    Merge,
    /// A cherry-pick is in progress.
    CherryPick,
    /// A revert is in progress.
    Revert,
    /// A bisect is in progress.
    Bisect,
    /// Another git process holds `index.lock`.
    IndexLocked,
    /// The index has unresolved conflict entries.
    Conflicts,
}

impl std::fmt::Display for BusyReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            BusyReason::Rebase => "a rebase is in progress",
            BusyReason::Merge => "a merge is in progress",
            BusyReason::CherryPick => "a cherry-pick is in progress",
            BusyReason::Revert => "a revert is in progress",
            BusyReason::Bisect => "a bisect is in progress",
            BusyReason::IndexLocked => "index.lock exists",
            BusyReason::Conflicts => "the index has conflict entries",
        })
    }
}

/// A ref or `HEAD` that moved while capture made the bundle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MovedRef {
    /// `HEAD`.
    Head,
    /// A ref under `refs/`.
    Ref(RefName),
}

impl std::fmt::Display for MovedRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MovedRef::Head => f.write_str("HEAD"),
            MovedRef::Ref(name) => f.write_str(name.as_str()),
        }
    }
}

/// What capture saw, next to the manifest.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CaptureReport {
    /// Files and symlinks in `files` and `harness_state`.
    pub files: u64,
    /// Their bytes, uncompressed.
    pub bytes: u64,
    /// Objects this capture wrote that the store did not have.
    pub new_objects: u64,
    /// Bytes on disk those objects took.
    pub new_bytes: u64,
    /// Ignored paths denied by a secret pattern.
    pub denied: Vec<RelPath>,
    /// Ignored paths excluded by `.fabricignore`.
    pub excluded: Vec<RelPath>,
    /// Untracked paths removed from the working-tree commit by the secret patterns or the excludes.
    pub denied_untracked: Vec<RelPath>,
    /// Paths in the harness state directory left out by a secret pattern.
    pub denied_harness: Vec<RelPath>,
    /// Tracked paths that match a secret pattern; they travel in the bundle.
    pub tracked_secrets: Vec<RelPath>,
    /// Paths in the stash's work tree, index or untracked commit that match a secret pattern; they travel in the bundle.
    pub stashed_secrets: Vec<RelPath>,
    /// Paths of `W` under a `filter` attribute whose blob differs from the
    /// file's own bytes; they travel as git's check-in output, so bytes a
    /// filter hides never enter `W`. A filter the repository configures with
    /// a clean step is refused first (`GitFilterUnsupported`), so this names
    /// a path another check-in conversion changed, or one whose filter was
    /// configured while capture ran.
    pub filtered: Vec<RelPath>,
    /// Symlinks whose target is absolute or climbs above the root.
    pub escaping_symlinks: Vec<RelPath>,
    /// FIFOs, sockets and devices in the workspace, left behind.
    pub special_files: Vec<RelPath>,
    /// FIFOs, sockets and devices in the harness state directory, left behind.
    pub special_harness: Vec<RelPath>,
    /// Directories of a repository capture could not open, left behind
    /// with everything under them, as git's listings leave them.
    pub unreadable: Vec<RelPath>,
    /// Nested repositories, tracked submodules aside: in a repository the
    /// whole nested tree stays behind, in a plain directory its files are
    /// carried and only its `.git` stays behind.
    pub nested_repositories: Vec<RelPath>,
    /// Nested repositories in the harness state directory, whose `.git` stayed behind.
    pub nested_harness: Vec<RelPath>,
    /// Config keys whose remote URL lost its userinfo.
    pub stripped_userinfo: Vec<GitConfigKey>,
    /// Allowlisted config keys left behind because `GitConfigValue` refuses the value, or because it is a remote URL with a query or fragment, where a token can travel.
    pub dropped_config: Vec<GitConfigKey>,
    /// The bundle shape; none when the root is not a repository.
    pub bundle: Option<BundleKind>,
}

/// A manifest ready to publish, with the report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Captured {
    /// The manifest; every object it names is in the store.
    pub manifest: SnapshotManifest,
    /// What capture saw.
    pub report: CaptureReport,
}

/// Why capture stopped.
#[derive(Debug, thiserror::Error)]
pub enum CaptureError {
    /// A filesystem call failed.
    #[error("{path}: {source}")]
    Io {
        /// The path.
        path: PathBuf,
        /// The underlying error.
        #[source]
        source: io::Error,
    },
    /// A git command failed.
    #[error(transparent)]
    Git(#[from] GitError),
    /// The store, or an object in it, refused.
    #[error(transparent)]
    Store(#[from] StoreError),
    /// The manifest does not validate.
    #[error(transparent)]
    Manifest(#[from] ManifestError),
    /// The root is not an absolute path to a directory.
    #[error("{path} is not an absolute directory path")]
    BadRoot {
        /// The path given.
        path: PathBuf,
    },
    /// A path in the workspace breaks a manifest path rule; rename it and retry.
    #[error("path {path:?}: {source}")]
    BadPath {
        /// The path as the filesystem gave it.
        path: String,
        /// Which rule it breaks.
        #[source]
        source: PathError,
    },
    /// A path's mtime is before 1970, which a manifest cannot hold; touch it.
    #[error("{path}: the mtime is before 1970")]
    MtimeBeforeEpoch {
        /// The path.
        path: RelPath,
    },
    /// The mtime of the workspace root or the harness-state root is before 1970; touch it.
    #[error("{path}: the mtime is before 1970")]
    RootMtimeBeforeEpoch {
        /// The root.
        path: PathBuf,
    },
    /// A file name or a symlink target is not UTF-8, which a manifest cannot hold; rename or relink it.
    #[error("{path:?}: the name or the link target is not UTF-8")]
    NotUtf8 {
        /// The path, with bytes that are not UTF-8 replaced for display.
        path: String,
    },
    /// The root lies inside a repository whose top level is elsewhere.
    #[error("{root} is inside the repository at {toplevel}; the job root must be the top level")]
    NotRepositoryRoot {
        /// The root given.
        root: PathBuf,
        /// The repository's top level.
        toplevel: PathBuf,
    },
    /// The repository is mid-operation or its index is locked or conflicted.
    #[error("git is busy: {reason}")]
    GitBusy {
        /// What was found.
        reason: BusyReason,
    },
    /// The root is a linked worktree, which shares refs with other jobs.
    #[error("{root} is a linked worktree of {common_dir}; use a primary clone")]
    GitLinkedWorktree {
        /// The root given.
        root: PathBuf,
        /// The shared git directory.
        common_dir: PathBuf,
    },
    /// A submodule has local changes no bundle can carry.
    #[error("submodule {path} has local changes")]
    GitSubmoduleDirty {
        /// The submodule path.
        path: RelPath,
    },
    /// The repository is a shallow clone; the bundle cannot carry the boundary `.git/shallow` records.
    #[error("the repository is a shallow clone; run git fetch --unshallow and capture again")]
    GitShallow,
    /// An index entry carries a flag the snapshot cannot reproduce; clear it and capture again.
    #[error("{path} is marked {flag} in the index, which a snapshot cannot carry")]
    GitIndexFlag {
        /// The path of the entry.
        path: RelPath,
        /// The flag.
        flag: IndexFlag,
    },
    /// A path has the LFS filter; the working-tree commit would hold pointers.
    #[error("{path} has filter=lfs, which capture does not support")]
    GitLfsUnsupported {
        /// The first path git says the filter applies to.
        path: RelPath,
    },
    /// A path has a clean filter the repository config sets up, such as
    /// git-crypt's; `W` would hold the cleaned bytes and restore writes
    /// them as they are, with no smudge.
    #[error(
        "{path} has filter={filter}, which this repository configures; capture would carry the filtered bytes, not the file"
    )]
    GitFilterUnsupported {
        /// The first path git says the filter applies to.
        path: RelPath,
        /// The filter driver's name.
        filter: String,
    },
    /// Untracked files above the limit would enter the user's object store.
    #[error(
        "untracked files above {LARGE_UNTRACKED_LIMIT} bytes: {paths:?}; ignore them or allow large untracked files"
    )]
    UntrackedTooLarge {
        /// The offending paths.
        paths: Vec<RelPath>,
    },
    /// A path vanished, was replaced or was written to between its listing and its read; capture again.
    #[error("{path} changed while capture ran")]
    WorkspaceChanged {
        /// The path.
        path: RelPath,
    },
    /// A path is both in the ignored listing and in the working-tree commit, so the snapshot could not be restored.
    #[error("{path} is both ignored and in the working-tree commit")]
    IgnoredAndInWorktree {
        /// The path.
        path: RelPath,
    },
    /// A ref or `HEAD` moved while the bundle was made; capture again.
    #[error("{moved} moved while capture ran; capture again")]
    RefsMoved {
        /// The ref that moved, or `HEAD`.
        moved: MovedRef,
    },
    /// The parent snapshot belongs to another job.
    #[error("parent snapshot {parent} belongs to job {job}")]
    ParentJobMismatch {
        /// The parent given.
        parent: SnapshotId,
        /// The job it belongs to.
        job: JobId,
    },
}

/// An object error always arrives as `StoreError::Object`, so a caller matches one shape.
impl From<ObjectError> for CaptureError {
    fn from(error: ObjectError) -> Self {
        CaptureError::Store(StoreError::Object(error))
    }
}

fn io_err(path: &Path, source: io::Error) -> CaptureError {
    CaptureError::Io {
        path: path.to_owned(),
        source,
    }
}

fn rel_path(text: &str) -> Result<RelPath, CaptureError> {
    RelPath::parse(text).map_err(|source| CaptureError::BadPath {
        path: text.to_owned(),
        source,
    })
}

/// Opens the directory that holds `rel` under `base` and returns it with the last name of `rel`.
///
/// `base` itself may be a link, as a harness state directory often is; no
/// component below it is followed. A component that is a link or not a
/// directory any more gives `None`: the tree changed after it was listed,
/// and a path-based open would have read through the link.
fn parent_below<'a>(
    base: &Path,
    rel: &'a RelPath,
) -> io::Result<Option<(rustix::fd::OwnedFd, &'a str)>> {
    use rustix::fs::{Mode as RawBits, OFlags};
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
    let mut dir = rustix::fs::open(base, flags, RawBits::empty())?;
    let mut parts: Vec<&str> = rel.as_str().split('/').collect();
    let name = parts.pop().unwrap_or_default();
    for part in parts {
        dir = match rustix::fs::openat(&dir, part, flags | OFlags::NOFOLLOW, RawBits::empty()) {
            Ok(fd) => fd,
            Err(rustix::io::Errno::LOOP | rustix::io::Errno::NOTDIR) => return Ok(None),
            Err(e) => return Err(e.into()),
        };
    }
    Ok(Some((dir, name)))
}

/// Reads the target of the link at `rel` under `base`, refusing one that is not UTF-8 instead of rewriting it.
fn utf8_link(base: &Path, rel: &RelPath) -> Result<String, CaptureError> {
    let full = base.join(rel.as_str());
    let changed = || CaptureError::WorkspaceChanged { path: rel.clone() };
    let Some((dir, name)) = parent_below(base, rel).map_err(|e| io_err(&full, e))? else {
        return Err(changed());
    };
    let target = match rustix::fs::readlinkat(&dir, name, Vec::new()) {
        Ok(target) => target,
        Err(rustix::io::Errno::NOENT | rustix::io::Errno::INVAL) => return Err(changed()),
        Err(e) => return Err(io_err(&full, e.into())),
    };
    String::from_utf8(target.into_bytes()).map_err(|_| CaptureError::NotUtf8 {
        path: rel.as_str().to_owned(),
    })
}

/// What identifies one state of a path: device, inode, size and mtime.
type Stamp = (u64, u64, u64, i64, i64, u32);

/// Device, inode, size, mtime and mode, so a `chmod` counts as a change as
/// a write does: the mode travels (M2-04).
fn stamp(meta: &fs::Metadata) -> Stamp {
    (
        meta.dev(),
        meta.ino(),
        meta.len(),
        meta.mtime(),
        meta.mtime_nsec(),
        meta.mode(),
    )
}

/// Stamps every path of `paths` under `root` that exists, without following links.
fn stamps<'a>(
    root: &Path,
    paths: impl Iterator<Item = &'a RelPath>,
) -> Result<HashMap<RelPath, Stamp>, CaptureError> {
    let mut out = HashMap::new();
    for rel in paths {
        let full = root.join(rel.as_str());
        match fs::symlink_metadata(&full) {
            Ok(meta) => {
                out.insert(rel.clone(), stamp(&meta));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(io_err(&full, e)),
        }
    }
    Ok(out)
}

/// Returns the mtime of `meta` in nanoseconds since the epoch.
///
/// A manifest records an unsigned time, so an mtime before 1970 is refused
/// instead of being read as a different time.
fn mtime_ns(meta: &fs::Metadata, rel: &RelPath) -> Result<u64, CaptureError> {
    unsigned_mtime(meta).ok_or_else(|| CaptureError::MtimeBeforeEpoch { path: rel.clone() })
}

/// The mtime of `meta` in nanoseconds since the epoch, or `None` before 1970.
fn unsigned_mtime(meta: &fs::Metadata) -> Option<u64> {
    let secs = u64::try_from(meta.mtime()).ok()?;
    let nanos = u64::try_from(meta.mtime_nsec()).ok()?;
    Some(secs.saturating_mul(1_000_000_000).saturating_add(nanos))
}

/// Reads the mode and mtime of a root directory, which no entry records
/// (M2-05), following a link to it as the walk below it does, since
/// restore makes a directory there.
fn root_meta(root: &Path) -> Result<PathMeta, CaptureError> {
    let meta = fs::metadata(root).map_err(|e| io_err(root, e))?;
    Ok(PathMeta {
        mode: Mode::from_masked(meta.mode()),
        mtime_ns: unsigned_mtime(&meta).ok_or_else(|| CaptureError::RootMtimeBeforeEpoch {
            path: root.to_owned(),
        })?,
    })
}

/// The mode a file of `W` travels with: its own bits, with the execute
/// bits made to agree with the tree, which records only whether the owner
/// may execute (`100755`). They disagree only where git does not trust the
/// execute bit (`core.fileMode=false`), and the target's git compares the
/// file with the tree. A file the tree calls executable gets an execute
/// bit wherever it has a read bit, as `chmod +x` gives it; one the tree
/// calls plain loses them all.
fn blob_mode(raw: u32, executable: bool) -> Mode {
    let mode = Mode::from_masked(raw);
    let bits = match (executable, mode.owner_executable()) {
        (true, false) => mode.bits() | ((mode.bits() & 0o444) >> 2) | 0o100,
        (false, true) => mode.bits() & !0o111,
        _ => mode.bits(),
    };
    Mode::from_masked(u32::from(bits))
}

/// True when a link at `rel` with `target` points outside the tree root.
pub(crate) fn symlink_escapes(rel: &RelPath, target: &str) -> bool {
    if target.starts_with('/') {
        return true;
    }
    let mut depth = rel.as_str().matches('/').count();
    for component in target.split('/') {
        match component {
            "" | "." => {}
            ".." => {
                if depth == 0 {
                    return true;
                }
                depth -= 1;
            }
            _ => depth += 1,
        }
    }
    false
}

/// What a listed path is; a FIFO, socket or device is never listed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FoundKind {
    Dir,
    File,
    Symlink,
}

/// One directory, regular file or symlink found on disk.
struct Found {
    rel: RelPath,
    kind: FoundKind,
    meta: fs::Metadata,
}

impl Found {
    /// Wraps a listed path, or returns `None` for a FIFO, socket or device.
    fn new(rel: RelPath, meta: fs::Metadata) -> Option<Found> {
        let file_type = meta.file_type();
        let kind = if file_type.is_dir() {
            FoundKind::Dir
        } else if file_type.is_symlink() {
            FoundKind::Symlink
        } else if file_type.is_file() {
            FoundKind::File
        } else {
            return None;
        };
        Some(Found { rel, kind, meta })
    }
}

/// Opens a listed regular file under `base`, refusing it unless it is still the inode the listing saw.
///
/// A path swapped for a link, a FIFO or another file after the listing
/// fails here, and so does a path whose directory was swapped for a link:
/// the open walks down from `base` through directory handles and follows
/// no link, so the bytes stored under a name are the bytes of the file the
/// secret patterns judged by that name.
fn open_listed(base: &Path, found: &Found) -> Result<File, CaptureError> {
    use rustix::fs::{Mode as RawBits, OFlags};
    let full = base.join(found.rel.as_str());
    let changed = || CaptureError::WorkspaceChanged {
        path: found.rel.clone(),
    };
    let Some((dir, name)) = parent_below(base, &found.rel).map_err(|e| io_err(&full, e))? else {
        return Err(changed());
    };
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let file = match rustix::fs::openat(&dir, name, flags, RawBits::empty()) {
        Ok(fd) => File::from(fd),
        Err(rustix::io::Errno::LOOP | rustix::io::Errno::NOENT) => return Err(changed()),
        Err(e) => return Err(io_err(&full, e.into())),
    };
    let meta = file.metadata().map_err(|e| io_err(&full, e))?;
    if !meta.is_file() {
        return Err(changed());
    }
    if meta.dev() != found.meta.dev() || meta.ino() != found.meta.ino() {
        return Err(changed());
    }
    Ok(file)
}

/// Stores a listed regular file, refusing it if it changed in place while it was read.
///
/// Only the inode is checked before the read, so the size and mtime of the
/// open file are compared with the listing after it: a write during the
/// read would otherwise store a torn file under the name.
fn store_listed(store: &Store, base: &Path, found: &Found) -> Result<StoredFile, CaptureError> {
    let full = base.join(found.rel.as_str());
    let file = open_listed(base, found)?;
    let stored = store.objects().put_reader(&file, &full)?;
    let after = file.metadata().map_err(|e| io_err(&full, e))?;
    if stored.size != found.meta.len()
        || after.len() != found.meta.len()
        || (after.mtime(), after.mtime_nsec()) != (found.meta.mtime(), found.meta.mtime_nsec())
    {
        return Err(CaptureError::WorkspaceChanged {
            path: found.rel.clone(),
        });
    }
    Ok(stored)
}

/// What `list_tree` found.
#[derive(Default)]
struct Listing {
    found: Vec<Found>,
    nested: Vec<RelPath>,
    special: Vec<RelPath>,
}

/// Lists a directory tree, sorted by path, never following symlinks.
///
/// A `.git` in any letter case, whether a directory or the file a linked
/// worktree or submodule checkout has, is skipped, and the directory
/// holding it is listed in `nested`; one at the base itself is the
/// repository the base is, not content. A FIFO, socket or device is
/// skipped and listed in `special`.
fn list_tree(base: &Path) -> Result<Listing, CaptureError> {
    fn walk(base: &Path, prefix: &str, out: &mut Listing) -> Result<(), CaptureError> {
        let dir = base.join(prefix);
        let mut names: Vec<_> = fs::read_dir(&dir)
            .map_err(|e| io_err(&dir, e))?
            .map(|e| e.map(|e| e.file_name()))
            .collect::<Result<_, _>>()
            .map_err(|e| io_err(&dir, e))?;
        names.sort();
        for name in names {
            let Some(name) = name.to_str().map(str::to_owned) else {
                return Err(CaptureError::NotUtf8 {
                    path: dir.join(&name).to_string_lossy().into_owned(),
                });
            };
            let text = if prefix.is_empty() {
                name.clone()
            } else {
                format!("{prefix}/{name}")
            };
            let full = base.join(&text);
            let meta = fs::symlink_metadata(&full).map_err(|e| io_err(&full, e))?;
            if name.eq_ignore_ascii_case(".git") {
                if !prefix.is_empty() {
                    out.nested.push(rel_path(prefix)?);
                }
                continue;
            }
            let rel = rel_path(&text)?;
            match Found::new(rel.clone(), meta) {
                Some(found) => {
                    let is_dir = found.kind == FoundKind::Dir;
                    out.found.push(found);
                    if is_dir {
                        walk(base, &text, out)?;
                    }
                }
                None => out.special.push(rel),
            }
        }
        Ok(())
    }
    let mut out = Listing::default();
    walk(base, "", &mut out)?;
    Ok(out)
}

/// What the walk for empty directories found.
#[derive(Default)]
struct EmptyDirs {
    /// Every empty directory.
    found: Vec<Found>,
    /// Every directory below the root it could not open.
    unreadable: Vec<RelPath>,
}

/// Lists every empty directory under `root`, without following links, for the git half, whose listings name only files.
///
/// A directory that holds `.git` in any letter case is a repository, a
/// nested one or a submodule checkout, and is not walked. `skip` names an
/// empty directory that travels another way, such as a submodule that was
/// never initialized, whose path `W` holds. A directory below the root that
/// cannot be opened for lack of permission, as a container's volume owned
/// by another user, is listed in `unreadable` and not walked: git's own
/// listings skip it with a warning, so nothing under it travels either way.
/// An entry removed after its directory was listed, as a watcher's
/// temporary file under an excluded `tmp/`, is skipped: nothing of it is
/// left to carry, and the walk covers paths the snapshot never carries.
fn empty_dirs(root: &Path, skip: &dyn Fn(&RelPath) -> bool) -> Result<EmptyDirs, CaptureError> {
    empty_dirs_with(root, skip, &|path| fs::symlink_metadata(path))
}

/// The lstat `empty_dirs_with` calls on each entry.
type Lstat<'a> = dyn Fn(&Path) -> io::Result<fs::Metadata> + 'a;

/// `empty_dirs` with the lstat it calls on each entry, so a test can remove one in between.
fn empty_dirs_with(
    root: &Path,
    skip: &dyn Fn(&RelPath) -> bool,
    lstat: &Lstat<'_>,
) -> Result<EmptyDirs, CaptureError> {
    fn walk(
        root: &Path,
        prefix: &str,
        (skip, lstat): (&dyn Fn(&RelPath) -> bool, &Lstat<'_>),
        out: &mut EmptyDirs,
    ) -> Result<(), CaptureError> {
        let dir = root.join(prefix);
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied && !prefix.is_empty() => {
                out.unreadable.push(rel_path(prefix)?);
                return Ok(());
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound && !prefix.is_empty() => return Ok(()),
            Err(e) => return Err(io_err(&dir, e)),
        };
        let mut names: Vec<_> = entries
            .map(|e| e.map(|e| e.file_name()))
            .collect::<Result<_, _>>()
            .map_err(|e| io_err(&dir, e))?;
        names.sort();
        let is_git = |name: &std::ffi::OsString| name.eq_ignore_ascii_case(".git");
        if !prefix.is_empty() && names.iter().any(is_git) {
            return Ok(());
        }
        if !prefix.is_empty() && names.is_empty() {
            let rel = rel_path(prefix)?;
            if !skip(&rel) {
                match lstat(&dir) {
                    Ok(meta) => out.found.push(Found {
                        rel,
                        kind: FoundKind::Dir,
                        meta,
                    }),
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => return Err(io_err(&dir, e)),
                }
            }
            return Ok(());
        }
        for name in names.iter().filter(|name| !is_git(name)) {
            let Some(name) = name.to_str() else {
                return Err(CaptureError::NotUtf8 {
                    path: dir.join(name).to_string_lossy().into_owned(),
                });
            };
            let text = if prefix.is_empty() {
                name.to_owned()
            } else {
                format!("{prefix}/{name}")
            };
            let full = root.join(&text);
            let meta = match lstat(&full) {
                Ok(meta) => meta,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(io_err(&full, e)),
            };
            if meta.is_dir() {
                walk(root, &text, (skip, lstat), out)?;
            }
        }
        Ok(())
    }
    let mut out = EmptyDirs::default();
    walk(root, "", (skip, lstat), &mut out)?;
    Ok(out)
}

/// Every path a listing saw, with the stamp of each, to tell whether the tree changed after it was listed.
///
/// A FIFO, socket or device has no stamp; only its name counts.
#[derive(Debug, Default, PartialEq, Eq)]
struct Census(BTreeMap<RelPath, Option<Stamp>>);

/// Whether the snapshot carries a listed path; a census leaves out every path it refuses.
type Carried<'a> = dyn FnMut(&RelPath) -> bool + 'a;

/// Answers whether the snapshot carries a workspace path under `policy`:
/// one a secret pattern denies, `.fabricignore` excludes or a cache in
/// `left_out` holds never travels.
fn carried_by<'a>(
    policy: &'a IgnorePolicy,
    root: &'a Path,
    left_out: Vec<&'a RelPath>,
) -> impl FnMut(&RelPath) -> bool + 'a {
    let mut markers = DirMarkers {
        root,
        seen: HashMap::new(),
    };
    move |rel| {
        let class = policy.classify(rel, &mut markers);
        class.carried()
            && !class
                .cache_root()
                .is_some_and(|c| left_out.contains(&&c.path))
    }
}

/// Every directory that holds a tracked path, ASCII case folded, as the
/// policy compares names.
fn tracked_dirs(tracked: &BTreeSet<RelPath>) -> HashSet<String> {
    let mut dirs = HashSet::new();
    for rel in tracked {
        let text = rel.as_str().to_ascii_lowercase();
        let mut end = text.len();
        // A directory already listed came with every directory above it.
        while let Some(at) = text[..end].rfind('/') {
            if !dirs.insert(text[..at].to_owned()) {
                break;
            }
            end = at;
        }
    }
    dirs
}

/// Answers whether `W` carries an untracked path under `policy`.
///
/// Below a cache it is judged as an ignored path is, by the cache's
/// narrower list, so a `node_modules` git does not ignore travels whole.
/// A directory with a cache's name that holds a tracked path is the
/// project's own, not a cache, such as a `build` beside `package.json`
/// that holds an app's tracked entitlements: a key dropped there gets the
/// full list, as anywhere outside a cache.
fn untracked_carried_by<'a>(
    policy: &'a IgnorePolicy,
    root: &'a Path,
    tracked_dirs: &'a HashSet<String>,
) -> impl FnMut(&RelPath) -> bool + 'a {
    let mut markers = DirMarkers {
        root,
        seen: HashMap::new(),
    };
    move |rel| {
        let class = policy.classify(rel, &mut markers);
        match class.cache_root() {
            Some(cache) if tracked_dirs.contains(&cache.path.as_str().to_ascii_lowercase()) => {
                !policy.denies_anywhere(rel)
            }
            _ => class.carried(),
        }
    }
}

impl Census {
    /// Stamps every found path that `carried` keeps and records the bare `names` beside them.
    ///
    /// A path the snapshot does not carry is not in it whatever it holds,
    /// so it may change while capture runs, as a dev server's log does. A
    /// directory is stamped by its identity alone: its mtime moves whenever
    /// an entry is added to it or removed, carried or not, and every carried
    /// entry is compared on its own.
    fn of<'a>(
        found: &[Found],
        names: impl Iterator<Item = &'a RelPath>,
        carried: &mut Carried<'_>,
    ) -> Census {
        let mut paths: BTreeMap<RelPath, Option<Stamp>> = found
            .iter()
            .filter(|item| carried(&item.rel))
            .map(|item| {
                let stamp = match item.kind {
                    FoundKind::Dir => (item.meta.dev(), item.meta.ino(), 0, 0, 0, 0),
                    FoundKind::File | FoundKind::Symlink => stamp(&item.meta),
                };
                (item.rel.clone(), Some(stamp))
            })
            .collect();
        paths.extend(names.map(|rel| (rel.clone(), None)));
        Census(paths)
    }

    /// Fails with `WorkspaceChanged` on the first path, by name, that only one of the two lists, or else that `later` lists with another stamp.
    ///
    /// An added file also changes its directory's stamp; the file is the
    /// one worth naming.
    fn unchanged_in(&self, later: &Census) -> Result<(), CaptureError> {
        let names: BTreeSet<&RelPath> = self.0.keys().chain(later.0.keys()).collect();
        let changed = names
            .iter()
            .find(|rel| self.0.contains_key(**rel) != later.0.contains_key(**rel))
            .or_else(|| {
                names
                    .iter()
                    .find(|rel| self.0.get(**rel) != later.0.get(**rel))
            });
        match changed {
            Some(rel) => Err(CaptureError::WorkspaceChanged {
                path: (*rel).clone(),
            }),
            None => Ok(()),
        }
    }

    /// Walks `base` again and fails with `WorkspaceChanged` when a path `carried` keeps was added, removed, replaced or written since this census.
    fn unchanged_under(&self, base: &Path, carried: &mut Carried<'_>) -> Result<(), CaptureError> {
        let later = list_tree(base)?;
        self.unchanged_in(&Census::of(&later.found, later.special.iter(), carried))
    }
}

/// Adds every directory above `rel` to `dirs`.
fn add_parents(rel: &RelPath, dirs: &mut BTreeSet<RelPath>) {
    let mut parent = rel.as_str();
    while let Some((dir, _)) = parent.rsplit_once('/') {
        if let Ok(dir) = RelPath::parse(dir) {
            dirs.insert(dir);
        }
        parent = dir;
    }
}

/// Counts of what the policy did under one cache root.
struct CacheSeen {
    class: CacheClass,
    carried: u64,
    denied: u64,
    excluded: u64,
    native: u64,
}

impl CacheSeen {
    const fn new(class: CacheClass) -> Self {
        CacheSeen {
            class,
            carried: 0,
            denied: 0,
            excluded: 0,
            native: 0,
        }
    }
}

struct Capturer<'a> {
    store: &'a Store,
    req: &'a CaptureRequest<'a>,
    report: CaptureReport,
    /// Files `store_ahead` has stored and `entry_for` has not taken yet.
    ahead: HashMap<RelPath, StoredFile>,
}

impl<'a> Capturer<'a> {
    fn new(store: &'a Store, req: &'a CaptureRequest<'a>) -> Capturer<'a> {
        Capturer {
            store,
            req,
            report: CaptureReport::default(),
            ahead: HashMap::new(),
        }
    }

    /// Stores the small files of `found` that `carried` keeps, on a few
    /// threads where each one waits for the device. `entry_for` stores any
    /// file this leaves out, one that failed among them.
    fn store_ahead(
        &mut self,
        base: &Path,
        found: &[Found],
        mut carried: impl FnMut(&RelPath) -> bool,
    ) {
        if ahead::WRITERS < 2 {
            return;
        }
        let small: Vec<&Found> = found
            .iter()
            .filter(|item| item.kind == FoundKind::File && item.meta.len() <= ahead::SMALL)
            .filter(|item| carried(&item.rel))
            .collect();
        let store = self.store;
        let stored = ahead(&store.objects().file_helpers, &small, |item| {
            store_listed(store, base, item).ok()
        });
        self.ahead = (small.iter().zip(stored))
            .filter_map(|(item, stored)| Some((item.rel.clone(), stored?)))
            .collect();
    }

    /// Turns a found path into an entry, writing its bytes into the store.
    fn entry_for(&mut self, base: &Path, found: &Found) -> Result<Entry, CaptureError> {
        let meta = &found.meta;
        let kind = match found.kind {
            FoundKind::Symlink => {
                let target = utf8_link(base, &found.rel)?;
                if symlink_escapes(&found.rel, &target) {
                    self.report.escaping_symlinks.push(found.rel.clone());
                }
                self.report.files += 1;
                EntryKind::Symlink { target }
            }
            FoundKind::Dir => EntryKind::Dir,
            FoundKind::File => {
                let stored = match self.ahead.remove(&found.rel) {
                    Some(stored) => stored,
                    None => store_listed(self.store, base, found)?,
                };
                self.report.files += 1;
                self.report.bytes += stored.size;
                self.report.new_objects += stored.new_objects;
                self.report.new_bytes += stored.new_bytes;
                EntryKind::File {
                    size: stored.size,
                    chunks: stored.chunks,
                }
            }
        };
        Ok(Entry {
            rel_path: found.rel.clone(),
            kind,
            mode: Mode::from_masked(meta.mode()),
            mtime_ns: mtime_ns(meta, &found.rel)?,
        })
    }

    /// Classifies `found` paths, stores the carried ones and returns the entries and cache rows.
    ///
    /// Of a cache in `left_out` nothing is stored; its row says so.
    fn classify_and_store(
        &mut self,
        base: &Path,
        found: Vec<Found>,
        left_out: &[&RelPath],
    ) -> Result<(Vec<Entry>, Vec<CacheEntry>), CaptureError> {
        let policy = self.req.policy;
        let mut caches: BTreeMap<RelPath, CacheSeen> = BTreeMap::new();
        let mut entries = Vec::new();
        let mut carried_dirs: BTreeSet<RelPath> = BTreeSet::new();
        let mut emitted_dirs: BTreeSet<RelPath> = BTreeSet::new();
        let mut markers = DirMarkers {
            root: base,
            seen: HashMap::new(),
        };
        self.store_ahead(base, &found, |rel| {
            policy.classify(rel, &mut markers).carried()
        });
        for item in found {
            let class = policy.classify(&item.rel, &mut markers);
            if let Some(root) = class.cache_root() {
                // A cache that holds only directories still gets its row, so
                // restore can ask the target about it like any other.
                caches
                    .entry(root.path.clone())
                    .or_insert(CacheSeen::new(root.class));
            }
            if matches!(&class, Class::Cache(root) if left_out.contains(&&root.path)) {
                continue;
            }
            if item.kind == FoundKind::Dir {
                // A directory travels on its own when the walker listed it
                // and nothing denies it, so an empty directory is not lost.
                if class.carried() {
                    emitted_dirs.insert(item.rel.clone());
                    add_parents(&item.rel, &mut carried_dirs);
                    entries.push(self.entry_for(base, &item)?);
                }
                continue;
            }
            let seen = class.cache_root().map(|root| {
                caches
                    .entry(root.path.clone())
                    .or_insert(CacheSeen::new(root.class))
            });
            match class {
                Class::Secret { .. } => {
                    if let Some(seen) = seen {
                        seen.denied += 1;
                    }
                    self.report.denied.push(item.rel);
                    continue;
                }
                Class::Excluded { .. } => {
                    if let Some(seen) = seen {
                        seen.excluded += 1;
                    }
                    self.report.excluded.push(item.rel);
                    continue;
                }
                Class::Cache(_) | Class::Precious => {
                    if let Some(seen) = seen {
                        seen.carried += 1;
                        // Node loads an addon through a link as it loads the
                        // file, so a link named `*.node` counts too.
                        if matches!(item.kind, FoundKind::File | FoundKind::Symlink)
                            && is_native_addon(&item.rel)
                        {
                            seen.native += 1;
                        }
                    }
                }
            }
            add_parents(&item.rel, &mut carried_dirs);
            entries.push(self.entry_for(base, &item)?);
        }
        for dir in carried_dirs.difference(&emitted_dirs) {
            let full = base.join(dir.as_str());
            let meta = fs::symlink_metadata(&full).map_err(|e| io_err(&full, e))?;
            entries.push(Entry {
                rel_path: dir.clone(),
                kind: EntryKind::Dir,
                mode: Mode::from_masked(meta.mode()),
                mtime_ns: mtime_ns(&meta, dir)?,
            });
        }
        entries.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
        let mut cache_entries = Vec::new();
        for (path, seen) in caches {
            let carry = if left_out.contains(&&path) {
                CarryState::NotCarried
            } else if seen.denied == 0 && seen.excluded == 0 {
                CarryState::Carried
            } else if seen.carried == 0 {
                CarryState::NotCarried
            } else {
                CarryState::Partial
            };
            cache_entries.push(CacheEntry {
                key: self.req.carry_keys.key(seen.class, &path),
                remake: self.req.carry_keys.remake(seen.class, &path),
                path,
                class: seen.class,
                carry,
                native_files: seen.native,
            });
        }
        Ok((entries, cache_entries))
    }

    /// Stores a file capture made and counts it in the report; the file goes with the guard.
    fn store_scratch_file(&mut self, file: TempFile) -> Result<Vec<ChunkId>, CaptureError> {
        let stored = self.store.objects().put_file(file.path())?;
        drop(file);
        self.report.new_objects += stored.new_objects;
        self.report.new_bytes += stored.new_bytes;
        self.report.bytes += stored.size;
        Ok(stored.chunks)
    }

    // Git follows a shared info/exclude symlink. This file is Git metadata.
    fn store_exclude(&mut self, path: &Path) -> Result<Option<Vec<ChunkId>>, CaptureError> {
        if !path.is_file() {
            return Ok(None);
        }
        let bytes = fs::read(path).map_err(|e| io_err(path, e))?;
        let stored = self.store.objects().put_bytes(&bytes)?;
        self.report.new_objects += stored.new_objects;
        self.report.new_bytes += stored.new_bytes;
        Ok(Some(stored.chunks))
    }

    /// Stores a bundle, records its kind, and returns its chunks with the base it excludes.
    fn store_bundle(
        &mut self,
        built: BuiltBundle,
    ) -> Result<(Vec<ChunkId>, Option<SnapshotId>), CaptureError> {
        let (stored, kind) = match built {
            BuiltBundle::Full(file) => ((self.store_scratch_file(file)?, None), BundleKind::Full),
            BuiltBundle::Incremental { file, base } => (
                (self.store_scratch_file(file)?, Some(base)),
                BundleKind::Incremental,
            ),
            BuiltBundle::Empty { base } => ((Vec::new(), Some(base)), BundleKind::Empty),
        };
        self.report.bundle = Some(kind);
        Ok(stored)
    }

    /// Captures the harness state directory: every path but those the secret list names.
    ///
    /// The adapter's state is not a workspace, so the excludes and cache
    /// classes do not apply, but a secret never travels from here either:
    /// Claude Code keeps `.credentials.json` in its state directory on Linux.
    fn harness_entries(&mut self, base: &Path) -> Result<Vec<Entry>, CaptureError> {
        let listing = list_tree(base)?;
        let census = Census::of(&listing.found, listing.special.iter(), &mut |_| true);
        self.report.nested_harness.extend(listing.nested);
        self.report.special_harness.extend(listing.special);
        let policy = self.req.policy;
        self.store_ahead(base, &listing.found, |rel| !policy.is_secret(rel));
        let mut entries = Vec::with_capacity(listing.found.len());
        for item in &listing.found {
            if self.req.policy.is_secret(&item.rel) {
                self.report.denied_harness.push(item.rel.clone());
                continue;
            }
            entries.push(self.entry_for(base, item)?);
        }
        // A file the adapter wrote after its directory was listed would
        // otherwise be missing from the snapshot, and lost with the move.
        census.unchanged_under(base, &mut |_| true)?;
        // The walk lists a directory's children before its siblings, which
        // puts `abc/tool.txt` before `abc.jsonl`; the manifest sorts by bytes.
        entries.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
        Ok(entries)
    }
}

/// Looks up a tool file in the workspace once per directory and name.
struct DirMarkers<'a> {
    root: &'a Path,
    seen: HashMap<(String, String), bool>,
}

impl Markers for DirMarkers<'_> {
    fn has(&mut self, dir: &str, name: &str) -> bool {
        let root = self.root;
        *self
            .seen
            .entry((dir.to_owned(), name.to_owned()))
            .or_insert_with(|| fs::symlink_metadata(root.join(dir).join(name)).is_ok())
    }
}

/// The refs and `HEAD` of a repository at one moment.
#[derive(Debug, PartialEq, Eq)]
struct RefView {
    /// Every ref but the symbolic ones, with its id; sorted by name.
    refs: Vec<(RefName, GitOid)>,
    /// Every symbolic ref whose target is in `refs`, with that target; sorted by name.
    symbolic: Vec<(RefName, RefName)>,
    head: GitHead,
}

impl RefView {
    /// Names what differs in `later`: `HEAD` first, then the first ref or symbolic ref by name.
    fn moved_in(&self, later: &RefView) -> Option<MovedRef> {
        // Both views are sorted by unique ref name. After the common prefix
        // the smaller of the next names is the first insertion, deletion or
        // change. A nested contains() scan was quadratic even with no moves.
        fn first_change<'a, V: Eq>(
            before: &'a [(RefName, V)],
            after: &'a [(RefName, V)],
        ) -> Option<&'a RefName> {
            let same = before.iter().zip(after).take_while(|(a, b)| a == b).count();
            before
                .get(same)
                .into_iter()
                .chain(after.get(same))
                .map(|(name, _)| name)
                .min()
        }
        if self.head != later.head {
            return Some(MovedRef::Head);
        }
        first_change(&self.refs, &later.refs)
            .into_iter()
            .chain(first_change(&self.symbolic, &later.symbolic))
            .min()
            .map(|name| MovedRef::Ref(name.clone()))
    }
}

/// The refs with their ids, and the symbolic refs with their targets, both sorted by name.
type ListedRefs = (Vec<(RefName, GitOid)>, Vec<(RefName, RefName)>);

/// The bundle capture tries to make.
enum BundlePlan {
    /// Every object the refs reach.
    Full,
    /// Only objects that `tips`, the refs of the snapshot `base`, do not reach.
    Incremental {
        /// The snapshot whose bundles carry the excluded objects.
        base: SnapshotId,
        /// The object ids in `base`'s refs; never empty.
        tips: Vec<GitOid>,
    },
}

impl BundlePlan {
    /// Plans the bundle after `parent`: incremental unless there is no parent
    /// with refs or its chain is already `MAX_BUNDLE_CHAIN` long.
    fn after(
        store: &Store,
        parent: Option<(SnapshotId, &SnapshotManifest)>,
    ) -> Result<BundlePlan, CaptureError> {
        let Some((base, manifest)) = parent else {
            return Ok(BundlePlan::Full);
        };
        let Some(git) = &manifest.git else {
            return Ok(BundlePlan::Full);
        };
        if git.refs.is_empty() || chain_depth(store, manifest)? >= MAX_BUNDLE_CHAIN {
            return Ok(BundlePlan::Full);
        }
        Ok(BundlePlan::Incremental {
            base,
            tips: git.refs.iter().map(|(_, oid)| oid.clone()).collect(),
        })
    }

    /// The parent's tips an incremental bundle leaves out; none for a full one.
    fn tips(&self) -> &[GitOid] {
        match self {
            BundlePlan::Full => &[],
            BundlePlan::Incremental { tips, .. } => tips,
        }
    }
}

/// A bundle capture made, with the file that holds it.
enum BuiltBundle {
    /// Every object the refs reach.
    Full(TempFile),
    /// Only objects the refs of `base` did not reach.
    Incremental {
        /// The bundle.
        file: TempFile,
        /// The snapshot whose refs the bundle excludes.
        base: SnapshotId,
    },
    /// The refs of `base` already reached every object.
    Empty {
        /// The snapshot whose refs reach every object.
        base: SnapshotId,
    },
}

/// The git half of a capture.
struct GitCapture<'a> {
    git: Git,
    root: &'a Path,
    /// The job's ignored-file policy, which judges what the snapshot carries.
    policy: &'a IgnorePolicy,
    job_id: JobId,
    scratch: PathBuf,
    /// Where git keeps the repository's parts.
    layout: Layout,
    /// The config git reads for the repository.
    config: RepoConfig,
    /// The user's own exclude rules, which every listing and `W` start from.
    user_excludes: String,
    /// A file holding `user_excludes`, passed to every listing as `core.excludesFile`.
    listing_excludes: TempFile,
}

/// The files in the git directory that mark an operation in progress, with the reason each gives.
const BUSY_MARKERS: [(&str, BusyReason); 6] = [
    ("rebase-merge", BusyReason::Rebase),
    ("rebase-apply", BusyReason::Rebase),
    ("MERGE_HEAD", BusyReason::Merge),
    ("CHERRY_PICK_HEAD", BusyReason::CherryPick),
    ("REVERT_HEAD", BusyReason::Revert),
    ("BISECT_LOG", BusyReason::Bisect),
];

/// Where git keeps the parts of a repository capture reads, from one `rev-parse`.
#[derive(Debug)]
struct Layout {
    /// The top level of the work tree.
    toplevel: PathBuf,
    /// The git directory of this work tree.
    git_dir: PathBuf,
    /// The git directory every work tree of the repository shares.
    common_dir: PathBuf,
    /// True when the repository is a shallow clone.
    shallow: bool,
    /// The path of each of `BUSY_MARKERS`, in that order.
    busy: Vec<PathBuf>,
    /// The index.
    index: PathBuf,
    /// The repository's `info/exclude`.
    info_exclude: PathBuf,
    /// The repository's own config file.
    config: PathBuf,
}

impl Layout {
    /// The `rev-parse` arguments whose answers, one per line in this order, `Layout::parse` reads.
    ///
    /// `--show-toplevel` comes last: it is the one answer that is not a
    /// path inside the git directory, and a newline in the root's name
    /// would otherwise shift every answer after it.
    fn args() -> Vec<&'static str> {
        let mut args = vec![
            "rev-parse",
            "--git-path",
            ".",
            "--git-common-dir",
            "--is-shallow-repository",
        ];
        for (marker, _) in BUSY_MARKERS {
            args.extend(["--git-path", marker]);
        }
        args.extend([
            "--git-path",
            "index",
            "--git-path",
            "info/exclude",
            "--git-path",
            "config",
            "--show-toplevel",
        ]);
        args
    }

    /// Reads the answers to `Layout::args`, resolving a relative path against `root`, where git ran.
    fn parse(root: &Path, out: &[u8]) -> Result<Layout, CaptureError> {
        let text = Git::text("rev-parse answers", out)?;
        let text = text.strip_suffix('\n').unwrap_or(text);
        let bad = || GitError::Parse {
            what: "rev-parse answers",
            text: text.to_owned(),
        };
        let mut lines = text.splitn(BUSY_MARKERS.len() + 7, '\n');
        let mut next = || lines.next().ok_or_else(bad);
        let git_dir = root.join(next()?);
        let common_dir = root.join(next()?);
        let shallow = next()? == "true";
        let mut busy = Vec::with_capacity(BUSY_MARKERS.len());
        for _ in BUSY_MARKERS {
            busy.push(root.join(next()?));
        }
        let index = root.join(next()?);
        let info_exclude = root.join(next()?);
        let config = root.join(next()?);
        let toplevel = PathBuf::from(next()?);
        Ok(Layout {
            toplevel,
            git_dir,
            common_dir,
            shallow,
            busy,
            index,
            info_exclude,
            config,
        })
    }
}

/// One entry of the config git reads for a repository.
#[derive(Debug)]
struct ConfigEntry {
    /// `local`, `worktree` or `command`; the global and system files are not read.
    scope: String,
    /// Where git read it, such as `file:.git/config`.
    origin: String,
    /// The key as git lists it: section and name in lower case.
    key: String,
    /// The value; `None` for a key written without `=`.
    value: Option<String>,
}

/// Every entry of the config git reads for a repository, includes too, in
/// the order git reads them, from one `git config --list`.
#[derive(Debug, Default)]
struct RepoConfig(Vec<ConfigEntry>);

impl RepoConfig {
    /// The arguments that list the config with each entry's scope and origin.
    const ARGS: [&str; 5] = ["config", "-z", "--list", "--show-scope", "--show-origin"];

    /// Reads the NUL-separated scope, origin and `key\nvalue` of each entry.
    fn parse(out: &[u8]) -> Result<RepoConfig, CaptureError> {
        let fields: Vec<&[u8]> = out.split(|b| *b == 0).collect();
        let mut entries = Vec::new();
        // The output ends with a NUL, so the last field is empty.
        for triple in fields.chunks(3).filter(|chunk| chunk != &[&b""[..]]) {
            let [scope, origin, item] = triple else {
                return Err(GitError::Parse {
                    what: "config entry",
                    text: String::from_utf8_lossy(out).into_owned(),
                }
                .into());
            };
            let item = Git::text("config entry", item)?;
            let (key, value) = match item.split_once('\n') {
                Some((key, value)) => (key, Some(value.to_owned())),
                None => (item, None),
            };
            entries.push(ConfigEntry {
                scope: Git::text("config scope", scope)?.to_owned(),
                // Only compared with the repository's own config file,
                // whose path capture has already read as UTF-8.
                origin: String::from_utf8_lossy(origin).into_owned(),
                key: key.to_owned(),
                value,
            });
        }
        Ok(RepoConfig(entries))
    }

    /// The last entry of `key`, lower case, which is the one git uses.
    fn last(&self, key: &str) -> Option<&ConfigEntry> {
        self.0.iter().rev().find(|entry| entry.key == key)
    }

    /// True when `core.autocrlf` is on, as `git config --get` reads it.
    fn autocrlf(&self) -> bool {
        self.last("core.autocrlf").is_some_and(|entry| {
            !matches!(
                entry.value.as_deref().unwrap_or("").trim(),
                "false" | "no" | "off" | "0" | ""
            )
        })
    }

    /// Names every filter driver whose clean step `git add` runs here: one
    /// with a non-empty `clean` or `process` command, includes too. An
    /// attribute that names any other driver leaves the bytes as they are.
    fn clean_filters(&self) -> Vec<String> {
        let mut names = Vec::new();
        for entry in &self.0 {
            // A key written without `=` is true, which is not empty.
            if entry.value.as_deref() == Some("") {
                continue;
            }
            let name = entry
                .key
                .strip_prefix("filter.")
                .and_then(|rest| {
                    rest.strip_suffix(".clean")
                        .or_else(|| rest.strip_suffix(".process"))
                })
                .unwrap_or("");
            if !name.is_empty() {
                names.push(name.to_owned());
            }
        }
        names
    }

    /// The entries of the repository's own config file, `file`, without
    /// what its includes add, as `git config --list --local` lists them.
    fn local<'c>(
        &'c self,
        root: &Path,
        file: &Path,
    ) -> impl Iterator<Item = &'c ConfigEntry> + use<'c> {
        let real = fs::canonicalize(file).ok();
        let file = file.to_owned();
        let root = root.to_owned();
        let mut seen: HashMap<&'c str, bool> = HashMap::new();
        self.0.iter().filter(move |entry| {
            entry.scope == "local"
                && *seen.entry(entry.origin.as_str()).or_insert_with(|| {
                    entry.origin.strip_prefix("file:").is_some_and(|path| {
                        let path = root.join(path);
                        path == file || (real.is_some() && fs::canonicalize(&path).ok() == real)
                    })
                })
        })
    }
}

/// Reads the exclude file git would use for this repository under the sandbox of `crate::git`.
///
/// That is `core.excludesFile` from the repository's own config, or else
/// `$XDG_CONFIG_HOME/git/ignore`, or else `$HOME/.config/git/ignore`; git
/// reads the default even when the global config is not read. A missing
/// file is no rules. A configured value git expands as a path, one that
/// starts with `~` or `%(`, or one with no value, is read through git's
/// own `--path`.
fn user_excludes(git: &Git, root: &Path, config: &RepoConfig) -> Result<String, CaptureError> {
    let configured = match config.last("core.excludesfile").map(|e| e.value.as_deref()) {
        Some(Some(value)) if !value.starts_with('~') && !value.starts_with("%(") => {
            Some(value.trim().to_owned())
        }
        Some(_) => {
            let out = git.output(&["config", "--path", "--get", "core.excludesFile"], &[])?;
            out.status
                .success()
                .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
        }
        None => None,
    };
    let path = if let Some(text) = configured {
        Some(root.join(text))
    } else {
        let xdg = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        let home = std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(|h| PathBuf::from(h).join(".config"));
        xdg.or(home).map(|dir| dir.join("git").join("ignore"))
    };
    let Some(path) = path else {
        return Ok(String::new());
    };
    match fs::read(&path) {
        Ok(bytes) => {
            let mut text = String::from_utf8_lossy(&bytes).into_owned();
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            Ok(text)
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(io_err(&path, e)),
    }
}

/// The records of an `ls-files -v` listing, each its tag and its path, in git's order.
///
/// An index entry is tagged `H`, `S` when skip-worktree is set and `M`
/// when it is unmerged, in lower case when assume-unchanged is set too; an
/// untracked path is tagged `?`, and an untracked nested repository is
/// listed as its directory with a trailing slash.
struct PathListing(Vec<(String, String)>);

impl PathListing {
    fn parse(out: &[u8]) -> Result<PathListing, CaptureError> {
        let mut records = Vec::new();
        for record in Git::records(out) {
            let text = Git::text("index entry", record)?;
            let (tag, path) = text.split_once(' ').unwrap_or((text, ""));
            records.push((tag.to_owned(), path.to_owned()));
        }
        Ok(PathListing(records))
    }

    /// Every record, untracked ones too.
    fn records(&self) -> impl Iterator<Item = (&str, &str)> {
        self.0
            .iter()
            .map(|(tag, path)| (tag.as_str(), path.as_str()))
    }

    /// The index's entries.
    fn index(&self) -> impl Iterator<Item = (&str, &str)> {
        self.records().filter(|(tag, _)| *tag != "?")
    }

    /// The untracked paths and nested repositories.
    fn untracked(&self) -> impl Iterator<Item = &str> {
        self.records()
            .filter(|(tag, _)| *tag == "?")
            .map(|(_, path)| path)
    }
}

/// The flag an `ls-files -v` tag marks that commits `I` and `W` cannot record.
fn index_flag(tag: &str) -> Option<IndexFlag> {
    match tag {
        "S" | "s" => Some(IndexFlag::SkipWorktree),
        "h" => Some(IndexFlag::AssumeUnchanged),
        _ => None,
    }
}

/// Splits untracked records into paths and, apart from them, nested repositories, which git lists with a trailing slash.
fn split_untracked<'r>(
    records: impl Iterator<Item = Result<&'r str, GitError>>,
) -> Result<(Vec<RelPath>, Vec<RelPath>), CaptureError> {
    let mut paths = Vec::new();
    let mut nested = Vec::new();
    for text in records {
        let text = text?;
        match text.strip_suffix('/') {
            Some(dir) => nested.push(rel_path(dir)?),
            None => paths.push(rel_path(text)?),
        }
    }
    Ok((paths, nested))
}

/// An entry of an index, as `ls-files -s` lists it.
#[derive(PartialEq, Eq)]
struct IndexBlob {
    /// `100644` or `100755` for a regular file.
    mode: String,
    /// The object id the index holds.
    oid: String,
    /// The path, relative to the root.
    path: String,
    /// True when a `filter` attribute applies to the path.
    filtered: bool,
}

/// The mtime of every path of `W` and the mode of every file of `W`, both
/// sorted by path, and an entry for every directory of `W`.
type WorktreeMeta = (Vec<(RelPath, u64)>, Vec<(RelPath, Mode)>, Vec<Entry>);

/// What the git half saw of the work tree, checked again once every file is stored.
struct GitSeen {
    /// Every tracked and untracked path, existing or not.
    paths: Vec<RelPath>,
    /// The stamps of those that existed just before `W` was built.
    stamps: HashMap<RelPath, Stamp>,
    /// The untracked listing: paths, then nested repositories.
    untracked: (Vec<RelPath>, Vec<RelPath>),
    /// The untracked paths `W` leaves out, which a secret pattern denies or `.fabricignore` excludes.
    left_out: BTreeSet<RelPath>,
    /// The directories that hold a tracked path, which judge an untracked one (`untracked_carried_by`).
    tracked_dirs: HashSet<String>,
    /// The directories of `W` with their mode and mtime, which travel in `files`.
    dirs: Vec<Entry>,
}

/// What `capture` checks after every file is stored, by the kind of root.
enum Settle<'a> {
    /// A repository: its paths, untracked listing and ignored files.
    Git(Box<(GitCapture<'a>, GitSeen, Census)>),
    /// A plain directory: its walk.
    Plain(Census),
}

impl GitCapture<'_> {
    /// Fails with `WorkspaceChanged` when a path of the work tree was added, removed or written after capture listed it.
    ///
    /// `W` holds the tracked and untracked paths as their stamps were just
    /// before it was built, and `files` the ignored ones as they were
    /// listed; a path that appeared or changed after that would be missing
    /// from the snapshot, or older in it, and lost with the move. A path
    /// the snapshot does not carry is in neither, so it may change: an
    /// untracked one `W` left out or that appears and the policy refuses
    /// (`untracked_carried_by`), or an ignored one `carried` refuses.
    fn unchanged_since(
        &self,
        seen: &GitSeen,
        ignored: &Census,
        carried: &mut Carried<'_>,
    ) -> Result<(), CaptureError> {
        let in_w = seen
            .paths
            .iter()
            .filter(|rel| !seen.left_out.contains(*rel));
        let now = stamps(self.root, in_w.clone())?;
        let changed = in_w
            .filter(|rel| now.get(*rel) != seen.stamps.get(*rel))
            .min();
        if let Some(rel) = changed {
            return Err(CaptureError::WorkspaceChanged { path: rel.clone() });
        }
        // The two listings are independent; the ignored one runs beside
        // the untracked one, and is judged after it, as before.
        let (untracked, ignored_now) = thread::scope(|scope| {
            let ignored_now = scope.spawn(|| self.ignored_alone());
            (self.untracked(), joined(ignored_now))
        });
        let (paths, nested) = untracked?;
        let before: BTreeSet<&RelPath> = seen
            .untracked
            .0
            .iter()
            .filter(|rel| !seen.left_out.contains(*rel))
            .chain(&seen.untracked.1)
            .collect();
        let mut untracked_carried =
            untracked_carried_by(self.policy, self.root, &seen.tracked_dirs);
        let after: BTreeSet<&RelPath> = paths
            .iter()
            .filter(|rel| untracked_carried(rel))
            .chain(&nested)
            .collect();
        if let Some(rel) = before.symmetric_difference(&after).min() {
            return Err(CaptureError::WorkspaceChanged {
                path: (*rel).clone(),
            });
        }
        let (found, report) = ignored_now?;
        let names = report
            .special_files
            .iter()
            .chain(&report.nested_repositories);
        ignored.unchanged_in(&Census::of(&found, names, carried))
    }

    /// `ignored` into a report of its own, for a listing that runs on another thread.
    fn ignored_alone(&self) -> Result<(Vec<Found>, CaptureReport), CaptureError> {
        let mut report = CaptureReport::default();
        let found = self.ignored(&mut report)?;
        Ok((found, report))
    }

    /// The `-c` value that makes a listing read the same user exclude rules as `W`.
    fn excludes_flag(&self) -> String {
        format!(
            "core.excludesFile={}",
            self.listing_excludes.path().display()
        )
    }

    /// Refuses a repository whose state a snapshot cannot hold, and returns its tracked and untracked paths.
    fn refuse_bad_states(&self) -> Result<PathListing, CaptureError> {
        let layout = &self.layout;
        let git_dir = fs::canonicalize(&layout.git_dir).ok();
        let common_dir = fs::canonicalize(&layout.common_dir).ok();
        if git_dir != common_dir {
            return Err(CaptureError::GitLinkedWorktree {
                root: self.root.to_owned(),
                common_dir: common_dir.unwrap_or_default(),
            });
        }
        for (marker, (_, reason)) in layout.busy.iter().zip(BUSY_MARKERS) {
            if marker.exists() {
                return Err(CaptureError::GitBusy { reason });
            }
        }
        // A shallow clone's boundary commits name parents it does not
        // have; restored without `.git/shallow`, the repository fails fsck.
        if layout.shallow {
            return Err(CaptureError::GitShallow);
        }
        let listing = self.paths()?;
        if listing
            .index()
            .any(|(tag, _)| tag.eq_ignore_ascii_case("M"))
        {
            return Err(CaptureError::GitBusy {
                reason: BusyReason::Conflicts,
            });
        }
        if let Some((path, flag)) = listing
            .index()
            .find_map(|(tag, path)| index_flag(tag).map(|flag| (path, flag)))
        {
            return Err(CaptureError::GitIndexFlag {
                path: rel_path(path)?,
                flag,
            });
        }
        // `--ignore-submodules=none` overrides a `submodule.<name>.ignore`
        // in the config or in .gitmodules, which would hide the local work.
        let status = self.git.run(&[
            "status",
            "--porcelain=v2",
            "-z",
            "--untracked-files=no",
            "--ignore-submodules=none",
        ])?;
        let mut records = Git::records(&status);
        while let Some(record) = records.next() {
            let text = Git::text("status record", record)?;
            // The path is the last field and, under -z, may hold spaces. A
            // rename record has one more field and is followed by a record
            // that holds the old path.
            let fields = match text.split(' ').next() {
                Some("1") => 9,
                Some("2") => {
                    records.next();
                    10
                }
                _ => continue,
            };
            let path = || rel_path(text.splitn(fields, ' ').last().unwrap_or(""));
            // An intent-to-add entry is added in the work tree and absent from the index.
            if fields == 9 && text.split(' ').nth(1) == Some(".A") {
                return Err(CaptureError::GitIndexFlag {
                    path: path()?,
                    flag: IndexFlag::IntentToAdd,
                });
            }
            let sub = text.split(' ').nth(2).unwrap_or("");
            if sub.starts_with('S') && sub[1..].chars().any(|c| c != '.') {
                return Err(CaptureError::GitSubmoduleDirty { path: path()? });
            }
        }
        self.refuse_filters(&listing)?;
        Ok(listing)
    }

    /// Lists the index's entries and the untracked, not ignored paths, each with its `ls-files -v` tag.
    fn paths(&self) -> Result<PathListing, CaptureError> {
        PathListing::parse(&self.git.run(&[
            "-c",
            &self.excludes_flag(),
            "ls-files",
            "-z",
            "-v",
            "--cached",
            "--others",
            "--exclude-standard",
        ])?)
    }

    /// Refuses a path whose bytes `git add -A` would change: one under the
    /// LFS filter, or under a clean filter the repository configures.
    fn refuse_filters(&self, listing: &PathListing) -> Result<(), CaptureError> {
        // git resolves the attributes itself, from every .gitattributes,
        // tracked or not, and from .git/info/attributes.
        let mut paths = Vec::new();
        for (_, path) in listing.records() {
            paths.extend_from_slice(path.as_bytes());
            paths.push(0);
        }
        let attrs =
            self.git
                .run_stdin_env(&["check-attr", "-z", "--stdin", "filter"], &[], &paths)?;
        let drivers = self.config.clean_filters();
        let fields: Vec<&[u8]> = attrs.split(|b| *b == 0).collect();
        for triple in fields.chunks_exact(3) {
            if triple[2] == b"lfs" {
                let text = Git::text("lfs path", triple[0])?;
                return Err(CaptureError::GitLfsUnsupported {
                    path: rel_path(text)?,
                });
            }
            // `git add -A` runs the driver's clean step into `W`, and
            // restore writes blobs with no smudge step, so the target would
            // hold the filtered bytes (git-crypt's ciphertext).
            if drivers.iter().any(|name| name.as_bytes() == triple[2]) {
                let text = Git::text("filtered path", triple[0])?;
                return Err(CaptureError::GitFilterUnsupported {
                    path: rel_path(text)?,
                    filter: Git::text("filter name", triple[2])?.to_owned(),
                });
            }
        }
        Ok(())
    }

    /// Refuses a skip-worktree or assume-unchanged entry in the index `env` names, and returns every path in it.
    fn refuse_flagged_entries(
        &self,
        env: &[(&str, &OsStr)],
    ) -> Result<BTreeSet<String>, CaptureError> {
        let entries = self.git.run_env(&["ls-files", "-v", "-z"], env)?;
        let mut paths = BTreeSet::new();
        for (tag, path) in PathListing::parse(&entries)?.records() {
            if let Some(flag) = index_flag(tag) {
                return Err(CaptureError::GitIndexFlag {
                    path: rel_path(path)?,
                    flag,
                });
            }
            paths.insert(path.to_owned());
        }
        Ok(paths)
    }

    /// Lists untracked, not ignored paths, and apart from them the untracked nested repositories.
    fn untracked(&self) -> Result<(Vec<RelPath>, Vec<RelPath>), CaptureError> {
        let out = self.git.run(&[
            "-c",
            &self.excludes_flag(),
            "ls-files",
            "--others",
            "--exclude-standard",
            "-z",
        ])?;
        split_untracked(Git::records(&out).map(|r| Git::text("untracked path", r)))
    }

    /// Lists ignored paths with their metadata; a nested repository is reported, not listed.
    fn ignored(&self, report: &mut CaptureReport) -> Result<Vec<Found>, CaptureError> {
        let listing = self.git.run(&[
            "-c",
            &self.excludes_flag(),
            "ls-files",
            "--others",
            "--ignored",
            "--exclude-standard",
            "-z",
        ])?;
        let mut found = Vec::new();
        for record in Git::records(&listing) {
            let text = Git::text("ignored path", record)?;
            if let Some(dir) = text.strip_suffix('/') {
                report.nested_repositories.push(rel_path(dir)?);
                continue;
            }
            let rel = rel_path(text)?;
            let full = self.root.join(rel.as_str());
            let meta = fs::symlink_metadata(&full).map_err(|e| io_err(&full, e))?;
            match Found::new(rel.clone(), meta) {
                Some(item) => found.push(item),
                None => report.special_files.push(rel),
            }
        }
        Ok(found)
    }

    fn head_commit(&self) -> Result<Option<GitOid>, CaptureError> {
        let out = self
            .git
            .output(&["rev-parse", "--verify", "-q", "HEAD"], &[])?;
        if !out.status.success() {
            return Ok(None);
        }
        let text = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        Ok(Some(GitOid::parse(&text).map_err(GitError::from)?))
    }

    /// Copies the real index and builds commit `I` from the copy.
    ///
    /// The flags `refuse_bad_states` refused on the real index are checked
    /// again on the copy `I` is built from, since another git process can
    /// set one between that probe and the copy. An intent-to-add entry is
    /// one the copy holds and its written tree leaves out.
    fn index_commit(&self, head: Option<&GitOid>) -> Result<(GitOid, String), CaptureError> {
        let index = &self.layout.index;
        let lock = index.with_extension("lock");
        let copy = TempFile::in_dir(&self.scratch);
        // The copy counts only if no lock appeared and the index was not
        // replaced while it was read: git writes `index.lock` and renames it
        // over the index, so a copy taken in between holds the old state.
        let stamp = |path: &Path| match fs::metadata(path) {
            Ok(meta) => Ok(Some((
                meta.dev(),
                meta.ino(),
                meta.len(),
                meta.mtime(),
                meta.mtime_nsec(),
            ))),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(io_err(path, e)),
        };
        let mut tries = 0;
        loop {
            if !lock.exists() {
                let before = stamp(index)?;
                match fs::copy(index, copy.path()) {
                    Ok(_) => {}
                    // No index yet: write-tree on a missing index file writes the empty tree.
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => return Err(io_err(index, e)),
                }
                if !lock.exists() && stamp(index)? == before {
                    break;
                }
            }
            tries += 1;
            if tries > 10 {
                return Err(CaptureError::GitBusy {
                    reason: BusyReason::IndexLocked,
                });
            }
            thread::sleep(Duration::from_millis(200));
        }
        let env: [(&str, &OsStr); 1] = [("GIT_INDEX_FILE", copy.path().as_os_str())];
        let indexed = self.refuse_flagged_entries(&env)?;
        let tree = self.git.run_text_env(&["write-tree"], &env)?;
        let written = self
            .git
            .run(&["ls-tree", "-r", "-z", "--name-only", &tree])?;
        let mut written: BTreeSet<&[u8]> = Git::records(&written).collect();
        for path in &indexed {
            if !written.remove(path.as_bytes()) {
                return Err(CaptureError::GitIndexFlag {
                    path: rel_path(path)?,
                    flag: IndexFlag::IntentToAdd,
                });
            }
        }
        let commit = self.commit_tree(&tree, head, None, "fabric index")?;
        Ok((commit, tree))
    }

    fn commit_tree(
        &self,
        tree: &str,
        head: Option<&GitOid>,
        second: Option<&GitOid>,
        message: &str,
    ) -> Result<GitOid, CaptureError> {
        let mut args = vec!["commit-tree", tree, "-m", message];
        if let Some(head) = head {
            args.extend(["-p", head.as_str()]);
        }
        if let Some(second) = second {
            args.extend(["-p", second.as_str()]);
        }
        let text = self.git.run_text(&args)?;
        Ok(GitOid::parse(&text).map_err(GitError::from)?)
    }

    /// Reuse a parent's worktree tree for sparse edits to regular files.
    ///
    /// The parent is a hint. Resolve it locally, require exactly today's
    /// approved paths, check that its blobs still exist and hash every file
    /// without filters. Timestamps cannot prove equality. Never seed I from W.
    /// Any unsupported layout or stale hint falls back to a fresh index.
    fn incremental_tree(
        &self,
        parent: &SnapshotManifest,
        tracked: &BTreeSet<RelPath>,
        carried: &BTreeSet<&RelPath>,
        before: &HashMap<RelPath, Stamp>,
    ) -> Result<Option<String>, CaptureError> {
        let Some(previous) = &parent.git else {
            return Ok(None);
        };
        let count = tracked.len() + carried.len();
        // The extra object check and hash processes only pay off at scale.
        if count < 512
            || self.root != Path::new(parent.root.as_str())
            || previous.worktree_mtimes.len() != count
            || self.config.autocrlf()
            || !self.config.clean_filters().is_empty()
            || self.config.last("core.filemode").is_some_and(|entry| {
                !matches!(entry.value.as_deref(), Some("true" | "1" | "on" | "yes"))
            })
        {
            return Ok(None);
        }
        let index = TempFile::in_dir(&self.scratch);
        let env: [(&str, &OsStr); 1] = [("GIT_INDEX_FILE", index.path().as_os_str())];
        self.git
            .run_env(&["read-tree", previous.worktree_commit.as_str()], &env)?;
        let mut entries = self.staged(&env)?;
        if entries.len() != count {
            return Ok(None);
        }
        let mut ids = Vec::new();
        let mut executable = Vec::with_capacity(count);
        for entry in &entries {
            let path = rel_path(&entry.path)?;
            let Some(&(_, _, _, _, _, mode)) = before.get(&path) else {
                return Ok(None);
            };
            if (!tracked.contains(&path) && !carried.contains(&path))
                || mode & 0o170_000 != 0o100_000 // S_IFREG on Unix
                || !matches!(entry.mode.as_str(), "100644" | "100755")
            {
                return Ok(None);
            }
            executable.push(mode & 0o100 != 0);
            ids.extend_from_slice(entry.oid.as_bytes());
            ids.push(b'\n');
        }
        let raw = self.checked_hashes(&entries, &env, &ids)?;
        let Some(raw) = raw else {
            return Ok(None);
        };
        let mut edits = Vec::new();
        let mut changed = 0;
        for ((file, exec), oid) in entries.iter_mut().zip(executable).zip(raw) {
            let mode = if exec { "100755" } else { "100644" };
            if file.oid != oid || file.mode != mode {
                edits.extend_from_slice(file.path.as_bytes());
                edits.push(0);
                changed += 1;
                file.oid = oid;
                mode.clone_into(&mut file.mode);
            }
        }
        if changed > count / 4 {
            return Ok(None);
        }
        if !edits.is_empty() {
            self.git
                .run_stdin_env(&["update-index", "-z", "--stdin"], &env, &edits)?;
            // An attribute can change in .git/info while the workspace
            // remains still. Check the resulting bytes, paths and modes.
            if self.staged(&env)? != entries {
                return Ok(None);
            }
        }
        if !self.convertible_files(&env, entries)?.is_empty() {
            return Ok(None);
        }
        Ok(Some(self.git.run_text_env(&["write-tree"], &env)?))
    }

    /// Check that every prior blob exists while two bounded readers hash
    /// the current files. Join in index order even when the right side wins.
    fn checked_hashes(
        &self,
        entries: &[IndexBlob],
        env: &[(&str, &OsStr)],
        ids: &[u8],
    ) -> Result<Option<Vec<String>>, CaptureError> {
        let (objects, hashes) = thread::scope(|scope| {
            let objects = scope.spawn(|| {
                self.git
                    .run_stdin_env(&["cat-file", "--batch-check=%(objecttype)"], env, ids)
            });
            let half = entries.len() / 2;
            let hash = |files: &[IndexBlob]| -> Result<Vec<String>, CaptureError> {
                let mut hashes = Vec::with_capacity(files.len());
                for batch in arg_batches(files, |file| file.path.len()) {
                    let paths = batch.iter().map(|file| file.path.as_str());
                    hashes.extend(self.hash_files(&["hash-object", "--no-filters"], paths, env)?);
                }
                Ok(hashes)
            };
            let (left, right) = entries.split_at(half);
            let first = scope.spawn(move || hash(left));
            let second = hash(right);
            (joined(objects), (joined(first), second))
        });
        if objects? != b"blob\n".repeat(entries.len()) {
            return Ok(None);
        }
        let mut raw = hashes.0?;
        raw.extend(hashes.1?);
        Ok(Some(raw))
    }

    /// Builds commit `W` from a private index seeded with `I`'s tree.
    ///
    /// `git add -A` runs with the user's exclude rules followed by the
    /// policy's patterns as the lowest-precedence excludes, which keeps most
    /// secrets out of the user's object store. The policy adds only positive
    /// patterns after the user's rules, so a path the ignored listing names
    /// is never in `W`. A negation in the repository's own ignore files can
    /// override that, so the private index is then listed and every path
    /// that is not tracked and that `leave_out` names is removed before the
    /// tree is written. Every untracked path in `carried` that `add -A`
    /// skipped is then added: one under a cache that only the full secret
    /// list names. Then `keep_worktree_bytes` puts back the bytes git's own
    /// conversions changed. The removed paths are returned, and the paths a
    /// clean filter changed.
    fn worktree_commit(
        &self,
        index_tree: &str,
        head: Option<&GitOid>,
        index_commit: &GitOid,
        excludes: &str,
        (tracked, carried): (&BTreeSet<RelPath>, &BTreeSet<&RelPath>),
        leave_out: &dyn Fn(&RelPath) -> bool,
    ) -> Result<(GitOid, Vec<RelPath>, Vec<RelPath>), CaptureError> {
        let index = TempFile::in_dir(&self.scratch);
        let exclude_file = TempFile::in_dir(&self.scratch);
        let all = format!("{}{excludes}", self.user_excludes);
        fs::write(exclude_file.path(), all).map_err(|e| io_err(exclude_file.path(), e))?;
        let env: [(&str, &OsStr); 1] = [("GIT_INDEX_FILE", index.path().as_os_str())];
        self.git.run_env(&["read-tree", index_tree], &env)?;
        let excludes_flag = format!("core.excludesFile={}", exclude_file.path().display());
        self.git
            .run_env(&["-c", &excludes_flag, "add", "-A", "--"], &env)?;
        let mut removed = Vec::new();
        let mut added = HashSet::new();
        let mut entries = self.staged(&env)?;
        for entry in &entries {
            let rel = rel_path(&entry.path)?;
            if !tracked.contains(&rel) && leave_out(&rel) {
                removed.push(rel);
            } else {
                added.insert(rel);
            }
        }
        // The excludes hold the full secret list, so `add -A` skipped a
        // path under a cache that only that list names; `carried` keeps it.
        // `--remove` drops a path that vanished since the listing, which
        // the check after the capture then names.
        let mut input = Vec::new();
        for rel in carried.iter().filter(|rel| !added.contains(**rel)) {
            input.extend_from_slice(rel.as_str().as_bytes());
            input.push(0);
        }
        // The listing above still describes the index unless one of these ran.
        let relist = !input.is_empty() || !removed.is_empty();
        if !input.is_empty() {
            self.git.run_stdin_env(
                &["update-index", "--add", "--remove", "-z", "--stdin"],
                &env,
                &input,
            )?;
        }
        if !removed.is_empty() {
            let mut input = Vec::new();
            for rel in &removed {
                input.extend_from_slice(rel.as_str().as_bytes());
                input.push(0);
            }
            self.git.run_stdin_env(
                &["update-index", "--force-remove", "-z", "--stdin"],
                &env,
                &input,
            )?;
        }
        if relist {
            entries = self.staged(&env)?;
        }
        let filtered = self.keep_worktree_bytes(&env, entries)?;
        let tree = self.git.run_text_env(&["write-tree"], &env)?;
        let commit = self.commit_tree(&tree, head, Some(index_commit), "fabric worktree")?;
        Ok((commit, removed, filtered))
    }

    /// Makes every regular file in the index `env` names hold the bytes in the work tree, except under a clean filter, and returns the paths a clean filter changed.
    ///
    /// `git add -A` stores what check-in makes of a file: line endings
    /// converted by `text`, `eol` or `core.autocrlf`, `$Id$` collapsed by
    /// `ident`, the text re-encoded by `working-tree-encoding`, the output
    /// of a `filter` driver. Restore writes the blob as it is, so such a
    /// file would come back with other bytes than it had. A path whose
    /// blob differs from the file hashed with no filters gets the file's
    /// own bytes instead, unless a `filter` attribute applies: the bytes a
    /// clean filter hides, as git-crypt's plaintext, never enter `W`, and
    /// the path is named for the report. `refuse_filters` has already
    /// refused a configured clean filter, so this guard holds only if one
    /// appears while capture runs.
    fn keep_worktree_bytes(
        &self,
        env: &[(&str, &OsStr)],
        entries: Vec<IndexBlob>,
    ) -> Result<Vec<RelPath>, CaptureError> {
        let files = self.convertible_files(env, entries)?;
        let mut changed: Vec<&IndexBlob> = Vec::new();
        let mut named = Vec::new();
        for batch in arg_batches(&files, |file| file.path.len()) {
            let paths = batch.iter().map(|file| file.path.as_str());
            let hashes = self.hash_files(&["hash-object", "--no-filters"], paths, env)?;
            for (file, hash) in batch.iter().zip(hashes) {
                if hash != file.oid && file.filtered {
                    named.push(rel_path(&file.path)?);
                } else if hash != file.oid {
                    changed.push(file);
                }
            }
        }
        let mut index_info = Vec::new();
        for batch in arg_batches(&changed, |file| file.path.len()) {
            let paths = batch.iter().map(|file| file.path.as_str());
            let hashes = self.hash_files(&["hash-object", "-w", "--no-filters"], paths, env)?;
            for (file, raw) in batch.iter().zip(hashes) {
                index_info
                    .extend_from_slice(format!("{} {raw}\t{}", file.mode, file.path).as_bytes());
                index_info.push(0);
            }
        }
        if !index_info.is_empty() {
            self.git
                .run_stdin_env(&["update-index", "-z", "--index-info"], env, &index_info)?;
        }
        Ok(named)
    }

    /// Lists the entries of the index `env` names, as `ls-files -s` does.
    fn staged(&self, env: &[(&str, &OsStr)]) -> Result<Vec<IndexBlob>, CaptureError> {
        let listing = self.git.run_env(&["ls-files", "-s", "-z"], env)?;
        let mut entries = Vec::new();
        for record in Git::records(&listing) {
            let text = Git::text("index entry", record)?;
            let bad = || GitError::Parse {
                what: "index entry",
                text: text.to_owned(),
            };
            let (meta, path) = text.split_once('\t').ok_or_else(bad)?;
            let mut fields = meta.split(' ');
            let (Some(mode), Some(oid)) = (fields.next(), fields.next()) else {
                return Err(bad().into());
            };
            entries.push(IndexBlob {
                mode: mode.to_owned(),
                oid: oid.to_owned(),
                path: path.to_owned(),
                filtered: false,
            });
        }
        Ok(entries)
    }

    /// Picks the regular files of `entries`, the index `env` names, that git can convert on check-in.
    ///
    /// Git converts nothing on check-in unless `core.autocrlf` is on or one
    /// of `ATTRS` applies to the path, so only those paths are worth hashing.
    fn convertible_files(
        &self,
        env: &[(&str, &OsStr)],
        entries: Vec<IndexBlob>,
    ) -> Result<Vec<IndexBlob>, CaptureError> {
        const ATTRS: [&str; 6] = [
            "filter",
            "ident",
            "working-tree-encoding",
            "text",
            "eol",
            "crlf",
        ];
        let mut files: Vec<IndexBlob> = entries
            .into_iter()
            .filter(|entry| entry.mode == "100644" || entry.mode == "100755")
            .collect();
        if files.is_empty() {
            return Ok(files);
        }
        let autocrlf = self.config.autocrlf();
        let mut input = Vec::new();
        for file in &files {
            input.extend_from_slice(file.path.as_bytes());
            input.push(0);
        }
        let mut args = vec!["check-attr", "-z", "--stdin"];
        args.extend(ATTRS);
        let attrs = self.git.run_stdin_env(&args, env, &input)?;
        // Each path's attributes come as (path, name, value) triples.
        let mut converting: BTreeSet<&[u8]> = BTreeSet::new();
        let mut filtered: BTreeSet<&[u8]> = BTreeSet::new();
        let fields: Vec<&[u8]> = attrs.split(|b| *b == 0).collect();
        for triple in fields.chunks_exact(3) {
            if triple[2] == b"unspecified" || triple[2] == b"unset" {
                continue;
            }
            converting.insert(triple[0]);
            if triple[1] == b"filter" {
                filtered.insert(triple[0]);
            }
        }
        files.retain(|file| autocrlf || converting.contains(file.path.as_bytes()));
        for file in &mut files {
            file.filtered = filtered.contains(file.path.as_bytes());
        }
        Ok(files)
    }

    /// Runs a `hash-object` command line on `paths` and returns one id per path, in order.
    fn hash_files<'p>(
        &self,
        command: &[&'p str],
        paths: impl Iterator<Item = &'p str>,
        env: &[(&str, &OsStr)],
    ) -> Result<Vec<String>, CaptureError> {
        let mut args = command.to_vec();
        args.push("--");
        args.extend(paths);
        let wanted = args.len() - command.len() - 1;
        let out = self.git.run_env(&args, env)?;
        let text = Git::text("blob ids", &out)?;
        let hashes: Vec<String> = text.lines().map(str::to_owned).collect();
        if hashes.len() != wanted {
            return Err(GitError::Parse {
                what: "blob ids",
                text: text.to_owned(),
            }
            .into());
        }
        Ok(hashes)
    }

    fn snap_prefix(&self) -> String {
        format!("refs/fabric/{}/snap/", self.job_id)
    }

    /// Lists the refs with their ids, and apart from them the symbolic
    /// refs with their targets, from one `for-each-ref` (M2-06).
    ///
    /// A symbolic ref, such as the `refs/remotes/origin/HEAD` of a clone,
    /// travels as one, so the target's `git remote show` and the next fetch
    /// still follow the remote's default branch. One whose target is not
    /// itself a ref of the listing, as a symbolic ref to another symbolic
    /// ref, keeps its id instead, as every ref did before format version 3.
    /// Older snapshot refs of this job are already deleted.
    fn refs(&self) -> Result<ListedRefs, CaptureError> {
        let out = self.git.run_text(&[
            "for-each-ref",
            "--format=%(refname) %(symref) %(objectname)",
        ])?;
        let mut listed = Vec::new();
        for line in out.lines() {
            let bad = || GitError::Parse {
                what: "ref line",
                text: line.to_owned(),
            };
            let mut fields = line.splitn(3, ' ');
            let (Some(name), Some(target), Some(oid)) =
                (fields.next(), fields.next(), fields.next())
            else {
                return Err(bad().into());
            };
            listed.push((
                RefName::parse(name).map_err(GitError::from)?,
                target,
                GitOid::parse(oid).map_err(GitError::from)?,
            ));
        }
        let direct: BTreeSet<&str> = (listed.iter())
            .filter(|(_, target, _)| target.is_empty())
            .map(|(name, _, _)| name.as_str())
            .collect();
        let mut refs = Vec::new();
        let mut symbolic = Vec::new();
        for (name, target, oid) in &listed {
            match RefName::parse(target) {
                Ok(target) if direct.contains(target.as_str()) => {
                    symbolic.push((name.clone(), target));
                }
                _ => refs.push((name.clone(), oid.clone())),
            }
        }
        refs.sort_by(|a, b| a.0.cmp(&b.0));
        symbolic.sort_by(|a, b| a.0.cmp(&b.0));
        Ok((refs, symbolic))
    }

    /// Reads the refs and `HEAD` together.
    fn ref_view(&self) -> Result<RefView, CaptureError> {
        // Both observations are repeated after the bundle. Do not reuse the
        // first view across the pin transaction or the bundle creation.
        let (refs, head) = thread::scope(|scope| {
            let head = scope.spawn(|| self.head());
            (self.refs(), joined(head))
        });
        let (refs, symbolic) = refs?;
        Ok(RefView {
            refs,
            symbolic,
            head: head?,
        })
    }

    fn head(&self) -> Result<GitHead, CaptureError> {
        let out = self.git.output(&["symbolic-ref", "-q", "HEAD"], &[])?;
        if out.status.success() {
            let text = String::from_utf8_lossy(&out.stdout).trim().to_owned();
            let branch = text
                .strip_prefix("refs/heads/")
                .ok_or_else(|| GitError::Parse {
                    what: "HEAD branch",
                    text: text.clone(),
                })?;
            return Ok(GitHead::Branch(
                BranchName::parse(branch).map_err(GitError::from)?,
            ));
        }
        let text = self.git.run_text(&["rev-parse", "HEAD"])?;
        Ok(GitHead::Detached(
            GitOid::parse(&text).map_err(GitError::from)?,
        ))
    }

    /// Creates the bundle `plan` asks for, or a full one when an incremental one cannot be made; an empty one has no file.
    fn bundle(&self, plan: &BundlePlan, view: &RefView) -> Result<BuiltBundle, CaptureError> {
        let path = TempFile::in_dir(&self.scratch);
        let path_text = path.path().to_string_lossy().into_owned();
        if let BundlePlan::Incremental { base, tips } = plan {
            let base = *base;
            let tips: BTreeSet<&str> = tips.iter().map(GitOid::as_str).collect();
            // One `rev-parse` peels every tip, and fails when one is gone
            // from the repository or is not a commit.
            let peeled: Vec<String> = tips.iter().map(|tip| format!("{tip}^{{commit}}")).collect();
            let mut peel = vec!["rev-parse"];
            peel.extend(peeled.iter().map(String::as_str));
            peel.push("--");
            if self.git.succeeds(&peel)? {
                // A retry may produce the exact same private commits. The
                // parent then covers every object, even after a ref rename.
                // Still re-read the refs and stash and validate the result
                // in bundle_with_stash. Do not shortcut on matching files.
                let head_covered = match &view.head {
                    GitHead::Branch(_) => true,
                    GitHead::Detached(id) => tips.contains(id.as_str()),
                };
                if head_covered && view.refs.iter().all(|(_, id)| tips.contains(id.as_str())) {
                    return Ok(BuiltBundle::Empty { base });
                }
                let mut args = vec!["bundle", "create", &path_text, "--all", "--not"];
                args.extend(tips);
                let out = self.git.output(&args, &[])?;
                if out.status.success() && self.git.succeeds(&["bundle", "verify", &path_text])? {
                    return Ok(BuiltBundle::Incremental { file: path, base });
                }
                let stderr = String::from_utf8_lossy(&out.stderr);
                if stderr.contains("empty bundle") {
                    return Ok(BuiltBundle::Empty { base });
                }
                tracing::warn!(stderr = %stderr.trim(), "incremental bundle failed; making a full one");
            }
        }
        self.git.run(&["bundle", "create", &path_text, "--all"])?;
        self.git.run(&["bundle", "verify", &path_text])?;
        Ok(BuiltBundle::Full(path))
    }

    /// Points the job's refs at `worktree` and at the stash entries, makes
    /// the bundle, and returns it with the refs and `HEAD` it is proven to
    /// hold and the stash entries.
    ///
    /// The refs and `HEAD` are read once, before the job's refs change, and
    /// the view the bundle is checked against is that reading with the
    /// changes `pin_refs` made. A stash pushed or dropped after the pin
    /// would leave refs that no longer match the stash list, and restore
    /// would rebuild another one.
    fn bundle_with_stash(
        &self,
        plan: &BundlePlan,
        worktree: &GitOid,
    ) -> Result<(BuiltBundle, RefView, Vec<GitOid>), CaptureError> {
        let read = self.ref_view()?;
        let stashes = self.stash_entries(&read)?;
        let view = self.pin_refs(read, worktree, &stashes)?;
        let built = self.bundle(plan, &view)?;
        let later = self.ref_view()?;
        if let Some(moved) = view.moved_in(&later) {
            return Err(CaptureError::RefsMoved { moved });
        }
        self.confirm_bundle(&built, &view, plan.tips())?;
        if self.stash_entries(&later)? != stashes {
            let stash = RefName::parse("refs/stash").map_err(GitError::from)?;
            return Err(CaptureError::RefsMoved {
                moved: MovedRef::Ref(stash),
            });
        }
        Ok((built, view, stashes))
    }

    /// Proves that the bundle chain holds every object `view` names.
    ///
    /// A ref the bundle lists must have the id `view` gives it. A full
    /// bundle must list every ref. A ref an incremental or empty bundle
    /// leaves out must be reachable from the parent's tips, which the
    /// earlier bundles of the chain carry. A symbolic ref the bundle lists,
    /// as git lists `refs/remotes/origin/HEAD`, must have its target's id.
    /// Anything else means a ref moved while the bundle was made, and the
    /// snapshot would not restore.
    fn confirm_bundle(
        &self,
        built: &BuiltBundle,
        view: &RefView,
        tips: &[GitOid],
    ) -> Result<(), CaptureError> {
        let listed: BTreeMap<String, String> = match built {
            BuiltBundle::Full(file) | BuiltBundle::Incremental { file, .. } => {
                bundle_heads(file.path())?
            }
            BuiltBundle::Empty { .. } => BTreeMap::new(),
        };
        let moved = |moved: &MovedRef| CaptureError::RefsMoved {
            moved: moved.clone(),
        };
        let mut wanted: Vec<(MovedRef, &GitOid)> = view
            .refs
            .iter()
            .map(|(name, oid)| (MovedRef::Ref(name.clone()), oid))
            .collect();
        if let GitHead::Detached(oid) = &view.head {
            wanted.push((MovedRef::Head, oid));
        }
        let mut left_out = Vec::new();
        for (name, oid) in &wanted {
            match listed.get(&name.to_string()) {
                Some(seen) if seen == oid.as_str() => {}
                Some(_) => return Err(moved(name)),
                None if matches!(built, BuiltBundle::Full(_)) => return Err(moved(name)),
                None => left_out.push((name, *oid)),
            }
        }
        // Direct refs have already been checked against their listed IDs.
        // Binary search the sorted names instead of formatting and scanning
        // every wanted ref for every entry of a large bundle.
        let direct = |name: &str| view.refs.binary_search_by(|(n, _)| n.as_str().cmp(name));
        let target_id = |name: &str| {
            let idx = view
                .symbolic
                .binary_search_by(|(n, _)| n.as_str().cmp(name))
                .ok()?;
            let target = &view.symbolic[idx].1;
            Some(view.refs[direct(target.as_str()).ok()?].1.as_str())
        };
        for (name, oid) in &listed {
            let known =
                name == "HEAD" || direct(name).is_ok() || target_id(name) == Some(oid.as_str());
            if !known {
                let name = RefName::parse(name).map_err(GitError::from)?;
                return Err(moved(&MovedRef::Ref(name)));
            }
        }
        if self.reaches_beyond(left_out.iter().map(|(_, oid)| *oid), tips)? {
            // Name the ref; this is the failure path, so one git run per ref is fine.
            for (name, oid) in &left_out {
                if self.reaches_beyond([*oid], tips)? {
                    return Err(moved(name));
                }
            }
        }
        Ok(())
    }

    /// True when `from` reaches a commit that no tip in `tips` reaches.
    fn reaches_beyond<'o>(
        &self,
        from: impl IntoIterator<Item = &'o GitOid>,
        tips: &[GitOid],
    ) -> Result<bool, CaptureError> {
        // The parent already carries its own tips, even after a branch
        // rename. Only other IDs need a reachability walk. Never infer
        // coverage from the ref name or from a clean worktree.
        let tips: BTreeSet<_> = tips.iter().collect();
        let mut input = String::new();
        for oid in from {
            if !tips.contains(oid) {
                input.push_str(oid.as_str());
                input.push('\n');
            }
        }
        if input.is_empty() {
            return Ok(false);
        }
        for tip in tips {
            input.push('^');
            input.push_str(tip.as_str());
            input.push('\n');
        }
        let out = self
            .git
            .run_stdin_env(&["rev-list", "--stdin", "-n1"], &[], input.as_bytes())?;
        Ok(!out.trim_ascii().is_empty())
    }

    /// The prefix of the refs that hold this job's older stash entries, `stash@{1}` at `<prefix>1`.
    fn stash_prefix(&self) -> String {
        stash_prefix(self.job_id)
    }

    /// Lists the stash entries, newest first, so `stash@{n}` is at index
    /// `n`; none when `view` holds no `refs/stash`.
    fn stash_entries(&self, view: &RefView) -> Result<Vec<GitOid>, CaptureError> {
        if !view
            .refs
            .iter()
            .any(|(name, _)| name.as_str() == "refs/stash")
        {
            return Ok(Vec::new());
        }
        let args = [
            "log",
            "--walk-reflogs",
            "--no-show-signature",
            "--format=%H",
            "refs/stash",
            "--",
        ];
        let out = self.git.output(&args, &[])?;
        // The stash may have been dropped since `view` was read.
        if !out.status.success()
            && !self
                .git
                .succeeds(&["rev-parse", "--verify", "-q", "refs/stash"])?
        {
            return Ok(Vec::new());
        }
        let out = Git::checked(&args, out)?;
        let mut entries = Vec::new();
        for line in Git::text("stash entries", &out)?.lines() {
            entries.push(GitOid::parse(line).map_err(GitError::from)?);
        }
        if entries.is_empty() {
            // A stash ref without a reflog is one entry.
            let tip = self.git.run_text(&["rev-parse", "refs/stash"])?;
            entries.push(GitOid::parse(&tip).map_err(GitError::from)?);
        }
        Ok(entries)
    }

    /// Points the snapshot ref at `worktree` and a ref under `stash_prefix`
    /// at every stash entry older than `refs/stash`, deletes the job's
    /// other refs under both prefixes, and returns `read` as those changes
    /// leave it.
    ///
    /// One `update-ref --stdin` transaction makes every change, so the
    /// refs it names end exactly as the returned view says. A bundle
    /// carries refs, not reflogs, so without the stash refs only
    /// `stash@{0}` would travel and every older entry would be lost on
    /// restore, which rebuilds the stash list from them. The job's older
    /// snapshot refs go, so they never enter `GitState.refs`.
    fn pin_refs(
        &self,
        read: RefView,
        worktree: &GitOid,
        stashes: &[GitOid],
    ) -> Result<RefView, CaptureError> {
        let (snap, stash) = (self.snap_prefix(), self.stash_prefix());
        let ours =
            |name: &RefName| name.as_str().starts_with(&snap) || name.as_str().starts_with(&stash);
        let mut pins = BTreeMap::new();
        pins.insert(format!("{snap}{}", worktree.as_str()), worktree.clone());
        for (n, oid) in stashes.iter().enumerate().skip(1) {
            pins.insert(format!("{stash}{n}"), oid.clone());
        }
        let mut commands = String::new();
        for (name, _) in &read.refs {
            if ours(name) && !pins.contains_key(name.as_str()) {
                commands.extend(["delete ", name.as_str(), "\n"]);
            }
        }
        for (name, oid) in &pins {
            commands.extend(["update ", name, " ", oid.as_str(), "\n"]);
        }
        self.git
            .run_stdin_env(&["update-ref", "--stdin"], &[], commands.as_bytes())?;
        let mut refs: BTreeMap<RefName, GitOid> = read
            .refs
            .into_iter()
            .filter(|(name, _)| !ours(name))
            .collect();
        for (name, oid) in pins {
            refs.insert(RefName::parse(&name).map_err(GitError::from)?, oid);
        }
        Ok(RefView {
            refs: refs.into_iter().collect(),
            symbolic: read.symbolic,
            head: read.head,
        })
    }

    /// Reads the mtime of every path in `W` and the mode of every file in
    /// it, reporting the links among them that escape the root, and the
    /// mode and mtime of every directory of `W`, from one listing of its
    /// tree.
    ///
    /// `before` holds the stamps taken just before `git add -A` built `W`.
    /// A path whose stamp differs now, or that had none, was written or
    /// changed mode while or after `W` was built, so `W` may hold older
    /// bytes or another execute bit than recorded here; that fails with
    /// `WorkspaceChanged` instead of publishing a snapshot that loses the
    /// edit.
    ///
    /// A tree records only `100644` or `100755`, so a file kept at 0600,
    /// such as a key committed by mistake, would come back readable by
    /// others; each file's own bits travel (`blob_mode`, M2-04).
    ///
    /// A tree holds no metadata of its own directories, so restore would
    /// make each with the default mode and a fresh mtime, and a directory
    /// the user kept at 0700 would open up; the directory entries carry
    /// the source's, as the walk of a plain directory does.
    fn worktree_meta(
        &self,
        worktree: &GitOid,
        before: &HashMap<RelPath, Stamp>,
        report: &mut CaptureReport,
    ) -> Result<WorktreeMeta, CaptureError> {
        let out = self
            .git
            .run(&["ls-tree", "-r", "-t", "-z", worktree.as_str()])?;
        let mut paths = Vec::new();
        let mut trees = Vec::new();
        for record in Git::records(&out) {
            let text = Git::text("tree entry", record)?;
            let (meta, path) = text.split_once('\t').ok_or_else(|| GitError::Parse {
                what: "tree entry",
                text: text.to_owned(),
            })?;
            let rel = rel_path(path)?;
            let mut fields = meta.split(' ');
            let tree_mode = fields.next().unwrap_or_default();
            if fields.next() == Some("tree") {
                trees.push(rel);
            } else {
                paths.push((rel, tree_mode));
            }
        }
        let mut mtimes = Vec::with_capacity(paths.len());
        let mut modes = Vec::with_capacity(paths.len());
        for (rel, tree_mode) in paths {
            let full = self.root.join(rel.as_str());
            let meta = match fs::symlink_metadata(&full) {
                Ok(meta) => meta,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    return Err(CaptureError::WorkspaceChanged { path: rel });
                }
                Err(e) => return Err(io_err(&full, e)),
            };
            if before.get(&rel) != Some(&stamp(&meta)) {
                return Err(CaptureError::WorkspaceChanged { path: rel });
            }
            if meta.file_type().is_symlink() {
                let target = utf8_link(self.root, &rel)?;
                if symlink_escapes(&rel, &target) {
                    report.escaping_symlinks.push(rel.clone());
                }
            }
            // A link's and a submodule's bits are never applied.
            match tree_mode {
                "100644" => modes.push((rel.clone(), blob_mode(meta.mode(), false))),
                "100755" => modes.push((rel.clone(), blob_mode(meta.mode(), true))),
                _ => {}
            }
            let mtime = mtime_ns(&meta, &rel)?;
            mtimes.push((rel, mtime));
        }
        mtimes.sort_by(|a, b| a.0.cmp(&b.0));
        modes.sort_by(|a, b| a.0.cmp(&b.0));
        let mut dirs = Vec::with_capacity(trees.len());
        for rel in trees {
            let full = self.root.join(rel.as_str());
            let meta = match fs::symlink_metadata(&full) {
                Ok(meta) if meta.is_dir() => meta,
                Ok(_) => return Err(CaptureError::WorkspaceChanged { path: rel }),
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    return Err(CaptureError::WorkspaceChanged { path: rel });
                }
                Err(e) => return Err(io_err(&full, e)),
            };
            dirs.push(Entry {
                mode: Mode::from_masked(meta.mode()),
                mtime_ns: mtime_ns(&meta, &rel)?,
                rel_path: rel,
                kind: EntryKind::Dir,
            });
        }
        Ok((mtimes, modes, dirs))
    }

    /// Lists the paths of every stash entry in `stashes` and of their index and untracked parents that `denies` names.
    ///
    /// The bundle carries every stash entry with its parents, so a `.env`
    /// saved by `git stash -u` travels with it although it was never tracked.
    fn stashed_secrets(
        &self,
        stashes: &[GitOid],
        denies: &dyn Fn(&RelPath) -> bool,
    ) -> Result<Vec<RelPath>, CaptureError> {
        if stashes.is_empty() {
            return Ok(Vec::new());
        }
        let revs: Vec<String> = stashes
            .iter()
            .flat_map(|stash| ["", "^2", "^3"].map(|suffix| format!("{}{suffix}", stash.as_str())))
            .collect();
        // Resolve the tree of each commit in one batch. A stash and its
        // index parent often have identical trees. Scan each unique tree
        // once, including any third parent containing untracked files.
        let mut input = String::new();
        for rev in &revs {
            input.extend([rev.as_str(), "^{commit}^{tree}\n"]);
        }
        let out = self.git.run_stdin_env(
            &["cat-file", "--batch-check=%(objectname)"],
            &[],
            input.as_bytes(),
        )?;
        let answers = Git::text("cat-file answers", &out)?;
        if answers.lines().count() != revs.len() {
            return Err(GitError::Parse {
                what: "cat-file answers",
                text: answers.to_owned(),
            }
            .into());
        }
        let mut found = BTreeSet::new();
        let mut seen = HashSet::new();
        for answer in answers.lines() {
            if answer.ends_with(" missing") || !seen.insert(answer) {
                continue;
            }
            let tree = GitOid::parse(answer).map_err(GitError::from)?;
            let out = self
                .git
                .run(&["ls-tree", "-r", "-z", "--name-only", tree.as_str()])?;
            for record in Git::records(&out) {
                let rel = rel_path(Git::text("stash path", record)?)?;
                if denies(&rel) {
                    found.insert(rel);
                }
            }
        }
        Ok(found.into_iter().collect())
    }

    /// Reads the allowlisted projection of the local config.
    ///
    /// A key git holds more than once, such as two `remote.origin.fetch`
    /// refspecs, keeps every value, in the order git lists them: the sort
    /// by key is stable.
    fn config(&self, report: &mut CaptureReport) -> Vec<(GitConfigKey, GitConfigValue)> {
        let mut config: Vec<(GitConfigKey, GitConfigValue)> = Vec::new();
        for entry in self.config.local(self.root, &self.layout.config) {
            let Ok(key) = GitConfigKey::parse(&entry.key) else {
                continue;
            };
            let mut value = entry.value.clone().unwrap_or_default();
            if key.is_remote_url()
                && let Some(stripped) = strip_userinfo(&value)
            {
                value = stripped;
                report.stripped_userinfo.push(key.clone());
            }
            let Ok(value) = GitConfigValue::parse(&value) else {
                report.dropped_config.push(key);
                continue;
            };
            // Only a query or fragment is left after the strip; the
            // receiving node would refuse the manifest that carried it.
            if key.is_remote_url() && value.has_credential() {
                report.dropped_config.push(key);
                continue;
            }
            config.push((key, value));
        }
        config.sort_by(|a, b| a.0.cmp(&b.0));
        config
    }
}

/// The result of a scoped thread, its panic carried on to the caller.
fn joined<T>(handle: thread::ScopedJoinHandle<'_, T>) -> T {
    handle
        .join()
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}

/// Reads the refs a bundle lists, by name, with their ids: the reference
/// lines of its header, which `git bundle list-heads` prints as they are.
///
/// The header is text up to the first empty line (gitformat-bundle(5)):
/// the signature `# v2 git bundle` or `# v3 git bundle`, a line per
/// capability that starts with `@`, a line per prerequisite that starts
/// with `-`, then `<id> <refname>` per reference. Reading it costs no
/// process; `bundle verify` has already checked the header with git's own
/// parser, and a ref this reads wrongly fails `confirm_bundle`, never
/// passes it.
fn bundle_heads(path: &Path) -> Result<BTreeMap<String, String>, CaptureError> {
    let bad = |text: &str| -> CaptureError {
        GitError::Parse {
            what: "bundle header",
            text: text.to_owned(),
        }
        .into()
    };
    let mut reader = BufReader::new(File::open(path).map_err(|e| io_err(path, e))?);
    let mut line = Vec::new();
    let mut heads = BTreeMap::new();
    let mut first = true;
    loop {
        line.clear();
        reader
            .read_until(b'\n', &mut line)
            .map_err(|e| io_err(path, e))?;
        let text = Git::text("bundle header", &line)?;
        let Some(text) = text.strip_suffix('\n') else {
            return Err(bad(text));
        };
        if first {
            if !matches!(text, "# v2 git bundle" | "# v3 git bundle") {
                return Err(bad(text));
            }
            first = false;
            continue;
        }
        if text.is_empty() {
            return Ok(heads);
        }
        if text.starts_with('@') || text.starts_with('-') {
            continue;
        }
        let (oid, name) = text.split_once(' ').ok_or_else(|| bad(text))?;
        heads.insert(name.to_owned(), oid.to_owned());
    }
}

/// The most path bytes one git command line carries, well under every `ARG_MAX`.
const ARG_BYTES: usize = 128 << 10;

/// Splits `items` into runs whose lengths by `len`, one byte more each, stay under `ARG_BYTES`.
fn arg_batches<T>(items: &[T], len: impl Fn(&T) -> usize) -> Vec<&[T]> {
    let mut batches = Vec::new();
    let (mut start, mut bytes) = (0, 0);
    for (index, item) in items.iter().enumerate() {
        let size = len(item) + 1;
        if index > start && bytes + size > ARG_BYTES {
            batches.push(&items[start..index]);
            (start, bytes) = (index, 0);
        }
        bytes += size;
    }
    if start < items.len() {
        batches.push(&items[start..]);
    }
    batches
}

/// The prefix of the refs that hold a job's stash entries older than `refs/stash`; restore rebuilds the stash list from them.
pub(crate) fn stash_prefix(job_id: JobId) -> String {
    format!("refs/fabric/{job_id}/stash/")
}

/// Removes the part of a remote URL that can hold a credential (`fabric_core::git::credential_range`).
fn strip_userinfo(url: &str) -> Option<String> {
    let range = credential_range(url)?;
    Some(format!("{}{}", &url[..range.start], &url[range.end..]))
}

/// The manifest of the snapshot `req` follows, refused when it belongs to another job.
fn parent_manifest(
    store: &Store,
    req: &CaptureRequest<'_>,
) -> Result<Option<(SnapshotId, SnapshotManifest)>, CaptureError> {
    let Some(parent) = req.parent else {
        return Ok(None);
    };
    let manifest = store.manifest(parent)?;
    if manifest.job_id != req.job_id {
        return Err(CaptureError::ParentJobMismatch {
            parent,
            job: manifest.job_id,
        });
    }
    Ok(Some((parent, manifest)))
}

/// The root as a manifest names it: an absolute path of UTF-8 text to a directory.
fn workspace_root(req: &CaptureRequest<'_>) -> Result<AbsPath, CaptureError> {
    (req.root.to_str())
        .and_then(|text| AbsPath::parse(text).ok())
        .filter(|_| req.root.is_dir())
        .ok_or_else(|| CaptureError::BadRoot {
            path: req.root.to_owned(),
        })
}

/// Captures the workspace described by `req` into `store` and returns the manifest.
///
/// The manifest is not yet published; the caller does that with
/// `Store::publish`, so the ledger can be the commit point (ADR 0004), and
/// runs no `Store::gc` in between, since gc may remove an object the
/// manifest reuses.
pub fn capture(store: &Store, req: &CaptureRequest<'_>) -> Result<Captured, CaptureError> {
    let root = workspace_root(req)?;
    let parent_manifest = parent_manifest(store, req)?;
    let mut capturer = Capturer::new(store, req);
    let mut worktree_dirs = Vec::new();
    let mut left_out: Vec<&RelPath> = req.carry_keys.left_out().iter().collect();
    let mut carried;
    let (git_state, found, settle) = if let Some(repo) = detect_git(req, store.objects().tmp_dir())?
    {
        let listing = repo.refuse_bad_states()?;
        let parent = parent_manifest
            .as_ref()
            .map(|(id, manifest)| (*id, manifest));
        // The ignored listing needs nothing the git half makes, and only
        // has to come before the files are stored, so it runs beside it.
        let (git_half, ignored_listing) = thread::scope(|scope| {
            let ignored_listing = scope.spawn(|| repo.ignored_alone());
            let git_half = capture_git(&mut capturer, &repo, &listing, parent);
            (git_half, joined(ignored_listing))
        });
        let (state, mut seen) = git_half?;
        let (mut found, listed) = ignored_listing?;
        worktree_dirs = std::mem::take(&mut seen.dirs);
        // One that holds a tracked path is the project's own, not a cache
        // (`untracked_carried_by`), so all of it is stored.
        left_out.retain(|path| {
            !seen
                .tracked_dirs
                .contains(&path.as_str().to_ascii_lowercase())
        });
        carried = carried_by(req.policy, req.root, left_out.clone());
        let names = listed
            .special_files
            .iter()
            .chain(&listed.nested_repositories);
        let ignored = Census::of(&found, names, &mut carried);
        let report = &mut capturer.report;
        report.special_files.extend(listed.special_files);
        report
            .nested_repositories
            .extend(listed.nested_repositories);
        // git lists files only, so an empty directory, untracked or
        // ignored, comes from a walk; one `W` holds as a submodule stays out.
        let in_w: HashSet<&RelPath> = seen.paths.iter().collect();
        let empty = empty_dirs(req.root, &|rel| in_w.contains(rel))?;
        found.extend(empty.found);
        capturer.report.unreadable = empty.unreadable;
        (
            Some(state),
            found,
            Settle::Git(Box::new((repo, seen, ignored))),
        )
    } else {
        let listing = list_tree(req.root)?;
        carried = carried_by(req.policy, req.root, left_out.clone());
        let census = Census::of(&listing.found, listing.special.iter(), &mut carried);
        capturer.report.nested_repositories.extend(listing.nested);
        capturer.report.special_files.extend(listing.special);
        (None, listing.found, Settle::Plain(census))
    };
    let (mut files, caches) = capturer.classify_and_store(req.root, found, &left_out)?;
    // A directory of `W` that also holds a carried ignored file has its entry already.
    for dir in worktree_dirs {
        if let Err(at) = files.binary_search_by(|e| e.rel_path.cmp(&dir.rel_path)) {
            files.insert(at, dir);
        }
    }
    match &settle {
        Settle::Git(git) => git.0.unchanged_since(&git.1, &git.2, &mut carried)?,
        Settle::Plain(census) => census.unchanged_under(req.root, &mut carried)?,
    }
    let harness_state = match req.harness_state {
        Some(dir) => HarnessState {
            entries: capturer.harness_entries(dir)?,
            root: Some(root_meta(dir)?),
        },
        None => HarnessState::default(),
    };
    let manifest = SnapshotManifest {
        job_id: req.job_id,
        root,
        root_meta: Some(root_meta(req.root)?),
        parent: req.parent,
        created_at: req.created_at,
        created_by: req.created_by,
        platform: Platform {
            os: std::env::consts::OS.to_owned(),
            arch: std::env::consts::ARCH.to_owned(),
        },
        git: git_state,
        files,
        harness_state,
        env_spec: req.env_spec,
        caches,
        left_behind: left_behind(&capturer.report, req.policy),
    };
    if let Some(state) = &manifest.git {
        refuse_overlap(&manifest.files, &state.worktree_mtimes)?;
    }
    crate::store::encode_manifest(&manifest)?;
    Ok(Captured {
        manifest,
        report: capturer.report,
    })
}

/// Every ignored or untracked workspace path a secret pattern or `.fabricignore` keeps on this node, with that reason, sorted by path.
///
/// An untracked path removed from the working-tree commit is a secret when
/// the secret list names it and an exclusion otherwise, since those are the
/// only two lists that remove one. The harness state's own denials are not
/// workspace paths and are not listed, and neither is what capture leaves
/// out for another reason (`special_files`, `unreadable`,
/// `nested_repositories`), which the report names.
fn left_behind(report: &CaptureReport, policy: &IgnorePolicy) -> Vec<LeftBehind> {
    let secret = |path: &RelPath| LeftBehind {
        path: path.clone(),
        reason: LeaveReason::Secret,
    };
    let mut left: Vec<LeftBehind> = report.denied.iter().map(secret).collect();
    left.extend(report.excluded.iter().map(|path| LeftBehind {
        path: path.clone(),
        reason: LeaveReason::Excluded,
    }));
    left.extend(report.denied_untracked.iter().map(|path| LeftBehind {
        path: path.clone(),
        reason: if policy.is_secret(path) {
            LeaveReason::Secret
        } else {
            LeaveReason::Excluded
        },
    }));
    left.sort_by(|a, b| a.path.cmp(&b.path));
    left.dedup_by(|a, b| a.path == b.path);
    left
}

/// Refuses a capture whose ignored files and working-tree commit share a path.
///
/// Restore checks out `W` and then writes `files` with exclusive creates, so
/// a shared path would make a snapshot that publishes and never restores.
fn refuse_overlap(files: &[Entry], worktree: &[(RelPath, u64)]) -> Result<(), CaptureError> {
    for entry in files {
        if worktree
            .binary_search_by(|(path, _)| path.cmp(&entry.rel_path))
            .is_ok()
        {
            return Err(CaptureError::IgnoredAndInWorktree {
                path: entry.rel_path.clone(),
            });
        }
    }
    Ok(())
}

/// Returns a git capture when the root is the top level of a repository.
fn detect_git<'a>(
    req: &CaptureRequest<'a>,
    scratch: &Path,
) -> Result<Option<GitCapture<'a>>, CaptureError> {
    let git = Git::new(req.root).with_date(req.created_at);
    GitCapture::open(git, req.root, req.policy, req.job_id, scratch)
}

impl<'a> GitCapture<'a> {
    /// Reads where git keeps the repository's parts and its config, and
    /// returns the capture, or `None` when `root` is not in a repository.
    fn open(
        git: Git,
        root: &'a Path,
        policy: &'a IgnorePolicy,
        job_id: JobId,
        scratch: &Path,
    ) -> Result<Option<GitCapture<'a>>, CaptureError> {
        let args = Layout::args();
        let out = git.output(&args, &[])?;
        if !out.status.success() {
            // Only "not a repository" makes the root a plain directory. Any
            // other failure, such as `safe.directory` refusing a repository
            // another user owns or a config git cannot parse, is surfaced:
            // capturing the root as plain files would drop its git state.
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
            if stderr.contains("not a git repository") {
                return Ok(None);
            }
            return Err(GitError::Failed {
                command: args.join(" "),
                code: out.status.code(),
                stderr,
            }
            .into());
        }
        let layout = Layout::parse(root, &out.stdout)?;
        let same = match (fs::canonicalize(&layout.toplevel), fs::canonicalize(root)) {
            (Ok(a), Ok(b)) => a == b,
            _ => false,
        };
        if !same {
            return Err(CaptureError::NotRepositoryRoot {
                root: root.to_owned(),
                toplevel: layout.toplevel,
            });
        }
        let config = RepoConfig::parse(&git.run(&RepoConfig::ARGS)?)?;
        let user_excludes = user_excludes(&git, root, &config)?;
        let listing_excludes = TempFile::in_dir(scratch);
        fs::write(listing_excludes.path(), &user_excludes)
            .map_err(|e| io_err(listing_excludes.path(), e))?;
        Ok(Some(GitCapture {
            git,
            root,
            policy,
            job_id,
            scratch: scratch.to_owned(),
            layout,
            config,
            user_excludes,
            listing_excludes,
        }))
    }
}

/// How many incremental bundles sit between `manifest` and the last full one.
fn chain_depth(store: &Store, manifest: &SnapshotManifest) -> Result<u32, CaptureError> {
    let mut depth = 0;
    let mut base = manifest.git.as_ref().and_then(|g| g.bundle_base);
    while let Some(id) = base {
        depth += 1;
        if depth >= MAX_BUNDLE_CHAIN {
            break;
        }
        base = store.snapshot(id)?.bundle_base;
    }
    Ok(depth)
}

/// Returns the untracked paths `W` leaves out, each named in the report,
/// and refuses one above `LARGE_UNTRACKED_LIMIT` that `W` would hold, unless
/// the request allows it.
///
/// An untracked path under a cache that holds no tracked path is judged
/// as an ignored one is, by the cache's narrower list: a cache git does
/// not ignore, such as a `node_modules` installed before a `.gitignore`
/// was written, travels in `W` whole, or the target would hold it with
/// holes its sentinel calls whole (`untracked_carried_by`).
fn untracked_left_out(
    capturer: &mut Capturer<'_>,
    untracked: &[RelPath],
    tracked_dirs: &HashSet<String>,
) -> Result<BTreeSet<RelPath>, CaptureError> {
    let req = capturer.req;
    let mut carried = untracked_carried_by(req.policy, req.root, tracked_dirs);
    let mut left_out = BTreeSet::new();
    let mut too_large = Vec::new();
    for rel in untracked {
        if !carried(rel) {
            capturer.report.denied_untracked.push(rel.clone());
            left_out.insert(rel.clone());
            continue;
        }
        let full = req.root.join(rel.as_str());
        let meta = fs::symlink_metadata(&full).map_err(|e| io_err(&full, e))?;
        if meta.is_file() && meta.len() > LARGE_UNTRACKED_LIMIT {
            too_large.push(rel.clone());
        }
    }
    if !too_large.is_empty() && !req.allow_large_untracked {
        return Err(CaptureError::UntrackedTooLarge { paths: too_large });
    }
    Ok(left_out)
}

/// Captures the git half from `listing`, the tracked and untracked paths `refuse_bad_states` listed.
fn capture_git(
    capturer: &mut Capturer<'_>,
    repo: &GitCapture<'_>,
    listing: &PathListing,
    parent: Option<(SnapshotId, &SnapshotManifest)>,
) -> Result<(GitState, GitSeen), CaptureError> {
    let req = capturer.req;
    let policy = req.policy;
    let (untracked, nested) = split_untracked(listing.untracked().map(Ok))?;
    capturer
        .report
        .nested_repositories
        .extend(nested.iter().cloned());
    let tracked: BTreeSet<RelPath> = listing
        .index()
        .map(|(_, path)| rel_path(path))
        .collect::<Result<_, _>>()?;
    let tracked_dirs = tracked_dirs(&tracked);
    let left_out = untracked_left_out(capturer, &untracked, &tracked_dirs)?;
    for rel in &tracked {
        if policy.denies_anywhere(rel) {
            capturer.report.tracked_secrets.push(rel.clone());
        }
    }

    let head_commit = repo.head_commit()?;
    let (index_commit, index_tree) = repo.index_commit(head_commit.as_ref())?;
    let under_nested = |rel: &RelPath| nested.iter().any(|root| rel.starts_with(root));
    // A nested repository without a commit makes `add -A` fail, so every
    // nested root is excluded up front as well as removed afterwards.
    let mut excludes = policy.gitignore_lines();
    for root in &nested {
        excludes.push('/');
        excludes.push_str(root.as_str());
        excludes.push_str("/\n");
    }
    let stamped: Vec<RelPath> = tracked.iter().chain(untracked.iter()).cloned().collect();
    let before = stamps(req.root, stamped.iter())?;
    let in_w: BTreeSet<&RelPath> = untracked
        .iter()
        .filter(|rel| !left_out.contains(*rel))
        .collect();
    let delta = parent.filter(|_| nested.is_empty()).and_then(|(_, prior)| {
        repo.incremental_tree(prior, &tracked, &in_w, &before)
            .ok()
            .flatten()
    });
    let (worktree_commit, removed, filtered) = if let Some(tree) = delta {
        let commit = repo.commit_tree(
            &tree,
            head_commit.as_ref(),
            Some(&index_commit),
            "fabric worktree",
        )?;
        (commit, Vec::new(), Vec::new())
    } else {
        repo.worktree_commit(
            &index_tree,
            head_commit.as_ref(),
            &index_commit,
            &excludes,
            (&tracked, &in_w),
            &|rel| !in_w.contains(rel) || under_nested(rel),
        )?
    };
    capturer.report.filtered = filtered;
    let denied = &mut capturer.report.denied_untracked;
    for rel in removed {
        if !under_nested(&rel) && !denied.contains(&rel) {
            denied.push(rel);
        }
    }
    denied.sort();
    let plan = BundlePlan::after(capturer.store, parent)?;
    let (built, view, stashes) = repo.bundle_with_stash(&plan, &worktree_commit)?;
    let (bundle, bundle_base) = capturer.store_bundle(built)?;
    let RefView {
        refs,
        symbolic,
        head,
    } = view;
    capturer.report.stashed_secrets =
        repo.stashed_secrets(&stashes, &|rel| policy.denies_anywhere(rel))?;
    let (worktree_mtimes, worktree_modes, dirs) =
        repo.worktree_meta(&worktree_commit, &before, &mut capturer.report)?;
    let config = repo.config(&mut capturer.report);
    let exclude = capturer.store_exclude(&repo.layout.info_exclude)?;
    let state = GitState {
        bundle,
        bundle_base,
        refs,
        symbolic_refs: symbolic,
        head,
        index_commit,
        worktree_commit,
        worktree_mtimes,
        worktree_modes,
        config,
        exclude,
    };
    let seen = GitSeen {
        paths: stamped,
        stamps: before,
        untracked: (untracked, nested),
        left_out,
        tracked_dirs,
        dirs,
    };
    Ok((state, seen))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::objects::ChunkParams;

    fn rel(s: &str) -> RelPath {
        RelPath::parse(s).unwrap()
    }

    /// The git half of a capture of a repository made at `root`, with its scratch files in `scratch`.
    fn new_repo<'a>(root: &'a Path, scratch: &Path, policy: &'a IgnorePolicy) -> GitCapture<'a> {
        let git = Git::new(root).with_date(1_760_000_000_000);
        git.run(&["init", "-q", "-b", "main"]).unwrap();
        GitCapture::open(git, root, policy, JobId::from_bytes([1; 16]), scratch)
            .unwrap()
            .unwrap()
    }

    /// The refs `git bundle list-heads` prints for the bundle at `path`, by name.
    fn listed_heads(git: &Git, path: &Path) -> BTreeMap<String, String> {
        let out = git
            .run_text(&["bundle", "list-heads", &path.to_string_lossy()])
            .unwrap();
        out.lines()
            .filter_map(|line| line.split_once(' '))
            .map(|(oid, name)| (name.to_owned(), oid.to_owned()))
            .collect()
    }

    /// The header of a full and of an incremental bundle, of a SHA-1 and
    /// of a SHA-256 repository (a `v3` bundle with a capability line),
    /// with prerequisites and a symbolic `HEAD`, reads as `list-heads`
    /// prints it.
    #[test]
    fn the_bundle_header_lists_what_list_heads_prints() {
        for format in ["sha1", "sha256"] {
            let dir = tempfile::tempdir().unwrap();
            let git = Git::new(dir.path()).with_date(1_760_000_000_000);
            git.run(&[
                "init",
                "-q",
                "-b",
                "main",
                &format!("--object-format={format}"),
            ])
            .unwrap();
            git.run(&["commit", "-q", "--allow-empty", "-m", "one"])
                .unwrap();
            git.run(&["tag", "-a", "-m", "tagged", "v1"]).unwrap();
            let first = git.run_text(&["rev-parse", "HEAD"]).unwrap();
            git.run(&["commit", "-q", "--allow-empty", "-m", "two"])
                .unwrap();
            git.run(&["branch", "side"]).unwrap();
            let (full, incremental) = (dir.path().join("full"), dir.path().join("incremental"));
            git.run(&["bundle", "create", &full.to_string_lossy(), "--all"])
                .unwrap();
            let incremental_text = incremental.to_string_lossy();
            git.run(&[
                "bundle",
                "create",
                &incremental_text,
                "--all",
                "--not",
                &first,
            ])
            .unwrap();
            for path in [&full, &incremental] {
                let heads = bundle_heads(path).unwrap();
                assert_eq!(
                    heads,
                    listed_heads(&git, path),
                    "{format} {}",
                    path.display()
                );
                assert!(heads.contains_key("refs/heads/side"), "{heads:?}");
            }
            let header = fs::read(&incremental).unwrap();
            assert!(
                header.windows(2).any(|w| w == b"\n-"),
                "no prerequisite line"
            );
            if format == "sha256" {
                assert!(header.starts_with(b"# v3 git bundle\n@object-format=sha256\n"));
            }
        }
    }

    #[test]
    fn a_bundle_header_that_is_not_one_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bundle");
        let oid = "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391";
        for bytes in [
            format!("# v9 git bundle\n{oid} refs/heads/main\n\n"),
            format!("# v2 git bundle\n{oid} refs/heads/main\n"),
            format!("# v2 git bundle\n{oid}\n\n"),
            String::new(),
        ] {
            fs::write(&path, &bytes).unwrap();
            assert!(bundle_heads(&path).is_err(), "{bytes:?}");
        }
        fs::write(
            &path,
            format!("# v2 git bundle\n-{oid} c\n{oid} refs/heads/main\n\nPACK"),
        )
        .unwrap();
        assert_eq!(
            bundle_heads(&path).unwrap(),
            BTreeMap::from([("refs/heads/main".to_owned(), oid.to_owned())])
        );
    }

    #[test]
    fn a_native_addon_is_a_file_named_dot_node() {
        assert!(is_native_addon(&rel("node_modules/x/build/Release/x.node")));
        assert!(is_native_addon(&rel("node_modules/x/X.NODE")));
        assert!(!is_native_addon(&rel("node_modules/x/.node")));
        assert!(!is_native_addon(&rel("node_modules/x/index.js")));
        assert!(!is_native_addon(&rel("node_modules/x.node.js")));
    }

    #[test]
    fn symlink_escape_rule() {
        assert!(symlink_escapes(&rel("a"), "/etc/passwd"));
        assert!(symlink_escapes(&rel("a"), "../x"));
        assert!(!symlink_escapes(&rel("d/a"), "../x"));
        assert!(symlink_escapes(&rel("d/a"), "../../x"));
        assert!(!symlink_escapes(&rel("d/a"), "b/../c"));
        assert!(!symlink_escapes(&rel("a"), "./b"));
    }

    /// An entry removed after its directory was listed, as a watcher's
    /// temporary file or directory under an excluded `tmp/`, is skipped:
    /// nothing of it is left to carry, and failing the walk would fail
    /// every capture while the watcher runs.
    #[test]
    fn an_entry_that_vanishes_during_the_empty_directory_walk_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("tmp/gone-dir/inner")).unwrap();
        fs::create_dir_all(root.join("tmp/gone-empty")).unwrap();
        fs::write(root.join("tmp/gone.txt"), "x").unwrap();
        fs::create_dir(root.join("empty")).unwrap();
        // An lstat of a doomed entry is where a watcher removes it: the
        // file before its lstat, the full directory right after, and the
        // empty one between its listing and the lstat that records it.
        let empty_seen = std::cell::Cell::new(false);
        let lstat = |path: &Path| {
            if path.ends_with("tmp/gone.txt")
                || path.ends_with("tmp/gone-empty") && empty_seen.get()
            {
                fs::remove_dir(path)
                    .or_else(|_| fs::remove_file(path))
                    .unwrap();
            }
            empty_seen.set(empty_seen.get() || path.ends_with("tmp/gone-empty"));
            let meta = fs::symlink_metadata(path);
            if path.ends_with("tmp/gone-dir") {
                fs::remove_dir_all(path).unwrap();
            }
            meta
        };
        let found = empty_dirs_with(root, &|_| false, &lstat).unwrap();
        let found: Vec<&str> = found.found.iter().map(|item| item.rel.as_str()).collect();
        assert_eq!(found, ["empty"]);
    }

    #[test]
    fn a_file_replaced_after_its_listing_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.txt");
        let key = dir.path().join("id_ed25519");
        fs::write(&path, "notes").unwrap();
        fs::write(&key, "secret").unwrap();
        let found = Found::new(rel("notes.txt"), fs::symlink_metadata(&path).unwrap()).unwrap();
        // The listed inode stays alive beside it, so no new file can reuse its number.
        fs::rename(&path, dir.path().join("kept")).unwrap();
        std::os::unix::fs::symlink(&key, &path).unwrap();
        assert!(matches!(
            open_listed(dir.path(), &found),
            Err(CaptureError::WorkspaceChanged { .. })
        ));
        fs::remove_file(&path).unwrap();
        fs::write(&path, "another file").unwrap();
        assert!(matches!(
            open_listed(dir.path(), &found),
            Err(CaptureError::WorkspaceChanged { .. })
        ));
    }

    /// A listing that walked through a directory swapped for a link saw the
    /// outside file's own inode, so only the walk from the base catches it.
    #[test]
    fn a_directory_replaced_by_a_link_is_not_read_through() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("work");
        let outside = dir.path().join("home");
        fs::create_dir_all(&base).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("notes.txt"), "secret").unwrap();
        std::os::unix::fs::symlink(&outside, base.join("sub")).unwrap();
        let listed = fs::symlink_metadata(outside.join("notes.txt")).unwrap();
        let found = Found::new(rel("sub/notes.txt"), listed).unwrap();
        assert!(matches!(
            open_listed(&base, &found),
            Err(CaptureError::WorkspaceChanged { .. })
        ));
        assert!(matches!(
            utf8_link(&base, &rel("sub/notes.txt")),
            Err(CaptureError::WorkspaceChanged { .. })
        ));
    }

    #[test]
    fn a_file_changed_in_place_after_its_listing_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::create(&dir.path().join("store"), ChunkParams::DEFAULT).unwrap();
        let path = dir.path().join("notes.txt");
        fs::write(&path, "notes").unwrap();
        let found = Found::new(rel("notes.txt"), fs::symlink_metadata(&path).unwrap()).unwrap();
        fs::write(&path, "notes, rewritten").unwrap();
        assert!(matches!(
            store_listed(&store, dir.path(), &found),
            Err(CaptureError::WorkspaceChanged { .. })
        ));
    }

    fn plain_request<'a>(root: &'a Path, policy: &'a IgnorePolicy) -> CaptureRequest<'a> {
        CaptureRequest {
            root,
            job_id: JobId::from_bytes([1; 16]),
            created_by: NodeId::from_bytes([2; 32]),
            created_at: 0,
            parent: None,
            policy,
            carry_keys: &UnmeasuredKeys,
            harness_state: None,
            env_spec: None,
            allow_large_untracked: false,
        }
    }

    /// Files stored at once fail as files stored one after another do.
    #[test]
    fn of_several_changed_files_the_first_one_is_named() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::create(&dir.path().join("store"), ChunkParams::DEFAULT).unwrap();
        let base = dir.path().join("work");
        fs::create_dir(&base).unwrap();
        for i in 0..40 {
            fs::write(base.join(format!("f{i:02}")), format!("file {i}")).unwrap();
        }
        let found = list_tree(&base).unwrap().found;
        for changed in ["f35", "f07", "f21"] {
            fs::write(base.join(changed), "written after the listing").unwrap();
        }
        let policy = IgnorePolicy::default();
        let req = plain_request(&base, &policy);
        assert!(matches!(
            Capturer::new(&store, &req).classify_and_store(&base, found, &[]),
            Err(CaptureError::WorkspaceChanged { path }) if path.as_str() == "f07"
        ));
    }

    /// A thread holds its file whole, so a large file waits for the loop.
    #[test]
    fn the_threads_take_small_files_and_only_on_linux() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::create(&dir.path().join("store"), ChunkParams::DEFAULT).unwrap();
        let base = dir.path().join("work");
        fs::create_dir(&base).unwrap();
        fs::write(base.join("a"), "small").unwrap();
        fs::write(base.join("b"), vec![1; 256 << 10]).unwrap();
        fs::write(base.join("c"), vec![1; (256 << 10) + 1]).unwrap();
        let policy = IgnorePolicy::default();
        let req = plain_request(&base, &policy);
        let mut capturer = Capturer::new(&store, &req);
        capturer.store_ahead(&base, &list_tree(&base).unwrap().found, |_| true);
        let mut taken: Vec<_> = capturer.ahead.keys().map(RelPath::as_str).collect();
        taken.sort_unstable();
        let expected: &[&str] = if cfg!(target_os = "linux") {
            &["a", "b"]
        } else {
            &[]
        };
        assert_eq!(taken, expected);
    }

    /// A file written after `W` was built fails capture instead of travelling with its old bytes.
    #[test]
    fn a_file_written_after_w_was_built_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("work");
        fs::create_dir(&root).unwrap();
        let policy = IgnorePolicy::default();
        let repo = new_repo(&root, dir.path(), &policy);
        fs::write(root.join("a.txt"), "before\n").unwrap();
        repo.git.run(&["add", "a.txt"]).unwrap();
        repo.git.run(&["commit", "-q", "-m", "one"]).unwrap();
        let w = repo.head_commit().unwrap().unwrap();
        let paths = [rel("a.txt")];
        let before = stamps(&root, paths.iter()).unwrap();
        let mut report = CaptureReport::default();
        assert!(repo.worktree_meta(&w, &before, &mut report).is_ok());
        fs::write(root.join("a.txt"), "written after W\n").unwrap();
        assert!(matches!(
            repo.worktree_meta(&w, &before, &mut report),
            Err(CaptureError::WorkspaceChanged { path }) if path.as_str() == "a.txt"
        ));
    }

    /// A chmod after `W` was built changes the mode the snapshot records,
    /// which may no longer be the execute bit `W` holds (M2-04).
    #[test]
    fn a_file_chmodded_after_w_was_built_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("work");
        fs::create_dir(&root).unwrap();
        let policy = IgnorePolicy::default();
        let repo = new_repo(&root, dir.path(), &policy);
        fs::write(root.join("a.txt"), "before\n").unwrap();
        fs::set_permissions(root.join("a.txt"), fs::Permissions::from_mode(0o600)).unwrap();
        repo.git.run(&["add", "a.txt"]).unwrap();
        repo.git.run(&["commit", "-q", "-m", "one"]).unwrap();
        let w = repo.head_commit().unwrap().unwrap();
        let paths = [rel("a.txt")];
        let before = stamps(&root, paths.iter()).unwrap();
        let mut report = CaptureReport::default();
        let (_, modes, _) = repo.worktree_meta(&w, &before, &mut report).unwrap();
        assert_eq!(modes, vec![(rel("a.txt"), Mode::from_masked(0o600))]);
        fs::set_permissions(root.join("a.txt"), fs::Permissions::from_mode(0o700)).unwrap();
        assert!(matches!(
            repo.worktree_meta(&w, &before, &mut report),
            Err(CaptureError::WorkspaceChanged { path }) if path.as_str() == "a.txt"
        ));
    }

    /// A symbolic ref pointed elsewhere while capture ran, as by `git
    /// remote set-head`, is a moved ref like any other (M2-06).
    #[test]
    fn a_symbolic_ref_pointed_elsewhere_counts_as_moved() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("work");
        fs::create_dir(&root).unwrap();
        let policy = IgnorePolicy::default();
        let repo = new_repo(&root, dir.path(), &policy);
        repo.git
            .run(&["commit", "-q", "--allow-empty", "-m", "one"])
            .unwrap();
        for name in ["refs/remotes/origin/main", "refs/remotes/origin/next"] {
            repo.git.run(&["update-ref", name, "HEAD"]).unwrap();
        }
        let set_head = |target: &str| {
            repo.git
                .run(&["symbolic-ref", "refs/remotes/origin/HEAD", target])
                .unwrap();
        };
        set_head("refs/remotes/origin/main");
        let view = repo.ref_view().unwrap();
        assert_eq!(view.symbolic.len(), 1);
        assert!(
            view.refs
                .iter()
                .all(|(n, _)| n.as_str() != "refs/remotes/origin/HEAD")
        );
        assert_eq!(view.moved_in(&repo.ref_view().unwrap()), None);
        set_head("refs/remotes/origin/next");
        assert!(matches!(
            view.moved_in(&repo.ref_view().unwrap()),
            Some(MovedRef::Ref(name)) if name.as_str() == "refs/remotes/origin/HEAD"
        ));
    }

    /// The execute bits of a file of `W` follow the tree, which records
    /// only the owner's; the other bits are the file's own.
    #[test]
    fn a_blob_mode_agrees_with_the_tree() {
        assert_eq!(blob_mode(0o100_600, false).bits(), 0o600);
        assert_eq!(blob_mode(0o100_750, true).bits(), 0o750);
        assert_eq!(blob_mode(0o100_644, true).bits(), 0o755);
        assert_eq!(blob_mode(0o100_640, true).bits(), 0o750);
        assert_eq!(blob_mode(0o100_755, false).bits(), 0o644);
        assert_eq!(blob_mode(0o100_4755, true).bits(), 0o755);
    }

    /// A flag set after `refuse_bad_states` probed the real index is refused on the copy `I` is built from.
    #[test]
    fn a_flag_set_after_the_probe_is_refused_on_the_index_copy() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("work");
        fs::create_dir(&root).unwrap();
        let policy = IgnorePolicy::default();
        let repo = new_repo(&root, dir.path(), &policy);
        fs::write(root.join("a.txt"), "a\n").unwrap();
        repo.git.run(&["add", "a.txt"]).unwrap();
        repo.git.run(&["commit", "-q", "-m", "one"]).unwrap();
        let head = repo.head_commit().unwrap();
        assert!(repo.index_commit(head.as_ref()).is_ok());

        repo.git
            .run(&["update-index", "--assume-unchanged", "a.txt"])
            .unwrap();
        assert!(matches!(
            repo.index_commit(head.as_ref()),
            Err(CaptureError::GitIndexFlag { flag: IndexFlag::AssumeUnchanged, path }) if path.as_str() == "a.txt"
        ));
        repo.git
            .run(&["update-index", "--no-assume-unchanged", "a.txt"])
            .unwrap();
        fs::write(root.join("b.txt"), "b\n").unwrap();
        repo.git.run(&["add", "-N", "b.txt"]).unwrap();
        assert!(matches!(
            repo.index_commit(head.as_ref()),
            Err(CaptureError::GitIndexFlag { flag: IndexFlag::IntentToAdd, path }) if path.as_str() == "b.txt"
        ));
    }

    /// A ref that moves after the bundle is made is refused, full or incremental.
    #[test]
    fn a_ref_the_bundle_does_not_hold_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("work");
        fs::create_dir(&root).unwrap();
        let policy = IgnorePolicy::default();
        let repo = new_repo(&root, dir.path(), &policy);
        let commit = |message: &str| {
            repo.git
                .run(&["commit", "-q", "--allow-empty", "-m", message])
                .unwrap();
        };
        commit("one");
        let view = repo.ref_view().unwrap();
        let full = repo.bundle(&BundlePlan::Full, &view).unwrap();
        assert!(repo.confirm_bundle(&full, &view, &[]).is_ok());

        commit("two");
        let moved = repo.ref_view().unwrap();
        assert!(matches!(
            repo.confirm_bundle(&full, &moved, &[]),
            Err(CaptureError::RefsMoved { moved: MovedRef::Ref(name) }) if name.as_str() == "refs/heads/main"
        ));

        let tips: Vec<GitOid> = moved.refs.iter().map(|(_, oid)| oid.clone()).collect();
        commit("three");
        let view = repo.ref_view().unwrap();
        let plan = BundlePlan::Incremental {
            base: SnapshotId::of(b"parent"),
            tips: tips.clone(),
        };
        let incremental = repo.bundle(&plan, &view).unwrap();
        assert!(matches!(incremental, BuiltBundle::Incremental { .. }));
        assert!(repo.confirm_bundle(&incremental, &view, &tips).is_ok());
        repo.git.run(&["checkout", "-q", "-b", "side"]).unwrap();
        commit("four");
        repo.git.run(&["checkout", "-q", "main"]).unwrap();
        let grown = repo.ref_view().unwrap();
        assert!(matches!(
            repo.confirm_bundle(&incremental, &grown, &tips),
            Err(CaptureError::RefsMoved { moved: MovedRef::Ref(name) }) if name.as_str() == "refs/heads/side"
        ));
    }

    #[test]
    fn userinfo_is_stripped_from_remote_urls() {
        assert_eq!(
            strip_userinfo("https://user:tok@example.com/x.git").as_deref(),
            Some("https://example.com/x.git")
        );
        assert_eq!(strip_userinfo("ssh://git@github.com/x/y"), None);
        assert_eq!(
            strip_userinfo("ssh://git:pw@github.com/x/y").as_deref(),
            Some("ssh://git@github.com/x/y")
        );
        assert_eq!(strip_userinfo("https://example.com/a@b"), None);
        assert_eq!(strip_userinfo("git@github.com:x/y.git"), None);
    }
}
