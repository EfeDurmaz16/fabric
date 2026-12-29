//! What `lay_out_changed_files` writes, and each reason it must not.

use std::collections::BTreeSet;
use std::error::Error;
use std::fs;
use std::io;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};

use fabric_core::id::{ChunkId, JobId, NodeId, SnapshotId};
use fabric_store::capture::{CaptureRequest, UnmeasuredKeys, capture};
use fabric_store::changed_files::lay_out_changed_files;
use fabric_store::objects::ChunkParams;
use fabric_store::policy::IgnorePolicy;
use fabric_store::store::Store;

mod common;

type Outcome = Result<(), Box<dyn Error>>;

/// A checkout, a result beside it, and the store that captured both and
/// stays open, as in the node.
struct World {
    dir: tempfile::TempDir,
    store: Store,
}

impl World {
    fn new(source: &[(&str, &[u8])]) -> Result<Self, Box<dyn Error>> {
        let dir = tempfile::tempdir()?;
        // Files above 4 KiB are several objects, as those above 8 MiB are in
        // the store of a node.
        let params = ChunkParams::new(4096, 1024, 2048, 4096, 3)?;
        let store = Store::create(&dir.path().join("store"), params)?;
        let world = Self { dir, store };
        for side in ["checkout", "result"] {
            for (name, bytes) in source {
                world.put(side, name, bytes)?;
            }
        }
        Ok(world)
    }

    fn path(&self, side: &str, name: &str) -> PathBuf {
        self.dir.path().join(side).join(name)
    }

    fn put(&self, side: &str, name: &str, bytes: &[u8]) -> io::Result<()> {
        let path = self.path(side, name);
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        fs::write(path, bytes)
    }

    fn capture(&mut self, side: &str) -> Result<SnapshotId, Box<dyn Error>> {
        let captured = capture(
            &self.store,
            &CaptureRequest {
                root: &self.dir.path().join(side),
                job_id: JobId::from_bytes([7; 16]),
                created_by: NodeId::from_bytes([1; 32]),
                created_at: 1_760_000_000_000,
                parent: None,
                policy: &IgnorePolicy::default(),
                carry_keys: &UnmeasuredKeys,
                harness_state: None,
                env_spec: None,
                allow_large_untracked: false,
            },
        )?;
        Ok(self.store.publish(&captured.manifest)?)
    }

    fn snapshots(&mut self) -> Result<[SnapshotId; 2], Box<dyn Error>> {
        Ok([self.capture("checkout")?, self.capture("result")?])
    }

    fn lay_out(&self, snapshots: [SnapshotId; 2], changed: &[&str]) -> io::Result<Review> {
        let review = Review(tempfile::tempdir()?);
        lay_out_changed_files(
            &self.dir.path().join("store"),
            &self.dir.path().join("checkout"),
            snapshots,
            &changed.iter().copied().collect::<BTreeSet<_>>(),
            review.0.path(),
        )?;
        Ok(review)
    }
}

#[derive(Debug)]
struct Review(tempfile::TempDir);

/// Name, content and owner's executable bit of a file.
type Shown = (String, Vec<u8>, bool);

impl Review {
    fn files(&self, side: &str) -> Result<Vec<Shown>, Box<dyn Error>> {
        let root = self.0.path().join(side);
        let mut found = Vec::new();
        let mut dirs = vec![root.clone()];
        while let Some(dir) = dirs.pop() {
            for item in fs::read_dir(dir)? {
                let path = item?.path();
                if path.is_dir() {
                    dirs.push(path);
                    continue;
                }
                let name = path.strip_prefix(&root)?.to_str().ok_or("name")?;
                let executable = path.metadata()?.permissions().mode() & 0o100 != 0;
                found.push((name.to_owned(), fs::read(&path)?, executable));
            }
        }
        found.sort();
        Ok(found)
    }
}

fn mode(path: &Path, bits: u32) -> io::Result<()> {
    fs::set_permissions(path, fs::Permissions::from_mode(bits))
}

fn file(name: &str, bytes: &[u8], executable: bool) -> Shown {
    (name.to_owned(), bytes.to_owned(), executable)
}

