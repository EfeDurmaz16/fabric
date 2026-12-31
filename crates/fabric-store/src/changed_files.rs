//! Only the changed files of a job result, for an owner who accepts it.
//!
//! A review lays out whole trees, and nearly all of their files are equal in
//! the job's source, in its result and in the owner's checkout. This module
//! proves that they are, and writes only the others.
//!
//! Invariant: success means that every file left out holds the same bytes in
//! the source, the result and the checkout, by their hash. Anything else, a
//! damaged object as much as a real difference, is an error that says "not
//! proven". It is never a refusal: the caller then reads the whole trees.
//!
//! It takes no store lock and runs beside the node that holds it. An object
//! reaches its name whole and is never rewritten, and every read here checks
//! the bytes against the hash that names them.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::error::Error;
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use fabric_core::id::{ChunkId, SnapshotId};
use fabric_core::snapshot::{Entry, EntryKind, Mode, SnapshotManifest};

use crate::diff::workspace_entries;
use crate::objects::{ChunkParams, ObjectStore, read_siblings};
use crate::policy::{FABRICIGNORE, IgnorePolicy};
use crate::writer::TreeWriter;

type Files<'a> = BTreeMap<&'a str, &'a Entry>;

fn unproven(why: impl Into<Box<dyn Error + Send + Sync>>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, why)
}

/// Writes `target` and `child` into the empty directory `into`: the files
/// that differ between the snapshots `source` and `result` in `store`, and
/// the few unchanged ones a reader of the source cannot do without.
///
/// `changed` is what the node found to differ. Both comparisons must agree.
pub fn lay_out_changed_files(
    store: &Path,
    project: &Path,
    [source, result]: [SnapshotId; 2],
    changed: &BTreeSet<&str>,
    into: &Path,
) -> io::Result<()> {
    // Reading needs none of the parameters that new objects are written with.
    let objects = ObjectStore::new(store, ChunkParams::DEFAULT);
    let source = manifest(&objects, source)?;
    let result = manifest(&objects, result)?;
    let (before, after) = (files(&source)?, files(&result)?);
    let mut shown = before
        .keys()
        .chain(after.keys())
        .copied()
        .filter(|name| content(&before, name) != content(&after, name))
        .collect::<BTreeSet<_>>();
    if shown != *changed || respelled(project, &before, &after) {
        return Err(unproven("the changed files need the whole trees"));
    }
    prove(&objects, project, before.values().copied())?;

    // The exclusions apply to new paths, and a source is never empty.
    shown.extend(
        before
            .keys()
            .filter(|name| name.eq_ignore_ascii_case(FABRICIGNORE)),
    );
    if !shown.iter().any(|name| before.contains_key(name)) {
        shown.extend(before.keys().next());
    }
    for (side, files) in [("target", &before), ("child", &after)] {
        let root = into.join(side);
        fs::create_dir(&root)?;
        let output = TreeWriter::open(&root).map_err(unproven)?;
        let written = || shown.iter().filter_map(|name| files.get(name).copied());
        for entry in written() {
            write(&objects, &output, entry)?;
        }
        prove(&objects, &root, written())?;
    }

    // The checkout can have gained exclusions that are no part of the source.
    let source = into.join("target");
    let has_rules = |root: &Path| root.join(FABRICIGNORE).symlink_metadata().is_ok();
    if has_rules(project) != has_rules(&source) {
        return Err(unproven("the checkout has other exclusions"));
    }
    let mut policy = IgnorePolicy::default();
    policy.load_fabricignore(&source).map_err(unproven)?;
    let excluded = |entry: &&Entry| {
        let mut parts = entry.rel_path.as_str().split('/');
        parts.any(|part| part.eq_ignore_ascii_case(".fabric"))
            || policy.denies_anywhere(&entry.rel_path)
    };
    if before.values().any(excluded) {
        return Err(unproven("the source holds an excluded path"));
    }
    Ok(())
}

// Up to 8 MiB a manifest is one object, and the snapshot id is the hash of
// the same bytes. A longer one can only be put together from the catalog.
fn manifest(objects: &ObjectStore, id: SnapshotId) -> io::Result<SnapshotManifest> {
    let id = ChunkId::from_bytes(id.to_bytes());
    let manifest =
        SnapshotManifest::decode(&objects.read(id).map_err(unproven)?).map_err(unproven)?;
    if manifest.git.is_some() {
        return Err(unproven("a Git checkpoint"));
    }
    Ok(manifest)
}

