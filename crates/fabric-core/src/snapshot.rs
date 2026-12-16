//! Snapshot manifests (ADR 0004).
//!
//! Invariant: a manifest describes a workspace by relative paths and content
//! hashes and holds no file bytes. Every list in it is strictly sorted by its
//! key, except that `config` repeats a key git holds more than once, one
//! entry per value in git's order, so one tree has one manifest, and its
//! postcard encoding is the thing that is hashed: two manifests with the
//! same fields have the same `SnapshotId` on every node and in every version
//! of this crate that writes their format version. A manifest is written
//! in version 3 when it records its root's mode and mtime, which every new
//! capture does, and in version 2 when it does not, as one a version 2
//! writer made; a version 2 manifest decodes and encodes to its own bytes,
//! so its `SnapshotId` never changes. A tree never places an entry
//! below a file or a symlink, `files` and the working-tree commit meet only
//! at a directory of `files`, and no mode bit above the low nine is
//! representable.

use std::collections::HashSet;

use std::fmt;

use serde::{Deserialize, Deserializer, Serialize};

use crate::codec::{self, CodecError, VersionedError};
use crate::env::SetupStep;
use crate::git::{BranchName, GitConfigKey, GitConfigValue, GitOid, RefName};
use crate::id::{ChunkId, EnvSpecId, JobId, NodeId, SnapshotId};
use crate::path::{AbsPath, RelPath};

/// The manifest format version this crate writes; the first varint of every encoded manifest.
///
/// Version 2 added what a target needs to decide each cache path on its
/// own (`CacheEntry::remake` and `CacheEntry::native_files`) and the list
/// of paths a secret pattern or `.fabricignore` kept on the capturing node
/// (`left_behind`). Version 3 added the mode and mtime of the workspace
/// root and of the harness-state root (`SnapshotManifest::root_meta`,
/// `HarnessState::root`), the permission bits of each file of the
/// working-tree commit (`GitState::worktree_modes`) and the symbolic refs
/// (`GitState::symbolic_refs`). A reader decodes version 2 too: it is a
/// manifest with no `root_meta`, and holds none of the other three.
pub const MANIFEST_VERSION: u16 = 3;

/// The older format version a reader still decodes, so a snapshot taken
/// before version 3 restores and keeps its id.
pub const LEGACY_MANIFEST_VERSION: u16 = 2;

/// The most bytes a reader decodes as a manifest; a memory bound against a
/// hostile peer, not a cap on snapshots.
pub const MAX_MANIFEST_LEN: usize = 64 << 20;

/// The most bytes one chunk or whole-file object holds (ADR 0004): the bound
/// the store cuts to and the network checks an arriving chunk against.
pub const MAX_CHUNK_LEN: usize = 8 << 20;

