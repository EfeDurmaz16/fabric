//! The journal binds captured workspace output to the attempt that produced it.

#![allow(
    clippy::unwrap_used,
    reason = "a failed unwrap inside a test is the test failing"
)]

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use fabric_core::git::GitOid;
use fabric_core::harness::HarnessKind;
use fabric_core::id::{ChunkId, JobId, NodeId, SnapshotId};
use fabric_core::managed::review_diff::Version;
use fabric_core::managed::{
    AcceptedCheckpointPair, AttemptId, CheckpointAck, CheckpointPairError, Command, CommitId,
    CutDigest, Envelope, ExitOutcome, Generation, GitCheckpointProofError, GitUri, GrantToken,
    Intent, JobPolicy, ManagedState, NewIds, Observation, OperationId, OperationKey, ResourceRef,
    RestartPolicy, SourceBinding, StoredResult, TaskId,
};
use fabric_core::snapshot::EntryKind;
use fabric_journal::{CheckpointSelection, CommitError, Journal};
use fabric_store::capture::{CaptureRequest, UnmeasuredKeys, capture};
use fabric_store::diff::git::{
    GitCheckpointDiffError, GitPathChange, git_checkpoint_diff, git_source_checkpoint_diff,
};
use fabric_store::diff::{CheckpointDiff, CheckpointDiffError, checkpoint_diff};
use fabric_store::objects::ChunkParams;
use fabric_store::policy::IgnorePolicy;
use fabric_store::review::{
    CheckpointReview, CheckpointReviewError, ReviewDisposition, preview_checkpoint_review,
};
use fabric_store::review_changes::{ReviewChanges, prepare_review_changes};
use fabric_store::review_git::{
    GitReviewError, GitReviewSide, GitReviewStatus, preview_git_checkpoint_review,
};
use fabric_store::stage_inputs::{CheckpointInputPlan, StageInputsError, stage_checkpoint_inputs};
use fabric_store::store::Store;

const NODE: NodeId = NodeId::from_bytes([1; 32]);
const JOB: JobId = JobId::from_bytes([1; 16]);

fn snapshot(store: &mut Store, root: &Path, job: JobId) -> SnapshotId {
    snapshot_from(store, root, job, None)
}

fn snapshot_from(
    store: &mut Store,
    root: &Path,
    job: JobId,
    parent: Option<SnapshotId>,
) -> SnapshotId {
    let captured = capture(
        store,
        &CaptureRequest {
            root,
            job_id: job,
            created_by: NODE,
            created_at: 1_760_000_000_000,
            parent,
            policy: &IgnorePolicy::default(),
            carry_keys: &UnmeasuredKeys,
            harness_state: None,
            env_spec: None,
            allow_large_untracked: false,
        },
    )
    .unwrap();
    store.publish(&captured.manifest).unwrap()
}

fn submit(journal: &mut Journal, key: &str, job: Option<JobId>, body: Command, id: u8) {
    let answer = journal
        .submit(
            &Envelope {
                key: OperationKey::parse(&format!("{key}-{id}")).unwrap(),
                job,
                expected: job.map(|job| journal.job(job).unwrap().unwrap().job.revision),
                body,
            },
            NewIds {
                job: job.unwrap_or_else(|| JobId::from_bytes([id; 16])),
                task: TaskId::from_bytes([id; 16]),
                attempt: AttemptId::from_bytes([id; 16]),
                operation: OperationId::from_bytes([id; 16]),
                at_ms: u64::from(id),
            },
        )
        .unwrap();
    assert!(matches!(answer.result, StoredResult::Accepted(_)));
}

fn report_checkpoint(
    journal: &mut Journal,
    token: GrantToken,
    snapshot: SnapshotId,
    at_ms: u64,
) -> CheckpointAck {
    let cut = CutDigest::from_bytes([3; 32]);
    journal
        .observe(
            &token,
            Some(NODE),
            &Observation::Captured {
                attempt: token.attempt,
                generation: token.generation,
                snapshot,
                cut,
            },
            at_ms,
        )
        .unwrap()
        .unwrap();
    CheckpointAck {
        attempt: token.attempt,
        generation: token.generation,
        snapshot,
        cut,
        manifests: 1,
        chunks: 2,
        bytes: 13,
        fetched_from: NODE,
    }
}

fn assert_pair_refusals(
    state: &ManagedState,
    token: GrantToken,
    base: SnapshotId,
    result: SnapshotId,
) {
    let wrong_job = GrantToken {
        job: JobId::from_bytes([2; 16]),
        ..token
    };
    let wrong_attempt = GrantToken {
        attempt: AttemptId::from_bytes([3; 16]),
        ..token
    };
    let wrong_generation = GrantToken {
        generation: Generation::new(token.generation.get() + 1).unwrap(),
        ..token
    };
    for (token, base, result, error) in [
        (wrong_job, base, result, CheckpointPairError::WrongJob),
        (
            wrong_attempt,
            base,
            result,
            CheckpointPairError::WrongAttempt,
        ),
        (
            wrong_generation,
            base,
            result,
            CheckpointPairError::WrongAttempt,
        ),
        (token, result, result, CheckpointPairError::WrongBase),
        (token, base, base, CheckpointPairError::UnacknowledgedResult),
    ] {
        assert_eq!(
            state.accepted_checkpoint_pair(token, base, result),
            Err(error)
        );
    }
}