fn large() -> Vec<u8> {
    common::pseudo_random(20_000, 1)
}

#[test]
fn only_changed_files_are_written_with_their_exact_bytes_and_modes() -> Outcome {
    let mut large = large();
    let mut world = World::new(&[
        (".fabricignore", b"excluded\n"),
        ("edited", b"old"),
        ("dir/gone", b"gone"),
        ("dir/same", b"same"),
        ("large", &large),
        ("tool", b"tool"),
    ])?;
    let before = large.clone();
    large.extend_from_slice(b"tail");
    world.put("result", "edited", b"new\0")?;
    world.put("result", "large", &large)?;
    world.put("result", "dir/deep/empty", b"")?;
    mode(&world.path("result", "tool"), 0o755)?;
    fs::remove_file(world.path("result", "dir/gone"))?;
    let snapshots = world.snapshots()?;
    let changed = ["dir/deep/empty", "dir/gone", "edited", "large", "tool"];
    let review = world.lay_out(snapshots, &changed)?;
    let rules = file(".fabricignore", b"excluded\n", false);
    let target = [
        rules.clone(),
        file("dir/gone", b"gone", false),
        file("edited", b"old", false),
        file("large", &before, false),
        file("tool", b"tool", false),
    ];
    let child = [
        rules,
        file("dir/deep/empty", b"", false),
        file("edited", b"new\0", false),
        file("large", &large, false),
        file("tool", b"tool", true),
    ];
    // A failed comparison must not print both large files.
    assert!(review.files("target")? == target, "target differs");
    assert!(review.files("child")? == child, "child differs");

    // The two comparisons must name the same files, not one more or less.
    for wrong in [&changed[1..], &[&changed[..], &["dir/same"]].concat()] {
        assert!(world.lay_out(snapshots, wrong).is_err(), "{wrong:?}");
    }
    Ok(())
}

#[test]
fn a_result_that_only_adds_files_still_shows_a_source() -> Outcome {
    let mut world = World::new(&[("a", b"a"), ("b", b"b")])?;
    world.put("result", "new", b"new")?;
    let snapshots = world.snapshots()?;
    let review = world.lay_out(snapshots, &["new"])?;
    assert_eq!(review.files("target")?, [file("a", b"a", false)]);
    assert_eq!(
        review.files("child")?,
        [file("a", b"a", false), file("new", b"new", false)]
    );
    Ok(())
}

#[test]
fn any_difference_in_an_unchanged_file_of_the_checkout_is_found() -> Outcome {
    let large = large();
    let mut world = World::new(&[
        ("dir/same", b"same"),
        ("edited", b"old"),
        ("large", &large),
        ("tool", b"tool"),
    ])?;
    world.put("result", "edited", b"new")?;
    let snapshots = world.snapshots()?;
    world.lay_out(snapshots, &["edited"])?;

    fs::create_dir(world.path("kept", ""))?;
    let spoil = |name: &str, change: &dyn Fn(&Path) -> io::Result<()>| -> io::Result<()> {
        let (path, kept) = (world.path("checkout", name), world.path("kept", "file"));
        fs::rename(&path, &kept)?;
        fs::copy(&kept, &path)?;
        change(&path)?;
        assert!(world.lay_out(snapshots, &["edited"]).is_err(), "{name}");
        fs::remove_file(&path)?;
        fs::rename(&kept, &path)
    };
    // The same size and time, as an index with assume-unchanged hides it.
    spoil("dir/same", &|path| {
        let time = path.metadata()?.modified()?;
        fs::write(path, "sAme")?;
        fs::File::options()
            .write(true)
            .open(path)?
            .set_modified(time)
    })?;
    spoil("dir/same", &|path| fs::write(path, "same and more"))?;
    // Only the last of several objects differs.
    spoil("large", &|path| {
        let mut other = large.clone();
        *other.last_mut().unwrap() ^= 1;
        fs::write(path, other)
    })?;
    spoil("tool", &|path| mode(path, 0o755))?;
    spoil("tool", &|path| {
        fs::hard_link(path, world.path("checkout", "second-name"))
    })?;
    fs::remove_file(world.path("checkout", "second-name"))?;
    // A link to the same bytes, as the file or as a directory above it.
    spoil("tool", &|path| {
        fs::write(world.path("kept", "outside"), "tool")?;
        fs::remove_file(path)?;
        symlink(world.path("kept", "outside"), path)
    })?;
    world.lay_out(snapshots, &["edited"])?;
    fs::rename(world.path("checkout", "dir"), world.path("kept", "dir"))?;
    symlink(world.path("kept", "dir"), world.path("checkout", "dir"))?;
    assert!(world.lay_out(snapshots, &["edited"]).is_err());
    Ok(())
}