/// Why a manifest was refused.
#[derive(Debug, thiserror::Error)]
pub enum ManifestError {
    /// The bytes are longer than a reader may decode.
    #[error("manifest is {len} bytes, above the {MAX_MANIFEST_LEN} byte decode bound")]
    TooLarge {
        /// The byte length that was offered.
        len: usize,
    },
    /// A list is not sorted by its key. Every list but `config` rises
    /// strictly, which also catches a repeated key; `config` may repeat a
    /// key and never goes down.
    #[error("{list} entry {index} is out of order")]
    OutOfOrder {
        /// Which list: `files`, `harness_state`, `caches`, `left_behind`, `refs`, `symbolic_refs`, `worktree_mtimes`, `worktree_modes` or `config`.
        list: &'static str,
        /// Zero-based index of the entry, within its list.
        index: usize,
    },
    /// An entry lies below a path that an earlier entry says is a file or a symlink.
    #[error("entry {index} lies below a file or symlink entry")]
    UnderNonDir {
        /// Zero-based index of the entry, within its tree.
        index: usize,
    },
    /// A cache row says setup steps make it again but names none.
    #[error("caches entry {index} names an empty list of setup steps")]
    EmptyRemake {
        /// Zero-based index of the entry, within `caches`.
        index: usize,
    },
    /// A path is both in `files` and in the working-tree commit, which restore writes first, so the second write would collide.
    #[error("{path} is both in files and in the working-tree commit")]
    InBothTrees {
        /// The path.
        path: RelPath,
    },
    /// A path in `files` and a path in the working-tree commit lie one below the other, and the upper one is not a directory, so restore cannot write both.
    ///
    /// Every working-tree path is a leaf of its commit's tree (a file, a
    /// symlink or a submodule), so nothing in `files` may lie below one, and
    /// a `files` entry above one must be the directory the two trees share.
    #[error("{files} in files and {worktree} in the working-tree commit lie one below the other")]
    TreesNest {
        /// The path in `files`.
        files: RelPath,
        /// The path in the working-tree commit.
        worktree: RelPath,
    },
    /// A symbolic ref has the name of a ref `refs` sets, so restore would set the name twice.
    #[error("{name} is both a ref and a symbolic ref")]
    SymbolicRefIsRef {
        /// The name.
        name: RefName,
    },
    /// A symbolic ref points at a name `refs` does not set, so the bundle
    /// need not hold what it reaches and restore would leave it dangling.
    #[error("symbolic ref {name} points at {target}, which is not in refs")]
    SymbolicRefTargetMissing {
        /// The symbolic ref.
        name: RefName,
        /// The name it points at.
        target: RefName,
    },
    /// A mode is recorded for a path the working-tree commit does not hold.
    #[error("{path} has a mode but is not in the working-tree commit")]
    ModeOutsideWorktree {
        /// The path.
        path: RelPath,
    },
    /// A manifest with no `root_meta` is format version 2, which has no
    /// field for what version 3 added; it holds one of them.
    #[error("a manifest without root_meta cannot hold {field}")]
    NotInVersion2 {
        /// The version 3 field that is set.
        field: &'static str,
    },
    /// Version 3 bytes with no `root_meta`, which only version 2 writes.
    #[error("a version 3 manifest must record root_meta")]
    MissingRootMeta,
    /// The git state mixes SHA-1 and SHA-256 object ids, which no one repository can hold.
    #[error("git state mixes SHA-1 and SHA-256 object ids")]
    MixedObjectFormat,
    /// A remote URL in the config projection carries a credential (`credential_range`), which is where a token lives.
    #[error("config entry {index} is a remote URL with a credential")]
    SecretInConfig {
        /// Zero-based index of the entry, within `config`.
        index: usize,
    },
    /// The bytes carry another version or do not decode, or the value does
    /// not encode. A path that breaks the rules of `RelPath` or `AbsPath`, a
    /// git name outside its rule and a mode bit above the low nine surface
    /// here too.
    #[error("manifest codec: {0}")]
    Codec(#[from] VersionedError),
}

impl From<CodecError> for ManifestError {
    fn from(err: CodecError) -> Self {
        ManifestError::Codec(VersionedError::Codec(err))
    }
}

/// What one snapshot of a workspace contains.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotManifest {
    /// The job the snapshot belongs to.
    pub job_id: JobId,
    /// The absolute workspace path the capture ran in; the target root on every node.
    pub root: AbsPath,
    /// The mode and mtime of the root directory itself, which no entry
    /// records, since a relative path cannot be empty. `None` only in a
    /// manifest format version 2 wrote; such a root restores with the
    /// umask's mode and the time of the restore, as it did then.
    pub root_meta: Option<PathMeta>,
    /// The snapshot this one follows, if any.
    pub parent: Option<SnapshotId>,
    /// Unix milliseconds at capture; informational.
    pub created_at: u64,
    /// The node that captured it.
    pub created_by: NodeId,
    /// The operating system and architecture of the capturing node.
    pub platform: Platform,
    /// Git state, or `None` when the workspace is not a repository.
    pub git: Option<GitState>,
    /// Ignored files selected by policy, or every path when `git` is `None`; sorted by path.
    pub files: Vec<Entry>,
    /// Opaque state owned by the harness adapter.
    pub harness_state: HarnessState,
    /// The environment spec the job had at capture.
    pub env_spec: Option<EnvSpecId>,
    /// One row per dependency, build or tool-cache path the policy saw; sorted by path.
    pub caches: Vec<CacheEntry>,
    /// Every ignored or untracked path a secret pattern or `.fabricignore`
    /// kept on the capturing node, with that reason; sorted by path. Names
    /// only, never bytes, so a target can say what it will not find. What
    /// capture leaves out for other reasons, such as a socket, a directory
    /// it cannot read or a nested repository, is named by the suspend that
    /// took the snapshot and not listed here.
    pub left_behind: Vec<LeftBehind>,
}

