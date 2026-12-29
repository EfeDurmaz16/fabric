//! Proves capture and restore against real repositories: the staged and
//! unstaged split survives, refs and the stash come back, secrets never enter
//! a manifest, a second snapshot carries only new objects, a hostile manifest
//! cannot write outside the target, and the refusals of ADR 0004 fire.

use std::collections::BTreeMap;
use std::error::Error;
use std::fs::{self, File};
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use fabric_core::git::{GitConfigKey, RefName};
use fabric_core::id::{ChunkId, JobId, NodeId, SnapshotId};
use fabric_core::path::RelPath;
use fabric_core::snapshot::{
    CacheClass, CacheEntry, CarryKey, CarryState, Entry, EntryKind, GitHead, LeaveReason,
    LeftBehind, ManifestError, Mode, Remake,
};
use fabric_store::capture::{
    BundleKind, BusyReason, CaptureError, CaptureRequest, Captured, CarryKeys, IndexFlag,
    MAX_BUNDLE_CHAIN, UnmeasuredKeys, capture,
};
use fabric_store::git::GitError;
use fabric_store::objects::{ChunkParams, ObjectError};
use fabric_store::policy::{IgnorePolicy, PolicyError, SECRET_PATTERNS};
use fabric_store::restore::{
    Durability, RestoreError, RestoreReport, RestoreRequest, RestoreState, Verify, Written,
    restore, restore_state, verify,
};
use fabric_store::store::{CheckDepth, Store, StoreError};
use fabric_store::writer::WriteError;

mod common;

use common::{LoggedGit, TestGit};

type Fallible<T = ()> = Result<T, Box<dyn Error>>;

const JOB: JobId = JobId::from_bytes([5; 16]);
const NODE: NodeId = NodeId::from_bytes([2; 32]);
const T0: u64 = 1_760_000_000_000;

fn git(root: &Path) -> TestGit {
    TestGit::new(root, T0)
}

fn set_mtime(path: &Path, secs: u64, nanos: u32) -> Fallible {
    let time = UNIX_EPOCH + Duration::new(secs, nanos);
    File::open(path)?.set_modified(time)?;
    Ok(())
}

fn store_in(dir: &Path) -> Fallible<Store> {
    Ok(Store::create(
        &dir.join("store"),
        ChunkParams::new(64 << 10, 4 << 10, 16 << 10, 64 << 10, 3)?,
    )?)
}

fn request<'a>(
    root: &'a Path,
    policy: &'a IgnorePolicy,
    parent: Option<SnapshotId>,
) -> CaptureRequest<'a> {
    CaptureRequest {
        root,
        job_id: JOB,
        created_by: NODE,
        created_at: T0 + u64::from(parent.is_some()) * 60_000,
        parent,
        policy,
        carry_keys: &UnmeasuredKeys,
        harness_state: None,
        env_spec: None,
        allow_large_untracked: false,
    }
}

fn restore_into(
    store: &Store,
    snapshot: SnapshotId,
    target: &Path,
) -> Result<RestoreReport, RestoreError> {
    restore(
        store,
        &RestoreRequest {
            snapshot,
            target,
            harness_state: None,
            verify: Verify::All,
            durability: Durability::ProcessCrash,
            carry: &|_| true,
            label: None,
        },
    )
}

/// A repository with every kind of change ADR 0004 names.
fn make_repo(root: &Path) -> Fallible {
    fs::create_dir_all(root.join("d"))?;
    fs::write(root.join("a"), "a\n")?;
    fs::write(root.join("d/b"), "b\n")?;
    fs::write(root.join("d/c"), "c\n")?;
    fs::write(root.join("e"), "e\n")?;
    fs::write(root.join("g"), "g\n")?;
    fs::write(root.join("exec.sh"), "#!/bin/sh\n")?;
    fs::set_permissions(root.join("exec.sh"), fs::Permissions::from_mode(0o755))?;
    symlink("a", root.join("link"))?;
    fs::write(root.join(".gitignore"), "*.log\nnode_modules/\n")?;
    let g = git(root);
    g.run(&["init", "-q", "-b", "main"])?;
    g.run(&["add", "-A"])?;
    g.run(&["commit", "-q", "-m", "one"])?;
    g.run(&["tag", "v1"])?;
    g.run(&["branch", "feature"])?;
    g.run(&[
        "remote",
        "add",
        "origin",
        "https://user:token@example.com/x.git",
    ])?;
    fs::write(root.join("a"), "a stashed\n")?;
    g.run(&["stash", "push", "-q", "-m", "wip"])?;
    fs::write(g.git_path("info/exclude")?, "scratch/\n")?;

    fs::write(root.join("a"), "a staged\n")?;
    g.run(&["add", "a"])?;
    fs::write(root.join("d/b"), "b unstaged\n")?;
    fs::remove_file(root.join("d/c"))?;
    g.run(&["mv", "e", "f"])?;
    fs::set_permissions(root.join("g"), fs::Permissions::from_mode(0o755))?;
    fs::write(root.join("new.txt"), "untracked\n")?;
    symlink("d/b", root.join("newlink"))?;
    fs::write(root.join(".env"), "SECRET=1\n")?;
    fs::write(root.join("build.log"), "precious ignored\n")?;
    fs::create_dir_all(root.join("node_modules/pkg"))?;
    fs::write(
        root.join("node_modules/pkg/index.js"),
        "module.exports = 1;\n",
    )?;
    fs::write(
        root.join("node_modules/pkg/cert.pem"),
        "fixture, not a secret here\n",
    )?;
    set_mtime(
        &root.join("node_modules/pkg/index.js"),
        1_600_000_000,
        123_456_789,
    )?;
    set_mtime(&root.join("build.log"), 1_650_000_000, 42)?;
    set_mtime(&root.join("d/b"), 1_655_000_000, 7)?;
    Ok(())
}

fn status(root: &Path) -> Fallible<String> {
    Ok(git(root)
        .run_text(&["status", "--porcelain=v2", "--untracked-files=all"])?
        .lines()
        .filter(|l| !l.ends_with(" .env"))
        .collect::<Vec<_>>()
        .join("\n"))
}

fn git_text(root: &Path, args: &[&str]) -> Fallible<String> {
    git(root).run_text(args)
}

fn mtime_of(path: &Path) -> Fallible<(i64, i64)> {
    let meta = fs::metadata(path)?;
    Ok((meta.mtime(), meta.mtime_nsec()))
}

/// Returns the first git view that differs between two repositories, if any.
fn git_difference(root: &Path, target: &Path) -> Fallible<Option<String>> {
    if status(target)? != status(root)? {
        return Ok(Some("status".to_owned()));
    }
    for args in [
        &["diff"][..],
        &["diff", "--cached"],
        &["for-each-ref"],
        &["stash", "list"],
        &["log", "--oneline", "--all"],
    ] {
        if git_text(target, args)? != git_text(root, args)? {
            return Ok(Some(args.join(" ")));
        }
    }
    Ok(None)
}

/// Gate finding F8: the restore summary said "0 files, 0 bytes" over a
/// workspace whose untracked notes it had written. Every file restore
/// writes is counted once, in its class.
#[test]
fn restore_counts_every_file_it_writes_by_class() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("work");
    make_repo(&root).unwrap();
    let mut store = store_in(dir.path()).unwrap();
    let policy = IgnorePolicy::default();
    let Captured { manifest, .. } = capture(&store, &request(&root, &policy, None)).unwrap();
    assert_eq!(
        manifest.left_behind,
        vec![LeftBehind {
            path: RelPath::parse(".env").unwrap(),
            reason: LeaveReason::Secret,
        }]
    );
    let snapshot = store.publish(&manifest).unwrap();
    let restored = restore_into(&store, snapshot, &dir.path().join("restored")).unwrap();
    // Seven of W's paths the index holds (a symlink counts as a file of no
    // bytes), two it does not, and three ignored files.
    let written = |files, bytes| Written { files, bytes };
    assert_eq!(restored.tracked, written(7, 54));
    assert_eq!(restored.untracked, written(2, 10));
    assert_eq!(restored.ignored, written(3, 64));
    assert_eq!(restored.harness, Written::default());
    assert_eq!(restored.total(), written(12, 128));
}

#[test]
fn git_state_survives_capture_and_restore() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("work");
    make_repo(&root).unwrap();
    let mut store = store_in(dir.path()).unwrap();
    let policy = IgnorePolicy::default();
    let Captured { manifest, report } = capture(&store, &request(&root, &policy, None)).unwrap();

    assert_eq!(report.bundle, Some(BundleKind::Full));
    assert_eq!(report.denied, Vec::<RelPath>::new());
    assert_eq!(
        report.denied_untracked,
        vec![RelPath::parse(".env").unwrap()]
    );
    assert_eq!(
        report.stripped_userinfo,
        vec![GitConfigKey::parse("remote.origin.url").unwrap()]
    );
    assert!(report.tracked_secrets.is_empty());
    let state = manifest.git.as_ref().unwrap();
    assert_eq!(state.head, GitHead::Branch("main".parse().unwrap()));
    assert!(state.refs.iter().any(|(r, _)| r.as_str() == "refs/stash"));
    assert!(state.refs.iter().any(|(r, _)| r.as_str() == "refs/tags/v1"));
    assert!(state.exclude.is_some());
    let paths: Vec<&str> = manifest.files.iter().map(|e| e.rel_path.as_str()).collect();
    assert_eq!(
        paths,
        vec![
            "build.log",
            "d",
            "node_modules",
            "node_modules/pkg",
            "node_modules/pkg/cert.pem",
            "node_modules/pkg/index.js"
        ]
    );
    assert_eq!(
        manifest.caches,
        vec![CacheEntry {
            path: RelPath::parse("node_modules").unwrap(),
            class: CacheClass::Deps,
            carry: CarryState::Carried,
            key: CarryKey::Unmeasured,
            remake: Remake::Nothing,
            native_files: 0,
        }]
    );

    let snapshot = store.publish(&manifest).unwrap();
    let target = dir.path().join("restored");
    let restored = restore_flushed(&store, snapshot, &target).unwrap();
    assert_eq!(restored.ignored.files, 3);
    // Three ignored files, two directories of theirs, one of W and the nine entries of W.
    assert_eq!(restored.verified, 15);
    assert_eq!(restore_state(&target).unwrap(), RestoreState::Present);

    assert_eq!(git_difference(&root, &target).unwrap(), None);
    assert_eq!(
        git_text(&target, &["config", "remote.origin.url"]).unwrap(),
        "https://example.com/x.git"
    );
    assert_eq!(
        fs::read_to_string(git(&target).git_path("info/exclude").unwrap()).unwrap(),
        "scratch/\n"
    );
    assert!(!target.join(".env").exists());
    assert_eq!(
        fs::read_link(target.join("link")).unwrap(),
        PathBuf::from("a")
    );
    assert_eq!(
        fs::read_link(target.join("newlink")).unwrap(),
        PathBuf::from("d/b")
    );
    assert_eq!(
        fs::metadata(target.join("exec.sh")).unwrap().mode() & 0o777,
        0o755
    );
    assert_eq!(
        fs::metadata(target.join("g")).unwrap().mode() & 0o777,
        0o755
    );
    for (path, mtime) in [
        ("node_modules/pkg/index.js", (1_600_000_000, 123_456_789)),
        ("build.log", (1_650_000_000, 42)),
        ("d/b", (1_655_000_000, 7)),
    ] {
        assert_eq!(mtime_of(&target.join(path)).unwrap(), mtime, "{path}");
    }
    assert_eq!(
        fs::read_to_string(target.join("new.txt")).unwrap(),
        "untracked\n"
    );
    assert!(store.check(CheckDepth::Hashes).unwrap().is_clean());
}

/// A directory of tracked files keeps its mode and mtime, which no git tree records.
#[test]
fn a_tracked_directory_keeps_its_mode_and_mtime() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("work");
    fs::create_dir_all(root.join("private/keys")).unwrap();
    fs::write(root.join("private/keys/notes.txt"), "notes\n").unwrap();
    let g = git(&root);
    g.run(&["init", "-q", "-b", "main"]).unwrap();
    g.run(&["add", "-A"]).unwrap();
    g.run(&["commit", "-q", "-m", "one"]).unwrap();
    fs::set_permissions(root.join("private"), fs::Permissions::from_mode(0o700)).unwrap();
    set_mtime(&root.join("private/keys"), 1_500_000_000, 5).unwrap();

    let mut store = store_in(dir.path()).unwrap();
    let policy = IgnorePolicy::default();
    let Captured { manifest, .. } = capture(&store, &request(&root, &policy, None)).unwrap();
    let snapshot = store.publish(&manifest).unwrap();
    let target = dir.path().join("restored");
    restore_into(&store, snapshot, &target).unwrap();
    assert_eq!(
        fs::metadata(target.join("private")).unwrap().mode() & 0o777,
        0o700
    );
    assert_eq!(
        mtime_of(&target.join("private/keys")).unwrap(),
        (1_500_000_000, 5)
    );
    assert_eq!(git_difference(&root, &target).unwrap(), None);
}

/// An empty directory in a repository, untracked or ignored, travels like one in a plain directory.
#[test]
fn an_empty_directory_in_a_repository_round_trips() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("work");
    one_commit_repo(&root).unwrap();
    fs::write(root.join(".gitignore"), "build/\n").unwrap();
    for empty in ["logs", "build/cache", "deep/er/est"] {
        fs::create_dir_all(root.join(empty)).unwrap();
    }
    set_mtime(&root.join("logs"), 1_500_000_000, 3).unwrap();

    let mut store = store_in(dir.path()).unwrap();
    let policy = IgnorePolicy::default();
    let Captured { manifest, .. } = capture(&store, &request(&root, &policy, None)).unwrap();
    let snapshot = store.publish(&manifest).unwrap();
    let target = dir.path().join("restored");
    restore_into(&store, snapshot, &target).unwrap();
    for empty in ["logs", "build/cache", "deep/er/est"] {
        assert!(target.join(empty).is_dir(), "{empty}");
        assert_eq!(
            fs::read_dir(target.join(empty)).unwrap().count(),
            0,
            "{empty}"
        );
    }
    assert_eq!(mtime_of(&target.join("logs")).unwrap(), (1_500_000_000, 3));
}

#[test]
fn a_sha256_repository_round_trips() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("work");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("a"), "a\n").unwrap();
    let g = git(&root);
    g.run(&["init", "-q", "-b", "main", "--object-format=sha256"])
        .unwrap();
    g.run(&["add", "-A"]).unwrap();
    g.run(&["commit", "-q", "-m", "one"]).unwrap();
    fs::write(root.join("a"), "a staged\n").unwrap();
    g.run(&["add", "a"]).unwrap();
    fs::write(root.join("a"), "a unstaged\n").unwrap();
    let mut store = store_in(dir.path()).unwrap();
    let policy = IgnorePolicy::default();
    let Captured { manifest, .. } = capture(&store, &request(&root, &policy, None)).unwrap();
    let snapshot = store.publish(&manifest).unwrap();
    let target = dir.path().join("restored");
    restore_into(&store, snapshot, &target).unwrap();
    assert_eq!(
        git_text(&target, &["rev-parse", "--show-object-format"]).unwrap(),
        "sha256"
    );
    assert_eq!(git_difference(&root, &target).unwrap(), None);
}

#[test]
fn verify_sees_a_tampered_file_and_link_in_the_working_tree() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("work");
    make_repo(&root).unwrap();
    let mut store = store_in(dir.path()).unwrap();
    let policy = IgnorePolicy::default();
    let Captured { manifest, .. } = capture(&store, &request(&root, &policy, None)).unwrap();
    let snapshot = store.publish(&manifest).unwrap();
    let target = dir.path().join("restored");
    restore_into(&store, snapshot, &target).unwrap();

    assert_eq!(
        verify(&store, snapshot, &target, Verify::All, &|_| true).unwrap(),
        15
    );
    fs::write(target.join("new.txt"), "cut short").unwrap();
    assert!(matches!(
        verify(&store, snapshot, &target, Verify::All, &|_| true),
        Err(RestoreError::VerifyFailed { path }) if path.as_str() == "new.txt"
    ));
    fs::write(target.join("new.txt"), "untracked\n").unwrap();
    fs::remove_file(target.join("newlink")).unwrap();
    symlink("a", target.join("newlink")).unwrap();
    assert!(matches!(
        verify(&store, snapshot, &target, Verify::All, &|_| true),
        Err(RestoreError::VerifyFailed { path }) if path.as_str() == "newlink"
    ));
}

#[test]
fn a_second_snapshot_carries_only_new_objects_and_restores_through_the_chain() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("work");
    make_repo(&root).unwrap();
    let mut store = store_in(dir.path()).unwrap();
    let policy = IgnorePolicy::default();
    let first = capture(&store, &request(&root, &policy, None)).unwrap();
    let s1 = store.publish(&first.manifest).unwrap();

    fs::write(root.join("second.txt"), "second commit\n").unwrap();
    git(&root).run(&["add", "second.txt"]).unwrap();
    git(&root).run(&["commit", "-q", "-m", "two"]).unwrap();
    fs::write(root.join("build.log"), "precious ignored, changed\n").unwrap();
    let second = capture(&store, &request(&root, &policy, Some(s1))).unwrap();
    assert_eq!(second.report.bundle, Some(BundleKind::Incremental));
    assert_eq!(second.manifest.git.as_ref().unwrap().bundle_base, Some(s1));
    assert_eq!(second.manifest.parent, Some(s1));
    // The new bundle, the changed log and nothing from node_modules.
    assert!(
        second.report.new_objects <= 3,
        "{}",
        second.report.new_objects
    );
    let s2 = store.publish(&second.manifest).unwrap();

    let user_refs = |root: &Path| -> Vec<String> {
        git_text(root, &["for-each-ref"])
            .unwrap()
            .lines()
            .filter(|line| !line.contains("\trefs/fabric/"))
            .map(str::to_owned)
            .collect()
    };
    let before = user_refs(&root);
    let third = capture(&store, &request(&root, &policy, Some(s2))).unwrap();
    assert_eq!(user_refs(&root), before);
    assert_eq!(third.report.bundle, Some(BundleKind::Empty));
    assert!(third.manifest.git.as_ref().unwrap().bundle.is_empty());
    let s3 = store.publish(&third.manifest).unwrap();

    let snap_refs = git_text(
        &root,
        &["for-each-ref", "--format=%(refname)", "refs/fabric/"],
    )
    .unwrap();
    assert_eq!(snap_refs.lines().count(), 1, "{snap_refs}");

    let target = dir.path().join("restored");
    let report = restore_into(&store, s3, &target).unwrap();
    assert_eq!(report.bundles_fetched, 2);
    assert_eq!(git_difference(&root, &target).unwrap(), None);
    assert_eq!(
        fs::read_to_string(target.join("build.log")).unwrap(),
        "precious ignored, changed\n"
    );
    // Scratch files live in the store's tmp/ and are gone afterwards.
    assert_eq!(
        fs::read_dir(dir.path().join("store/tmp")).unwrap().count(),
        0
    );

    // s2's bundle excludes s1's refs, so s1 must outlive it.
    assert!(matches!(store.forget(s1), Err(StoreError::BaseInUse { base }) if base == s1));
    assert!(store.check(CheckDepth::Presence).unwrap().is_clean());
    store.forget(s3).unwrap();
    store.forget(s2).unwrap();
    store.forget(s1).unwrap();
}