fn assert_workspace_changes(diff: &CheckpointDiff) {
    let [added, changed, removed]: &[_; 3] = diff.paths.as_slice().try_into().unwrap();
    assert_eq!(added.path.as_str(), "added");
    assert!(added.before.is_none() && added.after.is_some());
    assert_eq!(changed.path.as_str(), "changed");
    assert_ne!(
        changed.before.as_ref().unwrap().kind,
        changed.after.as_ref().unwrap().kind
    );
    assert_eq!(removed.path.as_str(), "removed");
    assert!(removed.before.is_some() && removed.after.is_none());
}

fn acknowledged_git_result(
    journal: &mut Journal,
    store: &mut Store,
    workspace: &Path,
    token: GrantToken,
) -> SnapshotId {
    assert!(
        std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(workspace)
            .status()
            .unwrap()
            .success()
    );
    let git_result = snapshot(store, workspace, JOB);
    let git_ack = report_checkpoint(journal, token, git_result, 5);
    journal.acknowledge(JOB, &git_ack, 6).unwrap();
    git_result
}

fn start_at(journal: &mut Journal, base: SnapshotId, first_id: u8) -> GrantToken {
    start_from_job(
        journal,
        SourceBinding::Snapshot { snapshot: base },
        Some(base),
        first_id,
    )
}

fn start_from(
    journal: &mut Journal,
    source: SourceBinding,
    initial_checkpoint: Option<SnapshotId>,
) -> GrantToken {
    start_from_job(journal, source, initial_checkpoint, 1)
}

fn start_from_job(
    journal: &mut Journal,
    source: SourceBinding,
    initial_checkpoint: Option<SnapshotId>,
    first_id: u8,
) -> GrantToken {
    let job = JobId::from_bytes([first_id; 16]);
    submit(
        journal,
        "create",
        None,
        Command::CreateJob {
            intent: Intent {
                goal: "update the workspace".into(),
                harness: HarnessKind::Codex,
                acceptance: Vec::new(),
            },
            source,
            policy: JobPolicy::m2_defaults(RestartPolicy::ExplicitOnly),
        },
        first_id,
    );
    let task = journal.job(job).unwrap().unwrap().job.primary;
    submit(
        journal,
        "start",
        Some(job),
        Command::StartAttempt {
            task,
            resource: ResourceRef::Node { node: NODE },
            initial_checkpoint,
        },
        first_id + 1,
    );
    let attempt = journal.job(job).unwrap().unwrap().attempts[0].clone();
    GrantToken {
        job,
        attempt: attempt.id,
        generation: attempt.generation,
    }
}

#[test]
fn a_reopened_journal_binds_the_plain_workspace_diff_to_its_grant() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    let journal_path = dir.path().join("authority.sqlite");
    fs::create_dir(&workspace).unwrap();
    let mut store = Store::create(
        &dir.path().join("store"),
        ChunkParams::new(64 << 10, 4 << 10, 16 << 10, 64 << 10, 3).unwrap(),
    )
    .unwrap();

    fs::write(workspace.join("changed"), b"before").unwrap();
    fs::write(workspace.join("removed"), b"gone").unwrap();
    fs::create_dir(workspace.join("node_modules")).unwrap();
    fs::write(workspace.join("node_modules/cache.js"), b"before").unwrap();
    let base = snapshot(&mut store, &workspace, JobId::from_bytes([2; 16]));
    let mut journal = Journal::create(&journal_path, NODE, 0).unwrap();
    let token = start_at(&mut journal, base, 1);
    fs::write(workspace.join("added"), b"new file").unwrap();
    fs::write(workspace.join("changed"), b"after").unwrap();
    fs::remove_file(workspace.join("removed")).unwrap();
    fs::write(workspace.join("node_modules/cache.js"), b"after").unwrap();
    let result = snapshot(&mut store, &workspace, JOB);
    assert!(
        store
            .manifest(result)
            .unwrap()
            .files
            .iter()
            .any(|entry| { entry.rel_path.as_str() == "node_modules/cache.js" })
    );
    let ack = report_checkpoint(&mut journal, token, result, 3);
    let state = journal.job(JOB).unwrap().unwrap();
    assert_eq!(
        state.accepted_checkpoint_pair(token, base, result),
        Err(CheckpointPairError::UnacknowledgedResult)
    );
    journal.acknowledge(JOB, &ack, 4).unwrap();

    let git_result = acknowledged_git_result(&mut journal, &mut store, &workspace, token);
    journal
        .observe(
            &token,
            Some(NODE),
            &Observation::Exited {
                attempt: token.attempt,
                generation: token.generation,
                outcome: ExitOutcome::Succeeded,
            },
            7,
        )
        .unwrap()
        .unwrap();
    drop(journal);

    let mut journal = Journal::open(&journal_path).unwrap();
    let head = journal.head(JOB).unwrap();
    let state = journal.job(JOB).unwrap().unwrap();
    assert_pair_refusals(&state, token, base, result);
    assert_eq!(
        state.accepted_git_checkpoint(token, result),
        Err(GitCheckpointProofError::NotGitSource)
    );

    let pair = state.accepted_checkpoint_pair(token, base, result).unwrap();
    let diff = checkpoint_diff(&store, &pair).unwrap();
    assert_eq!(diff.pair, pair);
    assert_workspace_changes(&diff);
    let git_pair = state
        .accepted_checkpoint_pair(token, base, git_result)
        .unwrap();
    assert!(matches!(
        checkpoint_diff(&store, &git_pair),
        Err(CheckpointDiffError::GitWorkspace)
    ));
    assert!(matches!(
        git_checkpoint_diff(&store, &git_pair),
        Err(GitCheckpointDiffError::MissingGitState)
    ));
    assert_eq!(journal.head(JOB).unwrap(), head);
    let selection = CheckpointSelection { token, result };
    assert_eq!(
        journal.current_checkpoint_pair(selection, base).unwrap(),
        pair
    );
    submit(
        &mut journal,
        "regrant",
        Some(JOB),
        Command::StartAttempt {
            task: state.job.primary,
            resource: ResourceRef::Node { node: NODE },
            initial_checkpoint: Some(result),
        },
        8,
    );
    let replacement_head = journal.head(JOB).unwrap();
    assert!(matches!(
        journal.current_checkpoint_pair(selection, base),
        Err(CommitError::ConsumerInput { .. })
    ));
    assert_eq!(journal.head(JOB).unwrap(), replacement_head);
    journal.verify().unwrap();
}