/// The operating system and architecture of a node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Platform {
    /// The operating system name, such as `macos`.
    pub os: String,
    /// The architecture name, such as `arm64`.
    pub arch: String,
}

/// One file, directory or symlink in a captured tree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    /// The path, relative to the tree's root.
    pub rel_path: RelPath,
    /// What kind of entry it is, with the bytes when it is a file.
    pub kind: EntryKind,
    /// Permission bits; only the low nine exist.
    pub mode: Mode,
    /// Modification time in nanoseconds since the Unix epoch.
    pub mtime_ns: u64,
}

/// The permission bits and modification time of one path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PathMeta {
    /// Permission bits; only the low nine exist.
    pub mode: Mode,
    /// Modification time in nanoseconds since the Unix epoch.
    pub mtime_ns: u64,
}

/// The permission bits of a tree entry: the low nine and nothing else.
///
/// setuid, setgid and sticky never travel (ADR 0004). Capture masks them
/// before it publishes, and a manifest that carries one does not decode:
/// `Deserialize` goes through `Mode::new`. On the wire a mode is a varint,
/// the same bytes as the `u32` it replaced.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
pub struct Mode(u16);

impl Mode {
    /// Wraps permission bits; `None` when a bit above `0o777` is set.
    #[must_use]
    pub const fn new(bits: u16) -> Option<Mode> {
        if bits & !0o777 != 0 {
            None
        } else {
            Some(Mode(bits))
        }
    }

    /// Keeps the permission bits of a raw `st_mode` and drops the rest; it cannot fail.
    #[must_use]
    pub const fn from_masked(raw: u32) -> Mode {
        Mode((raw & 0o777) as u16)
    }

    /// Returns the bits.
    #[must_use]
    pub const fn bits(self) -> u16 {
        self.0
    }

    /// True when the owner may execute: the one permission bit a git tree
    /// records, as mode `100755` in place of `100644`.
    #[must_use]
    pub const fn owner_executable(self) -> bool {
        self.0 & 0o100 != 0
    }
}

impl fmt::Debug for Mode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Mode(0o{:03o})", self.0)
    }
}

impl<'de> Deserialize<'de> for Mode {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let bits = u16::deserialize(deserializer)?;
        Mode::new(bits).ok_or_else(|| serde::de::Error::custom("mode bits above 0o777"))
    }
}

/// What an adapter's `capture` produced, as paths and hashes only.
///
/// Paths are relative to the state root the adapter declared. The bytes live
/// in the store under their chunk ids; this type never holds them, and the
/// core never reads what is inside (ADR 0006).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct HarnessState {
    /// The captured files, directories and links.
    pub entries: Vec<Entry>,
    /// The mode and mtime of the state root itself; `None` when no
    /// directory was captured, and in a format version 2 manifest.
    pub root: Option<PathMeta>,
}

/// The kind of a tree entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum EntryKind {
    /// A regular file.
    File {
        /// Byte length of the file.
        size: u64,
        /// The objects that hold the file's bytes, in order.
        chunks: Vec<ChunkId>,
    },
    /// A directory.
    Dir,
    /// A symbolic link written verbatim; restore never writes through it.
    Symlink {
        /// The unparsed link target.
        target: String,
    },
}

/// One cache path and whether the bytes under it were carried.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheEntry {
    /// The cache path, relative to the root.
    pub path: RelPath,
    /// Which class the policy gave it.
    pub class: CacheClass,
    /// Whether and how far the bytes under the path travel.
    pub carry: CarryState,
    /// The exact strings the source measured; the target compares before trusting the bytes.
    pub key: CarryKey,
    /// What makes the path again on a node that does not write the bytes,
    /// as the capturing node's detection saw it (ADR 0012).
    pub remake: Remake,
    /// How many native addon files (`*.node`) lie under the path. Such a
    /// file loads only under the Node ABI it was built for, so a tree that
    /// holds one is not pure JavaScript.
    pub native_files: u64,
}