/// Inspect which index the second capture used, then compare both commits
/// with a fresh capture at the exact same time.
#[test]
fn incremental_tree_child() -> Fallible {
    let Some(dir) = common::logged_git_dir() else {
        return Ok(());
    };
    let root = dir.join("work");
    one_commit_repo(&root)?;
    let g = git(&root);
    g.run(&["config", "core.filemode", "true"])?;
    for i in 0..512 {
        fs::write(root.join(format!("file {i}")), format!("value {i}\n"))?;
    }
    g.run(&["add", "-A"])?;
    g.run(&["commit", "-qm", "many files"])?;
    fs::write(root.join("untracked file"), "before\n")?;
    fs::write(root.join(".env"), "secret\n")?;
    set_mtime(&root.join("untracked file"), 1_600_000_000, 0)?;
    let mut store = store_in(&dir)?;
    let policy = IgnorePolicy::default();
    let first = capture(&store, &request(&root, &policy, None))?;
    let parent = store.publish(&first.manifest)?;

    // Same inode, size and mtime as the parent. The bytes must still win.
    fs::write(root.join("untracked file"), "edited\n")?;
    set_mtime(&root.join("untracked file"), 1_600_000_000, 0)?;
    fs::write(root.join("a"), "stage\n")?;
    g.run(&["add", "a"])?;
    fs::write(root.join("a"), "worktree\n")?;
    fs::set_permissions(root.join("file 31"), fs::Permissions::from_mode(0o755))?;
    let index = g.git_path("index")?;
    let before = fs::read(&index)?;
    let start = common::logged_git_calls().len();
    let next = request(&root, &policy, Some(parent));
    let second = capture(&store, &next)?;
    let ran = common::git_commands(&common::logged_git_calls(), start);
    assert!(ran.iter().any(|cmd| cmd == "update-index -z --stdin"));
    assert!(!ran.iter().any(|cmd| cmd.starts_with("add -A")));
    assert_eq!(fs::read(&index)?, before);
    let state = second.manifest.git.as_ref().ok_or("missing git state")?;
    let target = dir.join("restored");
    let id = store.publish(&second.manifest)?;
    restore_into(&store, id, &target)?;
    assert_eq!(fs::read(target.join("untracked file"))?, b"edited\n");
    assert_eq!(fs::read(target.join("a"))?, b"worktree\n");
    assert_eq!(git_text(&target, &["show", ":a"])?, "stage");
    assert_eq!(fs::metadata(target.join("file 31"))?.mode() & 0o777, 0o755);
    assert!(!target.join(".env").exists());

    let mut reference = request(&root, &policy, None);
    reference.created_at = next.created_at;
    let full = capture(&store, &reference)?;
    let fresh = full.manifest.git.ok_or("missing full git state")?;
    assert_eq!(state.worktree_commit, fresh.worktree_commit);
    assert_eq!(state.index_commit, fresh.index_commit);

    // Attributes outside the tree can change even when no paths did.
    // Keep the raw bytes rather than the normalised check-in contents.
    let attrs = g.git_path("info/attributes")?;
    fs::write(&attrs, "a text eol=lf\n")?;
    fs::write(root.join("a"), b"raw\r\n")?;
    let start = common::logged_git_calls().len();
    let converted = capture(&store, &request(&root, &policy, Some(id)))?;
    let ran = common::git_commands(&common::logged_git_calls(), start);
    assert!(ran.iter().any(|cmd| cmd.starts_with("add -A")));
    let work = converted
        .manifest
        .git
        .ok_or("missing git state")?
        .worktree_commit;
    assert_eq!(g.run(&["show", &format!("{work}:a")])?, b"raw\r\n");
    fs::remove_file(attrs)?;

    // Equal counts alone cannot prove membership. Replace the previously
    // carried file with a new one while the old path becomes ignored.
    fs::write(g.git_path("info/exclude")?, "untracked file\n")?;
    fs::write(root.join("new file"), "new\n")?;
    let start = common::logged_git_calls().len();
    let third = capture(&store, &request(&root, &policy, Some(id)))?;
    let ran = common::git_commands(&common::logged_git_calls(), start);
    assert!(ran.iter().any(|cmd| cmd.starts_with("add -A")));
    let paths = third.manifest.git.ok_or("no git state")?.worktree_mtimes;
    assert!(paths.iter().any(|(path, _)| path.as_str() == "new file"));
    assert!(
        !paths
            .iter()
            .any(|(path, _)| path.as_str() == "untracked file")
    );
    Ok(())
}

#[test]
fn incremental_tree_rechecks_bytes_modes_and_membership() {
    common::run_with_logged_git("incremental_tree_child", LoggedGit::Plain).unwrap();
}

fn sample_for(pattern: &str) -> String {
    let name = pattern.replace('*', "x");
    if matches!(pattern, ".aws" | ".ssh" | ".gnupg") {
        format!("{name}/inner")
    } else {
        name
    }
}

fn secret_fixture(root: &Path) -> Fallible {
    for base in ["", "precious/"] {
        for pattern in SECRET_PATTERNS {
            let path = root.join(format!("{base}{}", sample_for(pattern)));
            fs::create_dir_all(path.parent().ok_or("parent")?)?;
            fs::write(&path, "secret")?;
        }
    }
    fs::write(root.join("precious/keep.txt"), "keep")?;
    fs::create_dir_all(root.join("node_modules/pkg"))?;
    fs::write(root.join("node_modules/pkg/cert.pem"), "fixture")?;
    fs::write(root.join("node_modules/pkg/.env"), "leak")?;
    fs::create_dir_all(root.join("node_modules/pkg/build/Release"))?;
    fs::write(
        root.join("node_modules/pkg/build/Release/pkg.node"),
        "addon",
    )?;
    fs::write(root.join(".fabricignore"), "scratch\n")?;
    fs::create_dir_all(root.join("scratch"))?;
    fs::write(root.join("scratch/out.bin"), "excluded")?;
    Ok(())
}

#[test]
fn every_secret_pattern_keeps_its_file_out_of_the_manifest() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("plain");
    secret_fixture(&root).unwrap();

    let store = store_in(dir.path()).unwrap();
    let mut policy = IgnorePolicy::default();
    policy.load_fabricignore(&root).unwrap();
    let Captured { manifest, report } = capture(&store, &request(&root, &policy, None)).unwrap();
    assert!(manifest.git.is_none());
    assert_eq!(report.bundle, None);

    let files: Vec<&str> = manifest.files.iter().map(|e| e.rel_path.as_str()).collect();
    for base in ["", "precious/"] {
        for pattern in SECRET_PATTERNS {
            let sample = format!("{base}{}", sample_for(pattern));
            let rel = RelPath::parse(&sample).unwrap();
            assert!(
                report.denied.contains(&rel),
                "{pattern}: {sample} not denied"
            );
            assert!(
                !files.contains(&sample.as_str()),
                "{pattern}: {sample} in manifest"
            );
        }
    }
    assert!(files.contains(&"precious/keep.txt"));
    assert!(files.contains(&"node_modules/pkg/cert.pem"));
    assert!(!files.contains(&"node_modules/pkg/.env"));
    assert!(!files.contains(&"scratch/out.bin"));
    assert_eq!(
        report.excluded,
        vec![RelPath::parse("scratch/out.bin").unwrap()]
    );
    assert!(files.contains(&".fabricignore"));
    assert_eq!(manifest.caches.len(), 1);
    assert_eq!(manifest.caches[0].carry, CarryState::Partial);
    assert_eq!(manifest.caches[0].native_files, 1);
    assert_eq!(report.denied.len(), SECRET_PATTERNS.len() * 2 + 1);
    // The manifest names every path that stayed behind, so the target can
    // say what it will not find: each secret, and the exclusion.
    let mut expected: Vec<LeftBehind> = report
        .denied
        .iter()
        .map(|path| LeftBehind {
            path: path.clone(),
            reason: LeaveReason::Secret,
        })
        .chain([LeftBehind {
            path: RelPath::parse("scratch/out.bin").unwrap(),
            reason: LeaveReason::Excluded,
        }])
        .collect();
    expected.sort_by(|a, b| a.path.cmp(&b.path));
    assert_eq!(manifest.left_behind, expected);
}

fn worktree_paths(
    root: &Path,
    manifest: &fabric_core::snapshot::SnapshotManifest,
) -> Fallible<Vec<String>> {
    let w = manifest
        .git
        .as_ref()
        .ok_or("no git state")?
        .worktree_commit
        .clone();
    Ok(
        git_text(root, &["ls-tree", "-r", "--name-only", w.as_str()])?
            .lines()
            .map(str::to_owned)
            .collect(),
    )
}

#[test]
fn a_gitignore_negation_cannot_put_a_secret_into_the_worktree_commit() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("work");
    make_repo(&root).unwrap();
    fs::write(
        root.join(".gitignore"),
        "*.log\nnode_modules/\n*.local\n!.env.local\n",
    )
    .unwrap();
    fs::write(root.join(".env.local"), "TOKEN=1\n").unwrap();
    fs::create_dir(root.join("keys")).unwrap();
    fs::write(root.join("keys/server.pem"), "pem\n").unwrap();
    fs::write(root.join(".fabricignore"), "keys\n").unwrap();
    let store = store_in(dir.path()).unwrap();
    let mut policy = IgnorePolicy::default();
    policy.load_fabricignore(&root).unwrap();
    let Captured { manifest, report } = capture(&store, &request(&root, &policy, None)).unwrap();

    let mut denied = report.denied_untracked.clone();
    denied.sort();
    assert_eq!(
        denied,
        vec![
            RelPath::parse(".env").unwrap(),
            RelPath::parse(".env.local").unwrap(),
            RelPath::parse("keys/server.pem").unwrap(),
        ]
    );
    let paths = worktree_paths(&root, &manifest).unwrap();
    assert!(paths.contains(&".gitignore".to_owned()));
    assert!(paths.contains(&"new.txt".to_owned()));
    for secret in [".env", ".env.local", "keys/server.pem"] {
        assert!(
            !paths.contains(&secret.to_owned()),
            "{secret} in W: {paths:?}"
        );
    }
    assert!(matches!(
        policy.add_exclude("!.env"),
        Err(PolicyError::BadPolicyPattern { .. })
    ));
}

#[test]
fn an_untracked_nested_repository_is_left_behind_and_named() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("work");
    make_repo(&root).unwrap();
    let nested = root.join("nested");
    fs::create_dir(&nested).unwrap();
    fs::write(nested.join("inner.txt"), "inner\n").unwrap();
    git(&nested).run(&["init", "-q"]).unwrap();
    let mut store = store_in(dir.path()).unwrap();
    let policy = IgnorePolicy::default();
    let Captured { manifest, report } = capture(&store, &request(&root, &policy, None)).unwrap();
    assert_eq!(
        report.nested_repositories,
        vec![RelPath::parse("nested").unwrap()]
    );
    assert_eq!(
        report.denied_untracked,
        vec![RelPath::parse(".env").unwrap()]
    );
    let paths = worktree_paths(&root, &manifest).unwrap();
    assert!(!paths.iter().any(|p| p.starts_with("nested")), "{paths:?}");

    let snapshot = store.publish(&manifest).unwrap();
    let target = dir.path().join("restored");
    restore_into(&store, snapshot, &target).unwrap();
    assert!(!target.join("nested").exists());
    assert_eq!(
        fs::read_to_string(target.join("new.txt")).unwrap(),
        "untracked\n"
    );
}

fn hostile_repo(root: &Path, outside: &Path) -> Fallible {
    fs::create_dir(root)?;
    fs::write(root.join("tracked.txt"), "tracked\n")?;
    symlink(outside, root.join("escape"))?;
    let g = git(root);
    g.run(&["init", "-q", "-b", "main"])?;
    g.run(&["add", "-A"])?;
    g.run(&["commit", "-q", "-m", "one"])?;
    Ok(())
}

#[test]
fn a_hostile_manifest_cannot_write_through_a_link_or_over_a_file() {
    let dir = tempfile::tempdir().unwrap();
    let outside = dir.path().join("outside");
    fs::create_dir(&outside).unwrap();
    let root = dir.path().join("work");
    hostile_repo(&root, &outside).unwrap();
    let mut store = store_in(dir.path()).unwrap();
    let policy = IgnorePolicy::default();
    let Captured { manifest, report } = capture(&store, &request(&root, &policy, None)).unwrap();
    assert_eq!(
        report.escaping_symlinks,
        vec![RelPath::parse("escape").unwrap()]
    );

    let evil = store.objects().put_bytes(b"evil").unwrap();
    let entry = |path: &str| Entry {
        rel_path: RelPath::parse(path).unwrap(),
        kind: EntryKind::File {
            size: evil.size,
            chunks: evil.chunks.clone(),
        },
        mode: Mode::new(0o644).unwrap(),
        mtime_ns: 0,
    };

    // A path below a working-tree link is refused before it can publish.
    let mut through_link = manifest.clone();
    through_link.files = vec![entry("escape/evil")];
    let err = store.publish(&through_link).unwrap_err();
    assert!(
        matches!(&err, StoreError::Manifest(ManifestError::TreesNest { files, worktree })
            if files.as_str() == "escape/evil" && worktree.as_str() == "escape"),
        "{err}"
    );
    // Validation sees the working tree only through `worktree_mtimes`, which
    // a peer can leave the link out of; the writer still refuses the path.
    let git_state = through_link.git.as_mut().unwrap();
    git_state
        .worktree_mtimes
        .retain(|(path, _)| path.as_str() != "escape");
    let id = store.publish(&through_link).unwrap();
    let target = dir.path().join("t1");
    let err = restore_into(&store, id, &target).unwrap_err();
    assert!(
        matches!(err, RestoreError::Write(WriteError::ThroughSymlink { .. })),
        "{err}"
    );
    assert!(fs::read_dir(&outside).unwrap().next().is_none());
    assert!(matches!(
        restore_state(&target).unwrap(),
        RestoreState::HalfRestored { .. }
    ));
    assert!(!target.exists());

    // A path in both trees is refused before it can publish.
    let mut over_file = manifest.clone();
    over_file.files = vec![entry("tracked.txt")];
    let err = store.publish(&over_file).unwrap_err();
    assert!(
        matches!(&err, StoreError::Manifest(ManifestError::InBothTrees { path }) if path.as_str() == "tracked.txt"),
        "{err}"
    );

    let occupied = dir.path().join("occupied");
    fs::create_dir(&occupied).unwrap();
    fs::write(occupied.join("mine"), "do not touch").unwrap();
    let err = restore_into(&store, id, &occupied).unwrap_err();
    assert!(matches!(err, RestoreError::TargetNotEmpty { .. }), "{err}");
    assert_eq!(restore_state(&occupied).unwrap(), RestoreState::Present);
    assert_eq!(fs::read_dir(&occupied).unwrap().count(), 1);
}

#[test]
fn the_large_untracked_guard_names_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("work");
    make_repo(&root).unwrap();
    let store = store_in(dir.path()).unwrap();
    let policy = IgnorePolicy::default();

    let huge = root.join("huge.bin");
    File::create(&huge)
        .unwrap()
        .set_len((64 << 20) + 1)
        .unwrap();
    let err = capture(&store, &request(&root, &policy, None)).unwrap_err();
    assert!(
        matches!(&err, CaptureError::UntrackedTooLarge { paths }
            if paths == &[RelPath::parse("huge.bin").unwrap()]),
        "{err}"
    );
    let mut allowed = request(&root, &policy, None);
    allowed.allow_large_untracked = true;
    assert!(capture(&store, &allowed).is_ok());
}

/// A repository with every kind of change, a store and the default policy.
struct BusyFixture {
    dir: tempfile::TempDir,
    root: PathBuf,
    store: Store,
    policy: IgnorePolicy,
}

impl BusyFixture {
    fn new() -> Fallible<BusyFixture> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("work");
        make_repo(&root)?;
        let store = store_in(dir.path())?;
        Ok(BusyFixture {
            dir,
            root,
            store,
            policy: IgnorePolicy::default(),
        })
    }

    /// Captures at `root` and returns the refusal, or `None` when capture succeeds.
    fn capture_at(&self, root: &Path) -> Option<CaptureError> {
        capture(&self.store, &request(root, &self.policy, None)).err()
    }

    fn capture_err(&self) -> Option<CaptureError> {
        self.capture_at(&self.root)
    }
}

#[test]
fn a_merge_in_progress_is_refused() {
    let fixture = BusyFixture::new().unwrap();
    let merge_head = git(&fixture.root).git_path("MERGE_HEAD").unwrap();
    fs::write(&merge_head, "0000000000000000000000000000000000000000\n").unwrap();
    let err = fixture.capture_err().unwrap();
    assert!(
        matches!(
            err,
            CaptureError::GitBusy {
                reason: BusyReason::Merge
            }
        ),
        "{err}"
    );
}