fn write_files(root: &Path, files: &[(&str, &str)]) {
    for &(path, contents) in files {
        let path = root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }
}

fn review_sources(dir: &Path) -> [PathBuf; 3] {
    let base_root = dir.join("original-base");
    let child_root = dir.join("original-child");
    let target_root = dir.join("original-target");
    write_files(
        &base_root,
        &[
            ("shared.txt", "original"),
            ("agreed.txt", "original"),
            ("removed/original.txt", "original"),
            ("blocked/original.txt", "original"),
            ("node_modules/example/cache.txt", "base cache"),
        ],
    );
    write_files(
        &child_root,
        &[
            ("shared.txt", "child"),
            ("agreed.txt", "same result"),
            ("incoming.txt", "child only"),
            ("blocked/original.txt", "original"),
            ("blocked/incoming.txt", "blocked by target file"),
            ("node_modules/example/cache.txt", "child cache"),
        ],
    );
    write_files(
        &target_root,
        &[
            ("shared.txt", "target"),
            ("agreed.txt", "same result"),
            ("removed/original.txt", "original"),
            ("removed/target-only.txt", "keep target file"),
            ("blocked", "target file"),
            ("node_modules/example/cache.txt", "target cache"),
        ],
    );
    [base_root, child_root, target_root]
}

fn assert_review_conflicts(preview: &CheckpointReview) {
    use ReviewDisposition::{AlreadyPresent, Conflict, Incoming};

    assert_eq!(
        preview
            .changes
            .iter()
            .map(|change| (change.path.as_str(), change.disposition))
            .collect::<Vec<_>>(),
        [
            ("agreed.txt", AlreadyPresent),
            ("blocked/incoming.txt", Conflict),
            ("incoming.txt", Incoming),
            ("removed", Conflict),
            ("removed/original.txt", Incoming),
            ("shared.txt", Conflict),
        ],
    );
    assert_eq!(
        fs::read_to_string(preview.child.workspace.join("blocked/incoming.txt")).unwrap(),
        "blocked by target file"
    );
    assert_eq!(
        fs::read_to_string(preview.target.workspace.join("removed/target-only.txt")).unwrap(),
        "keep target file"
    );
}