/// What makes a cache path again on a node that does not write its bytes (ADR 0012).
///
/// The capturing node records it, because only that node ran detection
/// over the workspace the bytes came from; the target reads it to tell a
/// path it can rebuild from one it would lose.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Remake {
    /// Setup steps of the job's spec fill the path from a lockfile.
    Setup {
        /// The steps, in the spec's order; never empty.
        steps: Vec<SetupStep>,
        /// Whether the path held, at capture, the record materialize
        /// writes once these steps exit 0 for the files they read then
        /// (`fabric_env::materialize::SENTINEL`). Without it a target that
        /// writes the bytes runs the steps again before it resumes, so the
        /// bytes alone do not stand in for them.
        installed: bool,
    },
    /// The next build or tool run makes it again; no setup step does.
    NextBuild,
    /// Nothing does: a dependency tree with no lockfile, or a cache the
    /// user declared that no setup step fills. It is the user's own files.
    Nothing,
}

/// A path whose bytes stayed on the capturing node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeftBehind {
    /// The path, relative to the root.
    pub path: RelPath,
    /// Why it stayed.
    pub reason: LeaveReason,
}

/// Why a path's bytes stayed on the capturing node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LeaveReason {
    /// It matches a secret pattern; secrets never travel (ADR 0004).
    Secret,
    /// It matches a pattern in `.fabricignore`.
    Excluded,
}

/// How much of a cache path travels with the snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CarryState {
    /// Every byte under the path travels.
    Carried,
    /// The bytes travel but the secret policy denied something under the path; materialize treats it as missing.
    Partial,
    /// Nothing under the path travels: the target cannot use the bytes or the user excluded them.
    NotCarried,
}

/// The class of an ignored cache path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CacheClass {
    /// A dependency directory the environment spec names.
    Deps,
    /// A build output directory the environment spec names.
    Build,
    /// A known tool cache; dropping it costs only time.
    ToolCache,
}

/// The exact strings a cache depends on (ADR 0012).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CarryKey {
    /// A `node_modules` tree.
    Node {
        /// The Node major version, such as `22`.
        node_major: String,
        /// The package manager name, such as `pnpm`.
        package_manager: String,
        /// The package manager major version.
        pm_major: String,
        /// The pnpm store path, when the manager is pnpm.
        pnpm_store_path: Option<String>,
    },
    /// A Cargo `target/` directory.
    Rust {
        /// The whole output of `rustc -vV`.
        rustc_vv: String,
        /// The `CARGO_HOME` path.
        cargo_home: AbsPath,
    },
    /// A Python virtual environment.
    Python {
        /// The interpreter's version string.
        python_version: String,
        /// The interpreter's home path.
        python_home: AbsPath,
    },
    /// Any other ecosystem.
    Other {
        /// The tool's name.
        tool: String,
        /// The tool's version string.
        version: String,
    },
    /// The source measured nothing; `matches` never accepts it, even against itself.
    Unmeasured,
}

impl CarryKey {
    /// True when bytes measured under `self` may be used on a node that measured `target` (ADR 0012).
    ///
    /// The keys must be equal and neither may be `Unmeasured`. A caller
    /// deciding the carry question, such as the `carry` closure it hands to
    /// restore, uses this; `==` is plain equality and says `Unmeasured`
    /// equals itself.
    #[must_use]
    pub fn matches(&self, target: &CarryKey) -> bool {
        !matches!(self, CarryKey::Unmeasured)
            && !matches!(target, CarryKey::Unmeasured)
            && self == target
    }
}

