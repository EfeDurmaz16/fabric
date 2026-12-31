//! Writes the regular files of a tree, on a few threads when there are many.
//!
//! Invariant: on one volume, at most [`HELPERS`] threads of this process
//! help the ones that call a restore, and at most [`TURNS`] of all these
//! threads create files at one time, whatever the number of restores.
//! Threads that create files on APFS wait for each other in the kernel, so
//! more of them finish later, not sooner. The bytes of a large file need no
//! turn: there the time goes to decoding and checking them. A turn is short
//! and the line is first come, first served, so a small tree does not wait
//! for a large one. A volume that stops answering, such as a network volume
//! that lost its server, keeps its own turns and nobody else's.
//!
//! A failed write ends as it would with one thread: what the threads made
//! is removed and one thread writes the list again, so the error is the one
//! of the first entry that fails.

use std::collections::{BTreeMap, VecDeque};
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;

use fabric_core::snapshot::{Entry, EntryKind};

use super::{Durability, RestoreError, Written, io_err};
use crate::checkpoint;
use crate::durable;
use crate::objects::ObjectStore;
use crate::writer::{FileMaker, TreeWriter};

/// How many threads create files on a volume at one time. Linux has no such bound: on
/// btrfs, several restores at once were slower with it than without.
const TURNS: usize = if cfg!(target_os = "macos") {
    4
} else {
    usize::MAX
};

/// How many threads help the ones that call a restore on a volume.
const HELPERS: usize = 3;

/// How many files a thread takes from the list at once.
const BLOCK: usize = 16;

/// What a thread writes in one turn, in bytes, each file counted as
/// `FILE_COST` more.
const TURN: u64 = 1 << 20;
const FILE_COST: u64 = TURN / BLOCK as u64;

/// The size from which a file's bytes are written without a turn.
const LARGE: u64 = TURN / 4;

/// The line of each volume that this process restored to, by device number.
static LINES: Mutex<BTreeMap<i128, Arc<Line>>> = Mutex::new(BTreeMap::new());

fn line_of(volume: i128) -> Arc<Line> {
    let mut lines = LINES.lock().unwrap_or_else(PoisonError::into_inner);
    let line = lines.entry(volume);
    Arc::clone(line.or_insert_with(|| Arc::new(Line::new(TURNS))))
}

/// Hands out the turns.
struct Line {
    turns: usize,
    state: Mutex<State>,
}

struct State {
    taken: usize,
    helpers: usize,
    /// Not empty only while every turn is taken.
    waiting: VecDeque<Sender<()>>,
}

impl State {
    /// Passes a turn to the next in line, if somebody waits.
    fn pass(&mut self) -> bool {
        (self.waiting.pop_front()).is_some_and(|next| next.send(()).is_ok())
    }
}

impl Line {
    fn new(turns: usize) -> Line {
        Line {
            turns,
            state: Mutex::new(State {
                taken: 0,
                helpers: 0,
                waiting: VecDeque::new(),
            }),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The thread that calls a restore. It takes its turn with its first file.
    fn caller(&self) -> Worker<'_> {
        Worker {
            line: self,
            left: 0,
            helper: false,
        }
    }

    /// A helper with a turn, when nobody else needs that turn.
    fn helper(&self) -> Option<Worker<'_>> {
        let mut state = self.state();
        if state.taken >= self.turns || state.helpers >= HELPERS {
            return None;
        }
        state.taken += 1;
        state.helpers += 1;
        Some(Worker {
            line: self,
            left: TURN,
            helper: true,
        })
    }
}

/// A thread that writes files.
struct Worker<'a> {
    line: &'a Line,
    /// What is left of its turn, in bytes; zero without a turn.
    left: u64,
    helper: bool,
}

