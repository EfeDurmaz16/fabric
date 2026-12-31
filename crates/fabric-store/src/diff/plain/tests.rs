use std::fs;

use fabric_core::id::{JobId, NodeId};
use fabric_core::path::{AbsPath, RelPath};
use fabric_core::snapshot::{
    CacheClass, CacheEntry, CarryKey, CarryState, Entry, HarnessState, Mode, Platform, Remake,
};

use super::*;
use crate::objects::{ChunkParams, ObjectError};

type Fallible = Result<(), Box<dyn std::error::Error>>;

fn compare(
    store: &Store,
    base: &SnapshotManifest,
    target: &SnapshotManifest,
    result: &SnapshotManifest,
    budget: usize,
) -> Result<Option<Vec<Change>>, CheckpointDiffError> {
    Batch::new(budget).compare(store, base, target, result, true)
}

fn entry(path: &str, kind: EntryKind, mode: u32) -> Entry {
    Entry {
        rel_path: RelPath::parse(path).unwrap(),
        kind,
        mode: Mode::from_masked(mode),
        mtime_ns: 1,
    }
}

fn file(store: &Store, path: &str, bytes: &[u8]) -> Entry {
    let stored = store.objects().put_bytes(bytes).unwrap();
    entry(
        path,
        EntryKind::File {
            size: stored.size,
            chunks: stored.chunks,
        },
        0o644,
    )
}

fn snapshot(files: Vec<Entry>) -> SnapshotManifest {
    SnapshotManifest {
        job_id: JobId::from_bytes([1; 16]),
        created_by: NodeId::from_bytes([2; 32]),
        created_at: 1,
        parent: None,
        root: AbsPath::parse("/workspace").unwrap(),
        root_meta: None,
        platform: Platform {
            os: "linux".into(),
            arch: "x86_64".into(),
        },
        git: None,
        files,
        harness_state: HarnessState::default(),
        env_spec: None,
        caches: Vec::new(),
        left_behind: Vec::new(),
    }
}

#[test]
fn compares_target_to_result_in_path_order_and_hides_non_workspace_bytes() -> Fallible {
    let dir = tempfile::tempdir()?;
    let mut store = Store::create(dir.path(), ChunkParams::new(4096, 64, 256, 1024, 3)?)?;
    let base = snapshot(vec![file(&store, "retry-only", b"intermediate")]);
    let target = snapshot(vec![
        file(&store, "a", b"head\nold\n"),
        file(&store, "delete", b"gone"),
        file(&store, "mode", b"same"),
        file(&store, "time", b"same"),
    ]);
    let large = vec![b'x'; 128 * 1024 + 1];
    let mut result = snapshot(vec![
        file(&store, "a", b"head\nnew\n"),
        file(&store, "binary", b"a\0b"),
        file(&store, "cache", b"private"),
        entry("dir", EntryKind::Dir, 0o750),
        file(&store, "dir/large", &large),
        file(&store, "invalid", &[255]),
        Entry {
            mode: Mode::from_masked(0o755),
            ..file(&store, "mode", b"same")
        },
        Entry {
            mtime_ns: 2,
            ..file(&store, "time", b"same")
        },
    ]);
    result.caches.push(CacheEntry {
        path: RelPath::parse("cache")?,
        class: CacheClass::Build,
        carry: CarryState::Carried,
        key: CarryKey::Unmeasured,
        remake: Remake::NextBuild,
        native_files: 0,
    });
    result
        .harness_state
        .entries
        .push(file(&store, "state", b"hidden"));
    let result_id = store.publish(&result)?;
    let result = store.manifest(result_id)?;
    let rows = compare(&store, &base, &target, &result, 100)?.unwrap();
    assert_eq!(
        rows.iter().map(|c| c.path.as_str()).collect::<Vec<_>>(),
        [
            "a",
            "binary",
            "delete",
            "dir",
            "dir/large",
            "invalid",
            "mode"
        ]
    );
    let span = rows[0].edit.as_ref().unwrap();
    assert_eq!(
        (span.line, span.removed.as_str(), span.added.as_str()),
        (2, "old\n", "new\n")
    );
    assert_eq!(rows[2].edit.as_ref().unwrap().removed, "gone");
    assert!(rows[2].after.is_none());
    let after = |i: usize| rows[i].after.as_ref().unwrap();
    assert_eq!(after(3).kind, "directory");
    assert_eq!(after(3).mode, 0o750);
    assert_eq!(after(4).blake3, Some(ChunkId::of(&large).to_string()));
    assert_eq!(after(6).mode, 0o755);
    assert_eq!(rows.iter().filter(|c| c.edit.is_some()).count(), 2);
    let capped = compare(&store, &base, &target, &result, 8)?.unwrap();
    assert!(capped[0].edit.is_some());
    assert!(capped[2].edit.is_none());
    Ok(())
}