/// Git state carried by commits and refs, never by `.git` files.
///
/// Every name in it is a parsed type from `crate::git`, so a manifest from a
/// peer cannot hold a config key outside the allowlist, a ref name git would
/// refuse, or a value that reads as an option on a command line; `validate`
/// adds that a remote URL carries no credential and that every object id has
/// the same width, one object format for the whole repository.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitState {
    /// The objects of the git bundle, full or incremental.
    pub bundle: Vec<ChunkId>,
    /// The snapshot whose refs this bundle excludes; `None` means full.
    pub bundle_base: Option<SnapshotId>,
    /// Every ref name and object id at capture time but the symbolic
    /// refs; sorted by name.
    pub refs: Vec<(RefName, GitOid)>,
    /// Every symbolic ref, such as `refs/remotes/origin/HEAD`, with the ref
    /// it points at, which `refs` sets; sorted by name. A symbolic ref
    /// whose target is not a ref of `refs` is in `refs` by its id instead.
    /// Empty in a format version 2 manifest, which recorded each by its id.
    pub symbolic_refs: Vec<(RefName, RefName)>,
    /// What `HEAD` pointed at.
    pub head: GitHead,
    /// Commit `I`: its tree is the index at capture time.
    pub index_commit: GitOid,
    /// Commit `W`: its tree is the working tree at capture time.
    pub worktree_commit: GitOid,
    /// Modification time in nanoseconds for every path in `W`; sorted by path.
    pub worktree_mtimes: Vec<(RelPath, u64)>,
    /// The permission bits of every regular file in `W`, each a path of
    /// `worktree_mtimes`; sorted by path. A tree records only `100644` or
    /// `100755`, so without these a file kept at 0600 would come back
    /// readable by others. The owner execute bit agrees with the tree.
    /// Empty in a format version 2 manifest, whose files restore with
    /// 0644 or 0755 as the tree says.
    pub worktree_modes: Vec<(RelPath, Mode)>,
    /// The allowlisted projection of the repository config, never the file;
    /// sorted by key. A key git holds more than once, such as two
    /// `remote.origin.fetch` refspecs, has one entry per value, in the order
    /// git lists them, since that order can matter (git fetches from the
    /// first `remote.<n>.url`).
    pub config: Vec<(GitConfigKey, GitConfigValue)>,
    /// The objects of `.git/info/exclude`, if present.
    pub exclude: Option<Vec<ChunkId>>,
}

/// What `HEAD` pointed at when the snapshot was taken.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum GitHead {
    /// A branch name, possibly unborn.
    Branch(BranchName),
    /// A detached commit id.
    Detached(GitOid),
}

/// Returns the index of the first key that is not strictly after the one
/// before it, which also finds a repeated key.
pub(crate) fn first_out_of_order<K: Ord>(keys: impl Iterator<Item = K>) -> Option<usize> {
    let mut previous: Option<K> = None;
    for (index, key) in keys.enumerate() {
        if previous.as_ref().is_some_and(|p| *p >= key) {
            return Some(index);
        }
        previous = Some(key);
    }
    None
}

/// Checks that `keys` rise strictly.
fn check_sorted<K: Ord>(
    list: &'static str,
    keys: impl Iterator<Item = K>,
) -> Result<(), ManifestError> {
    match first_out_of_order(keys) {
        Some(index) => Err(ManifestError::OutOfOrder { list, index }),
        None => Ok(()),
    }
}

/// Returns the proper ancestors of a relative path, shortest first: `a` and `a/b` for `a/b/c`.
fn ancestors(path: &str) -> impl Iterator<Item = &str> {
    path.match_indices('/').map(move |(i, _)| &path[..i])
}

fn check_tree(list: &'static str, entries: &[Entry]) -> Result<(), ManifestError> {
    check_sorted(list, entries.iter().map(|e| &e.rel_path))?;
    let mut non_dirs = HashSet::new();
    let mut previous_parent = None;
    for (index, entry) in entries.iter().enumerate() {
        let path = entry.rel_path.as_str();
        // Siblings share all ancestors. Strict ordering means no ancestor
        // can appear after the first sibling, even with implicit parents.
        let parent = path.rsplit_once('/').map(|(dir, _)| dir);
        if parent != previous_parent && ancestors(path).any(|a| non_dirs.contains(a)) {
            return Err(ManifestError::UnderNonDir { index });
        }
        previous_parent = parent;
        if !matches!(entry.kind, EntryKind::Dir) {
            non_dirs.insert(path);
        }
    }
    Ok(())
}

