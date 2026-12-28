//! A plain snapshot made from a list of files, most of which the store holds.
//!
//! Invariant: the snapshot is the one [`super::capture`] would make of a
//! directory with every listed file in it, apart from times. A listed file
//! is known by the blake3 of its bytes, never by its name. One the base
//! snapshot does not hold is read from the directory and hashed here. What
//! cannot be shown to match is refused, and the caller copies every file.
//!
//! The list is `.fabric/list` under the directory, which no project file can
//! be: staging leaves out every path with a `.fabric` component. The mode of
//! `.fabric` is the one the caller gives a new directory.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;
use std::fs;
use std::io::{self, Read};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::Path;

use fabric_core::id::{ChunkId, SnapshotId};
use fabric_core::path::{AbsPath, RelPath};
use fabric_core::snapshot::{
    CacheEntry, CarryState, Entry, EntryKind, HarnessState, Mode, Platform, SnapshotManifest,
};

use super::{
    CaptureError, CaptureRequest, Found, add_parents, io_err, is_native_addon, root_meta,
    store_listed,
};
use crate::store::{Store, StoreError};
use crate::writer::TreeWriter;

const DIRECTORY: &str = ".fabric";
const LIST: &str = ".fabric/list";
/// The longest list that is written or read.
const MAX_LIST: u64 = 32 << 20;