#[test]
fn corruption_in_unchanged_or_retry_only_objects_fails_the_diff() -> Fallible {
    let dir = tempfile::tempdir()?;
    let store = Store::create(dir.path(), ChunkParams::DEFAULT)?;
    let base = snapshot(vec![file(&store, "retry", b"intermediate")]);
    let target = snapshot(vec![file(&store, "same", b"same")]);
    for manifest in [&target, &base] {
        let id = Store::data_chunks(manifest)[0];
        let path = store.objects().object_path(id);
        let original = fs::read(&path)?;
        fs::write(&path, b"broken")?;
        assert!(matches!(
            compare(&store, &base, &target, &target, 0),
            Err(CheckpointDiffError::Store(StoreError::Object(ObjectError::Corrupt { id: bad }))) if bad == id
        ));
        fs::write(path, original)?;
    }
    Ok(())
}

#[test]
fn implicit_parents_require_restore_and_file_bounds_apply_even_when_unchanged() -> Fallible {
    let dir = tempfile::tempdir()?;
    let store = Store::create(dir.path(), ChunkParams::DEFAULT)?;
    let implicit = snapshot(vec![file(&store, "a/b", b"text")]);
    assert!(compare(&store, &implicit, &implicit, &implicit, 0)?.is_none());
    let mut bad = snapshot(vec![file(&store, "a", b"text")]);
    for size in [3, LARGE_UNTRACKED_LIMIT + 1] {
        bad.files[0].kind = EntryKind::File {
            size,
            chunks: vec![ChunkId::of(b"text")],
        };
        assert!(compare(&store, &bad, &bad, &bad, 0).is_err());
    }
    Ok(())
}

#[test]
fn retry_only_files_are_verified_without_the_cli_read_limit() -> Fallible {
    let dir = tempfile::tempdir()?;
    let store = Store::create(dir.path(), ChunkParams::DEFAULT)?;
    let data = vec![0; 64 * 1024];
    store.objects().put(&data)?;
    let intermediate = snapshot(vec![entry(
        "temporary",
        EntryKind::File {
            size: 1025 * 64 * 1024,
            chunks: vec![ChunkId::of(&data); 1025],
        },
        0o600,
    )]);
    let empty = snapshot(vec![]);
    assert!(
        compare(&store, &intermediate, &empty, &empty, 0)?
            .unwrap()
            .is_empty()
    );
    for (target, result) in [(&empty, &intermediate), (&intermediate, &empty)] {
        assert!(compare(&store, &empty, target, result, 0)?.is_none());
    }
    Ok(())
}

#[test]
fn unchanged_links_stay_on_fast_path_but_changed_links_need_host_permissions() -> Fallible {
    let dir = tempfile::tempdir()?;
    let store = Store::create(dir.path(), ChunkParams::DEFAULT)?;
    let empty = snapshot(vec![]);
    let linked = snapshot(vec![entry(
        "link",
        EntryKind::Symlink {
            target: "/outside".into(),
        },
        0o755,
    )]);
    assert!(
        compare(&store, &linked, &linked, &linked, 0)?
            .unwrap()
            .is_empty()
    );
    let changes = compare(&store, &empty, &empty, &linked, 100)?;
    if cfg!(target_os = "linux") {
        let changes = changes.unwrap();
        let link = changes[0].after.as_ref().unwrap();
        assert_eq!(link.kind, "symlink");
        assert_eq!(link.mode, 0o777);
        assert_eq!(link.blake3, Some(ChunkId::of(b"/outside").to_string()));
        assert!(changes[0].edit.is_none());
    } else {
        assert!(changes.is_none());
    }
    Ok(())
}