#[test]
fn a_linked_worktree_is_refused() {
    let fixture = BusyFixture::new().unwrap();
    let linked = fixture.dir.path().join("linked");
    git(&fixture.root)
        .run(&["worktree", "add", "-q", linked.to_str().unwrap(), "feature"])
        .unwrap();
    let err = fixture.capture_at(&linked).unwrap();
    assert!(
        matches!(err, CaptureError::GitLinkedWorktree { .. }),
        "{err}"
    );
}

#[test]
fn a_root_below_the_top_level_is_refused() {
    let fixture = BusyFixture::new().unwrap();
    let err = fixture.capture_at(&fixture.root.join("d")).unwrap();
    assert!(
        matches!(err, CaptureError::NotRepositoryRoot { .. }),
        "{err}"
    );
}

#[test]
fn a_rebase_in_progress_is_refused() {
    let fixture = BusyFixture::new().unwrap();
    fs::create_dir(git(&fixture.root).git_path("rebase-merge").unwrap()).unwrap();
    let err = fixture.capture_err().unwrap();
    assert!(
        matches!(
            err,
            CaptureError::GitBusy {
                reason: BusyReason::Rebase
            }
        ),
        "{err}"
    );
}

#[test]
fn a_held_index_lock_is_refused() {
    let fixture = BusyFixture::new().unwrap();
    fs::write(git(&fixture.root).git_path("index.lock").unwrap(), "").unwrap();
    let err = fixture.capture_err().unwrap();
    assert!(
        matches!(
            err,
            CaptureError::GitBusy {
                reason: BusyReason::IndexLocked
            }
        ),
        "{err}"
    );
}

#[test]
fn unmerged_index_entries_are_refused() {
    let fixture = BusyFixture::new().unwrap();
    // A stash applied over a conflicting commit leaves unmerged entries and no MERGE_HEAD.
    let g = git(&fixture.root);
    g.run(&["stash", "push", "-q"]).unwrap();
    fs::write(fixture.root.join("a"), "a committed\n").unwrap();
    g.run(&["commit", "-q", "-am", "conflicting"]).unwrap();
    assert!(!g.succeeds(&["stash", "apply", "-q"]).unwrap());
    let err = fixture.capture_err().unwrap();
    assert!(
        matches!(
            err,
            CaptureError::GitBusy {
                reason: BusyReason::Conflicts
            }
        ),
        "{err}"
    );
}

#[test]
fn a_repository_git_cannot_read_is_an_error_not_a_plain_directory() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("work");
    one_commit_repo(&root).unwrap();
    let config = root.join(".git/config");
    let mut text = fs::read_to_string(&config).unwrap();
    text.push_str("[broken\n");
    fs::write(&config, text).unwrap();
    let store = store_in(dir.path()).unwrap();
    let policy = IgnorePolicy::default();
    let err = capture(&store, &request(&root, &policy, None)).unwrap_err();
    assert!(matches!(err, CaptureError::Git(_)), "{err}");
}

#[test]
fn a_shallow_clone_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let upstream = dir.path().join("upstream");
    fs::create_dir(&upstream).unwrap();
    let u = git(&upstream);
    u.run(&["init", "-q", "-b", "main"]).unwrap();
    for message in ["one", "two"] {
        u.run(&["commit", "-q", "--allow-empty", "-m", message])
            .unwrap();
    }
    let url = format!("file://{}", upstream.display());
    git(dir.path())
        .run(&["clone", "-q", "--depth", "1", &url, "work"])
        .unwrap();
    let store = store_in(dir.path()).unwrap();
    let policy = IgnorePolicy::default();
    let root = dir.path().join("work");
    let err = capture(&store, &request(&root, &policy, None)).unwrap_err();
    assert!(matches!(err, CaptureError::GitShallow), "{err}");
}

#[test]
fn an_intent_to_add_entry_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("work");
    make_repo(&root).unwrap();
    git(&root).run(&["add", "-N", "new.txt"]).unwrap();
    let store = store_in(dir.path()).unwrap();
    let policy = IgnorePolicy::default();
    let err = capture(&store, &request(&root, &policy, None)).unwrap_err();
    assert!(
        matches!(
            &err,
            CaptureError::GitIndexFlag { path, flag: IndexFlag::IntentToAdd }
                if path.as_str() == "new.txt"
        ),
        "{err}"
    );
}

#[test]
fn a_sparse_checkout_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("work");
    make_repo(&root).unwrap();
    let g = git(&root);
    g.run(&["stash", "push", "-q", "--include-untracked"])
        .unwrap();
    g.run(&["sparse-checkout", "set", "--no-cone", "/a", "/d/"])
        .unwrap();
    assert!(!root.join("exec.sh").exists());
    let store = store_in(dir.path()).unwrap();
    let policy = IgnorePolicy::default();
    let err = capture(&store, &request(&root, &policy, None)).unwrap_err();
    assert!(
        matches!(
            &err,
            CaptureError::GitIndexFlag {
                flag: IndexFlag::SkipWorktree,
                ..
            }
        ),
        "{err}"
    );
}

#[test]
fn an_assume_unchanged_entry_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("work");
    make_repo(&root).unwrap();
    git(&root)
        .run(&["update-index", "--assume-unchanged", "d/b"])
        .unwrap();
    let store = store_in(dir.path()).unwrap();
    let policy = IgnorePolicy::default();
    let err = capture(&store, &request(&root, &policy, None)).unwrap_err();
    assert!(
        matches!(
            &err,
            CaptureError::GitIndexFlag { path, flag: IndexFlag::AssumeUnchanged }
                if path.as_str() == "d/b"
        ),
        "{err}"
    );
}

#[test]
fn an_lfs_filter_on_an_untracked_file_is_refused() {
    let fixture = BusyFixture::new().unwrap();
    // Set only in .git/info/attributes.
    let info = git(&fixture.root).git_path("info/attributes").unwrap();
    fs::write(&info, "*.bin filter=lfs\n").unwrap();
    fs::write(fixture.root.join("blob.bin"), "large\n").unwrap();
    let err = fixture.capture_err().unwrap();
    assert!(
        matches!(&err, CaptureError::GitLfsUnsupported { path } if path.as_str() == "blob.bin"),
        "{err}"
    );
}

/// A clean filter puts what it makes of a file into `W`, and restore
/// writes blobs with no smudge, so the target would hold the cleaned bytes:
/// git-crypt's ciphertext where the agent had plaintext. An attribute
/// whose driver is not configured changes nothing and is not refused.
#[test]
fn a_path_under_a_configured_clean_filter_is_refused() {
    let fixture = BusyFixture::new().unwrap();
    fs::write(fixture.root.join(".gitattributes"), "*.up filter=upper\n").unwrap();
    fs::write(fixture.root.join("note.up"), "plain\n").unwrap();
    assert!(fixture.capture_err().is_none());
    git(&fixture.root)
        .run(&["config", "filter.upper.clean", "tr a-z A-Z"])
        .unwrap();
    let err = fixture.capture_err().unwrap();
    assert!(
        matches!(
            &err,
            CaptureError::GitFilterUnsupported { path, filter }
                if path.as_str() == "note.up" && filter == "upper"
        ),
        "{err}"
    );
}

type Listing = BTreeMap<String, (String, u32, i64, i64)>;

fn listing(root: &Path) -> Fallible<Listing> {
    fn walk(base: &Path, rel: &str, out: &mut Listing) -> Fallible {
        for entry in fs::read_dir(base.join(rel))? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let path = if rel.is_empty() {
                name
            } else {
                format!("{rel}/{name}")
            };
            let meta = fs::symlink_metadata(base.join(&path))?;
            let kind = if meta.file_type().is_symlink() {
                format!("link:{}", fs::read_link(base.join(&path))?.display())
            } else if meta.is_dir() {
                "dir".to_owned()
            } else {
                format!("file:{}", fs::read_to_string(base.join(&path))?)
            };
            out.insert(
                path.clone(),
                (kind, meta.mode() & 0o777, meta.mtime(), meta.mtime_nsec()),
            );
            if meta.is_dir() {
                walk(base, &path, out)?;
            }
        }
        Ok(())
    }
    let mut out = BTreeMap::new();
    walk(root, "", &mut out)?;
    Ok(out)
}

#[test]
fn a_secret_in_the_harness_state_is_left_behind_and_named() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("plain");
    let state = dir.path().join("state");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(state.join("sessions")).unwrap();
    fs::write(state.join("sessions/s1.jsonl"), "{}\n").unwrap();
    fs::write(state.join(".credentials.json"), "{\"token\":1}\n").unwrap();

    let store = store_in(dir.path()).unwrap();
    let policy = IgnorePolicy::default();
    let mut req = request(&root, &policy, None);
    req.harness_state = Some(&state);
    let Captured { manifest, report } = capture(&store, &req).unwrap();
    let paths: Vec<&str> = manifest
        .harness_state
        .entries
        .iter()
        .map(|e| e.rel_path.as_str())
        .collect();
    assert_eq!(paths, vec!["sessions", "sessions/s1.jsonl"]);
    assert_eq!(
        report.denied_harness,
        vec![RelPath::parse(".credentials.json").unwrap()]
    );
}

/// Files go into the store before the manifest is built, so a file that must
/// stay behind must not become an object either.
#[test]
fn bytes_that_stay_behind_never_become_an_object() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("plain");
    let state = dir.path().join("state");
    fs::create_dir_all(root.join("node_modules/pkg")).unwrap();
    fs::create_dir_all(&state).unwrap();
    for i in 0..40 {
        fs::write(root.join(format!("f{i}.txt")), format!("file {i}\n")).unwrap();
        fs::write(state.join(format!("s{i}.jsonl")), format!("line {i}\n")).unwrap();
    }
    fs::write(root.join(".env"), "TOKEN=1\n").unwrap();
    fs::write(root.join("node_modules/pkg/.env"), "TOKEN=2\n").unwrap();
    fs::write(root.join("out.skip"), "excluded\n").unwrap();
    fs::write(state.join(".credentials.json"), "{\"token\":3}\n").unwrap();

    let store = store_in(dir.path()).unwrap();
    let mut policy = IgnorePolicy::default();
    policy.add_exclude("*.skip").unwrap();
    let mut req = request(&root, &policy, None);
    req.harness_state = Some(&state);
    capture(&store, &req).unwrap();
    let held = |bytes: &str| store.objects().stored_len(ChunkId::of(bytes.as_bytes()));
    for carried in ["file 0\n", "file 39\n", "line 0\n", "line 39\n"] {
        assert!(held(carried).is_ok(), "{carried}");
    }
    for left in ["TOKEN=1\n", "TOKEN=2\n", "excluded\n", "{\"token\":3}\n"] {
        assert!(
            matches!(held(left), Err(ObjectError::Missing { .. })),
            "{left}"
        );
    }
}

#[test]
fn a_git_file_in_a_plain_directory_is_left_behind_and_named() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("plain");
    fs::create_dir_all(root.join("checkout")).unwrap();
    fs::write(root.join("checkout/.git"), "gitdir: ../../elsewhere\n").unwrap();
    fs::write(root.join("checkout/x.txt"), "x\n").unwrap();
    let store = store_in(dir.path()).unwrap();
    let policy = IgnorePolicy::default();
    let Captured { manifest, report } = capture(&store, &request(&root, &policy, None)).unwrap();
    let files: Vec<&str> = manifest.files.iter().map(|e| e.rel_path.as_str()).collect();
    assert_eq!(files, vec!["checkout", "checkout/x.txt"]);
    assert_eq!(
        report.nested_repositories,
        vec![RelPath::parse("checkout").unwrap()]
    );
}

#[test]
fn an_mtime_before_1970_is_refused_not_rewritten() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("plain");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("old.txt"), "old\n").unwrap();
    let half_second_before = UNIX_EPOCH - Duration::from_millis(500);
    File::open(root.join("old.txt"))
        .unwrap()
        .set_modified(half_second_before)
        .unwrap();
    let store = store_in(dir.path()).unwrap();
    let policy = IgnorePolicy::default();
    let err = capture(&store, &request(&root, &policy, None)).unwrap_err();
    assert!(
        matches!(&err, CaptureError::MtimeBeforeEpoch { path } if path.as_str() == "old.txt"),
        "{err}"
    );
}

#[test]
fn a_link_target_that_is_not_utf8_is_refused_not_rewritten() {
    use std::os::unix::ffi::OsStrExt;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("plain");
    fs::create_dir_all(&root).unwrap();
    symlink(std::ffi::OsStr::from_bytes(b"bad\xff"), root.join("link")).unwrap();
    let store = store_in(dir.path()).unwrap();
    let policy = IgnorePolicy::default();
    let err = capture(&store, &request(&root, &policy, None)).unwrap_err();
    assert!(
        matches!(&err, CaptureError::NotUtf8 { path } if path == "link"),
        "{err}"
    );
}

fn plain_tree(root: &Path, state: &Path) -> Fallible {
    fs::create_dir_all(root.join("a/b"))?;
    fs::create_dir_all(root.join("empty"))?;
    fs::write(root.join("a/b/deep.txt"), "deep\n")?;
    fs::write(root.join("run.sh"), "#!/bin/sh\n")?;
    fs::set_permissions(root.join("run.sh"), fs::Permissions::from_mode(0o750))?;
    symlink("a/b/deep.txt", root.join("alias"))?;
    set_mtime(&root.join("a/b/deep.txt"), 1_500_000_000, 999)?;
    set_mtime(&root.join("a/b"), 1_500_000_001, 1)?;
    set_mtime(&root.join("empty"), 1_500_000_002, 2)?;
    fs::create_dir_all(state.join("sessions/s1"))?;
    fs::write(state.join("sessions/s1/tool.txt"), "tool\n")?;
    fs::write(state.join("sessions/s1.jsonl"), "{}\n")?;
    Ok(())
}

/// Carry keys that write a file into the workspace the first time capture asks, after the listing.
struct WritesLate<'a> {
    file: &'a Path,
}

impl CarryKeys for WritesLate<'_> {
    fn key(&self, _class: CacheClass, _path: &RelPath) -> CarryKey {
        if !self.file.exists() {
            // A failed write leaves nothing to find, and the test's assertion fails.
            let _ = fs::write(self.file, "written after the listing\n");
        }
        CarryKey::Unmeasured
    }

    fn remake(&self, _class: CacheClass, _path: &RelPath) -> Remake {
        Remake::Nothing
    }
}

/// A file a still-running harness writes after its directory was listed fails the capture instead of being left out.
#[test]
fn a_file_added_after_the_listing_fails_the_capture() {
    for repository in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("work");
        fs::create_dir_all(root.join("node_modules/pkg")).unwrap();
        fs::write(root.join("node_modules/pkg/index.js"), "1;\n").unwrap();
        fs::write(root.join("a.txt"), "a\n").unwrap();
        if repository {
            fs::write(root.join(".gitignore"), "node_modules/\n").unwrap();
            let g = git(&root);
            g.run(&["init", "-q", "-b", "main"]).unwrap();
            g.run(&["add", "-A"]).unwrap();
            g.run(&["commit", "-q", "-m", "one"]).unwrap();
        }
        let store = store_in(dir.path()).unwrap();
        let policy = IgnorePolicy::default();
        for late in ["late.txt", "node_modules/pkg/late.js"] {
            let file = root.join(late);
            let keys = WritesLate { file: &file };
            let mut req = request(&root, &policy, None);
            req.carry_keys = &keys;
            let err = capture(&store, &req).unwrap_err();
            assert!(
                matches!(&err, CaptureError::WorkspaceChanged { path } if path.as_str() == late),
                "repository {repository}: {err}"
            );
            fs::remove_file(&file).unwrap();
        }
    }
}

/// Carry keys that append a line to `file` the first time capture asks, after `W` was built.
struct AppendsLate<'a> {
    file: &'a Path,
    done: std::cell::Cell<bool>,
}

impl CarryKeys for AppendsLate<'_> {
    fn key(&self, _class: CacheClass, _path: &RelPath) -> CarryKey {
        if !self.done.replace(true) {
            // A failed write leaves the file as it was, and the test's assertion fails.
            let _ = fs::OpenOptions::new()
                .append(true)
                .open(self.file)
                .and_then(|mut file| std::io::Write::write_all(&mut file, b"written late\n"));
        }
        CarryKey::Unmeasured
    }

    fn remake(&self, _class: CacheClass, _path: &RelPath) -> Remake {
        Remake::Nothing
    }
}

/// A tracked file written after `W` was built and its mtimes were read
/// fails the capture, instead of travelling with the bytes it had before.
#[test]
fn a_tracked_file_written_after_w_was_built_fails_the_capture() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("work");
    fs::create_dir_all(root.join("node_modules/pkg")).unwrap();
    fs::write(root.join("node_modules/pkg/index.js"), "1;\n").unwrap();
    fs::write(root.join("a.txt"), "a\n").unwrap();
    fs::write(root.join(".gitignore"), "node_modules/\n").unwrap();
    let g = git(&root);
    g.run(&["init", "-q", "-b", "main"]).unwrap();
    g.run(&["add", "-A"]).unwrap();
    g.run(&["commit", "-q", "-m", "one"]).unwrap();
    let store = store_in(dir.path()).unwrap();
    let policy = IgnorePolicy::default();
    let file = root.join("a.txt");
    let keys = AppendsLate {
        file: &file,
        done: std::cell::Cell::new(false),
    };
    let mut req = request(&root, &policy, None);
    req.carry_keys = &keys;
    let err = capture(&store, &req).unwrap_err();
    assert!(
        matches!(&err, CaptureError::WorkspaceChanged { path } if path.as_str() == "a.txt"),
        "{err}"
    );
}

/// A harness state directory that gains a file while capture stores it
/// fails the capture, as a workspace does: a file the adapter wrote after
/// the directory was listed would be missing from the snapshot. The
/// directory here is the store's own `objects/`, which capture writes into
/// as it stores each file it listed there.
#[test]
fn a_harness_file_added_after_the_listing_fails_the_capture() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("plain");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("a.txt"), "a\n").unwrap();
    let store = store_in(dir.path()).unwrap();
    let policy = IgnorePolicy::default();
    let objects = dir.path().join("store/objects");
    let mut req = request(&root, &policy, None);
    req.harness_state = Some(&objects);
    let err = capture(&store, &req).unwrap_err();
    assert!(
        matches!(&err, CaptureError::WorkspaceChanged { .. }),
        "{err}"
    );
}