#[test]
fn a_local_review_preserves_both_sides_of_a_conflict() {
    let dir = tempfile::tempdir().unwrap();
    let [base_root, child_root, target_root] = review_sources(dir.path());
    let mut store = Store::create(
        &dir.path().join("store"),
        ChunkParams::new(64 << 10, 4 << 10, 16 << 10, 64 << 10, 3).unwrap(),
    )
    .unwrap();
    let base = snapshot(&mut store, &base_root, JobId::from_bytes([2; 16]));
    let candidate = snapshot(&mut store, &child_root, JOB);
    let target = snapshot(&mut store, &target_root, JobId::from_bytes([3; 16]));
    let mut journal = Journal::create(&dir.path().join("authority.sqlite"), NODE, 0).unwrap();
    submit(
        &mut journal,
        "create",
        None,
        Command::CreateJob {
            intent: Intent {
                goal: "update shared files".into(),
                harness: HarnessKind::Codex,
                acceptance: Vec::new(),
            },
            source: SourceBinding::Snapshot { snapshot: base },
            policy: JobPolicy::m2_defaults(RestartPolicy::ExplicitOnly),
        },
        1,
    );
    let task = journal.job(JOB).unwrap().unwrap().job.primary;
    submit(
        &mut journal,
        "start",
        Some(JOB),
        Command::StartAttempt {
            task,
            resource: ResourceRef::Node { node: NODE },
            initial_checkpoint: Some(base),
        },
        2,
    );
    let token = GrantToken {
        job: JOB,
        attempt: AttemptId::from_bytes([2; 16]),
        generation: Generation::FIRST,
    };
    let ack = report_checkpoint(&mut journal, token, candidate, 3);
    journal.acknowledge(JOB, &ack, 4).unwrap();
    let head = journal.head(JOB).unwrap();
    let state = journal.job(JOB).unwrap().unwrap();
    let pair = state
        .accepted_checkpoint_pair(token, base, candidate)
        .unwrap();

    let snapshots = store.snapshots().unwrap();
    let preview = preview_checkpoint_review(&store, &pair, target, dir.path()).unwrap();
    assert_eq!(
        (
            preview.pair,
            preview.base.snapshot,
            preview.target.snapshot,
            preview.child.snapshot
        ),
        (pair, base, target, candidate)
    );
    assert_eq!(
        fs::metadata(&preview.root).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_review_conflicts(&preview);
    for (original, side, shared) in [
        (base_root, preview.base, "original"),
        (target_root, preview.target, "target"),
        (child_root, preview.child, "child"),
    ] {
        assert_eq!(
            fs::read_to_string(original.join("shared.txt")).unwrap(),
            shared
        );
        assert_eq!(
            fs::read_to_string(side.workspace.join("shared.txt")).unwrap(),
            shared
        );
        assert!(!side.workspace.join("node_modules").exists());
        assert!(original.join("node_modules/example/cache.txt").is_file());
    }
    assert_eq!(store.snapshots().unwrap(), snapshots);
    assert_eq!(journal.head(JOB).unwrap(), head);
}

fn git(root: &Path, args: &[&str]) -> String {
    let output = std::process::Command::new("git")
        .args([
            "-c",
            "user.name=Fabric",
            "-c",
            "user.email=fabric@localhost",
        ])
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .current_dir(root)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn names(paths: &[GitPathChange]) -> Vec<&str> {
    paths.iter().map(|change| change.path.as_str()).collect()
}

#[test]
fn git_checkpoints_compare_commit_index_and_worktree_without_a_checkout() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("workspace");
    fs::create_dir(&root).unwrap();
    let mut store = Store::create(
        &dir.path().join("store"),
        ChunkParams::new(64 << 10, 4 << 10, 16 << 10, 64 << 10, 3).unwrap(),
    )
    .unwrap();
    git(&root, &["init", "-q", "--initial-branch=main"]);
    fs::write(root.join(".gitignore"), b"ignored.log\nnode_modules/\n").unwrap();
    for name in ["committed.txt", "staged.txt", "unstaged.txt"] {
        fs::write(root.join(name), b"base").unwrap();
    }
    git(&root, &["add", "."]);
    git(&root, &["commit", "-qm", "base"]);
    let base_oid = GitOid::parse(git(&root, &["rev-parse", "HEAD"]).trim()).unwrap();
    let base = snapshot(&mut store, &root, JOB);
    let mut journal = Journal::create(&dir.path().join("authority.sqlite"), NODE, 0).unwrap();
    let token = start_at(&mut journal, base, 1);

    fs::write(root.join("committed.txt"), b"committed").unwrap();
    git(&root, &["commit", "-qam", "result"]);
    let result_oid = GitOid::parse(git(&root, &["rev-parse", "HEAD"]).trim()).unwrap();
    git(&root, &["checkout", "-q", "--detach"]);
    fs::write(root.join("staged.txt"), b"in the index").unwrap();
    git(&root, &["add", "staged.txt"]);
    fs::write(root.join("staged.txt"), b"base").unwrap();
    fs::write(root.join("unstaged.txt"), b"only in worktree").unwrap();
    fs::write(root.join("untracked.bin"), [0, 255, 1, 0]).unwrap();
    let binary_oid = GitOid::parse(git(&root, &["hash-object", "untracked.bin"]).trim()).unwrap();
    fs::write(root.join("ignored.log"), b"supplemental work").unwrap();
    fs::create_dir(root.join("node_modules")).unwrap();
    fs::write(root.join("node_modules/cache.js"), b"cache").unwrap();

    let result = snapshot_from(&mut store, &root, JOB, Some(base));
    let manifest = store.manifest(result).unwrap();
    assert_eq!(manifest.git.unwrap().bundle_base, Some(base));
    let ack = report_checkpoint(&mut journal, token, result, 3);
    journal.acknowledge(JOB, &ack, 4).unwrap();
    let state = journal.job(JOB).unwrap().unwrap();
    let pair = state.accepted_checkpoint_pair(token, base, result).unwrap();
    fs::rename(&root, dir.path().join("original")).unwrap();

    let diff = git_checkpoint_diff(&store, &pair).unwrap();
    assert!(!root.exists());
    assert_eq!(diff.pair, pair);
    assert_eq!(diff.base_head, Some(base_oid));
    assert_eq!(diff.result_head, Some(result_oid));
    assert_eq!(names(&diff.committed), ["committed.txt"]);
    assert_eq!(names(&diff.index), ["committed.txt", "staged.txt"]);
    assert_eq!(
        names(&diff.worktree),
        ["committed.txt", "unstaged.txt", "untracked.bin"]
    );
    let binary = diff.worktree.last().unwrap();
    assert!(binary.before.is_none());
    assert_eq!(binary.after.as_ref().unwrap().oid, binary_oid);
    assert_eq!(diff.supplemental.len(), 1);
    assert_eq!(diff.supplemental[0].path.as_str(), "ignored.log");
    assert!(matches!(
        preview_git_checkpoint_review(&store, &pair, base, dir.path()),
        Err(GitReviewError::Uncommitted(GitReviewSide::Child))
    ));
}

#[test]
fn git_review_stages_clean_changes_and_keeps_all_three_index_stages_on_conflict() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("original");
    fs::create_dir(&root).unwrap();
    let mut store = Store::create(
        &dir.path().join("store"),
        ChunkParams::new(64 << 10, 4 << 10, 16 << 10, 64 << 10, 3).unwrap(),
    )
    .unwrap();
    git(&root, &["init", "-q", "--initial-branch=main"]);
    fs::write(root.join("shared.txt"), b"base\n").unwrap();
    git(&root, &["add", "shared.txt"]);
    git(&root, &["commit", "-qm", "base"]);
    let base = snapshot(&mut store, &root, JOB);
    git(&root, &["checkout", "-qb", "child"]);
    fs::write(root.join("shared.txt"), b"child\n").unwrap();
    git(&root, &["commit", "-qam", "child commit"]);
    let child = snapshot_from(&mut store, &root, JOB, Some(base));
    git(&root, &["checkout", "-q", "main"]);
    fs::write(root.join("shared.txt"), b"target\n").unwrap();
    git(&root, &["commit", "-qam", "target commit"]);
    let target = snapshot(&mut store, &root, JOB);

    let mut journal = Journal::create(&dir.path().join("authority.sqlite"), NODE, 0).unwrap();
    let token = start_at(&mut journal, base, 1);
    let ack = report_checkpoint(&mut journal, token, child, 3);
    journal.acknowledge(JOB, &ack, 4).unwrap();
    let state = journal.job(JOB).unwrap().unwrap();
    let pair = state.accepted_checkpoint_pair(token, base, child).unwrap();
    let head = journal.head(JOB).unwrap();
    let refs = git(&root, &["show-ref"]);
    let contained = preview_git_checkpoint_review(&store, &pair, target, &root).unwrap_err();
    assert!(
        matches!(&contained, GitReviewError::InsideWorkspace(path) if *path == fs::canonicalize(&root).unwrap()),
        "{contained}"
    );

    let clean = preview_git_checkpoint_review(&store, &pair, base, dir.path()).unwrap();
    assert_eq!(clean.status, GitReviewStatus::Staged);
    assert_eq!(
        clean.staged_tree.as_ref().unwrap().as_str(),
        git(&clean.checkout, &["write-tree"]).trim()
    );
    assert_eq!(git(&clean.checkout, &["show", ":shared.txt"]), "child\n");
    assert!(git(&clean.checkout, &["ls-files", "--unmerged"]).is_empty());
    assert_eq!(
        git(&clean.checkout, &["rev-parse", "HEAD"]).trim(),
        clean.target_commit.as_str()
    );
    assert_eq!(
        git(&clean.checkout, &["rev-parse", "--abbrev-ref", "HEAD"]).trim(),
        "HEAD"
    );

    // The second review uses stored objects even when the original checkout is unavailable.
    let moved = dir.path().join("offline");
    fs::rename(&root, &moved).unwrap();
    let conflicted = preview_git_checkpoint_review(&store, &pair, target, dir.path()).unwrap();
    assert_eq!(conflicted.status, GitReviewStatus::Conflicted);
    assert!(conflicted.staged_tree.is_none());
    assert_eq!(conflicted.diff.pair, pair);
    assert_eq!(conflicted.target_snapshot, target);
    assert_eq!(
        fs::metadata(&conflicted.root).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        git(&conflicted.checkout, &["rev-parse", "HEAD"]).trim(),
        conflicted.target_commit.as_str()
    );
    for (revision, contents) in [
        (":1:shared.txt", "base\n"),
        (":2:shared.txt", "target\n"),
        (":3:shared.txt", "child\n"),
    ] {
        assert_eq!(git(&conflicted.checkout, &["show", revision]), contents);
    }
    assert_eq!(
        fs::read_to_string(conflicted.child.join("shared.txt")).unwrap(),
        "child\n"
    );
    assert_eq!(git(&moved, &["show-ref"]), refs);
    assert_eq!(git(&moved, &["status", "--porcelain=v1"]), "");
    assert_eq!(
        fs::read_to_string(moved.join("shared.txt")).unwrap(),
        "target\n"
    );
    assert!(!root.exists());
    assert_eq!(journal.head(JOB).unwrap(), head);
}