#[test]
fn nested_direct_batch_inputs_include_the_parents_needed_for_manifest_diff() -> Fallible {
    use crate::capture::{CaptureRequest, UnmeasuredKeys, capture};
    use crate::policy::IgnorePolicy;
    use crate::restore::stage_project;
    let dir = tempfile::tempdir()?;
    let store = Store::create(&dir.path().join("store"), ChunkParams::DEFAULT)?;
    let staged = dir.path().join("staged");
    fs::create_dir(&staged)?;
    fs::create_dir_all(dir.path().join("src/lib"))?;
    let file = "src/lib/example";
    fs::write(dir.path().join(file), "before")?;
    stage_project(dir.path(), &staged, &[RelPath::parse(file)?])?;
    let request = CaptureRequest {
        root: &staged,
        job_id: JobId::from_bytes([1; 16]),
        created_by: NodeId::from_bytes([2; 32]),
        created_at: 1,
        parent: None,
        policy: &IgnorePolicy::default(),
        carry_keys: &UnmeasuredKeys,
        harness_state: None,
        env_spec: None,
        allow_large_untracked: false,
    };
    let target = capture(&store, &request)?.manifest;
    fs::write(staged.join(file), "after")?;
    let result = capture(&store, &request)?.manifest;
    let changes = compare(&store, &target, &target, &result, 100)?.unwrap();
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].path, file);
    assert_eq!(changes[0].edit.as_ref().unwrap().added, "after");
    Ok(())
}

#[test]
fn preview_fallback_still_checks_result_and_retry_objects() -> Fallible {
    let dir = tempfile::tempdir()?;
    let store = Store::create(dir.path(), ChunkParams::DEFAULT)?;
    let target = snapshot(vec![file(&store, "a/b", b"text")]);
    let base = snapshot(vec![file(&store, "retry", b"intermediate")]);
    let mut result = snapshot(vec![]);
    result
        .harness_state
        .entries
        .push(file(&store, "hidden", b"private"));
    assert!(compare(&store, &base, &target, &result, 0)?.is_none());
    for id in [ChunkId::of(b"private"), ChunkId::of(b"intermediate")] {
        let path = store.objects().object_path(id);
        let original = fs::read(&path)?;
        fs::write(&path, b"broken")?;
        assert!(matches!(
            compare(&store, &base, &target, &result, 0),
            Err(CheckpointDiffError::Store(StoreError::Object(ObjectError::Corrupt { id: bad }))) if bad == id
        ));
        fs::write(path, original)?;
    }
    Ok(())
}

#[test]
fn ten_siblings_share_verification_and_excerpt_budget_but_not_layout_checks() -> Fallible {
    let dir = tempfile::tempdir()?;
    let store = Store::create(dir.path(), ChunkParams::DEFAULT)?;
    let shared = file(&store, "input", b"same");
    let target = snapshot(vec![shared.clone()]);
    let mut batch = Batch::new(4);
    for i in 0..10 {
        let output = file(&store, "output", format!("{i}\n").as_bytes());
        let mut result = snapshot(vec![shared.clone(), output]);
        result
            .harness_state
            .entries
            .push(file(&store, "state", b"same"));
        let rows = batch
            .compare(&store, &target, &target, &result, i == 0)?
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].path, "output");
        assert_eq!(rows[0].edit.is_some(), i < 2);
    }
    assert_eq!(batch.reads, 11);
    let mut malformed = shared;
    if let EntryKind::File { size, .. } = &mut malformed.kind {
        *size += 1;
    }
    assert!(matches!(
        batch.compare(&store, &target, &target, &snapshot(vec![malformed]), false),
        Err(CheckpointDiffError::Store(StoreError::SizeMismatch { .. }))
    ));
    assert_eq!(batch.reads, 11);
    Ok(())
}