/// Checks that restore can write `files` after the working-tree commit `W`.
///
/// Restore checks out `W`, whose paths `worktree_mtimes` lists, and then
/// creates `files` exclusively. A shared path never restores, nor does a
/// `files` entry below a `W` path, which is a file, a symlink or a
/// submodule, nor a `files` file or symlink above a `W` path, where `W`
/// already made a directory. Both lists are sorted by path, so each
/// ancestor is one binary search.
fn check_trees_apart(files: &[Entry], worktree: &[(RelPath, u64)]) -> Result<(), ManifestError> {
    let in_worktree = |path: &str| {
        worktree
            .binary_search_by(|(p, _)| p.as_str().cmp(path))
            .ok()
    };
    for entry in files {
        let path = entry.rel_path.as_str();
        if in_worktree(path).is_some() {
            return Err(ManifestError::InBothTrees {
                path: entry.rel_path.clone(),
            });
        }
        if let Some(index) = ancestors(path).find_map(in_worktree) {
            return Err(ManifestError::TreesNest {
                files: entry.rel_path.clone(),
                worktree: worktree[index].0.clone(),
            });
        }
    }
    for (path, _) in worktree {
        let above = ancestors(path.as_str()).find_map(|a| {
            files
                .binary_search_by(|e| e.rel_path.as_str().cmp(a))
                .ok()
                .filter(|&i| !matches!(files[i].kind, EntryKind::Dir))
        });
        if let Some(index) = above {
            return Err(ManifestError::TreesNest {
                files: files[index].rel_path.clone(),
                worktree: path.clone(),
            });
        }
    }
    Ok(())
}

/// Checks that each symbolic ref of `git` points at a ref `refs` sets and
/// has a name of its own. Restore writes `refs` first and then points each
/// symbolic ref at its target, so the bundle holds what every one reaches.
/// Both lists are sorted by name, so each check is one binary search.
fn check_symbolic_refs(git: &GitState) -> Result<(), ManifestError> {
    let in_refs = |name: &RefName| git.refs.binary_search_by(|(n, _)| n.cmp(name)).is_ok();
    for (name, target) in &git.symbolic_refs {
        if in_refs(name) {
            return Err(ManifestError::SymbolicRefIsRef { name: name.clone() });
        }
        if !in_refs(target) {
            return Err(ManifestError::SymbolicRefTargetMissing {
                name: name.clone(),
                target: target.clone(),
            });
        }
    }
    Ok(())
}

/// Checks that a manifest with no `root_meta`, which encodes as format
/// version 2, holds nothing that version has no field for.
fn check_version2(manifest: &SnapshotManifest) -> Result<(), ManifestError> {
    let field = if manifest.harness_state.root.is_some() {
        Some("harness_state.root")
    } else {
        manifest.git.as_ref().and_then(|git| {
            if !git.symbolic_refs.is_empty() {
                Some("symbolic_refs")
            } else if !git.worktree_modes.is_empty() {
                Some("worktree_modes")
            } else {
                None
            }
        })
    };
    match field {
        Some(field) => Err(ManifestError::NotInVersion2 { field }),
        None => Ok(()),
    }
}