fn acknowledged_pair(
    journal: &mut Journal,
    store: &mut Store,
    token: GrantToken,
    base: SnapshotId,
    workspace: &Path,
) -> AcceptedCheckpointPair {
    let result = snapshot(store, workspace, token.job);
    let ack = report_checkpoint(journal, token, result, 10);
    journal.acknowledge(token.job, &ack, 11).unwrap();
    journal
        .job(token.job)
        .unwrap()
        .unwrap()
        .accepted_checkpoint_pair(token, base, result)
        .unwrap()
}

#[test]
fn two_checkpoint_inputs_are_isolated_and_available_to_a_local_consumer() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source");
    let scratch = dir.path().join("scratch");
    fs::create_dir(&source).unwrap();
    fs::create_dir(&scratch).unwrap();
    let mut store = Store::create(
        &dir.path().join("store"),
        ChunkParams::new(64 << 10, 4 << 10, 16 << 10, 64 << 10, 3).unwrap(),
    )
    .unwrap();
    let mut journal = Journal::create(&dir.path().join("authority.sqlite"), NODE, 0).unwrap();
    let base = snapshot(&mut store, &source, JobId::from_bytes([9; 16]));
    let a = start_at(&mut journal, base, 1);
    let b = start_at(&mut journal, base, 3);
    fs::write(source.join("answer.bin"), [0, 1, 255]).unwrap();
    fs::create_dir(source.join("node_modules")).unwrap();
    fs::write(source.join("node_modules/cache.js"), b"cache").unwrap();
    let first = acknowledged_pair(&mut journal, &mut store, a, base, &source);
    fs::write(source.join("answer.bin"), [0, 2, 254]).unwrap();
    let second = acknowledged_pair(&mut journal, &mut store, b, base, &source);
    git(&source, &["init", "-q", "--initial-branch=main"]);
    let mixed = acknowledged_pair(&mut journal, &mut store, b, base, &source);
    let plan = CheckpointInputPlan {
        base,
        jobs: [b.job, a.job],
    };

    assert!(matches!(
        stage_checkpoint_inputs(&store, &scratch, plan, [first, first]),
        Err(StageInputsError::Jobs)
    ));
    let wrong_base = CheckpointInputPlan {
        base: first.result(),
        ..plan
    };
    assert!(matches!(
        stage_checkpoint_inputs(&store, &scratch, wrong_base, [first, second]),
        Err(StageInputsError::Base)
    ));
    assert!(matches!(
        stage_checkpoint_inputs(&store, &scratch, plan, [first, mixed]),
        Err(StageInputsError::WorkspaceType)
    ));
    assert_eq!(fs::read_dir(&scratch).unwrap().count(), 0);

    let staged = stage_checkpoint_inputs(&store, &scratch, plan, [second, first]).unwrap();
    let replay = stage_checkpoint_inputs(&store, &scratch, plan, [first, second]).unwrap();
    assert_eq!(staged.ordered(), &[first, second]);
    let manifest = fs::read_to_string(staged.root().join("inputs.manifest")).unwrap();
    let expected = format!(
        "fabric-checkpoint-inputs-v1\nbase {base}\na {} {} {} {}\nb {} {} {} {}\n",
        a.job,
        a.attempt,
        a.generation.get(),
        first.result(),
        b.job,
        b.attempt,
        b.generation.get(),
        second.result()
    );
    assert_eq!(manifest, expected);
    assert_eq!(
        fs::read(replay.root().join("inputs.manifest")).unwrap(),
        manifest.as_bytes()
    );

    let bytes_a = fs::read(staged.root().join("a/answer.bin")).unwrap();
    let bytes_b = fs::read(staged.root().join("b/answer.bin")).unwrap();
    assert_eq!(
        [bytes_a.as_slice(), bytes_b.as_slice()].concat(),
        [0, 1, 255, 0, 2, 254]
    );
    assert!(!staged.root().join("a/node_modules/cache.js").exists());
    fs::write(staged.root().join("a/answer.bin"), b"changed copy").unwrap();
    assert_eq!(
        fs::read(staged.root().join("b/answer.bin")).unwrap(),
        bytes_b
    );
    assert_eq!(
        fs::read(replay.root().join("a/answer.bin")).unwrap(),
        bytes_a
    );
    drop(staged);
    drop(replay);
    assert_eq!(fs::read_dir(scratch).unwrap().count(), 0);
}