/// Carry keys that, the first time capture asks, append to `grows` and
/// write `appears`, as a dev server writes and rotates its log.
struct WritesAside<'a> {
    grows: &'a Path,
    appears: &'a Path,
}

impl CarryKeys for WritesAside<'_> {
    fn key(&self, _class: CacheClass, _path: &RelPath) -> CarryKey {
        if !self.appears.exists() {
            // A failed write leaves nothing changed, and the test proves nothing.
            let _ = fs::OpenOptions::new()
                .append(true)
                .open(self.grows)
                .and_then(|mut file| std::io::Write::write_all(&mut file, b"one more line\n"));
            let _ = fs::write(self.appears, "rotated\n");
        }
        CarryKey::Unmeasured
    }

    fn remake(&self, _class: CacheClass, _path: &RelPath) -> Remake {
        Remake::Nothing
    }
}

/// Carry keys that leave out `node_modules` and `target`, and write a file
/// into the first the first time capture asks, after the listing.
struct LeavesOut<'a> {
    paths: Vec<RelPath>,
    appears: &'a Path,
}

impl CarryKeys for LeavesOut<'_> {
    fn key(&self, _class: CacheClass, _path: &RelPath) -> CarryKey {
        // A failed write leaves nothing changed, and the test's assertion fails.
        let _ = fs::write(self.appears, "2;\n");
        CarryKey::Unmeasured
    }

    fn remake(&self, _class: CacheClass, path: &RelPath) -> Remake {
        if self.paths.contains(path) {
            Remake::NextBuild
        } else {
            Remake::Nothing
        }
    }

    fn left_out(&self) -> &[RelPath] {
        &self.paths
    }
}

/// A cache the keys leave out keeps its row, which says it did not travel
/// and what makes it again, and nothing of it is stored, waited for or
/// restored; a secret under it is still named. The directory of a cache's
/// name that holds a tracked file is the project's own and is stored whole.
#[test]
fn a_cache_the_keys_leave_out_keeps_only_its_row() {
    for repository in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("work");
        for (path, text) in [
            ("Cargo.toml", ""),
            ("package.json", "{}\n"),
            (".gitignore", "node_modules/\ntarget/\ndist/\n"),
            ("node_modules/pkg/index.js", "1;\n"),
            ("node_modules/pkg/addon.node", "addon"),
            ("node_modules/pkg/.env", "TOKEN=1\n"),
            ("target/notes.txt", "tracked\n"),
            ("target/debug/app", "app\n"),
            ("dist/app.js", "app\n"),
        ] {
            let path = root.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        fs::create_dir(root.join("node_modules/empty")).unwrap();
        if repository {
            let g = git(&root);
            g.run(&["init", "-q", "-b", "main"]).unwrap();
            g.run(&["add", "-A"]).unwrap();
            g.run(&["add", "-f", "target/notes.txt"]).unwrap();
            g.run(&["commit", "-q", "-m", "one"]).unwrap();
        }
        let mut store = store_in(dir.path()).unwrap();
        let policy = IgnorePolicy::default();
        let appears = root.join("node_modules/pkg/late.js");
        let keys = LeavesOut {
            paths: ["node_modules", "target"]
                .map(|path| RelPath::parse(path).unwrap())
                .to_vec(),
            appears: &appears,
        };
        let mut req = request(&root, &policy, None);
        req.carry_keys = &keys;
        let captured = capture(&store, &req).unwrap();
        assert!(appears.exists(), "nothing was written");
        let row = |path: &str| {
            let at = captured.manifest.caches.iter();
            at.clone()
                .find(|row| row.path.as_str() == path)
                .map(|row| (row.carry, row.remake.clone(), row.native_files))
        };
        assert_eq!(
            row("node_modules"),
            Some((CarryState::NotCarried, Remake::NextBuild, 0)),
            "repository {repository}"
        );
        assert_eq!(
            row("dist"),
            Some((CarryState::Carried, Remake::Nothing, 0)),
            "repository {repository}"
        );
        assert_eq!(
            captured.manifest.left_behind,
            vec![LeftBehind {
                path: RelPath::parse("node_modules/pkg/.env").unwrap(),
                reason: LeaveReason::Secret,
            }],
            "repository {repository}"
        );
        let snapshot = store.publish(&captured.manifest).unwrap();
        let target = dir.path().join("restored");
        restore_into(&store, snapshot, &target).unwrap();
        assert!(!target.join("node_modules").exists());
        assert_eq!(fs::read(target.join("dist/app.js")).unwrap(), b"app\n");
        // Only a repository says which files are the project's own.
        assert_eq!(
            row("target").map(|(carry, ..)| carry),
            Some(if repository {
                CarryState::Carried
            } else {
                CarryState::NotCarried
            })
        );
        assert_eq!(target.join("target/debug/app").exists(), repository);
    }
}

/// A file the snapshot never carries, here one `.fabricignore` excludes,
/// may change or appear while capture runs, as a running dev server's log
/// does, in the root or beside carried files: it is not in the snapshot
/// either way, so the capture goes on. In a repository the log is listed
/// as untracked, or, when git ignores it too as most repositories ignore
/// `*.log`, with the ignored files.
#[test]
fn a_file_the_snapshot_leaves_out_may_change_while_capture_runs() {
    for (repository, gitignored) in [(false, false), (true, false), (true, true)] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("work");
        fs::create_dir_all(root.join("node_modules/pkg")).unwrap();
        fs::create_dir_all(root.join("logs")).unwrap();
        fs::write(root.join("node_modules/pkg/index.js"), "1;\n").unwrap();
        fs::write(root.join("logs/README"), "logs\n").unwrap();
        fs::write(root.join(".fabricignore"), "*.log\n").unwrap();
        if repository {
            let ignore = if gitignored {
                "node_modules/\n*.log\n"
            } else {
                "node_modules/\n"
            };
            fs::write(root.join(".gitignore"), ignore).unwrap();
            let g = git(&root);
            g.run(&["init", "-q", "-b", "main"]).unwrap();
            g.run(&["add", "-A"]).unwrap();
            g.run(&["commit", "-q", "-m", "one"]).unwrap();
        }
        fs::write(root.join("dev.log"), "started\n").unwrap();
        let store = store_in(dir.path()).unwrap();
        let mut policy = IgnorePolicy::default();
        policy.load_fabricignore(&root).unwrap();
        let (grows, appears) = (root.join("dev.log"), root.join("logs/dev.1.log"));
        let keys = WritesAside {
            grows: &grows,
            appears: &appears,
        };
        let mut req = request(&root, &policy, None);
        req.carry_keys = &keys;
        let captured = capture(&store, &req);
        assert!(
            appears.exists(),
            "repository {repository}, gitignored {gitignored}: nothing was written"
        );
        let Captured { manifest, .. } = captured
            .unwrap_or_else(|e| panic!("repository {repository}, gitignored {gitignored}: {e}"));
        assert!(
            !manifest
                .files
                .iter()
                .any(|e| matches!(e.rel_path.as_str(), "dev.log" | "logs/dev.1.log")),
            "repository {repository}, gitignored {gitignored}"
        );
    }
}

/// git leaves a directory it cannot read out of its listings, with a
/// warning, as a container's database volume owned by another user: the
/// walk that finds empty directories leaves it out too and the report
/// names it, instead of failing every capture of the repository.
#[test]
fn a_directory_capture_cannot_read_is_left_behind_and_named() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("work");
    fs::create_dir_all(root.join("pgdata")).unwrap();
    fs::write(root.join("pgdata/PG_VERSION"), "17\n").unwrap();
    fs::write(root.join("a.txt"), "a\n").unwrap();
    fs::write(root.join(".gitignore"), "pgdata/\n").unwrap();
    let g = git(&root);
    g.run(&["init", "-q", "-b", "main"]).unwrap();
    g.run(&["add", "-A"]).unwrap();
    g.run(&["commit", "-q", "-m", "one"]).unwrap();
    let pgdata = root.join("pgdata");
    fs::set_permissions(&pgdata, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::read_dir(&pgdata).is_ok() {
        // Run as root, which reads any directory: nothing to prove here.
        fs::set_permissions(&pgdata, fs::Permissions::from_mode(0o755)).unwrap();
        return;
    }
    let store = store_in(dir.path()).unwrap();
    let policy = IgnorePolicy::default();
    let captured = capture(&store, &request(&root, &policy, None));
    fs::set_permissions(&pgdata, fs::Permissions::from_mode(0o755)).unwrap();
    let Captured { report, .. } = captured.unwrap();
    assert_eq!(report.unreadable, vec![RelPath::parse("pgdata").unwrap()]);
}

/// A cache git does not ignore, as a `node_modules` an agent installed
/// before anyone wrote a `.gitignore`, travels in `W` as an ignored cache
/// travels in the files: whole, with what only the full secret list names,
/// such as a package's test key. Otherwise the target holds a cache with a
/// hole that its sentinel calls whole. A secret the cache list names, and
/// one outside any cache, still stay behind.
#[test]
fn a_cache_git_does_not_ignore_travels_whole() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("work");
    one_commit_repo(&root).unwrap();
    fs::create_dir_all(root.join("node_modules/pkg/test")).unwrap();
    fs::write(root.join("node_modules/pkg/index.js"), "1;\n").unwrap();
    fs::write(root.join("node_modules/pkg/test/fixture.pem"), "fixture\n").unwrap();
    fs::write(root.join("node_modules/pkg/.env"), "TOKEN=1\n").unwrap();
    fs::write(root.join("server.pem"), "key\n").unwrap();
    let mut store = store_in(dir.path()).unwrap();
    let policy = IgnorePolicy::default();
    let Captured { manifest, report } = capture(&store, &request(&root, &policy, None)).unwrap();
    assert_eq!(
        report.denied_untracked,
        vec![
            RelPath::parse("node_modules/pkg/.env").unwrap(),
            RelPath::parse("server.pem").unwrap(),
        ]
    );
    let snapshot = store.publish(&manifest).unwrap();
    let target = dir.path().join("restored");
    restore_into(&store, snapshot, &target).unwrap();
    assert_eq!(
        fs::read_to_string(target.join("node_modules/pkg/test/fixture.pem")).unwrap(),
        "fixture\n"
    );
    assert!(target.join("node_modules/pkg/index.js").is_file());
    assert!(!target.join("node_modules/pkg/.env").exists());
    assert!(!target.join("server.pem").exists());
}

/// A directory with a cache's name that holds a tracked file is the
/// project's own, not a cache: an untracked key dropped beside the tracked
/// file, as a signing key in an Electron app's `build`, is judged by the
/// full secret list. It stays behind, the report names it, and it never
/// becomes an object in the repository.
#[test]
fn an_untracked_key_beside_a_tracked_file_under_a_cache_name_stays_behind() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("work");
    fs::create_dir_all(root.join("build")).unwrap();
    fs::write(root.join("package.json"), "{}\n").unwrap();
    fs::write(root.join("build/entitlements.plist"), "<plist/>\n").unwrap();
    let g = git(&root);
    g.run(&["init", "-q", "-b", "main"]).unwrap();
    g.run(&["add", "-A"]).unwrap();
    g.run(&["commit", "-q", "-m", "one"]).unwrap();
    fs::write(root.join("build/developer-id.p12"), "key\n").unwrap();
    let store = store_in(dir.path()).unwrap();
    let policy = IgnorePolicy::default();
    let Captured { report, .. } = capture(&store, &request(&root, &policy, None)).unwrap();
    assert_eq!(
        report.denied_untracked,
        vec![RelPath::parse("build/developer-id.p12").unwrap()]
    );
    let objects = g.run_text(&["rev-list", "--objects", "--all"]).unwrap();
    assert!(!objects.contains("developer-id.p12"), "{objects}");
}

#[test]
fn a_plain_directory_and_harness_state_round_trip_exactly() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("plain");
    let state = dir.path().join("state");
    plain_tree(&root, &state).unwrap();

    let mut store = store_in(dir.path()).unwrap();
    let policy = IgnorePolicy::default();
    let mut req = request(&root, &policy, None);
    req.harness_state = Some(&state);
    let Captured { manifest, report } = capture(&store, &req).unwrap();
    assert_eq!(report.files, 5);
    assert_eq!(manifest.harness_state.entries.len(), 4);
    let snapshot = store.publish(&manifest).unwrap();

    let target = dir.path().join("restored");
    let state_target = dir.path().join("state-restored");
    let report = restore(
        &store,
        &RestoreRequest {
            snapshot,
            target: &target,
            harness_state: Some(&state_target),
            verify: Verify::Sample(1),
            durability: Durability::PowerLoss,
            carry: &|_| true,
            label: None,
        },
    )
    .unwrap();
    assert_eq!(report.total().files, 5);
    assert_eq!(report.verified, 2);
    assert_eq!(listing(&target).unwrap(), listing(&root).unwrap());
    assert_eq!(listing(&state_target).unwrap(), listing(&state).unwrap());
    // Three directories, two files and a link.
    assert_eq!(
        verify(&store, snapshot, &target, Verify::All, &|_| true).unwrap(),
        6
    );
    fs::remove_dir(target.join("empty")).unwrap();
    assert!(matches!(
        verify(&store, snapshot, &target, Verify::All, &|_| true),
        Err(RestoreError::VerifyFailed { path }) if path.as_str() == "empty"
    ));
    fs::create_dir(target.join("empty")).unwrap();
    fs::remove_file(target.join("alias")).unwrap();
    symlink("run.sh", target.join("alias")).unwrap();
    assert!(matches!(
        verify(&store, snapshot, &target, Verify::All, &|_| true),
        Err(RestoreError::VerifyFailed { path }) if path.as_str() == "alias"
    ));
    fs::remove_file(target.join("alias")).unwrap();
    symlink("a/b/deep.txt", target.join("alias")).unwrap();
    fs::write(target.join("a/b/deep.txt"), "tampered\n").unwrap();
    assert!(matches!(
        verify(&store, snapshot, &target, Verify::All, &|_| true),
        Err(RestoreError::VerifyFailed { path }) if path.as_str() == "a/b/deep.txt"
    ));
}

#[test]
fn verify_reports_a_file_replaced_by_a_fifo_instead_of_waiting_on_it() {
    let dir = tempfile::tempdir().unwrap();
    let (store, snapshot) = plain_snapshot(dir.path()).unwrap();
    let target = dir.path().join("restored");
    restore_into(&store, snapshot, &target).unwrap();
    fs::remove_file(target.join("run.sh")).unwrap();
    let made = std::process::Command::new("mkfifo")
        .arg(target.join("run.sh"))
        .status()
        .unwrap();
    assert!(made.success());
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let outcome = verify(&store, snapshot, &target, Verify::All, &|_| true);
        let _ = tx.send(outcome);
    });
    let outcome = rx
        .recv_timeout(Duration::from_secs(10))
        .expect("verify blocked on the FIFO");
    assert!(
        matches!(&outcome, Err(RestoreError::VerifyFailed { path }) if path.as_str() == "run.sh"),
        "{outcome:?}"
    );
}

/// Gives the owner write permission on every directory under `dir`, so the temp directory can be removed.
fn make_writable(dir: &Path) -> Fallible {
    let meta = fs::symlink_metadata(dir)?;
    if meta.is_dir() {
        fs::set_permissions(dir, fs::Permissions::from_mode(meta.mode() | 0o700))?;
        for entry in fs::read_dir(dir)? {
            make_writable(&entry?.path())?;
        }
    }
    Ok(())
}

#[test]
fn a_read_only_directory_that_holds_files_round_trips() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("plain");
    fs::create_dir_all(root.join("ro/sub")).unwrap();
    fs::write(root.join("ro/sub/f.txt"), "f\n").unwrap();
    fs::set_permissions(root.join("ro/sub"), fs::Permissions::from_mode(0o555)).unwrap();
    fs::set_permissions(root.join("ro"), fs::Permissions::from_mode(0o555)).unwrap();

    let mut store = store_in(dir.path()).unwrap();
    let policy = IgnorePolicy::default();
    let Captured { manifest, .. } = capture(&store, &request(&root, &policy, None)).unwrap();
    let snapshot = store.publish(&manifest).unwrap();
    let target = dir.path().join("restored");
    let outcome = restore_into(&store, snapshot, &target);
    let same = outcome.is_ok() && listing(&target).unwrap() == listing(&root).unwrap();
    make_writable(dir.path()).unwrap();
    outcome.unwrap();
    assert!(same);
}

/// Captures `plain_tree` with its harness state and publishes it.
fn plain_snapshot(dir: &Path) -> Fallible<(Store, SnapshotId)> {
    let root = dir.join("plain");
    let state = dir.join("state");
    plain_tree(&root, &state)?;
    let mut store = store_in(dir)?;
    let policy = IgnorePolicy::default();
    let mut req = request(&root, &policy, None);
    req.harness_state = Some(&state);
    let Captured { manifest, .. } = capture(&store, &req)?;
    let snapshot = store.publish(&manifest)?;
    Ok((store, snapshot))
}

fn restore_with_state(
    store: &Store,
    snapshot: SnapshotId,
    target: &Path,
    state: &Path,
) -> Result<RestoreReport, RestoreError> {
    restore(
        store,
        &RestoreRequest {
            snapshot,
            target,
            harness_state: Some(state),
            verify: Verify::All,
            durability: Durability::ProcessCrash,
            carry: &|_| true,
            label: None,
        },
    )
}

/// Runs the flush of a kept harness directory; a power cut is not simulated.
#[test]
fn a_power_loss_rerun_keeps_and_flushes_a_complete_harness_directory() {
    let dir = tempfile::tempdir().unwrap();
    let (store, snapshot) = plain_snapshot(dir.path()).unwrap();
    let state = dir.path().join("state-restored");
    restore_with_state(&store, snapshot, &dir.path().join("first"), &state).unwrap();
    let report = restore(
        &store,
        &RestoreRequest {
            snapshot,
            target: &dir.path().join("second"),
            harness_state: Some(&state),
            verify: Verify::All,
            durability: Durability::PowerLoss,
            carry: &|_| true,
            label: None,
        },
    )
    .unwrap();
    assert_eq!(report.verified, 10);
}