impl SnapshotManifest {
    /// Checks the manifest's own rules.
    pub fn validate(&self) -> Result<(), ManifestError> {
        if self.root_meta.is_none() {
            check_version2(self)?;
        }
        check_tree("files", &self.files)?;
        check_tree("harness_state", &self.harness_state.entries)?;
        check_sorted("caches", self.caches.iter().map(|c| &c.path))?;
        for (index, cache) in self.caches.iter().enumerate() {
            if matches!(&cache.remake, Remake::Setup { steps, .. } if steps.is_empty()) {
                return Err(ManifestError::EmptyRemake { index });
            }
        }
        check_sorted("left_behind", self.left_behind.iter().map(|l| &l.path))?;
        if let Some(git) = &self.git {
            check_sorted("refs", git.refs.iter().map(|(name, _)| name))?;
            check_sorted("symbolic_refs", git.symbolic_refs.iter().map(|(n, _)| n))?;
            check_symbolic_refs(git)?;
            check_sorted(
                "worktree_mtimes",
                git.worktree_mtimes.iter().map(|(p, _)| p),
            )?;
            check_sorted("worktree_modes", git.worktree_modes.iter().map(|(p, _)| p))?;
            for (path, _) in &git.worktree_modes {
                if git
                    .worktree_mtimes
                    .binary_search_by(|(p, _)| p.cmp(path))
                    .is_err()
                {
                    return Err(ManifestError::ModeOutsideWorktree { path: path.clone() });
                }
            }
            if let Some(index) = git.config.windows(2).position(|w| w[0].0 > w[1].0) {
                return Err(ManifestError::OutOfOrder {
                    list: "config",
                    index: index + 1,
                });
            }
            // SHA-1 and SHA-256 repositories do not interoperate, so a state
            // that mixes the two widths cannot be restored into any one repository.
            let sha256 = git.index_commit.is_sha256();
            let detached = match &git.head {
                GitHead::Detached(oid) => Some(oid),
                GitHead::Branch(_) => None,
            };
            let mixed = std::iter::once(&git.worktree_commit)
                .chain(detached)
                .chain(git.refs.iter().map(|(_, oid)| oid))
                .any(|oid| oid.is_sha256() != sha256);
            if mixed {
                return Err(ManifestError::MixedObjectFormat);
            }
            check_trees_apart(&self.files, &git.worktree_mtimes)?;
            // ADR 0004 strips credentials at capture; the receiving node holds
            // the same line, or a token in remote.origin.url would be written
            // into every target's .git/config.
            for (index, (key, value)) in git.config.iter().enumerate() {
                if key.is_remote_url() && value.has_credential() {
                    return Err(ManifestError::SecretInConfig { index });
                }
            }
        }
        Ok(())
    }

    /// The format version `encode` writes: `MANIFEST_VERSION`, or
    /// `LEGACY_MANIFEST_VERSION` for a manifest with no `root_meta`.
    #[must_use]
    pub const fn version(&self) -> u16 {
        if self.root_meta.is_some() {
            MANIFEST_VERSION
        } else {
            LEGACY_MANIFEST_VERSION
        }
    }

    /// Returns the canonical bytes of a valid manifest: the version, then the fields.
    ///
    /// A manifest with no `root_meta` is written as format version 2, so
    /// one decoded from version 2 bytes encodes to those bytes again.
    pub fn encode(&self) -> Result<Vec<u8>, ManifestError> {
        self.validate()?;
        if self.root_meta.is_some() {
            Ok(codec::encode_versioned(MANIFEST_VERSION, self)?)
        } else {
            let legacy = v2::Manifest::from(self.clone());
            Ok(codec::encode_versioned(LEGACY_MANIFEST_VERSION, &legacy)?)
        }
    }

    /// Decodes bytes under the size bound, refusing versions but 3 and 2, and checks the result.
    pub fn decode(bytes: &[u8]) -> Result<Self, ManifestError> {
        if bytes.len() > MAX_MANIFEST_LEN {
            return Err(ManifestError::TooLarge { len: bytes.len() });
        }
        let manifest = match codec::decode_versioned::<SnapshotManifest>(bytes, MANIFEST_VERSION) {
            Ok(manifest) if manifest.root_meta.is_none() => {
                return Err(ManifestError::MissingRootMeta);
            }
            Ok(manifest) => manifest,
            Err(VersionedError::UnknownVersion(LEGACY_MANIFEST_VERSION)) => {
                codec::decode_versioned::<v2::Manifest>(bytes, LEGACY_MANIFEST_VERSION)?.into()
            }
            Err(e) => return Err(e.into()),
        };
        manifest.validate()?;
        Ok(manifest)
    }

    /// Returns the snapshot's identity: blake3 of its canonical bytes.
    pub fn id(&self) -> Result<SnapshotId, ManifestError> {
        Ok(SnapshotId::of(&self.encode()?))
    }
}

/// The wire form of format version 2: the version 3 types without the
/// fields version 3 added, in the same order. Version 2 bytes decode into
/// it and convert to a `SnapshotManifest` with no `root_meta`, and a
/// manifest with no `root_meta` converts back, so the bytes, and the id,
/// come back the same.
mod v2 {
    use serde::{Deserialize, Serialize};