#[test]
fn a_fresh_git_source_uses_the_pinned_commit_in_its_accepted_bundle() {
    let dir = tempfile::tempdir().unwrap();
    let origin = dir.path().join("origin");
    let root = dir.path().join("work");
    fs::create_dir(&origin).unwrap();
    git(&origin, &["init", "-q", "--initial-branch=main"]);
    for name in ["staged.txt", "unstaged.txt", "untouched.txt"] {
        fs::write(origin.join(name), b"base").unwrap();
    }
    git(&origin, &["add", "."]);
    git(&origin, &["commit", "-qm", "base"]);
    let commit = CommitId::parse(git(&origin, &["rev-parse", "HEAD"]).trim()).unwrap();
    let uri = GitUri::parse(&format!("file://{}", origin.display())).unwrap();
    let source = SourceBinding::Git {
        uri: uri.clone(),
        commit: commit.clone(),
    };

    // Advance the branch so fetching its current tree would give a different base.
    fs::write(origin.join("after-base.txt"), b"later").unwrap();
    git(&origin, &["add", "."]);
    git(&origin, &["commit", "-qm", "later"]);
    fabricd::sources::prepare_in(&root, &source, None).unwrap();
    assert!(!root.join("after-base.txt").exists());
    assert_eq!(git(&root, &["rev-parse", "HEAD"]).trim(), commit.as_str());

    let mut journal = Journal::create(&dir.path().join("fresh.sqlite"), NODE, 0).unwrap();
    let token = start_from(&mut journal, source, None);
    let mut store = Store::create(
        &dir.path().join("store"),
        ChunkParams::new(64 << 10, 4 << 10, 16 << 10, 64 << 10, 3).unwrap(),
    )
    .unwrap();
    fs::write(root.join("staged.txt"), b"index only").unwrap();
    git(&root, &["add", "staged.txt"]);
    fs::write(root.join("staged.txt"), b"base").unwrap();
    fs::write(root.join("unstaged.txt"), b"worktree only").unwrap();
    fs::write(root.join("untracked.bin"), [0, 255, 0]).unwrap();
    let result = snapshot(&mut store, &root, JOB);
    let ack = report_checkpoint(&mut journal, token, result, 3);
    let state = journal.job(JOB).unwrap().unwrap();
    assert_eq!(
        state.accepted_git_checkpoint(token, result),
        Err(GitCheckpointProofError::Checkpoint(
            CheckpointPairError::UnacknowledgedResult
        ))
    );
    journal.acknowledge(JOB, &ack, 4).unwrap();
    fs::rename(&origin, dir.path().join("origin-aside")).unwrap();
    fs::rename(&root, dir.path().join("work-aside")).unwrap();

    let state = journal.job(JOB).unwrap().unwrap();
    let proof = state.accepted_git_checkpoint(token, result).unwrap();
    assert_eq!(proof.commit(), &commit);
    assert_eq!(proof.uri(), &uri);
    let diff = git_source_checkpoint_diff(&store, &proof).unwrap();
    assert_eq!(diff.proof, proof);
    assert!(diff.committed.is_empty());
    assert_eq!(names(&diff.index), ["staged.txt"]);
    assert_eq!(names(&diff.worktree), ["unstaged.txt", "untracked.bin"]);
    assert!(diff.supplemental.is_empty());

    assert_unavailable_pin(&dir, &store, uri, result);
}