impl Worker<'_> {
    /// Waits for a turn unless this thread has one.
    fn take_turn(&mut self) {
        if self.left > 0 {
            return;
        }
        let mut state = self.line.state();
        if state.taken < self.line.turns {
            state.taken += 1;
        } else {
            let (pass, passed) = mpsc::channel();
            state.waiting.push_back(pass);
            drop(state);
            // A sender leaves the line only to send, so this does not fail.
            let _ = passed.recv();
        }
        self.left = TURN;
    }

    /// Takes `cost` off the turn. A turn that is used up goes to the next in line, or on.
    fn spend(&mut self, cost: u64) {
        if self.left > 0 {
            self.left = self.left.saturating_sub(cost);
            if self.left == 0 && !self.line.state().pass() {
                self.left = TURN;
            }
        }
    }

    /// Whether a helper takes another block. It leaves when somebody waits
    /// for a turn, and never waits in line itself: the one who waited may
    /// have taken the turn of this helper, and then nobody waits any more.
    fn goes_on(&mut self) -> bool {
        let mut state = self.line.state();
        if !state.waiting.is_empty() {
            return false;
        }
        if self.left == 0 {
            if state.taken >= self.line.turns {
                return false;
            }
            state.taken += 1;
            self.left = TURN;
        }
        true
    }

    fn end_turn(&mut self) {
        if self.left > 0 {
            self.left = 0;
            let mut state = self.line.state();
            if !state.pass() {
                state.taken -= 1;
            }
        }
    }
}

impl Drop for Worker<'_> {
    fn drop(&mut self) {
        self.end_turn();
        if self.helper {
            self.line.state().helpers -= 1;
        }
    }
}

/// What became of one block of the list.
#[derive(Default)]
struct Block {
    /// How many of its files were made, from its first one on.
    made: usize,
    bytes: u64,
    error: Option<RestoreError>,
}

fn first_error(blocks: &mut [Block]) -> Option<RestoreError> {
    blocks.iter_mut().find_map(|block| block.error.take())
}

/// Writes `files`, the entries of regular files, with their modes and
/// mtimes, and flushes each one under `PowerLoss`.
pub(super) fn write_files(
    objects: &ObjectStore,
    writer: &TreeWriter,
    files: &[&Entry],
    durability: Durability,
) -> Result<Written, RestoreError> {
    Tree {
        objects,
        writer,
        flush: durability == Durability::PowerLoss,
        line: &line_of(writer.volume()?),
    }
    .write(files)
}

/// The tree to write into and where the bytes come from.
struct Tree<'a> {
    objects: &'a ObjectStore,
    writer: &'a TreeWriter,
    flush: bool,
    line: &'a Line,
}