/// Why no snapshot was made from a list. The caller can still copy every file.
#[derive(Debug, thiserror::Error)]
pub enum ListedError {
    /// The list, or the snapshot it builds on, is not one to use here.
    #[error("{0}")]
    Unusable(&'static str),
    /// A file could not be read or stored.
    #[error(transparent)]
    Capture(#[from] CaptureError),
    /// The store refused the snapshot or misses an object of it.
    #[error(transparent)]
    Store(#[from] StoreError),
}

struct Listed {
    path: RelPath,
    executable: bool,
    content: ChunkId,
}

/// Writes the list of `files` under `root`: path, whether it is executable,
/// and the blake3 of its bytes.
pub fn write_list<'a>(
    root: &Path,
    files: impl IntoIterator<Item = (&'a str, bool, &'a str)>,
) -> io::Result<()> {
    let mut list = String::new();
    for (path, executable, content) in files {
        let mark = if executable { 'x' } else { '-' };
        let _ = writeln!(list, "{content} {mark} {path}");
    }
    if list.len() as u64 > MAX_LIST {
        return Err(io::Error::other("the list of files is too long"));
    }
    fs::DirBuilder::new()
        .mode(0o755)
        .create(root.join(DIRECTORY))?;
    fs::write(root.join(LIST), list)
}

/// Reads the list as staging reads a project file: no link at any step, and a
/// regular file only.
fn read_list(root: &Path) -> Result<(Vec<Listed>, Mode), ListedError> {
    let bad = |_| ListedError::Unusable("the list of files cannot be read");
    let list = RelPath::parse(LIST).map_err(|_| ListedError::Unusable("no list of files"))?;
    let file = TreeWriter::open(root)
        .and_then(|tree| tree.open_file(&list))
        .map_err(|_| ListedError::Unusable("no list of files"))?;
    let mut text = String::new();
    file.take(MAX_LIST + 1)
        .read_to_string(&mut text)
        .map_err(bad)?;
    if text.len() as u64 > MAX_LIST {
        return Err(ListedError::Unusable("the list of files is too long"));
    }
    let directory = fs::symlink_metadata(root.join(DIRECTORY)).map_err(bad)?;
    let files = text.lines().map(parse).collect::<Option<Vec<_>>>();
    let files = files.ok_or(ListedError::Unusable("the list of files is damaged"))?;
    Ok((files, Mode::from_masked(directory.mode())))
}

fn parse(line: &str) -> Option<Listed> {
    let (content, rest) = line.split_once(' ')?;
    let (mark, path) = rest.split_once(' ')?;
    Some(Listed {
        path: RelPath::parse(path).ok()?,
        executable: match mark {
            "x" => true,
            "-" => false,
            _ => return None,
        },
        content: content.parse().ok()?,
    })
}

/// Publishes the snapshot of the files listed under `req.root`, or returns
/// `base` when it is that snapshot already. `base` must be a snapshot this
/// function or a plain [`super::capture`] made on this node.
pub fn import_listed(
    store: &mut Store,
    req: &CaptureRequest<'_>,
    base: SnapshotId,
) -> Result<SnapshotId, ListedError> {
    let (listed, directory) = read_list(req.root)?;
    let held = store.manifest(base)?;
    let mut manifest = SnapshotManifest {
        job_id: req.job_id,
        root: (req.root.to_str())
            .and_then(|text| AbsPath::parse(text).ok())
            .ok_or(ListedError::Unusable("not a normalized UTF-8 path"))?,
        root_meta: Some(root_meta(req.root)?),
        parent: None,
        created_at: req.created_at,
        created_by: req.created_by,
        platform: Platform {
            os: std::env::consts::OS.to_owned(),
            arch: std::env::consts::ARCH.to_owned(),
        },
        git: None,
        files: Vec::new(),
        harness_state: HarnessState::default(),
        env_spec: None,
        caches: cache_rows(req, &listed)?,
        left_behind: Vec::new(),
    };
    if !same_but_files(&manifest, &held) {
        return Err(ListedError::Unusable(
            "the last snapshot is of another kind",
        ));
    }
    manifest.files = entries(store, req, &listed, directory, &held)?;
    let same = manifest.caches == held.caches
        && manifest.files.len() == held.files.len()
        && manifest.files.iter().zip(&held.files).all(|(new, old)| {
            new.rel_path == old.rel_path && new.kind == old.kind && new.mode == old.mode
        });
    if same {
        store.still_held(base, &held)?;
        return Ok(base);
    }
    Ok(store.publish_over(&manifest, Some(base))?)
}

/// Whether nothing but files, caches, times and names of origin tells `new` from `held`.
fn same_but_files(new: &SnapshotManifest, held: &SnapshotManifest) -> bool {
    let mode = |of: &SnapshotManifest| of.root_meta.as_ref().map(|meta| meta.mode);
    held.git.is_none()
        && held.parent.is_none()
        && held.env_spec.is_none()
        && held.left_behind.is_empty()
        && held.harness_state == new.harness_state
        && held.created_by == new.created_by
        && held.platform == new.platform
        && mode(held) == mode(new)
}

/// Judges every listed path as capture does. A file this node's policy keeps
/// back is one the caller's did not, so capture itself has to see the files.
fn cache_rows(req: &CaptureRequest<'_>, listed: &[Listed]) -> Result<Vec<CacheEntry>, ListedError> {
    let mut names: HashSet<&str> = HashSet::with_capacity(listed.len() * 2);
    for file in listed {
        let mut path = file.path.as_str();
        while names.insert(path) {
            let Some((parent, _)) = path.rsplit_once('/') else {
                break;
            };
            path = parent;
        }
    }
    let mut markers = |dir: &str, name: &str| match dir {
        "" => names.contains(name),
        _ => names.contains(format!("{dir}/{name}").as_str()),
    };
    let mut caches = BTreeMap::new();
    for file in listed {
        let class = req.policy.classify(&file.path, &mut markers);
        if !class.carried() {
            return Err(ListedError::Unusable("this node keeps a listed file back"));
        }
        if let Some(root) = class.cache_root() {
            let row = caches
                .entry(root.path.clone())
                .or_insert_with(|| CacheEntry {
                    path: root.path.clone(),
                    class: root.class,
                    carry: CarryState::Carried,
                    key: req.carry_keys.key(root.class, &root.path),
                    remake: req.carry_keys.remake(root.class, &root.path),
                    native_files: 0,
                });
            row.native_files += u64::from(is_native_addon(&file.path));
        }
    }
    Ok(caches.into_values().collect())
}

fn entries(
    store: &Store,
    req: &CaptureRequest<'_>,
    listed: &[Listed],
    directory: Mode,
    base: &SnapshotManifest,
) -> Result<Vec<Entry>, ListedError> {
    let held: HashMap<ChunkId, &EntryKind> = base
        .files
        .iter()
        .filter_map(|entry| match &entry.kind {
            EntryKind::File { chunks, .. } => match chunks[..] {
                // The ID of an object is the blake3 of its bytes, so a file
                // of one object has its own digest for a name.
                [content] => Some((content, &entry.kind)),
                _ => None,
            },
            _ => None,
        })
        .collect();
    let mtime_ns = req.created_at.saturating_mul(1_000_000);
    let mut dirs = BTreeSet::new();
    let mut entries = Vec::with_capacity(base.files.len());
    for file in listed {
        let kind = match held.get(&file.content) {
            Some(kind) => (*kind).clone(),
            None => store_file(store, req.root, file)?,
        };
        add_parents(&file.path, &mut dirs);
        entries.push(Entry {
            rel_path: file.path.clone(),
            kind,
            mode: Mode::from_masked(if file.executable { 0o755 } else { 0o644 }),
            mtime_ns,
        });
    }
    entries.extend(dirs.into_iter().map(|rel_path| Entry {
        rel_path,
        kind: EntryKind::Dir,
        mode: directory,
        mtime_ns,
    }));
    entries.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    Ok(entries)
}

fn store_file(store: &Store, root: &Path, file: &Listed) -> Result<EntryKind, ListedError> {
    let full = root.join(file.path.as_str());
    let meta = fs::symlink_metadata(&full).map_err(|e| io_err(&full, e))?;
    let found = Found::new(file.path.clone(), meta)
        .ok_or(ListedError::Unusable("a listed file is not a regular file"))?;
    let stored = store_listed(store, root, &found)?;
    if matches!(stored.chunks[..], [content] if content != file.content) {
        return Err(ListedError::Unusable("a listed file has other bytes"));
    }
    Ok(EntryKind::File {
        size: stored.size,
        chunks: stored.chunks,
    })
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::{PermissionsExt, symlink};

    use fabric_core::id::{JobId, NodeId};

    use super::*;
    use crate::capture::{UnmeasuredKeys, capture};
    use crate::objects::ChunkParams;
    use crate::policy::IgnorePolicy;

    type Fallible = Result<(), Box<dyn std::error::Error>>;
    type Files<'a> = &'a [(&'a str, bool, &'a [u8])];

    struct World {
        dir: tempfile::TempDir,
        store: Store,
        policy: IgnorePolicy,
        made: usize,
    }

    impl World {
        fn new() -> World {
            let dir = tempfile::tempdir().unwrap();
            let store = Store::create(&dir.path().join("store"), ChunkParams::DEFAULT).unwrap();
            World {
                dir,
                store,
                policy: IgnorePolicy::default(),
                made: 0,
            }
        }

        fn write(&mut self, files: Files<'_>) -> std::path::PathBuf {
            self.made += 1;
            let root = self.dir.path().join(format!("tree-{}", self.made));
            fs::create_dir(&root).unwrap();
            for (path, executable, bytes) in files {
                let path = root.join(path);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(&path, bytes).unwrap();
                let mode = if *executable { 0o755 } else { 0o644 };
                fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
            }
            root
        }

        /// The snapshot of a directory that holds every file.
        fn captured(&mut self, files: Files<'_>) -> SnapshotId {
            let root = self.write(files);
            let made = capture(&self.store, &request(&self.policy, &root)).unwrap();
            self.store.publish(&made.manifest).unwrap()
        }

        /// The snapshot of a list of `files`, with only `copied` beside it.
        fn listed(
            &mut self,
            files: Files<'_>,
            copied: Files<'_>,
            base: SnapshotId,
        ) -> Result<SnapshotId, ListedError> {
            let root = self.write(copied);
            list(&root, files);
            import_listed(&mut self.store, &request(&self.policy, &root), base)
        }

        /// What a snapshot holds, apart from its times and origin.
        fn held(&self, id: SnapshotId) -> impl PartialEq + std::fmt::Debug + use<> {
            let made = self.store.manifest(id).unwrap();
            let files = made.files.into_iter().map(|e| (e.rel_path, e.kind, e.mode));
            let root = made.root_meta.map(|meta| meta.mode);
            (files.collect::<Vec<_>>(), made.caches, root)
        }
    }

    fn request<'a>(policy: &'a IgnorePolicy, root: &'a Path) -> CaptureRequest<'a> {
        CaptureRequest {
            root,
            job_id: JobId::from_bytes([1; 16]),
            created_by: NodeId::from_bytes([2; 32]),
            created_at: 1_760_000_000_000,
            parent: None,
            policy,
            carry_keys: &UnmeasuredKeys,
            harness_state: None,
            env_spec: None,
            allow_large_untracked: false,
        }
    }

    fn list(root: &Path, files: Files<'_>) {
        let digests: Vec<_> = files
            .iter()
            .map(|(.., bytes)| ChunkId::of(bytes).to_string())
            .collect();
        let rows = files.iter().zip(&digests);
        write_list(root, rows.map(|((path, x, _), d)| (*path, *x, d.as_str()))).unwrap();
    }

    const FIRST: Files<'static> = &[
        ("a/same", false, b"same"),
        ("a/edited", false, b"before"),
        ("a/deleted", false, b"deleted"),
        ("run.sh", false, b"script"),
        ("web/package.json", false, b"{}"),
        ("web/dist/app.js", false, b"built"),
        ("web/dist/addon.node", false, b"native"),
    ];

    #[test]
    fn a_list_makes_the_snapshot_that_every_file_would_make() {
        let mut world = World::new();
        let base = world.captured(FIRST);
        assert_eq!(world.listed(FIRST, &[], base).unwrap(), base);

        // The paths stay and one file has other bytes, or another mode.
        for (executable, bytes) in [(false, &b"after"[..]), (true, b"before")] {
            let mut edited = FIRST.to_vec();
            edited[1] = ("a/edited", executable, bytes);
            let made = world.listed(&edited, &edited[1..2], base).unwrap();
            let whole = world.captured(&edited);
            assert_eq!(world.held(made), world.held(whole));
        }

        let next: Files<'_> = &[
            ("a/edited", false, b"after"),
            ("a/new/moved", false, b"same"),
            ("run.sh", true, b"script"),
            ("web/package.json", false, b"{}"),
            ("web/dist/app.js", false, b"built"),
            ("web/dist/more.node", false, b"native"),
            ("web/dist/addon.node", false, b"native"),
        ];
        let made = world.listed(next, &next[..1], base).unwrap();
        let whole = world.captured(next);
        assert_eq!(world.held(made), world.held(whole));
        assert_ne!(world.held(made), world.held(base));
        // The next list builds on a snapshot that came from a list.
        assert_eq!(world.listed(next, &[], made).unwrap(), made);
    }