fn assert_unavailable_pin(dir: &tempfile::TempDir, store: &Store, uri: GitUri, result: SnapshotId) {
    let mut journal = Journal::create(&dir.path().join("different-pin.sqlite"), NODE, 0).unwrap();
    let absent = CommitId::parse(&"f".repeat(40)).unwrap();
    let token = start_from(
        &mut journal,
        SourceBinding::Git {
            uri: uri.clone(),
            commit: absent.clone(),
        },
        None,
    );
    let ack = report_checkpoint(&mut journal, token, result, 3);
    journal.acknowledge(JOB, &ack, 4).unwrap();
    let state = journal.job(JOB).unwrap().unwrap();
    let proof = state.accepted_git_checkpoint(token, result).unwrap();
    assert!(matches!(
        git_source_checkpoint_diff(store, &proof),
        Err(GitCheckpointDiffError::SourceBaseUnavailable { commit, .. }) if commit == absent
    ));

    let mut resumed = Journal::create(&dir.path().join("resumed.sqlite"), NODE, 0).unwrap();
    let token = start_from(
        &mut resumed,
        SourceBinding::Git {
            uri,
            commit: absent,
        },
        Some(result),
    );
    let state = resumed.job(JOB).unwrap().unwrap();
    assert_eq!(
        state.accepted_git_checkpoint(token, result),
        Err(GitCheckpointProofError::ResumedSnapshot)
    );
}

/// The files under `root` with what a reader of the tree sees of each.
fn tree(root: &Path) -> BTreeMap<String, Version> {
    let mut found = BTreeMap::new();
    let mut pending = vec![root.to_owned()];
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                pending.push(path);
                continue;
            }
            let version = Version {
                kind: "file".into(),
                mode: fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                blake3: Some(ChunkId::of(&fs::read(&path).unwrap()).to_string()),
            };
            let name = path.strip_prefix(root).unwrap().to_str().unwrap();
            found.insert(name.to_owned(), version);
        }
    }
    found
}

/// A store, a target and an acknowledged result with every kind of change,
/// and a retry base neither of them shares its content with.
struct Accept {
    dir: tempfile::TempDir,
    store: Store,
    pair: AcceptedCheckpointPair,
    target: SnapshotId,
}

