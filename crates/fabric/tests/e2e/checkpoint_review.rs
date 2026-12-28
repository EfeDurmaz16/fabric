//! Owner-local previews use authority evidence and preserve the live workspaces.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use fabric_client::Client;
use fabric_client::api::{
    MAX_REVIEW_BATCH, ManagedConsumerSelection, ManagedReviewApprovalPreview, ManagedReviewFormat,
    ManagedReviewPreviewRequest, ManagedReviewPreviewResult, ManagedReviewStatus, Reply, Request,
    SystemPath,
};
use fabric_core::id::{ChunkId, SnapshotId};
use fabric_core::managed::AcceptedCheckpointPair;
use fabric_core::managed::review_diff::{LISTING, Listing};
use fabric_journal::{FILE_NAME, Journal};

use crate::checkpoint_inputs::init_git_source;
use crate::checkpoint_producers::{install_checkpoint_harness, produce};
use crate::world::{Env, Fallible, Node, Wire};

const MARKER: &str = "        mv answer.tmp answer.bin || exit 1";

fn review_args(base: SnapshotId, target: SnapshotId, input: &str) -> Vec<String> {
    [
        "--json",
        "managed",
        "review-preview",
        "--base",
        &base.to_string(),
        "--target",
        &target.to_string(),
        "--input",
        input,
    ]
    .map(str::to_owned)
    .to_vec()
}

fn input(pair: AcceptedCheckpointPair, generation: u64, result: SnapshotId) -> String {
    let token = pair.token();
    format!("{}:{}:{generation}:{result}", token.job, token.attempt)
}

pub(super) fn review(
    node: &Node,
    pair: AcceptedCheckpointPair,
    target: SnapshotId,
) -> Fallible<ManagedReviewPreviewResult> {
    let args = review_args(
        pair.base(),
        target,
        &input(pair, pair.token().generation.get(), pair.result()),
    );
    let output = node.run(&args.iter().map(String::as_str).collect::<Vec<_>>())?;
    if !output.status.success() {
        return Err(format!(
            "preview failed: {}\n{}",
            String::from_utf8_lossy(&output.stderr),
            node.log()
        )
        .into());
    }
    assert!(output.stderr.is_empty());
    assert_eq!(String::from_utf8_lossy(&output.stdout).lines().count(), 1);
    let report: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    let review: ManagedReviewPreviewResult = serde_json::from_value(report["preview"].clone())?;
    assert_eq!(review.base, pair.base());
    assert_eq!(review.target, target);
    assert_eq!(review.input.job, pair.token().job);
    assert_eq!(review.input.attempt, pair.token().attempt);
    assert_eq!(review.input.generation, pair.token().generation);
    assert_eq!(review.input.result, pair.result());
    assert_eq!(
        review.directory.as_path().parent(),
        Some(node.state().canonicalize()?.as_path())
    );
    assert_eq!(
        fs::metadata(&review.directory)?.permissions().mode() & 0o777,
        0o700
    );
    Ok(review)
}

async fn import(client: &Client, path: &Path) -> Fallible<SnapshotId> {
    let path = SystemPath::parse(path.to_str().ok_or("non-UTF-8 path")?)?;
    Ok(client
        .managed_import(path, Vec::new(), |_| {})
        .await?
        .snapshot)
}

fn before_answer(env: &Env, script: &str) -> Fallible {
    install_checkpoint_harness(env)?;
    let harness = fs::read_to_string(env.bin().join("codex"))?;
    assert!(harness.contains(MARKER));
    env.install(
        "codex",
        &harness.replacen(MARKER, &format!("{script}\n{MARKER}"), 1),
    )
}

fn review_count(node: &Node) -> std::io::Result<usize> {
    Ok(fs::read_dir(node.state())?
        .filter_map(Result::ok)
        .filter(|entry| {
            matches!(
                entry.path().extension().and_then(|ext| ext.to_str()),
                Some("review" | "git-review" | "changes")
            )
        })
        .count())
}