    #[test]
    fn a_list_that_proves_too_little_makes_no_snapshot() {
        let mut world = World::new();
        let base = world.captured(FIRST);
        let refused = |made: Result<SnapshotId, ListedError>, why: &str| {
            let error = made.unwrap_err().to_string();
            assert!(error.contains(why), "{error}");
        };
        let new: Files<'_> = &[("new", false, b"new")];
        refused(world.listed(new, &[], base), "new");
        let other: Files<'_> = &[("new", false, b"old")];
        refused(world.listed(new, other, base), "other bytes");
        let secret: Files<'_> = &[(".env", false, b"same")];
        refused(world.listed(secret, &[], base), "keeps a listed file back");
        let unknown = SnapshotId::from_bytes([9; 32]);
        refused(world.listed(FIRST, &[], unknown), &unknown.to_string());

        // Another node's snapshot, and one whose root had another mode.
        let root = world.write(FIRST);
        let made = capture(&world.store, &request(&world.policy, &root)).unwrap();
        let mut foreign = made.manifest.clone();
        foreign.created_by = NodeId::from_bytes([3; 32]);
        let mut open = made.manifest;
        open.root_meta.as_mut().unwrap().mode = Mode::from_masked(0o777);
        for other in [foreign, open] {
            let other = world.store.publish(&other).unwrap();
            refused(world.listed(FIRST, &[], other), "another kind");
        }
    }