#[test]
fn fresh_batch_rechecks_shared_objects_and_late_retry_corruption_fails() -> Fallible {
    let dir = tempfile::tempdir()?;
    let store = Store::create(dir.path(), ChunkParams::DEFAULT)?;
    let target = snapshot(vec![file(&store, "input", b"unchanged")]);
    let retry = snapshot(vec![file(&store, "retry", b"retry-only")]);
    let mut batch = Batch::new(0);
    assert!(
        batch
            .compare(&store, &target, &target, &target, true)?
            .unwrap()
            .is_empty()
    );
    let retry_id = ChunkId::of(b"retry-only");
    fs::write(store.objects().object_path(retry_id), b"broken")?;
    assert!(matches!(
        batch.compare(&store, &retry, &target, &target, false),
        Err(CheckpointDiffError::Store(StoreError::Object(ObjectError::Corrupt {id}))) if id == retry_id
    ));
    let shared = ChunkId::of(b"unchanged");
    fs::remove_file(store.objects().object_path(shared))?;
    assert!(matches!(
        compare(&store, &target, &target, &target, 0),
        Err(CheckpointDiffError::Store(StoreError::Object(ObjectError::Missing {id}))) if id == shared
    ));
    Ok(())
}

#[test]
fn sorted_merge_keeps_insertions_deletions_and_replacements_in_path_order() -> Fallible {
    let dir = tempfile::tempdir()?;
    let store = Store::create(dir.path(), ChunkParams::DEFAULT)?;
    let before = snapshot(
        ["b", "c", "f", "g"]
            .map(|s| file(&store, s, b"old"))
            .to_vec(),
    );
    let after = snapshot(
        ["a", "c", "d", "e", "g", "h"]
            .map(|s| file(&store, s, b"new"))
            .to_vec(),
    );
    let rows = compare(&store, &before, &before, &after, 0)?.unwrap();
    let paths: Vec<_> = rows
        .iter()
        .map(|r| (r.path.as_str(), r.before.is_some(), r.after.is_some()))
        .collect();
    assert_eq!(
        paths,
        [
            ("a", false, true),
            ("b", true, false),
            ("c", true, true),
            ("d", false, true),
            ("e", false, true),
            ("f", true, false),
            ("g", true, true),
            ("h", false, true)
        ]
    );
    Ok(())
}

#[test]
fn common_edited_bytes_are_read_once_for_all_excerpts() -> Fallible {
    let dir = tempfile::tempdir()?;
    let store = Store::create(dir.path(), ChunkParams::DEFAULT)?;
    let target = snapshot(vec![file(&store, "shared", b"start")]);
    let mut batch = Batch::new(1024);
    for i in 0..10 {
        let result = snapshot(vec![file(&store, "shared", format!("end {i}").as_bytes())]);
        let rows = batch
            .compare(&store, &target, &target, &result, i == 0)?
            .unwrap();
        let edit = rows[0].edit.as_ref().unwrap();
        assert_eq!(edit.removed, "start");
        assert_eq!(edit.added, format!("end {i}"));
    }
    assert_eq!(batch.reads, 11);
    Ok(())
}

#[test]
fn left_out_folders_come_from_the_rows_with_a_bounded_list() {
    let row = |path: String, carry, remake| CacheEntry {
        path: RelPath::parse(&path).unwrap(),
        class: CacheClass::Deps,
        carry,
        key: CarryKey::Unmeasured,
        remake,
        native_files: 0,
    };
    let mut result = snapshot(vec![]);
    assert_eq!(LeftOut::of(&result), LeftOut::default());
    // The rows a build from before the final capture left folders out can hold.
    result.caches = (0..40)
        .map(|i| {
            row(
                format!("a{i:02}/.cache"),
                CarryState::NotCarried,
                Remake::Nothing,
            )
        })
        .collect();
    let setup = Remake::Setup {
        steps: Vec::new(),
        installed: false,
    };
    result.caches.extend([
        row("held".into(), CarryState::Carried, setup.clone()),
        row("node_modules".into(), CarryState::NotCarried, setup),
        row("part".into(), CarryState::Partial, Remake::NextBuild),
        row("target".into(), CarryState::NotCarried, Remake::NextBuild),
    ]);
    let left_out = LeftOut::of(&result);
    assert_eq!((left_out.total, left_out.folders.len()), (42, 32));
    let named: Vec<_> = left_out
        .folders
        .iter()
        .take(3)
        .map(|folder| (folder.path.as_str(), folder.reason.as_str()))
        .collect();
    assert_eq!(
        named,
        [
            ("node_modules", "setup"),
            ("target", "next_build"),
            ("a00/.cache", "excluded")
        ]
    );
}