impl Accept {
    fn new(prepare: impl FnOnce(&Path)) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let target_root = dir.path().join("original-target");
        let child_root = dir.path().join("original-child");
        let base_root = dir.path().join("original-base");
        write_files(&base_root, &[("retry-only", "intermediate")]);
        let several_chunks = "0123456789".repeat(20_000);
        for root in [&target_root, &child_root] {
            write_files(
                root,
                &[
                    ("kept/large", &several_chunks),
                    ("kept/empty", ""),
                    ("kept/tool", "tool"),
                    ("edited/large", &several_chunks),
                    ("edited/mode", "script"),
                    ("edited/emptied", "text"),
                    ("deleted", "gone"),
                ],
            );
            let tool = fs::Permissions::from_mode(0o755);
            fs::set_permissions(root.join("kept/tool"), tool).unwrap();
        }
        let script = fs::Permissions::from_mode(0o755);
        fs::set_permissions(child_root.join("edited/mode"), script).unwrap();
        let edited = several_chunks + "tail";
        write_files(
            &child_root,
            &[
                ("edited/large", &edited),
                ("edited/emptied", ""),
                ("new/file", "new"),
                ("new/empty", ""),
            ],
        );
        fs::remove_file(child_root.join("deleted")).unwrap();
        prepare(&child_root);
        let mut store = Store::create(
            &dir.path().join("store"),
            ChunkParams::new(64 << 10, 4 << 10, 16 << 10, 64 << 10, 3).unwrap(),
        )
        .unwrap();
        let base = snapshot(&mut store, &base_root, JobId::from_bytes([2; 16]));
        let target = snapshot(&mut store, &target_root, JobId::from_bytes([3; 16]));
        let mut journal = Journal::create(&dir.path().join("authority.sqlite"), NODE, 0).unwrap();
        let token = start_at(&mut journal, base, 1);
        let pair = acknowledged_pair(&mut journal, &mut store, token, base, &child_root);
        fs::create_dir(dir.path().join("scratch")).unwrap();
        Self {
            dir,
            store,
            pair,
            target,
        }
    }

    fn scratch(&self) -> PathBuf {
        self.dir.path().join("scratch")
    }

    fn prepare(&self) -> Result<Option<ReviewChanges>, CheckpointReviewError> {
        let [base, target, result] = [self.pair.base(), self.target, self.pair.result()]
            .map(|id| self.store.manifest(id).unwrap());
        prepare_review_changes(
            &self.store,
            &self.pair,
            [&base, &target, &result],
            &self.scratch(),
        )
    }
}

#[test]
fn an_accept_writes_only_files_that_differ_and_lists_what_the_full_preview_holds() {
    let accept = Accept::new(|_| {});
    let full = preview_checkpoint_review(
        &accept.store,
        &accept.pair,
        accept.target,
        &accept.scratch(),
    )
    .unwrap();
    let full = [&full.target.workspace, &full.child.workspace].map(|root| tree(root));
    let changes = accept.prepare().unwrap().unwrap();
    let mode = fs::metadata(&changes.root).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o700);
    // The full preview strips write permission. Accept reads only the
    // owner's executable bit of either.
    let seen = |files: &BTreeMap<String, Version>| {
        let mut files = files.clone();
        for version in files.values_mut() {
            version.mode &= 0o100;
        }
        files
    };
    assert_eq!(seen(&changes.listing.target), seen(&full[0]));
    assert_eq!(seen(&changes.listing.child), seen(&full[1]));
    let written = ["target", "child"].map(|side| seen(&tree(&changes.root.join(side))));
    for (files, side) in written.iter().zip(&full) {
        for (name, version) in files {
            assert_eq!(seen(side)[name], *version, "{name}");
        }
    }
    let names = written.map(|files| files.into_keys().collect::<Vec<_>>());
    assert_eq!(
        names[0],
        ["deleted", "edited/emptied", "edited/large", "edited/mode"]
    );
    assert_eq!(
        names[1],
        [
            "edited/emptied",
            "edited/large",
            "edited/mode",
            "new/empty",
            "new/file"
        ]
    );
}

#[test]
fn an_accept_refuses_a_corrupt_object_in_any_file_of_the_three_snapshots() {
    for (path, side) in [
        ("new/file", "child"),
        ("deleted", "target"),
        ("kept/tool", "target"),
        ("retry-only", "base"),
    ] {
        let accept = Accept::new(|_| {});
        let snapshot = match side {
            "base" => accept.pair.base(),
            "target" => accept.target,
            _ => accept.pair.result(),
        };
        let manifest = accept.store.manifest(snapshot).unwrap();
        let entry = manifest
            .files
            .iter()
            .find(|entry| entry.rel_path.as_str() == path)
            .unwrap();
        let EntryKind::File { chunks, .. } = &entry.kind else {
            panic!("{path} is not a file");
        };
        let id = chunks[0].to_string();
        let shard = accept.dir.path().join("store/objects").join(&id[..2]);
        fs::write(shard.join(id), "broken").unwrap();
        assert!(accept.prepare().is_err(), "{path}");
        assert_eq!(fs::read_dir(accept.scratch()).unwrap().count(), 0, "{path}");
    }
}

#[test]
fn a_directory_that_may_be_an_existing_one_needs_the_full_preview() {
    for (name, needs_full) in [
        ("KEPT/file", true),
        ("k\u{e9}pt/file", true),
        ("other/file", false),
    ] {
        let accept = Accept::new(|child| {
            // A filesystem that folds case cannot hold both spellings.
            if name == "KEPT/file" {
                fs::remove_dir_all(child.join("kept")).unwrap();
            }
            write_files(child, &[(name, "added")]);
        });
        assert_eq!(accept.prepare().unwrap().is_none(), needs_full, "{name}");
    }
}