#[test]
fn a_damaged_or_missing_object_is_never_written() -> Outcome {
    let mut world = World::new(&[("edited", b"old"), ("same", b"same")])?;
    world.put("result", "edited", b"new")?;
    let snapshots = world.snapshots()?;
    let manifests = snapshots.map(|id| ChunkId::from_bytes(id.to_bytes()));
    let contents = [ChunkId::of(b"old"), ChunkId::of(b"new")];
    for id in manifests.into_iter().chain(contents) {
        let path = common::object_path(&world.dir.path().join("store"), id);
        let whole = fs::read(&path)?;
        mode(&path, 0o600)?;
        let mut damaged = whole.clone();
        *damaged.last_mut().unwrap() ^= 1;
        fs::write(&path, damaged)?;
        assert!(world.lay_out(snapshots, &["edited"]).is_err());
        fs::remove_file(&path)?;
        assert!(world.lay_out(snapshots, &["edited"]).is_err());
        fs::write(&path, whole)?;
        world.lay_out(snapshots, &["edited"])?;
    }
    Ok(())
}

#[test]
fn paths_that_only_whole_trees_can_judge_are_left_to_them() -> Outcome {
    // On a disk that ignores case, these would land on `src` or `top`.
    for (new, gone) in [("Src/new", "src/main"), ("TOP", "top")] {
        let mut world = World::new(&[("src/main", b"main"), ("top", b"top"), ("z", b"z")])?;
        fs::remove_file(world.path("result", gone))?;
        let _ = fs::remove_dir(world.path("result", "src"));
        world.put("result", new, b"new")?;
        let snapshots = world.snapshots()?;
        assert!(world.lay_out(snapshots, &[new, gone]).is_err(), "{new}");
    }
    // Which other letters are the same only the disk knows.
    let mut world = World::new(&[("a", b"a")])?;
    world.put("result", "\u{fc}", b"new")?;
    let snapshots = world.snapshots()?;
    world.lay_out(snapshots, &["\u{fc}"])?;
    world.put("checkout", "\u{fc}", b"there")?;
    assert!(world.lay_out(snapshots, &["\u{fc}"]).is_err());
    // An unchanged file that no accept would take.
    for name in ["line\nbreak", "private", ".Fabric/state", "link"] {
        let mut world = World::new(&[(".fabricignore", b"private\n"), ("a", b"a")])?;
        for side in ["checkout", "result"] {
            if name == "link" {
                symlink("a", world.path(side, name))?;
            } else {
                world.put(side, name, b"same")?;
            }
        }
        world.put("result", "a", b"new")?;
        let snapshots = world.snapshots()?;
        assert!(world.lay_out(snapshots, &["a"]).is_err(), "{name}");
    }
    // Git keeps the files it tracks out of the entries.
    let mut world = World::new(&[("a", b"a")])?;
    for side in ["checkout", "result"] {
        common::TestGit::new(&world.path(side, ""), 0).run(&["init", "-q"])?;
    }
    let snapshots = world.snapshots()?;
    assert!(world.lay_out(snapshots, &[]).is_err());
    // Exclusions that the owner added after the job started.
    let mut world = World::new(&[("a", b"a"), ("b", b"b")])?;
    world.put("result", "a", b"new")?;
    let snapshots = world.snapshots()?;
    world.lay_out(snapshots, &["a"])?;
    world.put("checkout", ".fabricignore", b"b\n")?;
    assert!(world.lay_out(snapshots, &["a"]).is_err());
    Ok(())
}