#[test]
fn a_harness_directory_with_foreign_files_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let (store, snapshot) = plain_snapshot(dir.path()).unwrap();
    let state = dir.path().join("state-restored");
    restore_with_state(&store, snapshot, &dir.path().join("first"), &state).unwrap();
    fs::write(state.join("other-session.jsonl"), "{}\n").unwrap();
    let err = restore_with_state(&store, snapshot, &dir.path().join("second"), &state).unwrap_err();
    assert!(
        matches!(&err, RestoreError::TargetNotEmpty { path } if *path == state),
        "{err}"
    );
}

#[test]
fn a_harness_directory_inside_the_target_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let (store, snapshot) = plain_snapshot(dir.path()).unwrap();
    let target = dir.path().join("restored");
    fs::create_dir(&target).unwrap();
    let err = restore_with_state(&store, snapshot, &target, &target.join(".claude")).unwrap_err();
    assert!(
        matches!(err, RestoreError::NestedDirectories { .. }),
        "{err}"
    );
    assert_eq!(restore_state(&target).unwrap(), RestoreState::Absent);
}

#[test]
fn a_cache_the_target_cannot_use_is_skipped_and_named() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("work");
    make_repo(&root).unwrap();
    let mut store = store_in(dir.path()).unwrap();
    let policy = IgnorePolicy::default();
    let Captured { manifest, .. } = capture(&store, &request(&root, &policy, None)).unwrap();
    let snapshot = store.publish(&manifest).unwrap();
    let target = dir.path().join("restored");
    let report = restore(
        &store,
        &RestoreRequest {
            snapshot,
            target: &target,
            harness_state: None,
            verify: Verify::All,
            durability: Durability::ProcessCrash,
            carry: &|entry: &CacheEntry| entry.class != CacheClass::Deps,
            label: None,
        },
    )
    .unwrap();
    assert_eq!(
        report.skipped_caches,
        vec![RelPath::parse("node_modules").unwrap()]
    );
    assert!(!target.join("node_modules").exists());
    assert!(target.join("build.log").exists());
    assert_eq!(report.ignored.files, 1);
    assert_eq!(status(&target).unwrap(), status(&root).unwrap());
}

/// Node follows a link named `*.node` and loads the addon it reaches,
/// which is built for one ABI, so the cache row counts the link as an
/// addon. Counted as nothing, a locked tree whose target cannot rebuild
/// it would travel as plain JavaScript (review of PR #11).
#[test]
fn a_native_addon_reached_through_a_link_is_counted() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("plain");
    fs::create_dir_all(root.join("node_modules/pkg")).unwrap();
    fs::create_dir_all(root.join("prebuilds")).unwrap();
    fs::write(root.join("node_modules/pkg/index.js"), "x\n").unwrap();
    fs::write(root.join("prebuilds/pkg-darwin-arm64.bin"), "addon").unwrap();
    std::os::unix::fs::symlink(
        "../../prebuilds/pkg-darwin-arm64.bin",
        root.join("node_modules/pkg/pkg.node"),
    )
    .unwrap();
    let store = store_in(dir.path()).unwrap();
    let policy = IgnorePolicy::default();
    let Captured { manifest, .. } = capture(&store, &request(&root, &policy, None)).unwrap();
    assert_eq!(manifest.caches.len(), 1, "{:?}", manifest.caches);
    assert_eq!(manifest.caches[0].native_files, 1);
}

/// A partial cache is written or left out as the caller's carry rule
/// says, like any other row: fabricd decides the hole once, for doctor,
/// move and resume, and rebuilds a partial cache a setup step fills while
/// it writes one nothing can make again. The secret under it never travels.
#[test]
fn a_partial_cache_is_written_only_where_the_carry_rule_says() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("plain");
    fs::create_dir_all(root.join("node_modules/pkg")).unwrap();
    fs::write(root.join("node_modules/pkg/index.js"), "x\n").unwrap();
    fs::write(root.join("node_modules/pkg/.env"), "leak\n").unwrap();
    fs::write(root.join("keep.txt"), "keep\n").unwrap();
    let mut store = store_in(dir.path()).unwrap();
    let policy = IgnorePolicy::default();
    let Captured { manifest, .. } = capture(&store, &request(&root, &policy, None)).unwrap();
    assert_eq!(manifest.caches[0].carry, CarryState::Partial);
    let snapshot = store.publish(&manifest).unwrap();
    let written = dir.path().join("written");
    let report = restore_into(&store, snapshot, &written).unwrap();
    assert!(report.skipped_caches.is_empty(), "{report:?}");
    assert_eq!(
        fs::read_to_string(written.join("node_modules/pkg/index.js")).unwrap(),
        "x\n"
    );
    assert!(!written.join("node_modules/pkg/.env").exists());
    let skipped = dir.path().join("skipped");
    let report = restore(
        &store,
        &RestoreRequest {
            snapshot,
            target: &skipped,
            harness_state: None,
            verify: Verify::All,
            durability: Durability::ProcessCrash,
            carry: &|_| false,
            label: None,
        },
    )
    .unwrap();
    assert_eq!(
        report.skipped_caches,
        vec![RelPath::parse("node_modules").unwrap()]
    );
    assert!(!skipped.join("node_modules").exists());
    assert!(skipped.join("keep.txt").exists());
}

#[test]
fn a_cache_of_empty_directories_gets_a_row_the_target_can_turn_down() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("plain");
    fs::create_dir_all(root.join("node_modules/.bin")).unwrap();
    fs::write(root.join("keep.txt"), "keep\n").unwrap();
    let mut store = store_in(dir.path()).unwrap();
    let policy = IgnorePolicy::default();
    let Captured { manifest, .. } = capture(&store, &request(&root, &policy, None)).unwrap();
    assert_eq!(manifest.caches.len(), 1);
    assert_eq!(manifest.caches[0].carry, CarryState::Carried);
    let snapshot = store.publish(&manifest).unwrap();
    let target = dir.path().join("restored");
    let report = restore(
        &store,
        &RestoreRequest {
            snapshot,
            target: &target,
            harness_state: None,
            verify: Verify::All,
            durability: Durability::ProcessCrash,
            carry: &|_| false,
            label: None,
        },
    )
    .unwrap();
    assert_eq!(
        report.skipped_caches,
        vec![RelPath::parse("node_modules").unwrap()]
    );
    assert!(!target.join("node_modules").exists());
}

#[test]
fn restore_state_tells_absent_from_half_restored_and_present() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("t");
    assert_eq!(restore_state(&target).unwrap(), RestoreState::Absent);
    fs::create_dir(&target).unwrap();
    assert_eq!(restore_state(&target).unwrap(), RestoreState::Absent);
    fs::create_dir_all(dir.path().join("t.fabric-restoring/tree")).unwrap();
    assert!(matches!(
        restore_state(&target).unwrap(),
        RestoreState::HalfRestored { .. }
    ));
    fs::remove_dir_all(dir.path().join("t.fabric-restoring")).unwrap();
    fs::write(target.join("x"), "x").unwrap();
    assert_eq!(restore_state(&target).unwrap(), RestoreState::Present);
}

/// A directory that happens to carry the staging name is refused, not deleted.
#[test]
fn a_staging_directory_restore_did_not_make_is_left_alone() {
    let dir = tempfile::tempdir().unwrap();
    let (store, snapshot) = plain_snapshot(dir.path()).unwrap();
    let target = dir.path().join("t");
    let foreign = dir.path().join("t.fabric-restoring");
    fs::create_dir(&foreign).unwrap();
    fs::write(foreign.join("mine.txt"), "not a restore's\n").unwrap();
    let err = restore_into(&store, snapshot, &target).unwrap_err();
    assert!(
        matches!(&err, RestoreError::ForeignStaging { path } if *path == foreign),
        "{err}"
    );
    assert_eq!(
        fs::read_to_string(foreign.join("mine.txt")).unwrap(),
        "not a restore's\n"
    );
    assert!(!target.exists());
}

/// The child half: runs with `XDG_CONFIG_HOME` pointing at a git ignore file of its own.
#[test]
fn a_file_only_the_global_ignore_names_child() {
    let Ok(dir) = std::env::var("FABRIC_GLOBAL_IGNORE_CHILD") else {
        return;
    };
    let dir = PathBuf::from(dir);
    let root = dir.join("work");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("a"), "a\n").unwrap();
    let g = git(&root);
    g.run(&["init", "-q", "-b", "main"]).unwrap();
    g.run(&["add", "-A"]).unwrap();
    g.run(&["commit", "-q", "-m", "one"]).unwrap();
    fs::create_dir(root.join(".claude")).unwrap();
    fs::write(root.join(".claude/settings.local.json"), "{}\n").unwrap();

    let mut store = store_in(&dir).unwrap();
    let policy = IgnorePolicy::default();
    let Captured { manifest, .. } = capture(&store, &request(&root, &policy, None)).unwrap();
    let files: Vec<&str> = manifest.files.iter().map(|e| e.rel_path.as_str()).collect();
    assert!(files.contains(&".claude/settings.local.json"), "{files:?}");
    let in_w = worktree_paths(&root, &manifest).unwrap();
    assert_eq!(in_w, vec!["a".to_owned()]);

    let snapshot = store.publish(&manifest).unwrap();
    let target = dir.join("restored");
    restore_into(&store, snapshot, &target).unwrap();
    assert_eq!(
        fs::read_to_string(target.join(".claude/settings.local.json")).unwrap(),
        "{}\n"
    );
}

#[test]
fn a_file_only_the_global_ignore_names_restores() {
    let dir = tempfile::tempdir().unwrap();
    let xdg = dir.path().join("xdg");
    fs::create_dir_all(xdg.join("git")).unwrap();
    fs::write(xdg.join("git/ignore"), "**/.claude/settings.local.json\n").unwrap();
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "a_file_only_the_global_ignore_names_child"])
        .env("FABRIC_GLOBAL_IGNORE_CHILD", dir.path())
        .env("XDG_CONFIG_HOME", &xdg)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{stdout}");
    assert!(stdout.contains("1 passed"), "{stdout}");
}

#[test]
fn a_fifo_or_socket_is_left_behind_and_named() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("plain");
    let state = dir.path().join("state");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&state).unwrap();
    fs::write(root.join("keep.txt"), "keep\n").unwrap();
    let _socket = std::os::unix::net::UnixListener::bind(root.join("dev.sock")).unwrap();
    assert!(
        std::process::Command::new("mkfifo")
            .arg(state.join("pipe"))
            .status()
            .unwrap()
            .success()
    );

    let (done, finished) = std::sync::mpsc::channel();
    let base = dir.path().to_owned();
    std::thread::spawn(move || {
        let store = store_in(&base).unwrap();
        let policy = IgnorePolicy::default();
        let mut req = request(&root, &policy, None);
        req.harness_state = Some(&state);
        let _ = done.send(capture(&store, &req).map_err(|e| e.to_string()));
    });
    let Captured { manifest, report } = finished
        .recv_timeout(Duration::from_mins(1))
        .expect("capture hung on a FIFO")
        .unwrap();
    let files: Vec<&str> = manifest.files.iter().map(|e| e.rel_path.as_str()).collect();
    assert_eq!(files, vec!["keep.txt"]);
    assert!(manifest.harness_state.entries.is_empty());
    assert_eq!(
        report.special_files,
        vec![RelPath::parse("dev.sock").unwrap()]
    );
    assert_eq!(
        report.special_harness,
        vec![RelPath::parse("pipe").unwrap()]
    );
}

/// Makes a repository at `<dir>/work` with a committed submodule at `my lib`.
fn repo_with_submodule(dir: &Path) -> Fallible<PathBuf> {
    let upstream = dir.join("upstream");
    fs::create_dir(&upstream)?;
    fs::write(upstream.join("lib.rs"), "one\n")?;
    let u = git(&upstream);
    u.run(&["init", "-q", "-b", "main"])?;
    u.run(&["add", "-A"])?;
    u.run(&["commit", "-q", "-m", "lib"])?;
    let root = dir.join("work");
    fs::create_dir(&root)?;
    let g = git(&root);
    g.run(&["init", "-q", "-b", "main"])?;
    g.run(&[
        "submodule",
        "add",
        "-q",
        upstream.to_str().ok_or("path")?,
        "my lib",
    ])?;
    g.run(&["commit", "-q", "-m", "with a submodule"])?;
    Ok(root)
}

#[test]
fn a_submodule_the_config_ignores_is_still_refused_when_dirty() {
    let dir = tempfile::tempdir().unwrap();
    let root = repo_with_submodule(dir.path()).unwrap();
    git(&root)
        .run(&["config", "submodule.my lib.ignore", "all"])
        .unwrap();
    fs::write(root.join("my lib/lib.rs"), "changed\n").unwrap();
    let store = store_in(dir.path()).unwrap();
    let policy = IgnorePolicy::default();
    let err = capture(&store, &request(&root, &policy, None)).unwrap_err();
    assert!(
        matches!(&err, CaptureError::GitSubmoduleDirty { path } if path.as_str() == "my lib"),
        "{err}"
    );
}

#[test]
fn a_renamed_dirty_submodule_is_refused_by_its_new_path() {
    let dir = tempfile::tempdir().unwrap();
    let root = repo_with_submodule(dir.path()).unwrap();
    git(&root).run(&["mv", "my lib", "your lib"]).unwrap();
    fs::write(root.join("your lib/lib.rs"), "changed\n").unwrap();
    let store = store_in(dir.path()).unwrap();
    let policy = IgnorePolicy::default();
    let err = capture(&store, &request(&root, &policy, None)).unwrap_err();
    assert!(
        matches!(&err, CaptureError::GitSubmoduleDirty { path } if path.as_str() == "your lib"),
        "{err}"
    );
}

#[test]
fn a_submodule_with_local_changes_is_refused_by_its_whole_path() {
    let dir = tempfile::tempdir().unwrap();
    let root = repo_with_submodule(dir.path()).unwrap();
    fs::write(root.join("my lib/lib.rs"), "changed\n").unwrap();

    let store = store_in(dir.path()).unwrap();
    let policy = IgnorePolicy::default();
    let err = capture(&store, &request(&root, &policy, None)).unwrap_err();
    assert!(
        matches!(&err, CaptureError::GitSubmoduleDirty { path } if path.as_str() == "my lib"),
        "{err}"
    );
}

/// Commits one small change and captures it after `parent`.
fn commit_and_capture(
    store: &mut Store,
    root: &Path,
    step: u32,
    parent: Option<SnapshotId>,
) -> Fallible<(SnapshotId, Captured)> {
    fs::write(root.join("step"), format!("{step}\n"))?;
    let g = git(root);
    g.run(&["add", "step"])?;
    g.run(&["commit", "-q", "-m", &format!("step {step}")])?;
    let policy = IgnorePolicy::default();
    let captured = capture(store, &request(root, &policy, parent))?;
    let id = store.publish(&captured.manifest)?;
    Ok((id, captured))
}

fn one_commit_repo(root: &Path) -> Fallible {
    fs::create_dir(root)?;
    fs::write(root.join("a"), "a\n")?;
    let g = git(root);
    g.run(&["init", "-q", "-b", "main"])?;
    g.run(&["add", "-A"])?;
    g.run(&["commit", "-q", "-m", "one"])?;
    Ok(())
}

#[test]
fn the_bundle_after_the_longest_allowed_chain_is_full() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("work");
    one_commit_repo(&root).unwrap();
    let mut store = store_in(dir.path()).unwrap();
    let mut parent = None;
    for step in 0..=MAX_BUNDLE_CHAIN + 1 {
        let (id, captured) = commit_and_capture(&mut store, &root, step, parent).unwrap();
        let state = captured.manifest.git.as_ref().unwrap();
        let expected = if step == 0 || step == MAX_BUNDLE_CHAIN + 1 {
            BundleKind::Full
        } else {
            BundleKind::Incremental
        };
        assert_eq!(captured.report.bundle, Some(expected), "step {step}");
        assert_eq!(
            state.bundle_base.is_none(),
            expected == BundleKind::Full,
            "step {step}"
        );
        parent = Some(id);
    }
}

#[test]
fn a_parent_tip_gone_from_the_repository_makes_a_full_bundle() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("work");
    one_commit_repo(&root).unwrap();
    // Enough paths for the incremental worktree path to try a parent.
    for i in 0..512 {
        fs::write(root.join(format!("same-{i}")), "same").unwrap();
    }
    let mut store = store_in(dir.path()).unwrap();
    let (first, _) = commit_and_capture(&mut store, &root, 0, None).unwrap();

    // Rewrite history so that no ref reaches the parent's tips, then prune them.
    let g = git(&root);
    g.run(&["checkout", "-q", "--orphan", "fresh"]).unwrap();
    g.run(&["commit", "-q", "-m", "rewritten"]).unwrap();
    g.run(&["branch", "-q", "-D", "main"]).unwrap();
    g.run(&["branch", "-q", "-m", "main"]).unwrap();
    let snap_refs = g
        .run_text(&["for-each-ref", "--format=%(refname)", "refs/fabric/"])
        .unwrap();
    for name in snap_refs.lines() {
        g.run(&["update-ref", "-d", name]).unwrap();
    }
    g.run(&["reflog", "expire", "--expire=now", "--all"])
        .unwrap();
    g.run(&["gc", "-q", "--prune=now"]).unwrap();

    let (second, captured) = commit_and_capture(&mut store, &root, 1, Some(first)).unwrap();
    assert_eq!(captured.report.bundle, Some(BundleKind::Full));
    assert_eq!(captured.manifest.git.as_ref().unwrap().bundle_base, None);
    let target = dir.path().join("restored");
    let report = restore_into(&store, second, &target).unwrap();
    assert_eq!(report.bundles_fetched, 1);
    assert_eq!(git_difference(&root, &target).unwrap(), None);
}

#[test]
fn a_parent_from_another_job_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("work");
    one_commit_repo(&root).unwrap();
    let mut store = store_in(dir.path()).unwrap();
    let (first, _) = commit_and_capture(&mut store, &root, 0, None).unwrap();
    let policy = IgnorePolicy::default();
    let mut other = request(&root, &policy, Some(first));
    other.job_id = JobId::from_bytes([6; 16]);
    let err = capture(&store, &other).unwrap_err();
    assert!(
        matches!(err, CaptureError::ParentJobMismatch { parent, job } if parent == first && job == JOB),
        "{err}"
    );
}