// An accept takes only regular files with printable names, in the whole tree.
fn files(manifest: &SnapshotManifest) -> io::Result<Files<'_>> {
    workspace_entries(manifest)
        .filter(|entry| entry.kind != EntryKind::Dir)
        .map(|entry| {
            let name = entry.rel_path.as_str();
            let plain = matches!(entry.kind, EntryKind::File { .. });
            (plain && !name.contains(char::is_control))
                .then_some((name, entry))
                .ok_or_else(|| unproven("not only regular files with printable paths"))
        })
        .collect()
}

// Not the modification time, which no review shows.
fn content<'a>(files: &Files<'a>, name: &str) -> Option<(&'a EntryKind, Mode)> {
    files.get(name).map(|entry| (&entry.kind, entry.mode))
}

// On a disk that ignores case, a new path can name a file or a directory of
// the source by another spelling, and only whole trees show what becomes of
// it. How other letters than ASCII fold is the disk's own rule, so ask it.
fn respelled(project: &Path, before: &Files<'_>, after: &Files<'_>) -> bool {
    fn prefixes(name: &str) -> impl Iterator<Item = &str> {
        let parents = name.match_indices('/').map(|(end, _)| &name[..end]);
        parents.chain([name])
    }
    let known = before
        .keys()
        .flat_map(|name| prefixes(name))
        .collect::<HashSet<_>>();
    let folded = known
        .iter()
        .map(|path| path.to_ascii_lowercase())
        .collect::<HashSet<_>>();
    let there = |path: &str| {
        let found = project.join(path).symlink_metadata();
        !found.is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
    };
    after
        .keys()
        .flat_map(|name| prefixes(name))
        .filter(|path| !known.contains(path))
        .any(|path| folded.contains(&path.to_ascii_lowercase()) || !path.is_ascii() && there(path))
}

// Reads every byte of every entry's file below `root`, on a few threads.
// Never follows a link, and never trusts a size, a time or Git's index.
fn prove<'a>(
    objects: &ObjectStore,
    root: &Path,
    entries: impl Iterator<Item = &'a Entry>,
) -> io::Result<()> {
    let tree = TreeWriter::open(root).map_err(unproven)?;
    let entries = entries.collect::<Vec<_>>();
    let blocks = entries.chunks(64).collect::<Vec<_>>();
    read_siblings(&blocks, |block| {
        let mut bytes = Vec::new();
        block
            .iter()
            .try_for_each(|entry| same(objects, &tree, entry, &mut bytes))
    })
    .into_iter()
    .collect()
}

fn same(
    objects: &ObjectStore,
    tree: &TreeWriter,
    entry: &Entry,
    bytes: &mut Vec<u8>,
) -> io::Result<()> {
    let EntryKind::File { size, chunks } = &entry.kind else {
        return Err(unproven("not a file"));
    };
    let mut file = tree.open_file(&entry.rel_path).map_err(unproven)?;
    let meta = file.metadata()?;
    let mut equal = meta.nlink() == 1
        && meta.len() == *size
        && (meta.mode() & 0o100 != 0) == entry.mode.owner_executable();
    for &id in chunks {
        let len = match chunks.len() {
            1 => *size,
            _ => objects.content_len(id).map_err(unproven)?,
        };
        bytes.clear();
        (&file).take(len).read_to_end(bytes)?;
        equal = equal && ChunkId::of(bytes) == id;
    }
    if !equal || file.read(&mut [0])? != 0 {
        return Err(unproven(format!(
            "{} differs from the source",
            entry.rel_path
        )));
    }
    Ok(())
}

fn write(objects: &ObjectStore, output: &TreeWriter, entry: &Entry) -> io::Result<()> {
    let EntryKind::File { chunks, .. } = &entry.kind else {
        return Err(unproven("not a file"));
    };
    let mode = Mode::from_masked(if entry.mode.owner_executable() {
        0o700
    } else {
        0o600
    });
    let mut file = output
        .create_file(&entry.rel_path, mode)
        .map_err(unproven)?;
    for &id in chunks {
        file.write_all(&objects.read(id).map_err(unproven)?)?;
    }
    Ok(())
}