    #[test]
    fn the_list_is_read_like_a_project_file() -> Fallible {
        let mut world = World::new();
        let base = world.captured(FIRST);
        let refused = |world: &mut World, root: &Path, why: &str| {
            let request = request(&world.policy, root);
            let error = import_listed(&mut world.store, &request, base).unwrap_err();
            assert!(error.to_string().contains(why), "{error}");
        };
        let root = world.write(&[]);
        refused(&mut world, &root, "no list");
        list(&root, FIRST);
        let (list, aside) = (root.join(LIST), root.join("aside"));
        fs::rename(&list, &aside)?;
        symlink(&aside, &list)?;
        refused(&mut world, &root, "no list");
        fs::remove_file(&list)?;
        fs::create_dir(&list)?;
        refused(&mut world, &root, "no list");
        fs::remove_dir(&list)?;
        fs::write(&list, "no digest - a\n")?;
        refused(&mut world, &root, "damaged");
        fs::File::create(&list)?.set_len(MAX_LIST + 1)?;
        refused(&mut world, &root, "too long");
        Ok(())
    }

    /// Publish finds an object that is gone, emptied or has no readable
    /// header. A snapshot that is returned again is held to that, and to the
    /// length each object was published with.
    #[test]
    fn a_damaged_object_is_found_before_its_snapshot_is_used_again() -> Fallible {
        let mut world = World::new();
        let base = world.captured(FIRST);
        let object = world.store.objects().object_path(ChunkId::of(b"same"));
        let stored = fs::read(&object)?;
        let changed: Files<'_> = &[("a/same", false, b"same"), ("b", false, b"new")];
        let mut damaged_header = stored.clone();
        damaged_header[0] ^= 1;
        for damage in [
            None,
            Some(&[][..]),
            Some(&stored[..stored.len() - 1]),
            Some(&damaged_header),
        ] {
            fs::remove_file(&object)?;
            if let Some(bytes) = damage {
                fs::write(&object, bytes)?;
            }
            assert!(world.listed(FIRST, &[], base).is_err(), "{damage:?}");
            assert!(
                world.listed(changed, &changed[1..], base).is_err(),
                "{damage:?}"
            );
            fs::write(&object, &stored)?;
            assert_eq!(world.listed(FIRST, &[], base)?, base);
        }
        Ok(())
    }
}