#[test]
fn a_restore_whose_bundle_base_is_gone_names_it() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("work");
    one_commit_repo(&root).unwrap();
    let mut store = store_in(dir.path()).unwrap();
    let (first, _) = commit_and_capture(&mut store, &root, 0, None).unwrap();
    let (second, _) = commit_and_capture(&mut store, &root, 1, Some(first)).unwrap();
    drop(store);

    let conn = rusqlite::Connection::open(dir.path().join("store/catalog.sqlite")).unwrap();
    conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
    conn.execute("DELETE FROM snapshots WHERE id = ?1", [first.to_bytes()])
        .unwrap();
    drop(conn);

    let store = Store::open(&dir.path().join("store")).unwrap();
    let err = restore_into(&store, second, &dir.path().join("restored")).unwrap_err();
    assert!(
        matches!(err, RestoreError::BundleChainBroken { snapshot, base }
            if snapshot == second && base == first),
        "{err}"
    );
}

/// The child half of `a_restore_writes_its_exclude_file_and_config_without_git`.
#[test]
fn restore_config_child() {
    let Some(dir) = common::logged_git_dir() else {
        return;
    };
    let root = dir.join("work");
    make_repo(&root).unwrap();
    let g = git(&root);
    for (key, value) in [
        ("branch.main.remote", "origin"),
        ("branch.main.merge", "refs/heads/main"),
        ("push.default", "simple"),
    ] {
        g.run(&["config", key, value]).unwrap();
    }
    let mut store = store_in(&dir).unwrap();
    let policy = IgnorePolicy::default();
    let Captured { manifest, .. } = capture(&store, &request(&root, &policy, None)).unwrap();
    let snapshot = store.publish(&manifest).unwrap();
    let target = dir.join("restored");
    let start = common::logged_git_calls().len();
    restore_into(&store, snapshot, &target).unwrap();
    let ran = common::git_commands(&common::logged_git_calls(), start);
    assert!(
        !ran.iter()
            .any(|call| call.starts_with("rev-parse ") || call.starts_with("config ")),
        "{}",
        ran.join("\n")
    );
    assert_eq!(
        fs::read_to_string(target.join(".git/info/exclude")).unwrap(),
        "scratch/\n"
    );
    let carried = [
        "config",
        "--local",
        "--get-regexp",
        "^(remote|branch|push)[.]",
    ];
    assert_eq!(
        git_text(&target, &carried).unwrap(),
        "remote.origin.url https://example.com/x.git\n\
         remote.origin.fetch +refs/heads/*:refs/remotes/origin/*\n\
         branch.main.remote origin\n\
         branch.main.merge refs/heads/main\n\
         push.default simple"
    );
}

/// A restore knows where the `git init` it ran keeps `info/exclude`, so it
/// asks git for no path, and it appends the carried config's sections to
/// the file `git init` wrote as `git config` would, so it runs no `git
/// config` for them (`write_config`): one to five git processes fewer per
/// resume and pull.
#[test]
fn a_restore_writes_its_exclude_file_and_config_without_git() {
    common::run_with_logged_git("restore_config_child", LoggedGit::Plain).unwrap();
}

/// The child half of `a_capture_reads_the_bundle_heads_without_git`.
#[test]
fn capture_heads_child() {
    let Some(dir) = common::logged_git_dir() else {
        return;
    };
    let root = dir.join("work");
    make_repo(&root).unwrap();
    let mut store = store_in(&dir).unwrap();
    let policy = IgnorePolicy::default();
    let start = common::logged_git_calls().len();
    let first = capture(&store, &request(&root, &policy, None)).unwrap();
    let s1 = store.publish(&first.manifest).unwrap();
    fs::write(root.join("second.txt"), "second commit\n").unwrap();
    git(&root).run(&["add", "second.txt"]).unwrap();
    git(&root).run(&["commit", "-q", "-m", "two"]).unwrap();
    let second = capture(&store, &request(&root, &policy, Some(s1))).unwrap();
    assert_eq!(first.report.bundle, Some(BundleKind::Full));
    assert_eq!(second.report.bundle, Some(BundleKind::Incremental));
    let ran = common::git_commands(&common::logged_git_calls(), start);
    let bundle: Vec<&str> = (ran.iter())
        .filter_map(|call| call.strip_prefix("bundle "))
        .filter_map(|call| call.split(' ').next())
        .collect();
    assert_eq!(
        bundle,
        ["create", "verify", "create", "verify"],
        "{}",
        ran.join("\n")
    );
}

/// A capture checks the refs a bundle lists against the refs it read
/// (`confirm_bundle`). It reads them from the bundle's header, the text
/// `git bundle list-heads` prints, so no `list-heads` runs: one git
/// process fewer per suspend.
#[test]
fn a_capture_reads_the_bundle_heads_without_git() {
    common::run_with_logged_git("capture_heads_child", LoggedGit::Plain).unwrap();
}

/// A chain of `links` snapshots of a one-commit repository at `root`, a
/// full bundle and then incremental ones, each after one more commit; the
/// snapshots and the commit each one added, oldest first.
fn chain_of(store: &mut Store, root: &Path, links: u32) -> Fallible<Vec<(SnapshotId, String)>> {
    one_commit_repo(root)?;
    let mut chain: Vec<(SnapshotId, String)> = Vec::new();
    for step in 0..links {
        let parent = chain.last().map(|(id, _)| *id);
        let (id, _) = commit_and_capture(store, root, step, parent)?;
        chain.push((id, git_text(root, &["rev-parse", "HEAD"])?));
    }
    Ok(chain)
}

/// True when the repository at `root` holds the object `oid`.
fn has_object(root: &Path, oid: &str) -> Fallible<bool> {
    git(root).succeeds(&["cat-file", "-e", oid])
}

/// Restores `snapshot` into `target` as the node does, flushed for a power loss.
fn restore_flushed(store: &Store, snapshot: SnapshotId, target: &Path) -> Fallible<RestoreReport> {
    Ok(restore(
        store,
        &RestoreRequest {
            snapshot,
            target,
            harness_state: None,
            verify: Verify::All,
            durability: Durability::PowerLoss,
            carry: &|_| true,
            label: None,
        },
    )?)
}

/// The child half of `a_resume_unpacks_only_the_links_the_node_lacks`.
#[test]
fn resume_cache_child() {
    let Some(dir) = common::logged_git_dir() else {
        return;
    };
    let root = dir.join("work");
    let mut store = store_in(&dir).unwrap();
    let chain = chain_of(&mut store, &root, 4).unwrap();
    let unbundles = |name: &str, snapshot: SnapshotId, durable: bool| -> usize {
        let start = common::logged_git_calls().len();
        let target = dir.join(name);
        if durable {
            restore_flushed(&store, snapshot, &target).unwrap();
        } else {
            restore_into(&store, snapshot, &target).unwrap();
        }
        (common::git_commands(&common::logged_git_calls(), start).iter())
            .filter(|call| call.starts_with("bundle unbundle "))
            .count()
    };
    // Three links the node never unpacked, then the one it lacks, then none.
    assert_eq!(unbundles("third", chain[2].0, false), 3);
    assert_eq!(unbundles("fourth", chain[3].0, true), 1);
    assert_eq!(git_difference(&root, &dir.join("fourth")).unwrap(), None);
    assert_eq!(unbundles("fourth-again", chain[3].0, false), 0);
    assert_eq!(
        git_difference(&root, &dir.join("fourth-again")).unwrap(),
        None
    );
    // An older snapshot of the chain gets only its own links' objects.
    assert_eq!(unbundles("second", chain[1].0, false), 0);
    let second = dir.join("second");
    assert!(has_object(&second, &chain[1].1).unwrap());
    assert!(!has_object(&second, &chain[2].1).unwrap());
    assert!(git(&second).succeeds(&["fsck", "--no-dangling"]).unwrap());
}

/// A restore replayed every link of the chain, so a resume grew with the
/// job's history, about 30 ms a link in the end-to-end fixture. The node's
/// bundle cache keeps the pack files of the links it unpacked, and a
/// restore unpacks only the links the cache lacks.
#[test]
fn a_resume_unpacks_only_the_links_the_node_lacks() {
    common::run_with_logged_git("resume_cache_child", LoggedGit::Plain).unwrap();
}

/// A cached pack file that changed on disk, or is gone, is not used: the
/// restore unpacks that link and the ones after it again, and the cache
/// holds them whole afterwards.
#[test]
fn a_cached_pack_that_changed_is_not_used() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("work");
    let mut store = store_in(dir.path()).unwrap();
    let chain = chain_of(&mut store, &root, 3).unwrap();
    let last = chain[2].0;
    let report = restore_into(&store, last, &dir.path().join("first")).unwrap();
    assert_eq!((report.bundles_fetched, report.bundles_unpacked), (3, 3));
    let cache = dir.path().join("store/bundle-cache").join(JOB.to_string());
    let mut packs: Vec<PathBuf> = fs::read_dir(&cache)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|e| e == "pack"))
        .collect();
    packs.sort();
    assert_eq!(packs.len(), 3);
    for (n, damage) in ["changed", "removed"].into_iter().enumerate() {
        let pack = fs::read_dir(&cache)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| path.extension().is_some_and(|e| e == "pack"))
            .unwrap();
        if damage == "changed" {
            fs::set_permissions(&pack, fs::Permissions::from_mode(0o644)).unwrap();
            let mut bytes = fs::read(&pack).unwrap();
            let middle = bytes.len() / 2;
            bytes[middle] ^= 0xff;
            fs::write(&pack, bytes).unwrap();
        } else {
            fs::remove_file(&pack).unwrap();
        }
        let target = dir.path().join(format!("after-{damage}"));
        let report = restore_into(&store, last, &target).unwrap();
        assert!(report.bundles_unpacked >= 1, "{damage}");
        assert_eq!(report.bundles_fetched, 3);
        assert_eq!(git_difference(&root, &target).unwrap(), None, "{damage}");
        assert!(git(&target).succeeds(&["fsck", "--no-dangling"]).unwrap());
        let again = restore_into(&store, last, &dir.path().join(format!("again-{n}"))).unwrap();
        assert_eq!(again.bundles_unpacked, 0, "{damage}");
    }
}

/// gc removes the bundle cache of a job the store holds no snapshot of
/// any more, and keeps the cache of a job it still holds: no restore can
/// take a chain from it, and its packs would otherwise wait for the
/// cache's own eviction, 14 days idle. An entry whose name is no job id
/// is not the cache's, and stays.
#[test]
fn gc_removes_the_bundle_cache_of_a_job_with_no_snapshot_left() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("work");
    let mut store = store_in(dir.path()).unwrap();
    let chain = chain_of(&mut store, &root, 2).unwrap();
    restore_into(&store, chain[1].0, &dir.path().join("restored")).unwrap();
    let caches = dir.path().join("store/bundle-cache");
    let cache = caches.join(JOB.to_string());
    let stranger = caches.join("not-a-job");
    fs::create_dir_all(&stranger).unwrap();
    assert!(cache.join("links").is_file());

    let kept = store
        .gc(std::time::SystemTime::now(), Duration::from_hours(1))
        .unwrap();
    assert_eq!(kept.removed_caches, 0);
    assert!(
        cache.join("links").is_file(),
        "a held job's cache was removed"
    );

    for (snapshot, _) in chain.iter().rev() {
        store.forget(*snapshot).unwrap();
    }
    let report = store
        .gc(std::time::SystemTime::now(), Duration::from_hours(1))
        .unwrap();
    assert_eq!(report.removed_caches, 1);
    assert!(!cache.exists(), "a forgotten job's cache was kept");
    assert!(stranger.is_dir());
}

/// Every file under `dir`, at any depth.
fn files_below(dir: &Path) -> Fallible<Vec<PathBuf>> {
    let mut found = Vec::new();
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_dir() {
            found.extend(files_below(&path)?);
        } else {
            found.push(path);
        }
    }
    Ok(found)
}

/// No hard links from the store into a workspace (ADR 0014, Objects):
/// a tool that rewrites a pack file of one restored repository in place
/// leaves the bundle cache and every other restored repository as they
/// were. Each cached file is a copy of the one git wrote, and each file a
/// restore takes from the cache is a copy of the cached one.
#[test]
fn a_pack_rewritten_in_place_in_one_restore_leaves_the_cache_and_the_others_alone() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("work");
    let mut store = store_in(dir.path()).unwrap();
    let chain = chain_of(&mut store, &root, 2).unwrap();
    let last = chain[1].0;
    let first = dir.path().join("first");
    assert_eq!(
        restore_into(&store, last, &first).unwrap().bundles_unpacked,
        2
    );
    let second = dir.path().join("second");
    assert_eq!(
        restore_into(&store, last, &second)
            .unwrap()
            .bundles_unpacked,
        0
    );
    let cache = dir.path().join("store/bundle-cache").join(JOB.to_string());
    for repo in [&first, &second] {
        let packs = files_below(&repo.join(".git/objects/pack")).unwrap();
        let cached = files_below(&cache).unwrap();
        assert_eq!(packs.len(), cached.len() - 1);
        for file in packs.iter().chain(&cached) {
            assert_eq!(fs::metadata(file).unwrap().nlink(), 1, "{}", file.display());
        }
    }

    for pack in files_below(&second.join(".git/objects/pack")).unwrap() {
        fs::set_permissions(&pack, fs::Permissions::from_mode(0o644)).unwrap();
        let mut bytes = fs::read(&pack).unwrap();
        let middle = bytes.len() / 2;
        bytes[middle] ^= 0xff;
        // `fs::write` truncates and writes the same inode: an in-place edit.
        fs::write(&pack, bytes).unwrap();
    }
    assert!(git(&first).succeeds(&["fsck", "--no-dangling"]).unwrap());
    let third = dir.path().join("third");
    assert_eq!(
        restore_into(&store, last, &third).unwrap().bundles_unpacked,
        0
    );
    assert_eq!(git_difference(&root, &third).unwrap(), None);
    assert!(git(&third).succeeds(&["fsck", "--no-dangling"]).unwrap());
}

/// A chain that parts from the cached one at a link drops the cached
/// links from there: the restore holds only its own chain's objects, and
/// the other chain's newer link is unpacked again when it comes back.
#[test]
fn a_chain_that_parts_from_the_cached_one_gets_only_its_own_objects() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("work");
    let mut store = store_in(dir.path()).unwrap();
    let chain = chain_of(&mut store, &root, 3).unwrap();
    restore_into(&store, chain[2].0, &dir.path().join("main")).unwrap();

    git(&root)
        .run(&["reset", "-q", "--hard", &chain[1].1])
        .unwrap();
    let (fork, _) = commit_and_capture(&mut store, &root, 9, Some(chain[1].0)).unwrap();
    let forked = git_text(&root, &["rev-parse", "HEAD"]).unwrap();
    let target = dir.path().join("fork");
    let report = restore_into(&store, fork, &target).unwrap();
    assert_eq!((report.bundles_fetched, report.bundles_unpacked), (3, 1));
    assert_eq!(git_difference(&root, &target).unwrap(), None);
    assert!(!has_object(&target, &chain[2].1).unwrap());

    let target = dir.path().join("main-again");
    let report = restore_into(&store, chain[2].0, &target).unwrap();
    assert_eq!(report.bundles_unpacked, 1);
    assert!(has_object(&target, &chain[2].1).unwrap());
    assert!(!has_object(&target, &forked).unwrap());
}

/// The cache holds the second link, but a chain that skips it still fails
/// on the third: the repository gets only the links of its own chain
/// before a link is unpacked.
#[test]
fn a_link_whose_prerequisites_only_the_cache_holds_fails_the_restore() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("work");
    let mut store = store_in(dir.path()).unwrap();
    let chain = chain_of(&mut store, &root, 3).unwrap();
    restore_into(&store, chain[2].0, &dir.path().join("warm")).unwrap();
    let mut skipped = store.manifest(chain[2].0).unwrap();
    skipped.git.as_mut().unwrap().bundle_base = Some(chain[0].0);
    let skipped = store.publish(&skipped).unwrap();
    let target = dir.path().join("restored");
    let err = restore_into(&store, skipped, &target).unwrap_err();
    assert!(
        matches!(&err, RestoreError::Git(GitError::Failed { command, stderr, .. })
            if command.starts_with("bundle unbundle") && stderr.contains("prerequisite")),
        "{err}"
    );
    assert!(!target.exists());
}

/// The child half of `a_restore_runs_bundle_unbundle_alone`.
#[test]
fn restore_unbundle_child() {
    let Some(dir) = common::logged_git_dir() else {
        return;
    };
    let root = dir.join("work");
    one_commit_repo(&root).unwrap();
    let mut store = store_in(&dir).unwrap();
    let (first, _) = commit_and_capture(&mut store, &root, 0, None).unwrap();
    let (second, _) = commit_and_capture(&mut store, &root, 1, Some(first)).unwrap();
    let start = common::logged_git_calls().len();
    let report = restore_into(&store, second, &dir.join("restored")).unwrap();
    let ran = common::git_commands(&common::logged_git_calls(), start);
    let bundle: Vec<&str> = (ran.iter())
        .filter_map(|call| call.strip_prefix("bundle "))
        .filter_map(|call| call.split(' ').next())
        .collect();
    assert_eq!(bundle, ["unbundle", "unbundle"], "{}", ran.join("\n"));
    assert_eq!(report.bundles_fetched, 2);
}

/// `git bundle unbundle` checks a bundle's prerequisites, as `git bundle
/// verify` does, before it indexes the pack (git's `bundle.c`), so a
/// restore runs it alone: one git process fewer per link of the chain.
#[test]
fn a_restore_runs_bundle_unbundle_alone() {
    common::run_with_logged_git("restore_unbundle_child", LoggedGit::Plain).unwrap();
}