fn request_for(pair: AcceptedCheckpointPair, target: SnapshotId) -> ManagedReviewPreviewRequest {
    ManagedReviewPreviewRequest {
        base: pair.base(),
        target,
        input: ManagedConsumerSelection {
            job: pair.token().job,
            attempt: pair.token().attempt,
            generation: pair.token().generation,
            result: pair.result(),
        },
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn e2e_batch_review_keeps_order_budget_and_refuses_one_invalid_result() -> Fallible {
    let env = Env::new()?;
    install_checkpoint_harness(&env)?;
    let mut node = Node::new(&env, "owner", Wire::TcpTls)?;
    node.start(None)?;
    let client = Client::new(node.state().join("fabric.sock"));
    let source = env.root.join("plain");
    fs::create_dir(&source)?;
    fs::write(source.join("base.txt"), "shared")?;
    let base = import(&client, &source).await?;
    let a = produce(&env, &node, &client, base, "a", b"answer-a\n").await?;
    let b = produce(&env, &node, &client, base, "b", b"answer-b\n").await?;
    let first = request_for(b, base);
    let second = request_for(a, base);
    let batch = |requests| Request::ManagedReviewBatchDiff {
        requests,
        edit_budget: 9,
    };
    let mut wrong = second;
    wrong.input.result = base;
    let mut stale = second;
    stale.input.generation = second.input.generation.next().ok_or("generation")?;
    for bad in [
        batch(vec![first, wrong]),
        batch(vec![first, stale]),
        batch(Vec::new()),
        batch(vec![first; MAX_REVIEW_BATCH + 1]),
        Request::ManagedReviewBatchDiff {
            requests: vec![first, second],
            edit_budget: 1_048_577,
        },
    ] {
        assert!(matches!(
            client.call(&bad, |_| {}).await,
            Err(fabric_client::ClientError::Refused(_))
        ));
    }
    let Reply::ManagedReviewBatchDiff {
        selections,
        changes: Some(groups),
    } = client.call(&batch(vec![first, second]), |_| {}).await?
    else {
        return Err("expected batch diff".into());
    };
    assert_eq!(
        selections,
        [first, second].map(ManagedReviewApprovalPreview::from)
    );
    assert_eq!(groups.len(), 2);
    let answer = groups[0]
        .iter()
        .find(|c| c.path == "answer.bin")
        .ok_or("missing answer")?;
    assert_eq!(
        answer.edit.as_ref().ok_or("missing excerpt")?.added,
        "answer-b\n"
    );
    assert!(groups[1].iter().any(|c| c.path == "answer.bin"));
    assert!(groups[1].iter().all(|c| c.edit.is_none()));
    // Cross a full eight-result read window and a final singleton.
    let inputs = [
        first, second, first, first, second, second, first, second, first,
    ];
    let Reply::ManagedReviewBatchDiff {
        selections,
        changes: Some(many),
    } = client.call(&batch(inputs.to_vec()), |_| {}).await?
    else {
        return Err("expected multi-window batch diff".into());
    };
    assert_eq!(selections, inputs.map(ManagedReviewApprovalPreview::from));
    assert_eq!(many.len(), inputs.len());
    assert_eq!(many[0], groups[0]);
    assert_eq!(many[7], groups[1]);
    assert!(many[8].iter().all(|c| c.edit.is_none()));
    assert_eq!(
        many[8]
            .iter()
            .find(|c| c.path == "answer.bin")
            .and_then(|c| c.after.as_ref()),
        answer.after.as_ref()
    );
    assert_eq!(review_count(&node)?, 0);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn e2e_owner_reads_only_changed_files_of_a_current_result() -> Fallible {
    let env = Env::new()?;
    install_checkpoint_harness(&env)?;
    let mut node = Node::new(&env, "owner", Wire::TcpTls)?;
    node.start(None)?;
    let client = Client::new(node.state().join("fabric.sock"));
    let source = env.root.join("plain");
    fs::create_dir(&source)?;
    fs::write(source.join("base.txt"), "shared")?;
    let base = import(&client, &source).await?;
    let pair = produce(&env, &node, &client, base, "a", b"answer-a\n").await?;
    let selection = request_for(pair, base);
    let changes = |request| Request::ManagedReviewChanges(Box::new(request));
    let mut wrong = selection;
    wrong.input.result = base;
    let mut stale = selection;
    stale.input.generation = selection.input.generation.next().ok_or("generation")?;
    for bad in [wrong, stale] {
        assert!(matches!(
            client.call(&changes(bad), |_| {}).await,
            Err(fabric_client::ClientError::Refused(_))
        ));
    }
    assert_eq!(review_count(&node)?, 0);
    let Reply::ManagedReviewChanges {
        selection: echoed,
        directory: Some(directory),
    } = client.call(&changes(selection), |_| {}).await?
    else {
        return Err("expected the changed files".into());
    };
    assert_eq!(echoed, selection.into());
    let root = directory.as_path();
    assert_eq!(root.parent(), Some(node.state().canonicalize()?.as_path()));
    assert!(!root.join("target/base.txt").exists() && !root.join("child/base.txt").exists());
    assert_eq!(fs::read(root.join("child/answer.bin"))?, b"answer-a\n");
    let listing: Listing = serde_json::from_slice(&fs::read(root.join(LISTING))?)?;
    let shared = Some(ChunkId::of(b"shared").to_string());
    for side in [&listing.target, &listing.child] {
        assert_eq!(side["base.txt"].blake3, shared);
    }
    assert!(!listing.target.contains_key("answer.bin"));
    assert!(listing.child.contains_key("answer.bin"));
    Ok(())
}

async fn check_manifest_diff(
    node: &Node,
    client: &Client,
    pair: AcceptedCheckpointPair,
    target: SnapshotId,
) -> Fallible {
    let base = pair.base();
    let selection = request_for(pair, target);
    let compare = |request, edit_budget| Request::ManagedReviewDiff {
        request: Box::new(request),
        edit_budget,
    };
    let mut wrong = selection;
    wrong.input.result = base;
    for bad in [compare(wrong, 0), compare(selection, 1_048_577)] {
        assert!(client.call(&bad, |_| {}).await.is_err());
    }
    for budget in [0, 1024] {
        let Reply::ManagedReviewDiff {
            selection: echoed,
            changes: Some(rows),
        } = client.call(&compare(selection, budget), |_| {}).await?
        else {
            return Err("expected a manifest diff".into());
        };
        assert_eq!(echoed, selection.into());
        let conflict = rows
            .iter()
            .find(|r| r.path == "conflict-1")
            .ok_or("missing conflict")?;
        if budget == 0 {
            assert!(rows.iter().all(|r| r.edit.is_none()));
        } else {
            let edit = conflict.edit.as_ref().ok_or("missing edit")?;
            assert_eq!((&*edit.removed, &*edit.added), ("target", "child"));
        }
        assert_eq!(review_count(node)?, 0);
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn e2e_owner_preview_bounds_conflicts_and_refuses_invalid_evidence() -> Fallible {
    let env = Env::new()?;
    before_answer(
        &env,
        r#"        for i in $(seq 1 36); do printf child > "conflict-$i" || exit 1; done"#,
    )?;
    let mut node = Node::new(&env, "authority", Wire::TcpTls)?;
    node.start(None)?;
    let client = Client::new(node.state().join("fabric.sock"));
    let source = env.root.join("plain");
    fs::create_dir(&source)?;
    fs::write(source.join("base.txt"), b"base")?;
    let base = import(&client, &source).await?;
    let pair = produce(&env, &node, &client, base, "a", b"answer-a\n").await?;
    for i in 1..=36 {
        fs::write(source.join(format!("conflict-{i}")), b"target")?;
    }
    let target = import(&client, &source).await?;
    let generation = pair.token().generation.get();
    for (target, pick, expected) in [
        (
            target,
            input(pair, generation + 1, pair.result()),
            "current successful primary attempt",
        ),
        (target, input(pair, generation, base), "acknowledged result"),
        (
            SnapshotId::of(b"missing target"),
            input(pair, generation, pair.result()),
            "is not in the store",
        ),
    ] {
        let args = review_args(base, target, &pick);
        let refused = node.fails(&args.iter().map(String::as_str).collect::<Vec<_>>())?;
        assert!(refused.contains("\"reason\":\"bad_request\""), "{refused}");
        assert!(refused.contains(expected), "{refused}");
    }
    assert_eq!(review_count(&node)?, 0);

    let original = env.work(&pair.token().job.to_string());
    fs::write(original.join("conflict-1"), b"changed after checkpoint")?;
    let journal = Journal::open(&node.state().join("managed").join(FILE_NAME))?;
    let head = journal.head(pair.token().job)?;
    check_manifest_diff(&node, &client, pair, target).await?;
    assert_eq!(journal.head(pair.token().job)?, head);
    let preview = review(&node, pair, target)?;
    assert_eq!(preview.format, ManagedReviewFormat::Plain);
    assert_eq!(preview.status, ManagedReviewStatus::Conflicted);
    assert_eq!(preview.conflict_count, 36);
    assert_eq!(preview.conflict_paths.len(), 32);
    let root = preview.directory.as_path();
    assert_eq!(fs::read(root.join("target/conflict-36"))?, b"target");
    assert_eq!(fs::read(root.join("child/conflict-36"))?, b"child");
    assert_eq!(fs::read(root.join("child/answer.bin"))?, b"answer-a\n");
    assert_eq!(
        fs::read(original.join("conflict-1"))?,
        b"changed after checkpoint"
    );
    assert_eq!(fs::read(source.join("conflict-1"))?, b"target");
    let another = review(&node, pair, target)?;
    assert_ne!(preview.directory, another.directory);
    assert_eq!(preview.input, another.input);
    assert_eq!(preview.conflict_paths, another.conflict_paths);
    assert_eq!(review_count(&node)?, 2);
    assert_eq!(journal.head(pair.token().job)?, head);
    Ok(())
}

fn git(at: &Path, args: &[&str]) -> Fallible<Vec<u8>> {
    let output = std::process::Command::new("git")
        .args([
            "-c",
            "user.name=Fabric",
            "-c",
            "user.email=fabric@localhost",
            "-c",
            "core.hooksPath=/dev/null",
        ])
        .args(args)
        .current_dir(at)
        .output()?;
    if !output.status.success() {
        return Err(format!("git {args:?}: {}", String::from_utf8_lossy(&output.stderr)).into());
    }
    Ok(output.stdout)
}

#[tokio::test(flavor = "multi_thread")]
async fn e2e_owner_git_preview_preserves_all_three_index_stages() -> Fallible {
    let env = Env::new()?;
    before_answer(
        &env,
        r"        printf child > tracked.txt || exit 1
        git -c user.name=Fabric -c user.email=fabric@localhost commit -qam child || exit 1",
    )?;
    let mut node = Node::new(&env, "authority", Wire::TcpTls)?;
    node.start(None)?;
    let client = Client::new(node.state().join("fabric.sock"));
    let source = env.root.join("git-source");
    fs::create_dir(&source)?;
    init_git_source(&source)?;
    // The signal used by the producer fixture is not part of the committed child result.
    fs::write(source.join(".fabricignore"), b"answer.bin\n")?;
    fs::write(source.join(".gitignore"), b"answer.bin\n")?;
    git(&source, &["add", ".fabricignore", ".gitignore"])?;
    git(&source, &["commit", "-qm", "exclude the fixture signal"])?;
    let base = import(&client, &source).await?;
    let pair = produce(&env, &node, &client, base, "a", b"answer-a\n").await?;
    fs::write(source.join("tracked.txt"), b"target")?;
    git(&source, &["commit", "-qam", "independent target change"])?;
    let target = import(&client, &source).await?;
    let source_head = git(&source, &["rev-parse", "HEAD"])?;
    let original = env.work(&pair.token().job.to_string());
    fs::write(original.join("tracked.txt"), b"changed after checkpoint")?;

    let preview = review(&node, pair, target)?;
    assert_eq!(preview.format, ManagedReviewFormat::Git);
    assert_eq!(preview.status, ManagedReviewStatus::Conflicted);
    assert_eq!(preview.conflict_count, 1);
    assert_eq!(preview.conflict_paths[0].as_str(), "tracked.txt");
    let root = preview.directory.as_path();
    for (argument, expected) in [
        (":1:tracked.txt", b"base".as_slice()),
        (":2:tracked.txt", b"target"),
        (":3:tracked.txt", b"child"),
    ] {
        assert_eq!(git(&root.join("checkout"), &["show", argument])?, expected);
    }
    assert_eq!(fs::read(root.join("child/tracked.txt"))?, b"child");
    let input = input(pair, pair.token().generation.get(), pair.result());
    let args = review_args(pair.base(), target, &input);
    let output = node.run(&args[1..].iter().map(String::as_str).collect::<Vec<_>>())?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let printed = std::str::from_utf8(&output.stdout)?;
    assert_eq!(printed.lines().count(), 1);
    let printed = Path::new(printed.trim_end());
    assert_eq!(
        printed.parent(),
        Some(node.state().canonicalize()?.as_path())
    );
    assert!(printed.join("checkout/.git/index").is_file());
    assert!(String::from_utf8_lossy(&output.stderr).contains("conflict: \"tracked.txt\""));
    assert_eq!(git(&source, &["rev-parse", "HEAD"])?, source_head);
    assert_eq!(
        fs::read(original.join("tracked.txt"))?,
        b"changed after checkpoint"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn e2e_compare_acknowledged_candidates_and_select_one_for_later_tests() -> Fallible {
    let env = Env::new()?;
    std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_fabric"), env.bin().join("fabric"))?;
    before_answer(
        &env,
        r"        cp answer.tmp tracked.txt || exit 1
        git -c user.name=Fabric -c user.email=fabric@localhost commit -qam candidate || exit 1",
    )?;
    let mut node = Node::new(&env, "authority", Wire::TcpTls)?;
    node.start(None)?;
    let client = Client::new(node.state().join("fabric.sock"));
    let source = env.root.join("git-source");
    fs::create_dir(&source)?;
    init_git_source(&source)?;
    fs::write(source.join(".gitignore"), b"answer.bin\n")?;
    fs::write(source.join(".fabricignore"), b"answer.bin\n")?;
    git(&source, &["add", ".gitignore", ".fabricignore"])?;
    git(&source, &["commit", "-qm", "exclude fixture signal"])?;
    let base = import(&client, &source).await?;
    let a = produce(&env, &node, &client, base, "a", b"answer-a\n").await?;
    let b = produce(&env, &node, &client, base, "b", b"answer-b\n").await?;
    let picks = [a, b].map(|pair| input(pair, pair.token().generation.get(), pair.result()));
    let compare = |extra: &[&str]| -> Fallible<serde_json::Value> {
        let output = env
            .command("python3", node.state())
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../scripts/compare-checkpoints.py"
            ))
            .args(["--base", &base.to_string(), "--input", &picks[0], &picks[1]])
            .args(extra)
            .output()?;
        if !output.status.success() {
            return Err(String::from_utf8_lossy(&output.stderr).into_owned().into());
        }
        Ok(serde_json::from_slice(&output.stdout)?)
    };
    let first = compare(&[])?;
    assert!(first.get("selected").is_none());
    let candidates = &first["candidates"];
    assert_ne!(candidates[0]["patch_base64"], candidates[1]["patch_base64"]);
    let first_copy = Path::new(candidates[1]["checkout"].as_str().ok_or("no checkout")?);
    fs::write(
        first_copy.join("tracked.txt"),
        b"modified by an independent test",
    )?;
    let winner = candidates[1]["candidate"].as_str().ok_or("missing ID")?;
    assert!(compare(&["--choose", "unknown", "--operation-key", "bad"]).is_err());
    let second = compare(&["--choose", winner, "--operation-key", "review-b"])?;
    assert_eq!(second["selected"]["result"], b.result().to_string());
    assert_eq!(second["selected"]["input"], picks[1]);
    let checked = Path::new(
        second["candidates"][1]["checkout"]
            .as_str()
            .ok_or("no checkout")?,
    );
    assert_eq!(fs::read(checked.join("tracked.txt"))?, b"answer-b\n");
    assert_eq!(fs::read(source.join("tracked.txt"))?, b"base");
    Ok(())
}