impl Tree<'_> {
    fn write(&self, files: &[&Entry]) -> Result<Written, RestoreError> {
        let (mut blocks, helped) = self.write_blocks(files, true);
        if helped && let Some(error) = first_error(&mut blocks) {
            for (part, block) in files.chunks(BLOCK).zip(&blocks) {
                for entry in &part[..block.made] {
                    if self.writer.remove_file(&entry.rel_path).is_err() {
                        return Err(error);
                    }
                }
            }
            (blocks, _) = self.write_blocks(files, false);
        }
        match first_error(&mut blocks) {
            Some(error) => Err(error),
            None => Ok(Written {
                files: files.len() as u64,
                bytes: blocks.iter().map(|block| block.bytes).sum(),
            }),
        }
    }

    /// Writes the list and says what became of each block, and whether a helper took part.
    ///
    /// The calling thread writes the first block alone. After each of its
    /// blocks it starts a helper when a turn is free, so a small tree starts
    /// none, and a helper leaves when somebody waits for a turn.
    fn write_blocks<'e>(&self, files: &[&'e Entry], may_help: bool) -> (Vec<Block>, bool) {
        let mut blocks = Vec::new();
        blocks.resize_with(files.len().div_ceil(BLOCK), Block::default);
        let work = Mutex::new(files.chunks(BLOCK).zip(&mut blocks).enumerate());
        let list = || work.lock().unwrap_or_else(PoisonError::into_inner);
        let failed = AtomicBool::new(false);
        let write_next = |maker: &mut FileMaker<'_, 'e>, worker: &mut Worker<'_>| {
            if failed.load(Ordering::Relaxed) {
                return false;
            }
            let Some((index, (part, block))) = list().next() else {
                return false;
            };
            self.write_block(part, maker, worker, block, index == 0);
            failed.fetch_or(block.error.is_some(), Ordering::Relaxed);
            true
        };
        let help = |mut helper: Worker<'_>| {
            let mut maker = self.writer.maker();
            while write_next(&mut maker, &mut helper) && helper.goes_on() {}
        };
        let helped = thread::scope(|scope| {
            let mut helped = false;
            let mut caller = self.line.caller();
            let mut maker = self.writer.maker();
            while write_next(&mut maker, &mut caller) {
                if may_help
                    && list().len() > 0
                    && let Some(helper) = self.line.helper()
                {
                    // A thread that does not start drops the helper, and this one goes on alone.
                    helped |= thread::Builder::new()
                        .spawn_scoped(scope, || help(helper))
                        .is_ok();
                }
            }
            helped
        });
        (blocks, helped)
    }

    /// Writes a block up to its first error.
    fn write_block<'e>(
        &self,
        files: &[&'e Entry],
        maker: &mut FileMaker<'_, 'e>,
        worker: &mut Worker<'_>,
        block: &mut Block,
        first: bool,
    ) {
        for entry in files {
            worker.take_turn();
            if let Err(error) = self.write_file(entry, maker, worker, block) {
                block.error = Some(error);
                return;
            }
            if first && block.made == 1 {
                checkpoint::reached("restore.after_first_file");
            }
        }
    }

    fn write_file<'e>(
        &self,
        entry: &'e Entry,
        maker: &mut FileMaker<'_, 'e>,
        worker: &mut Worker<'_>,
        block: &mut Block,
    ) -> Result<(), RestoreError> {
        let EntryKind::File { size, chunks } = &entry.kind else {
            return Ok(());
        };
        let io = |source| io_err(Path::new(entry.rel_path.as_str()), source);
        let mut file = maker.create_file(&entry.rel_path, entry.mode)?;
        block.made += 1;
        if *size >= LARGE {
            worker.end_turn();
        }
        let mut written = 0u64;
        for chunk in chunks {
            let bytes = self.objects.read(*chunk)?;
            file.write_all(&bytes).map_err(io)?;
            written += bytes.len() as u64;
        }
        if written != *size {
            return Err(RestoreError::SizeMismatch {
                path: entry.rel_path.clone(),
                written,
                size: *size,
            });
        }
        // The mtime goes on before the flush, so the flush carries it too.
        TreeWriter::set_file_mtime(&file, &entry.rel_path, entry.mtime_ns)?;
        if self.flush {
            // Plain fsync(2); the parent directory's F_FULLFSYNC after the
            // rename flushes the device cache once for all of them.
            durable::flush_file(&file).map_err(io)?;
        }
        worker.spend(FILE_COST + written);
        block.bytes += written;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::MetadataExt;
    use std::sync::atomic::AtomicUsize;
    use std::time::{Duration, Instant};

    use fabric_core::id::{JobId, NodeId};
    use fabric_core::path::RelPath;
    use fabric_core::snapshot::Mode;

    use super::*;
    use crate::capture::{CaptureRequest, UnmeasuredKeys, capture};
    use crate::objects::ChunkParams;
    use crate::policy::IgnorePolicy;
    use crate::restore::{RestoreRequest, Verify, restore};
    use crate::store::Store;
    use crate::writer::WriteError;

    type Fallible = Result<(), Box<dyn std::error::Error>>;

    /// A store, an empty tree and a line of its own.
    struct Fixture {
        dir: tempfile::TempDir,
        objects: ObjectStore,
        writer: TreeWriter,
        line: Line,
    }

    impl Fixture {
        fn new() -> Fixture {
            let dir = tempfile::tempdir().unwrap();
            let objects = ObjectStore::new(&dir.path().join("store"), ChunkParams::DEFAULT);
            fs::create_dir(dir.path().join("store")).unwrap();
            objects.create_dirs().unwrap();
            fs::create_dir(dir.path().join("tree")).unwrap();
            Fixture {
                writer: TreeWriter::open(&dir.path().join("tree")).unwrap(),
                line: Line::new(4),
                objects,
                dir,
            }
        }

        fn tree(&self) -> Tree<'_> {
            Tree {
                objects: &self.objects,
                writer: &self.writer,
                flush: false,
                line: &self.line,
            }
        }

        fn file(&self, path: &str, bytes: &[u8]) -> Entry {
            let stored = self.objects.put_bytes(bytes).unwrap();
            Entry {
                rel_path: RelPath::parse(path).unwrap(),
                kind: EntryKind::File {
                    size: stored.size,
                    chunks: stored.chunks,
                },
                mode: Mode::from_masked(0o644),
                mtime_ns: 1_600_000_000_000_000_000,
            }
        }

        /// `count` files in folders of five, which differ in bytes, mode and mtime.
        fn files(&self, count: usize) -> Vec<Entry> {
            (0..count)
                .map(|i| {
                    let bytes = i.to_string().repeat(i % 7);
                    let mut entry = self.file(&format!("d{:03}/f{i:03}", i / 5), bytes.as_bytes());
                    entry.mode = Mode::from_masked([0o644, 0o755, 0o400, 0o600][i % 4]);
                    entry.mtime_ns += i as u64;
                    entry
                })
                .collect()
        }

        fn read(&self, entry: &Entry) -> std::io::Result<Vec<u8>> {
            fs::read(self.dir.path().join("tree").join(entry.rel_path.as_str()))
        }

        fn counts(&self) -> (usize, usize, usize) {
            let state = self.line.state();
            (state.taken, state.helpers, state.waiting.len())
        }
    }

    #[test]
    fn helpers_write_every_file_with_its_bytes_mode_and_mtime() -> Fallible {
        let fixture = Fixture::new();
        let entries = fixture.files(400);
        let files: Vec<&Entry> = entries.iter().collect();
        let (blocks, helped) = fixture.tree().write_blocks(&files, true);
        assert!(helped, "no helper took part");
        assert_eq!(blocks.iter().map(|block| block.made).sum::<usize>(), 400);
        assert!(blocks.iter().all(|block| block.error.is_none()));
        let mut bytes = 0;
        for (i, entry) in entries.iter().enumerate() {
            let read = fixture.read(entry)?;
            assert_eq!(read, i.to_string().repeat(i % 7).as_bytes());
            bytes += read.len() as u64;
            let path = fixture.dir.path().join("tree");
            let meta = fs::metadata(path.join(entry.rel_path.as_str()))?;
            assert_eq!(meta.mode() & 0o7777, u32::from(entry.mode.bits()));
            let mtime = meta.mtime() * 1_000_000_000 + meta.mtime_nsec();
            assert_eq!(u64::try_from(mtime)?, entry.mtime_ns);
        }
        assert_eq!(blocks.iter().map(|block| block.bytes).sum::<u64>(), bytes);
        assert_eq!(fixture.counts(), (0, 0, 0));
        Ok(())
    }

    /// Two names that a case-folding volume holds as one fail at the second
    /// one in the manifest's order, whichever a thread wrote first. The same
    /// name twice does this on every volume.
    #[test]
    fn a_failed_write_ends_as_with_one_thread() -> Fallible {
        let fixture = Fixture::new();
        let mut entries = fixture.files(160);
        // The last of the second block and the first of the third.
        entries[31] = fixture.file("same", b"first");
        entries[32] = fixture.file("same", b"second");
        let EntryKind::File { chunks, .. } = &mut entries[100].kind else {
            return Err("not a file".into());
        };
        *chunks = vec![fabric_core::id::ChunkId::of(b"not in the store")];
        let files: Vec<&Entry> = entries.iter().collect();
        for _ in 0..20 {
            let error = fixture.tree().write(&files).unwrap_err();
            assert!(
                matches!(&error, RestoreError::Write(WriteError::Collision { path }) if path == Path::new("same")),
                "{error}"
            );
            assert_eq!(fixture.read(&entries[31])?, b"first");
            assert!(
                fixture.read(&entries[33]).is_err(),
                "written after the error"
            );
            for entry in &entries[..32] {
                fs::remove_file(
                    fixture
                        .dir
                        .path()
                        .join("tree")
                        .join(entry.rel_path.as_str()),
                )?;
            }
        }
        Ok(())
    }

    #[test]
    fn a_failed_write_keeps_a_file_it_did_not_make() -> Fallible {
        let fixture = Fixture::new();
        let entries = fixture.files(160);
        let files: Vec<&Entry> = entries.iter().collect();
        let there = &entries[80];
        let path = fixture
            .dir
            .path()
            .join("tree")
            .join(there.rel_path.as_str());
        fs::create_dir(path.parent().ok_or("no parent")?)?;
        fs::write(path, "not from this restore")?;
        fixture.tree().write(&files).unwrap_err();
        assert_eq!(fixture.read(there)?, b"not from this restore");
        Ok(())
    }

    /// What was flushed on this thread since the last call: inodes and lengths, and mtimes.
    fn flushes() -> (Vec<(u64, u64)>, Vec<i64>) {
        (durable::flushed::take(), durable::MTIMES.take())
    }

    /// What `flushes` says after each of `entries` was flushed once, as it is now.
    fn all_flushed(tree: &Path, entries: &[Entry]) -> (Vec<(u64, u64)>, Vec<i64>) {
        let id = |entry: &Entry| {
            let file = fs::File::open(tree.join(entry.rel_path.as_str())).unwrap();
            durable::flushed::id(&file).unwrap()
        };
        let mtime = |entry: &Entry| i64::try_from(entry.mtime_ns).unwrap();
        (
            entries.iter().map(id).collect(),
            entries.iter().map(mtime).collect(),
        )
    }

    /// Before the next file is made, and so before any folder is flushed or
    /// renamed, each file is flushed with all its bytes and its mtime. A
    /// thread that helps does the same.
    #[test]
    fn each_file_is_flushed_complete_and_only_under_power_loss() {
        for helper in [false, true] {
            for flush in [true, false] {
                let fixture = Fixture::new();
                let entries = fixture.files(BLOCK);
                let tree = Tree {
                    flush,
                    ..fixture.tree()
                };
                let mut maker = fixture.writer.maker();
                let mut worker = if helper {
                    fixture.line.helper().unwrap()
                } else {
                    fixture.line.caller()
                };
                let root = fixture.dir.path().join("tree");
                flushes();
                for entry in &entries {
                    let mut block = Block::default();
                    tree.write_block(&[entry], &mut maker, &mut worker, &mut block, false);
                    assert!(block.error.is_none());
                    let one = all_flushed(&root, std::slice::from_ref(entry));
                    let expected = if flush { one } else { Default::default() };
                    assert_eq!(flushes(), expected, "helper {helper}, flush {flush}");
                }
            }
        }
    }

    #[test]
    fn a_failed_flush_fails_the_restore() {
        let fixture = Fixture::new();
        let mut entry = fixture.file("lost", b"text");
        entry.mtime_ns = u64::try_from(durable::FAILS).unwrap();
        for flush in [true, false] {
            let tree = Tree {
                flush,
                ..fixture.tree()
            };
            assert_eq!(tree.write(&[&entry]).is_err(), flush);
            fixture.writer.remove_file(&entry.rel_path).unwrap();
        }
    }

    /// A whole restore: the promise it was asked for reaches the files, of
    /// the workspace and of the harness state, and the folder that holds the
    /// restored tree is flushed after all of them.
    #[test]
    fn a_restore_flushes_its_files_before_the_rename_is_made_durable() -> Fallible {
        let fixture = Fixture::new();
        let root = fixture.dir.path();
        let (work, state) = (root.join("work"), root.join("hstate"));
        for (dir, names) in [(&work, ["a", "b", "c"]), (&state, ["x", "y", "z"])] {
            fs::create_dir(dir)?;
            for name in names {
                fs::write(dir.join(name), name.repeat(usize::from(name.as_bytes()[0])))?;
            }
        }
        let mut store = Store::create(&root.join("full"), ChunkParams::DEFAULT)?;
        let captured = capture(
            &store,
            &CaptureRequest {
                root: &work,
                job_id: JobId::from_bytes([7; 16]),
                created_by: NodeId::from_bytes([1; 32]),
                created_at: 1_760_000_000_000,
                parent: None,
                policy: &IgnorePolicy::default(),
                carry_keys: &UnmeasuredKeys,
                harness_state: Some(&state),
                env_spec: None,
                allow_large_untracked: false,
            },
        )?;
        let snapshot = store.publish(&captured.manifest)?;
        for durability in [Durability::PowerLoss, Durability::ProcessCrash] {
            let out = root.join(format!("{durability:?}"));
            fs::create_dir(&out)?;
            let (target, harness) = (out.join("work"), out.join("hstate"));
            flushes();
            restore(
                &store,
                &RestoreRequest {
                    snapshot,
                    target: &target,
                    harness_state: Some(&harness),
                    verify: Verify::None,
                    durability,
                    carry: &|_| true,
                    label: None,
                },
            )?;
            let (seen, _) = flushes();
            let parent = durable::flushed::id(&fs::File::open(&out)?)?;
            let last_rename = seen.iter().rposition(|id| *id == parent).unwrap();
            for path in ["a", "b", "c"]
                .map(|name| target.join(name))
                .into_iter()
                .chain(["x", "y", "z"].map(|name| harness.join(name)))
            {
                let id = durable::flushed::id(&fs::File::open(&path)?)?;
                let at: Vec<usize> = (0..seen.len()).filter(|i| seen[*i] == id).collect();
                if durability == Durability::PowerLoss {
                    assert_eq!(at.len(), 1, "{path:?} in {seen:?}");
                    assert!(at[0] < last_rename, "{path:?} in {seen:?}");
                } else {
                    assert!(at.is_empty(), "{path:?} in {seen:?}");
                }
            }
        }
        Ok(())
    }

    #[test]
    fn a_file_that_is_not_as_long_as_recorded_fails() {
        let fixture = Fixture::new();
        let mut entry = fixture.file("short", b"four");
        if let EntryKind::File { size, .. } = &mut entry.kind {
            *size = 5;
        }
        assert!(matches!(
            fixture.tree().write(&[&entry]),
            Err(RestoreError::SizeMismatch {
                written: 4,
                size: 5,
                ..
            })
        ));
    }

    #[test]
    fn turns_are_bounded_for_all_restores_together() {
        let fixture = Fixture::new();
        let (now, most) = (AtomicUsize::new(0), AtomicUsize::new(0));
        thread::scope(|scope| {
            for _ in 0..12 {
                scope.spawn(|| {
                    for _ in 0..20 {
                        let mut worker = fixture.line.caller();
                        worker.take_turn();
                        most.fetch_max(now.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                        thread::sleep(Duration::from_micros(200));
                        now.fetch_sub(1, Ordering::SeqCst);
                    }
                });
            }
        });
        assert_eq!(most.into_inner(), 4);
        assert_eq!(fixture.counts(), (0, 0, 0));
    }

    #[test]
    fn a_used_up_turn_goes_to_the_next_in_line() {
        let fixture = Fixture::new();
        let mut workers: Vec<Worker<'_>> = (0..4).map(|_| fixture.line.caller()).collect();
        workers.iter_mut().for_each(Worker::take_turn);
        workers[0].spend(TURN);
        assert_eq!(workers[0].left, TURN, "nobody waits, so the turn goes on");
        thread::scope(|scope| {
            let (got, has) = mpsc::channel();
            let line = &fixture.line;
            scope.spawn(move || {
                line.caller().take_turn();
                got.send(()).unwrap();
            });
            let limit = Instant::now() + Duration::from_secs(10);
            while fixture.counts().2 == 0 && Instant::now() < limit {
                thread::yield_now();
            }
            workers[0].spend(TURN - 1);
            let before = fixture.counts();
            workers[0].spend(1);
            let passed = has.recv_timeout(Duration::from_secs(10)).is_ok();
            let left = workers[0].left;
            // Before the checks, so the thread ends when one of them fails.
            workers.clear();
            assert_eq!(before, (4, 0, 1), "the turn is not used up");
            assert!(passed, "the next in line got no turn");
            assert_eq!(left, 0);
        });
        assert_eq!(fixture.counts(), (0, 0, 0));
    }

    #[test]
    fn a_helper_needs_a_free_turn_and_gives_it_back() {
        let fixture = Fixture::new();
        let helpers = || -> Vec<_> { std::iter::from_fn(|| fixture.line.helper()).collect() };
        let mut callers: Vec<Worker<'_>> = (0..3).map(|_| fixture.line.caller()).collect();
        callers.iter_mut().for_each(Worker::take_turn);
        let one = helpers();
        assert_eq!(one.len(), 1);
        // A thread that does not start drops its helper like this.
        drop(one);
        assert_eq!(fixture.counts(), (3, 0, 0));
        // Callers have no turn while they write large files, and still no
        // more helpers start.
        callers.clear();
        assert_eq!(helpers().len(), HELPERS);
    }

    #[test]
    fn a_helper_whose_turn_went_to_the_only_one_waiting_leaves() {
        let fixture = Fixture::new();
        let mut callers: Vec<Worker<'_>> = (0..3).map(|_| fixture.line.caller()).collect();
        callers.iter_mut().for_each(Worker::take_turn);
        let mut helper = fixture.line.helper().unwrap();
        assert!(helper.goes_on(), "nobody waits");
        let (pass, passed) = mpsc::channel();
        fixture.line.state().waiting.push_back(pass);
        assert!(!helper.goes_on(), "somebody waits");
        helper.spend(TURN);
        passed.try_recv().unwrap();
        // The line is empty, but only since it took this helper's turn.
        assert!(!helper.goes_on(), "it would wait in line for a turn");
        drop(callers);
        assert!(helper.goes_on(), "a turn is free");
        assert_eq!(fixture.counts(), (2, 1, 0));
    }

    #[test]
    fn a_volume_shares_its_line_with_no_other() -> Fallible {
        let lines = [line_of(-1), line_of(-1), line_of(-2)];
        let held: Vec<_> = std::iter::from_fn(|| lines[0].helper()).collect();
        assert_eq!(held.len(), HELPERS);
        assert!(lines[1].helper().is_none(), "the same volume");
        assert!(lines[2].helper().is_some(), "another volume");
        let fixture = Fixture::new();
        let device = fs::metadata(fixture.dir.path())?.dev();
        assert_eq!(fixture.writer.volume()?, i128::from(device));
        Ok(())
    }

    #[test]
    fn helpers_leave_when_others_wait() {
        let fixture = Fixture::new();
        let mut entries = vec![fixture.file("0", b"text"); 4000];
        for (i, entry) in entries.iter_mut().enumerate() {
            entry.rel_path = RelPath::parse(&i.to_string()).unwrap();
        }
        let files: Vec<&Entry> = entries.iter().collect();
        let gate = Mutex::new(());
        thread::scope(|scope| {
            let write = scope.spawn(|| fixture.tree().write(&files).is_ok());
            while fixture.counts().1 == 0 && !write.is_finished() {
                thread::yield_now();
            }
            let closed = gate.lock().unwrap();
            for _ in 0..5 {
                scope.spawn(|| {
                    let mut other = fixture.line.caller();
                    other.take_turn();
                    drop(gate.lock());
                });
            }
            let limit = Instant::now() + Duration::from_secs(10);
            while fixture.counts().1 > 0 && Instant::now() < limit {
                thread::sleep(Duration::from_millis(1));
            }
            let (helpers, finished) = (fixture.counts().1, write.is_finished());
            // Before the checks, so the threads end when one of them fails.
            drop(closed);
            assert!(write.join().unwrap());
            assert_eq!((helpers, finished), (0, false));
        });
        assert_eq!(fixture.counts(), (0, 0, 0));
    }

    #[test]
    fn a_large_file_is_written_without_a_turn() -> Fallible {
        let fixture = Fixture::new();
        let large = fixture.file("large", &vec![7; usize::try_from(LARGE)?]);
        let small = fixture.file("small", &[7; 100]);
        let tree = fixture.tree();
        let (mut worker, mut maker) = (fixture.line.caller(), fixture.writer.maker());
        for (entry, left) in [(&small, TURN - FILE_COST - 100), (&large, 0)] {
            tree.write_block(
                &[entry],
                &mut maker,
                &mut worker,
                &mut Block::default(),
                false,
            );
            assert_eq!(worker.left, left);
            assert_eq!(fixture.counts().0, usize::from(left > 0));
        }
        Ok(())
    }
}