/// A link whose prerequisites the links below it do not hold fails the
/// restore before anything is in place, now in `git bundle unbundle`.
#[test]
fn a_link_whose_prerequisites_the_chain_lacks_fails_the_restore() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("work");
    one_commit_repo(&root).unwrap();
    let mut store = store_in(dir.path()).unwrap();
    let (first, _) = commit_and_capture(&mut store, &root, 0, None).unwrap();
    let (second, _) = commit_and_capture(&mut store, &root, 1, Some(first)).unwrap();
    let (_, third) = commit_and_capture(&mut store, &root, 2, Some(second)).unwrap();
    // The third link needs the second's commits; this chain skips them.
    let mut skipped = third.manifest.clone();
    skipped.git.as_mut().unwrap().bundle_base = Some(first);
    let skipped = store.publish(&skipped).unwrap();
    let target = dir.path().join("restored");
    let err = restore_into(&store, skipped, &target).unwrap_err();
    assert!(
        matches!(&err, RestoreError::Git(GitError::Failed { command, stderr, .. })
            if command.starts_with("bundle unbundle") && stderr.contains("prerequisite")),
        "{err}"
    );
    assert!(!target.exists());
}

#[test]
fn names_git_would_unquote_or_trim_verify_after_restore() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("work");
    one_commit_repo(&root).unwrap();
    fs::write(root.join("\"q"), "quoted\n").unwrap();
    fs::write(root.join("x\r"), "carriage return\n").unwrap();
    let g = git(&root);
    g.run(&["add", "-A"]).unwrap();
    g.run(&["commit", "-q", "-m", "odd names"]).unwrap();
    fs::write(root.join("Icon\r"), "").unwrap();
    let mut store = store_in(dir.path()).unwrap();
    let policy = IgnorePolicy::default();
    let Captured { manifest, .. } = capture(&store, &request(&root, &policy, None)).unwrap();
    let snapshot = store.publish(&manifest).unwrap();
    let report = restore_into(&store, snapshot, &dir.path().join("restored")).unwrap();
    assert_eq!(report.verified, 4);
}

#[test]
fn a_secret_saved_in_the_stash_is_named() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("work");
    one_commit_repo(&root).unwrap();
    fs::write(root.join(".env"), "AWS_SECRET=hunter2\n").unwrap();
    git(&root)
        .run(&["stash", "push", "-q", "--include-untracked"])
        .unwrap();
    let store = store_in(dir.path()).unwrap();
    let policy = IgnorePolicy::default();
    let Captured { report, .. } = capture(&store, &request(&root, &policy, None)).unwrap();
    assert_eq!(
        report.stashed_secrets,
        vec![RelPath::parse(".env").unwrap()]
    );
}

/// A file whose bytes git converts on check-in comes back with the bytes it had, not the converted blob.
#[test]
fn a_file_git_converts_on_check_in_restores_with_its_own_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("work");
    fs::create_dir(&root).unwrap();
    let g = git(&root);
    g.run(&["init", "-q", "-b", "main"]).unwrap();
    fs::write(
        root.join(".gitattributes"),
        "*.txt text eol=crlf\n*.id ident\n",
    )
    .unwrap();
    fs::write(root.join("lines.txt"), "one\r\ntwo\r\n").unwrap();
    fs::write(root.join("stamp.id"), "$Id$\n").unwrap();
    g.run(&["add", "-A"]).unwrap();
    g.run(&["commit", "-q", "-m", "one"]).unwrap();
    // Checkout expands `$Id$`; the blob keeps it collapsed.
    fs::remove_file(root.join("stamp.id")).unwrap();
    g.run(&["checkout", "--", "stamp.id"]).unwrap();
    fs::write(root.join("new.txt"), "untracked\r\n").unwrap();
    let expanded = fs::read(root.join("stamp.id")).unwrap();
    assert_ne!(expanded, b"$Id$\n");

    let mut store = store_in(dir.path()).unwrap();
    let policy = IgnorePolicy::default();
    let Captured { manifest, report } = capture(&store, &request(&root, &policy, None)).unwrap();
    assert!(report.filtered.is_empty(), "{:?}", report.filtered);
    let snapshot = store.publish(&manifest).unwrap();
    let target = dir.path().join("restored");
    restore_into(&store, snapshot, &target).unwrap();
    for name in ["lines.txt", "stamp.id", "new.txt"] {
        assert_eq!(
            fs::read(target.join(name)).unwrap(),
            fs::read(root.join(name)).unwrap(),
            "{name}"
        );
    }
    assert_eq!(git_difference(&root, &target).unwrap(), None);
}

/// Every stash entry comes back at its index, and a secret in an older one is named.
#[test]
fn every_stash_entry_survives_capture_and_restore() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("work");
    one_commit_repo(&root).unwrap();
    let g = git(&root);
    fs::write(root.join(".env"), "AWS_SECRET=hunter2\n").unwrap();
    g.run(&["stash", "push", "-q", "--include-untracked", "-m", "oldest"])
        .unwrap();
    for message in ["middle", "newest"] {
        fs::write(root.join("a"), format!("{message}\n")).unwrap();
        g.run(&["stash", "push", "-q", "-m", message]).unwrap();
    }
    let mut store = store_in(dir.path()).unwrap();
    let policy = IgnorePolicy::default();
    let Captured { manifest, report } = capture(&store, &request(&root, &policy, None)).unwrap();
    assert_eq!(
        report.stashed_secrets,
        vec![RelPath::parse(".env").unwrap()]
    );
    let snapshot = store.publish(&manifest).unwrap();
    let target = dir.path().join("restored");
    restore_into(&store, snapshot, &target).unwrap();

    let list = git_text(&target, &["stash", "list"]).unwrap();
    assert_eq!(list, git_text(&root, &["stash", "list"]).unwrap());
    assert_eq!(list.lines().count(), 3, "{list}");
    for n in 0..3 {
        let entry = format!("stash@{{{n}}}");
        assert_eq!(
            git_text(&target, &["rev-parse", &entry]).unwrap(),
            git_text(&root, &["rev-parse", &entry]).unwrap(),
            "{entry}"
        );
    }
}

/// Captures a branch named `before`, replaces it with `after` and restores the incremental snapshot.
fn rename_branch_across_an_incremental_link(before: &str, after: &str) -> Fallible {
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("work");
    one_commit_repo(&root)?;
    let g = git(&root);
    g.run(&["branch", before])?;
    let mut store = store_in(dir.path())?;
    let policy = IgnorePolicy::default();
    let first = capture(&store, &request(&root, &policy, None))?;
    let s1 = store.publish(&first.manifest)?;

    g.run(&["branch", "-D", before])?;
    g.run(&["commit", "-q", "--allow-empty", "-m", "two"])?;
    g.run(&["branch", after])?;
    let second = capture(&store, &request(&root, &policy, Some(s1)))?;
    assert_eq!(second.report.bundle, Some(BundleKind::Incremental));
    let s2 = store.publish(&second.manifest)?;

    let target = dir.path().join("restored");
    restore_into(&store, s2, &target)?;
    assert_eq!(git_difference(&root, &target)?, None);
    Ok(())
}

#[test]
fn a_branch_that_becomes_a_directory_of_branches_restores() {
    rename_branch_across_an_incremental_link("feature", "feature/x").unwrap();
}

#[test]
fn a_directory_of_branches_that_becomes_a_branch_restores() {
    rename_branch_across_an_incremental_link("feature/x", "feature").unwrap();
}

#[test]
fn the_target_keeps_the_filesystem_settings_git_init_probed() {
    let dir = tempfile::tempdir().unwrap();
    let probe = dir.path().join("probe");
    fs::create_dir(&probe).unwrap();
    git(&probe).run(&["init", "-q"]).unwrap();
    let probed = git_text(&probe, &["config", "--bool", "core.ignorecase"]).unwrap_or_default();
    let opposite = if probed == "true" { "false" } else { "true" };

    let root = dir.path().join("work");
    one_commit_repo(&root).unwrap();
    git(&root)
        .run(&["config", "core.ignorecase", opposite])
        .unwrap();
    let mut store = store_in(dir.path()).unwrap();
    let policy = IgnorePolicy::default();
    let Captured { manifest, .. } = capture(&store, &request(&root, &policy, None)).unwrap();
    let snapshot = store.publish(&manifest).unwrap();
    let target = dir.path().join("restored");
    restore_into(&store, snapshot, &target).unwrap();
    let restored = git_text(&target, &["config", "--bool", "core.ignorecase"]).unwrap_or_default();
    assert_eq!(restored, probed);
}

#[test]
fn a_remote_url_with_a_query_token_is_left_behind() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("work");
    one_commit_repo(&root).unwrap();
    git(&root)
        .run(&[
            "remote",
            "add",
            "origin",
            "https://example.com/x.git?access_token=sekrit",
        ])
        .unwrap();
    let mut store = store_in(dir.path()).unwrap();
    let policy = IgnorePolicy::default();
    let Captured { manifest, report } = capture(&store, &request(&root, &policy, None)).unwrap();
    let key = GitConfigKey::parse("remote.origin.url").unwrap();
    assert_eq!(report.dropped_config, vec![key]);
    let snapshot = store.publish(&manifest).unwrap();
    let target = dir.path().join("restored");
    restore_into(&store, snapshot, &target).unwrap();
    let config = fs::read_to_string(target.join(".git/config")).unwrap();
    assert!(!config.contains("sekrit"), "{config}");
}

#[test]
fn a_credential_in_a_branch_remote_url_is_stripped() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("work");
    one_commit_repo(&root).unwrap();
    git(&root)
        .run(&[
            "config",
            "branch.main.remote",
            "https://token@example.com/x.git",
        ])
        .unwrap();
    let mut store = store_in(dir.path()).unwrap();
    let policy = IgnorePolicy::default();
    let Captured { manifest, report } = capture(&store, &request(&root, &policy, None)).unwrap();
    let key = GitConfigKey::parse("branch.main.remote").unwrap();
    assert_eq!(report.stripped_userinfo, vec![key]);
    let snapshot = store.publish(&manifest).unwrap();
    let target = dir.path().join("restored");
    restore_into(&store, snapshot, &target).unwrap();
    assert_eq!(
        git_text(&target, &["config", "branch.main.remote"]).unwrap(),
        "https://example.com/x.git"
    );
}

/// git holds a key more than once after `git config --add`, as for a
/// second fetch refspec that maps pull requests or a second remote URL for
/// a mirror. Every value travels in git's order, which decides the URL git
/// fetches from.
#[test]
fn every_value_of_a_repeated_config_key_travels_in_order() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("work");
    one_commit_repo(&root).unwrap();
    let g = git(&root);
    g.run(&["remote", "add", "origin", "https://example.com/a.git"])
        .unwrap();
    for (key, value) in [
        (
            "remote.origin.fetch",
            "+refs/pull/*/head:refs/remotes/origin/pr/*",
        ),
        ("remote.origin.url", "https://example.com/b.git"),
    ] {
        g.run(&["config", "--add", key, value]).unwrap();
    }
    let mut store = store_in(dir.path()).unwrap();
    let policy = IgnorePolicy::default();
    let Captured { manifest, .. } = capture(&store, &request(&root, &policy, None)).unwrap();
    let snapshot = store.publish(&manifest).unwrap();
    let target = dir.path().join("restored");
    restore_into(&store, snapshot, &target).unwrap();
    assert_eq!(
        git_text(&target, &["config", "--get-all", "remote.origin.fetch"]).unwrap(),
        "+refs/heads/*:refs/remotes/origin/*\n+refs/pull/*/head:refs/remotes/origin/pr/*"
    );
    assert_eq!(
        git_text(&target, &["config", "--get-all", "remote.origin.url"]).unwrap(),
        "https://example.com/a.git\nhttps://example.com/b.git"
    );
}

#[test]
fn a_config_value_the_projection_refuses_is_named() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("work");
    one_commit_repo(&root).unwrap();
    let config = git(&root).git_path("config").unwrap();
    let mut text = fs::read_to_string(&config).unwrap();
    text.push_str("[remote \"odd\"]\n\turl = -oProxyCommand=x\n");
    fs::write(&config, text).unwrap();
    let store = store_in(dir.path()).unwrap();
    let policy = IgnorePolicy::default();
    let Captured { manifest, report } = capture(&store, &request(&root, &policy, None)).unwrap();
    let key = GitConfigKey::parse("remote.odd.url").unwrap();
    assert_eq!(report.dropped_config, vec![key.clone()]);
    assert!(
        !manifest
            .git
            .unwrap()
            .config
            .iter()
            .any(|(carried, _)| *carried == key)
    );
}

/// Capture reads the config once, as one listing of every file git reads
/// (issue #26). A file the repository's config includes counts as git
/// counts it, for the exclude file and for `core.autocrlf`, but only the
/// repository's own config file travels, as `git config --local` reads it.
#[test]
fn a_config_file_the_repository_includes_counts_but_does_not_travel() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("work");
    one_commit_repo(&root).unwrap();
    let g = git(&root);
    g.run(&["config", "include.path", "extra.cfg"]).unwrap();
    fs::write(
        g.git_path("extra.cfg").unwrap(),
        "[core]\n\texcludesFile = only-here.ignore\n\tautocrlf = true\n\
         [remote \"upstream\"]\n\turl = https://example.com/u.git\n",
    )
    .unwrap();
    fs::write(root.join("only-here.ignore"), "notes.local\n").unwrap();
    fs::write(root.join("notes.local"), "ignored by the included file\n").unwrap();
    fs::write(root.join("crlf.txt"), "one\r\ntwo\r\n").unwrap();

    let mut store = store_in(dir.path()).unwrap();
    let policy = IgnorePolicy::default();
    let Captured { manifest, .. } = capture(&store, &request(&root, &policy, None)).unwrap();
    let in_w = worktree_paths(&root, &manifest).unwrap();
    assert_eq!(in_w, ["a", "crlf.txt", "only-here.ignore"]);
    assert!(
        manifest
            .files
            .iter()
            .any(|entry| entry.rel_path.as_str() == "notes.local")
    );
    let carried: Vec<String> = (manifest.git.as_ref().unwrap().config.iter())
        .map(|(key, _)| key.to_string())
        .collect();
    assert!(
        !carried.iter().any(|key| key.starts_with("remote.")),
        "{carried:?}"
    );

    let snapshot = store.publish(&manifest).unwrap();
    let target = dir.path().join("restored");
    restore_into(&store, snapshot, &target).unwrap();
    assert_eq!(
        fs::read(target.join("crlf.txt")).unwrap(),
        b"one\r\ntwo\r\n",
        "core.autocrlf from the included file was not read"
    );
}

/// A retry at the same Git timestamp reuses parent objects only when
/// *all* tips match. Changing the worktree must still produce a bundle.
#[test]
fn exact_tips_child() -> Fallible {
    let Some(dir) = common::logged_git_dir() else {
        return Ok(());
    };
    let root = dir.join("work");
    one_commit_repo(&root)?;
    let g = git(&root);
    g.run(&["branch", "before"])?;
    fs::write(root.join(".env"), "stashed\n")?;
    g.run(&["add", ".env"])?;
    g.run(&["stash", "push", "-q"])?;
    fs::write(root.join("a"), "staged\n")?;
    g.run(&["add", "a"])?;
    fs::write(root.join("a"), "unstaged\n")?;
    let mut store = store_in(&dir)?;
    let policy = IgnorePolicy::default();
    let first = capture(&store, &request(&root, &policy, None))?;
    let parent = store.publish(&first.manifest)?;
    g.run(&["branch", "-m", "before", "after"])?;
    let mut retry = request(&root, &policy, Some(parent));
    retry.created_at = T0;
    let start = common::logged_git_calls().len();
    let second = capture(&store, &retry)?;
    let ran = common::git_commands(&common::logged_git_calls(), start);
    assert_eq!(second.report.bundle, Some(BundleKind::Empty));
    assert_eq!(second.report.stashed_secrets, vec![RelPath::parse(".env")?]);
    assert!(
        !ran.iter()
            .any(|cmd| cmd.starts_with("rev-list ") || cmd.starts_with("bundle create "))
    );
    // One index listing, one scan for the identical stash and stash index.
    assert_eq!(
        ran.iter()
            .filter(|cmd| cmd.starts_with("ls-tree -r -z --name-only "))
            .count(),
        2
    );
    let exact = store.publish(&second.manifest)?;
    let target = dir.join("retry");
    restore_into(&store, exact, &target)?;
    assert_eq!(git_difference(&root, &target)?, None);
    fs::write(root.join("a"), "new bytes\n")?;
    retry.parent = Some(exact);
    let third = capture(&store, &retry)?;
    assert_eq!(third.report.bundle, Some(BundleKind::Incremental));
    let changed = store.publish(&third.manifest)?;
    for name in ["cold", "warm"] {
        let target = dir.join(name);
        restore_into(&store, changed, &target)?;
        assert_eq!(git_difference(&root, &target)?, None);
    }
    Ok(())
}

#[test]
fn exact_tips_skip_pack_and_walk_without_losing_staged_edits() {
    common::run_with_logged_git("exact_tips_child", LoggedGit::Plain).unwrap();
}

/// The git processes a capture and a restore start. Each costs about 3 ms,
/// and about 9 ms through the macOS `/usr/bin/git` stub; on 2026-10-24 a
/// suspend ran 58 of them (issue #26). A change that adds one changes these.
/// The restore's count is for git 2.46 and later; before, `HEAD` takes one
/// `symbolic-ref` more, and the first restore of a process one refused
/// transaction more (`a_git_without_symref_update_sets_them_one_by_one_and_is_not_asked_again`).
const GIT_RUNS: [(&str, usize); 3] = [
    ("first capture", 32),
    ("second capture", 33),
    ("restore", 13),
];