    use super::{CacheEntry, Entry, GitHead, LeftBehind, Platform};
    use crate::git::{GitConfigKey, GitConfigValue, GitOid, RefName};
    use crate::id::{ChunkId, EnvSpecId, JobId, NodeId, SnapshotId};
    use crate::path::{AbsPath, RelPath};

    #[derive(Serialize, Deserialize)]
    pub(super) struct Manifest {
        job_id: JobId,
        root: AbsPath,
        parent: Option<SnapshotId>,
        created_at: u64,
        created_by: NodeId,
        platform: Platform,
        git: Option<GitState>,
        files: Vec<Entry>,
        harness_state: HarnessState,
        env_spec: Option<EnvSpecId>,
        caches: Vec<CacheEntry>,
        left_behind: Vec<LeftBehind>,
    }

    #[derive(Serialize, Deserialize)]
    struct HarnessState {
        entries: Vec<Entry>,
    }

    #[derive(Serialize, Deserialize)]
    struct GitState {
        bundle: Vec<ChunkId>,
        bundle_base: Option<SnapshotId>,
        refs: Vec<(RefName, GitOid)>,
        head: GitHead,
        index_commit: GitOid,
        worktree_commit: GitOid,
        worktree_mtimes: Vec<(RelPath, u64)>,
        config: Vec<(GitConfigKey, GitConfigValue)>,
        exclude: Option<Vec<ChunkId>>,
    }

    impl From<Manifest> for super::SnapshotManifest {
        fn from(m: Manifest) -> Self {
            super::SnapshotManifest {
                job_id: m.job_id,
                root: m.root,
                root_meta: None,
                parent: m.parent,
                created_at: m.created_at,
                created_by: m.created_by,
                platform: m.platform,
                git: m.git.map(|g| super::GitState {
                    bundle: g.bundle,
                    bundle_base: g.bundle_base,
                    refs: g.refs,
                    symbolic_refs: Vec::new(),
                    head: g.head,
                    index_commit: g.index_commit,
                    worktree_commit: g.worktree_commit,
                    worktree_mtimes: g.worktree_mtimes,
                    worktree_modes: Vec::new(),
                    config: g.config,
                    exclude: g.exclude,
                }),
                files: m.files,
                harness_state: super::HarnessState {
                    entries: m.harness_state.entries,
                    root: None,
                },
                env_spec: m.env_spec,
                caches: m.caches,
                left_behind: m.left_behind,
            }
        }
    }

    /// Drops the version 3 fields; `check_version2` has seen they are empty.
    impl From<super::SnapshotManifest> for Manifest {
        fn from(m: super::SnapshotManifest) -> Self {
            Manifest {
                job_id: m.job_id,
                root: m.root,
                parent: m.parent,
                created_at: m.created_at,
                created_by: m.created_by,
                platform: m.platform,
                git: m.git.map(|g| GitState {
                    bundle: g.bundle,
                    bundle_base: g.bundle_base,
                    refs: g.refs,
                    head: g.head,
                    index_commit: g.index_commit,
                    worktree_commit: g.worktree_commit,
                    worktree_mtimes: g.worktree_mtimes,
                    config: g.config,
                    exclude: g.exclude,
                }),
                files: m.files,
                harness_state: HarnessState {
                    entries: m.harness_state.entries,
                },
                env_spec: m.env_spec,
                caches: m.caches,
                left_behind: m.left_behind,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn from_masked_keeps_only_the_permission_bits() {
        assert_eq!(Mode::from_masked(0o100_755).bits(), 0o755);
        assert_eq!(Mode::from_masked(0o4777).bits(), 0o777);
    }

    #[test]
    fn an_unmeasured_key_matches_nothing_and_equal_keys_match() {
        let npm = CarryKey::Other {
            tool: "npm".to_owned(),
            version: "10".to_owned(),
        };
        assert!(npm.matches(&npm.clone()));
        assert!(!CarryKey::Unmeasured.matches(&CarryKey::Unmeasured));
        assert!(!CarryKey::Unmeasured.matches(&npm));
        assert!(!npm.matches(&CarryKey::Unmeasured));
    }
}