/// The child half: runs with a `git` first on the `PATH` that logs each call.
#[test]
fn git_processes_child() {
    let Some(dir) = common::logged_git_dir() else {
        return;
    };
    let root = dir.join("work");
    make_repo(&root).unwrap();
    let mut store = store_in(&dir).unwrap();
    let policy = IgnorePolicy::default();
    let mut runs = Vec::new();

    let start = common::logged_git_calls().len();
    let first = capture(&store, &request(&root, &policy, None)).unwrap();
    runs.push(common::git_commands(&common::logged_git_calls(), start));
    let s1 = store.publish(&first.manifest).unwrap();
    fs::write(root.join("second.txt"), "second commit\n").unwrap();
    git(&root).run(&["add", "second.txt"]).unwrap();
    git(&root).run(&["commit", "-q", "-m", "two"]).unwrap();

    let start = common::logged_git_calls().len();
    let second = capture(&store, &request(&root, &policy, Some(s1))).unwrap();
    runs.push(common::git_commands(&common::logged_git_calls(), start));
    assert_eq!(second.report.bundle, Some(BundleKind::Incremental));
    let s2 = store.publish(&second.manifest).unwrap();

    let start = common::logged_git_calls().len();
    restore_into(&store, s2, &dir.join("restored")).unwrap();
    runs.push(common::git_commands(&common::logged_git_calls(), start));

    let before_2_46 = if git_takes_symref_update(&dir).unwrap() {
        0
    } else {
        2
    };
    for ((name, expected), ran) in GIT_RUNS.iter().zip(&runs) {
        let expected = expected + if *name == "restore" { before_2_46 } else { 0 };
        assert_eq!(ran.len(), expected, "{name}:\n{}", ran.join("\n"));
    }
}

#[test]
fn a_capture_and_a_restore_start_a_known_number_of_git_processes() {
    common::run_with_logged_git("git_processes_child", LoggedGit::Plain).unwrap();
}

/// M2-03: untracked work whose name the store's old list denied, an env
/// template and source files named like keys, travels in `W` and comes
/// back; a `.env` beside them stays behind and is named.
#[test]
fn untracked_work_the_core_carries_comes_back() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("work");
    one_commit_repo(&root).unwrap();
    fs::create_dir(root.join("src")).unwrap();
    let work = [".env.example", "src/id_test.go", "src/credentials.ts"];
    for name in work {
        fs::write(root.join(name), "work\n").unwrap();
    }
    fs::write(root.join(".env"), "TOKEN=x\n").unwrap();
    let mut store = store_in(dir.path()).unwrap();
    let policy = IgnorePolicy::default();
    let Captured { manifest, report } = capture(&store, &request(&root, &policy, None)).unwrap();
    assert_eq!(
        report.denied_untracked,
        vec![RelPath::parse(".env").unwrap()]
    );
    let snapshot = store.publish(&manifest).unwrap();
    let target = dir.path().join("restored");
    restore_into(&store, snapshot, &target).unwrap();
    for name in work {
        assert_eq!(
            fs::read_to_string(target.join(name)).unwrap(),
            "work\n",
            "{name}"
        );
    }
    assert!(!target.join(".env").exists());
}

/// M2-04 (issue #20): a git tree records only `100644` or `100755`, so a
/// key committed by mistake at 0600 comes back readable by others and an
/// untracked file loses its group write. Each file of `W` keeps its own
/// permission bits.
#[test]
fn a_file_of_the_working_tree_keeps_its_permission_bits() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("work");
    one_commit_repo(&root).unwrap();
    fs::write(root.join("deploy_key"), "key\n").unwrap();
    fs::write(root.join("tool.sh"), "#!/bin/sh\n").unwrap();
    let g = git(&root);
    g.run(&["add", "-A"]).unwrap();
    g.run(&["commit", "-q", "-m", "two"]).unwrap();
    fs::write(root.join("shared.txt"), "untracked\n").unwrap();
    let modes = [
        ("deploy_key", 0o600),
        ("tool.sh", 0o750),
        ("shared.txt", 0o664),
    ];
    for (name, mode) in modes {
        fs::set_permissions(root.join(name), fs::Permissions::from_mode(mode)).unwrap();
    }
    let mut store = store_in(dir.path()).unwrap();
    let policy = IgnorePolicy::default();
    let Captured { manifest, .. } = capture(&store, &request(&root, &policy, None)).unwrap();
    let snapshot = store.publish(&manifest).unwrap();
    let target = dir.path().join("restored");
    restore_into(&store, snapshot, &target).unwrap();
    for (name, mode) in modes {
        let restored = fs::metadata(target.join(name)).unwrap().mode() & 0o777;
        assert_eq!(restored, mode, "{name}: {restored:o}");
    }
}

/// M2-04: a recorded mode whose owner execute bit is not the tree's would
/// leave the file changed against the index on the target, so a manifest
/// that holds one, which no capture writes, is refused before restore
/// writes the working tree.
#[test]
fn a_mode_that_disagrees_with_the_tree_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("work");
    one_commit_repo(&root).unwrap();
    fs::set_permissions(root.join("a"), fs::Permissions::from_mode(0o644)).unwrap();
    let mut store = store_in(dir.path()).unwrap();
    let policy = IgnorePolicy::default();
    let Captured { mut manifest, .. } = capture(&store, &request(&root, &policy, None)).unwrap();
    let git = manifest.git.as_mut().unwrap();
    assert_eq!(
        git.worktree_modes,
        vec![(RelPath::parse("a").unwrap(), Mode::new(0o644).unwrap())]
    );
    git.worktree_modes[0].1 = Mode::new(0o744).unwrap();
    let snapshot = store.publish(&manifest).unwrap();
    let target = dir.path().join("restored");
    assert!(matches!(
        restore_into(&store, snapshot, &target),
        Err(RestoreError::ModeDisagreesWithTree { path, .. }) if path.as_str() == "a"
    ));
}

/// M2-05 (issue #21): no entry records the workspace root itself, so a
/// root kept at 0700 comes back with the umask's mode and the time of
/// the restore. It keeps its mode and mtime.
#[test]
fn the_workspace_root_keeps_its_mode_and_mtime() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("work");
    one_commit_repo(&root).unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    set_mtime(&root, 1_500_000_000, 7).unwrap();
    let mut store = store_in(dir.path()).unwrap();
    let policy = IgnorePolicy::default();
    let Captured { manifest, .. } = capture(&store, &request(&root, &policy, None)).unwrap();
    let snapshot = store.publish(&manifest).unwrap();
    let target = dir.path().join("restored");
    restore_into(&store, snapshot, &target).unwrap();
    let meta = fs::metadata(&target).unwrap();
    assert_eq!(meta.mode() & 0o777, 0o700);
    assert_eq!((meta.mtime(), meta.mtime_nsec()), (1_500_000_000, 7));
}

/// M2-05: the harness-state root keeps its mode and mtime too, and a
/// workspace root without owner write, which the rename into place needs,
/// gets its exact mode once it is there.
#[test]
fn the_harness_state_root_and_a_read_only_root_keep_their_mode_and_mtime() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("work");
    one_commit_repo(&root).unwrap();
    let state = dir.path().join("hstate");
    fs::create_dir(&state).unwrap();
    fs::write(state.join("session.jsonl"), "{}\n").unwrap();
    fs::set_permissions(&state, fs::Permissions::from_mode(0o750)).unwrap();
    set_mtime(&state, 1_400_000_000, 9).unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o500)).unwrap();
    set_mtime(&root, 1_500_000_000, 7).unwrap();
    let mut store = store_in(dir.path()).unwrap();
    let policy = IgnorePolicy::default();
    let mut req = request(&root, &policy, None);
    req.harness_state = Some(&state);
    let captured = capture(&store, &req);
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    let snapshot = store.publish(&captured.unwrap().manifest).unwrap();
    let target = dir.path().join("restored");
    let to = dir.path().join("hrestored");
    let restored = restore(
        &store,
        &RestoreRequest {
            snapshot,
            target: &target,
            harness_state: Some(&to),
            verify: Verify::All,
            durability: Durability::PowerLoss,
            carry: &|_| true,
            label: None,
        },
    );
    let meta = fs::metadata(&target).unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o700)).unwrap();
    restored.unwrap();
    assert_eq!(meta.mode() & 0o777, 0o500);
    assert_eq!((meta.mtime(), meta.mtime_nsec()), (1_500_000_000, 7));
    let meta = fs::metadata(&to).unwrap();
    assert_eq!(meta.mode() & 0o777, 0o750);
    assert_eq!((meta.mtime(), meta.mtime_nsec()), (1_400_000_000, 9));
}

/// A clone of a one-commit repository, whose `refs/remotes/origin/HEAD`
/// is symbolic, captured and published; the store and the snapshot.
fn clone_snapshot(dir: &Path) -> Fallible<(Store, SnapshotId)> {
    one_commit_repo(&dir.join("upstream"))?;
    git(dir).run(&["clone", "-q", "upstream", "work"])?;
    let mut store = store_in(dir)?;
    let policy = IgnorePolicy::default();
    let captured = capture(&store, &request(&dir.join("work"), &policy, None))?;
    let snapshot = store.publish(&captured.manifest)?;
    Ok((store, snapshot))
}

/// Restores `snapshot` into `dir/<name>`, checks that both symbolic refs
/// of `clone_snapshot` came back, and returns the `update-ref` and
/// `symbolic-ref` calls the restore made.
fn restore_symbolic(
    store: &Store,
    snapshot: SnapshotId,
    dir: &Path,
    name: &str,
) -> Fallible<Vec<String>> {
    let start = common::logged_git_calls().len();
    let target = dir.join(name);
    restore_into(store, snapshot, &target)?;
    let ran = common::git_commands(&common::logged_git_calls(), start);
    for (name, target_ref) in [
        ("HEAD", "refs/heads/main"),
        ("refs/remotes/origin/HEAD", "refs/remotes/origin/main"),
    ] {
        let found = git_text(&target, &["symbolic-ref", name])?;
        if found != target_ref {
            return Err(format!("{name} points at {found}").into());
        }
    }
    Ok(ran
        .into_iter()
        .filter(|call| call.starts_with("update-ref ") || call.starts_with("symbolic-ref "))
        .collect())
}

/// True when the git on the `PATH` takes `symref-update` in `update-ref --stdin` (2.46 and later).
fn git_takes_symref_update(dir: &Path) -> Fallible<bool> {
    let probe = dir.join("symref-probe");
    fs::create_dir(&probe)?;
    git(&probe).run(&["init", "-q"])?;
    let mut child = std::process::Command::new("git")
        .args(["update-ref", "--no-deref", "--stdin"])
        .current_dir(&probe)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .stdin(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()?;
    std::io::Write::write_all(
        &mut child.stdin.take().ok_or("no pipe to git")?,
        b"symref-update HEAD refs/heads/probe\n",
    )?;
    Ok(child.wait()?.success())
}

/// The `update-ref` and `symbolic-ref` calls of a restore of `clone_snapshot`
/// on git before 2.46; `HEAD` is on `main` from the restore's `git init`.
const SYMREFS_ONE_BY_ONE: [&str; 2] = [
    "update-ref --stdin",
    "symbolic-ref refs/remotes/origin/HEAD refs/remotes/origin/main",
];

/// The child half of `a_restore_sets_head_and_symbolic_refs_without_a_process_each`.
#[test]
fn symref_transaction_child() {
    let Some(dir) = common::logged_git_dir() else {
        return;
    };
    let (store, snapshot) = clone_snapshot(&dir).unwrap();
    let ran = restore_symbolic(&store, snapshot, &dir, "restored").unwrap();
    if git_takes_symref_update(&dir).unwrap() {
        assert_eq!(ran, ["update-ref --no-deref --stdin"]);
    } else {
        let mut expected = vec!["update-ref --no-deref --stdin"];
        expected.extend(SYMREFS_ONE_BY_ONE);
        assert_eq!(ran, expected);
    }
}

/// On git 2.46 and later, a restore sets the symbolic refs with
/// `symref-update` in the one `update-ref --stdin` transaction of the
/// direct refs, and its `git init` puts `HEAD` on the snapshot's branch,
/// instead of one `git symbolic-ref` each: two git processes fewer per
/// resume and pull of a clone.
#[test]
fn a_restore_sets_head_and_symbolic_refs_without_a_process_each() {
    common::run_with_logged_git("symref_transaction_child", LoggedGit::Plain).unwrap();
}

/// The child half of `a_git_without_symref_update_sets_them_one_by_one_and_is_not_asked_again`.
#[test]
fn symref_fallback_child() {
    let Some(dir) = common::logged_git_dir() else {
        return;
    };
    let (store, snapshot) = clone_snapshot(&dir).unwrap();
    let mut first = vec!["update-ref --no-deref --stdin"];
    first.extend(SYMREFS_ONE_BY_ONE);
    assert_eq!(
        restore_symbolic(&store, snapshot, &dir, "first").unwrap(),
        first
    );
    assert_eq!(
        restore_symbolic(&store, snapshot, &dir, "second").unwrap(),
        SYMREFS_ONE_BY_ONE
    );
}

/// git before 2.46 refuses the transaction at `symref-update` before it
/// changes a ref; the restore then sets the refs as before, one
/// `symbolic-ref` per symbolic ref, and this process does not ask that git
/// again.
#[test]
fn a_git_without_symref_update_sets_them_one_by_one_and_is_not_asked_again() {
    common::run_with_logged_git("symref_fallback_child", LoggedGit::WithoutSymrefUpdate).unwrap();
}

/// The branch `HEAD` points at in `root`, or `None` when it is detached.
fn head_branch(root: &Path) -> Fallible<Option<String>> {
    let g = git(root);
    Ok(if g.succeeds(&["symbolic-ref", "-q", "HEAD"])? {
        Some(g.run_text(&["symbolic-ref", "HEAD"])?)
    } else {
        None
    })
}

/// git refuses one `update-ref --stdin` transaction that updates `HEAD`
/// and also the branch `HEAD` points at ("multiple updates for 'HEAD'
/// (including one via its referent ...)"). The `HEAD` of a fresh `git
/// init` points at `master` (`main` on git 3), so a repository with that
/// branch failed to restore once `HEAD` joined the transaction of the
/// refs; and a detached `HEAD` must not pick, in the restore's own
/// repository, a branch the snapshot holds.
#[test]
fn a_repository_with_the_branch_git_init_names_restores() {
    let scenarios: [(&str, &[&str]); 7] = [
        ("master", &["checkout -q master"]),
        ("main", &["branch master", "checkout -q main"]),
        ("master", &["branch main", "checkout -q master"]),
        ("main", &["branch master", "checkout -q --detach"]),
        (
            "main",
            &[
                "branch master",
                "branch fabric-detached",
                "checkout -q --detach",
            ],
        ),
        ("main", &["symbolic-ref refs/heads/master refs/heads/main"]),
        (
            "master",
            &["symbolic-ref refs/heads/main refs/heads/master"],
        ),
    ];
    for (n, (first, steps)) in scenarios.into_iter().enumerate() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("work");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("a"), "a\n").unwrap();
        let g = git(&root);
        g.run(&["init", "-q", "-b", first]).unwrap();
        g.run(&["add", "-A"]).unwrap();
        g.run(&["commit", "-q", "-m", "one"]).unwrap();
        for step in steps {
            g.run(&step.split(' ').collect::<Vec<_>>()).unwrap();
        }
        let mut store = store_in(dir.path()).unwrap();
        let policy = IgnorePolicy::default();
        let Captured { manifest, .. } = capture(&store, &request(&root, &policy, None)).unwrap();
        let snapshot = store.publish(&manifest).unwrap();
        let target = dir.path().join("restored");
        let restored = restore_into(&store, snapshot, &target);
        assert!(restored.is_ok(), "scenario {n} {steps:?}: {restored:?}");
        assert_eq!(
            git_difference(&root, &target).unwrap(),
            None,
            "scenario {n}"
        );
        assert_eq!(
            head_branch(&target).unwrap(),
            head_branch(&root).unwrap(),
            "scenario {n}"
        );
        for name in ["HEAD", "refs/heads/master", "refs/heads/main"] {
            assert_eq!(
                git(&target).run_text(&["symbolic-ref", "-q", name]).ok(),
                git(&root).run_text(&["symbolic-ref", "-q", name]).ok(),
                "scenario {n} {name}"
            );
        }
        assert!(
            !git_text(&target, &["for-each-ref", "--format=%(refname)"])
                .unwrap()
                .contains("fabric-detached")
                || steps.contains(&"branch fabric-detached"),
            "scenario {n}"
        );
    }
}

/// M2-06 (issue #22): a clone's `refs/remotes/origin/HEAD` is a symbolic
/// ref; it comes back as one, not as a frozen commit.
#[test]
fn a_symbolic_ref_comes_back_symbolic() {
    let dir = tempfile::tempdir().unwrap();
    let upstream = dir.path().join("upstream");
    one_commit_repo(&upstream).unwrap();
    let root = dir.path().join("work");
    git(dir.path())
        .run(&["clone", "-q", "upstream", "work"])
        .unwrap();
    let origin_head = ["symbolic-ref", "refs/remotes/origin/HEAD"];
    assert_eq!(
        git_text(&root, &origin_head).unwrap().trim(),
        "refs/remotes/origin/main"
    );
    let mut store = store_in(dir.path()).unwrap();
    let policy = IgnorePolicy::default();
    let Captured { manifest, .. } = capture(&store, &request(&root, &policy, None)).unwrap();
    assert_eq!(
        manifest.git.as_ref().unwrap().symbolic_refs,
        vec![(
            RefName::parse("refs/remotes/origin/HEAD").unwrap(),
            RefName::parse("refs/remotes/origin/main").unwrap()
        )]
    );
    let first = store.publish(&manifest).unwrap();
    let target = dir.path().join("restored");
    restore_into(&store, first, &target).unwrap();
    assert_eq!(
        git_text(&target, &origin_head).unwrap().trim(),
        "refs/remotes/origin/main"
    );
    // The next snapshot's bundle is incremental, and the ref still travels
    // as one when its target moved.
    git(&root)
        .run(&["commit", "-q", "--allow-empty", "-m", "two"])
        .unwrap();
    git(&root)
        .run(&["update-ref", "refs/remotes/origin/main", "HEAD"])
        .unwrap();
    let Captured { manifest, report } =
        capture(&store, &request(&root, &policy, Some(first))).unwrap();
    assert_eq!(report.bundle, Some(BundleKind::Incremental));
    let second = store.publish(&manifest).unwrap();
    let target = dir.path().join("restored-2");
    restore_into(&store, second, &target).unwrap();
    assert_eq!(
        git_text(&target, &origin_head).unwrap().trim(),
        "refs/remotes/origin/main"
    );
    assert_eq!(
        git_text(&target, &["rev-parse", "refs/remotes/origin/HEAD"]).unwrap(),
        git_text(&root, &["rev-parse", "HEAD"]).unwrap()
    );
}
