//! A live owner approves the exact staged Git tree and replays after restart.

use std::fs;
use std::path::Path;
use std::process::Command;

use fabric_client::Client;
use fabric_client::api::{
    ManagedConsumerSelection, ManagedReviewApproveRequest, ManagedReviewPreviewRequest, Reason,
    Reply, Request, SystemPath,
};
use fabric_core::id::SnapshotId;
use fabric_core::managed::OperationKey;
use fabric_store::store::Store;

use crate::checkpoint_producers::{install_checkpoint_harness, produce};
use crate::world::{Env, Fallible, Node, Wire};

fn git(path: &Path, args: &[&str]) -> Fallible<String> {
    let output = Command::new("git")
        .current_dir(path)
        .args([
            "-c",
            "user.name=Fabric Fixture",
            "-c",
            "user.email=fixture@example.invalid",
        ])
        .args(args)
        .output()?;
    if !output.status.success() {
        return Err(format!("git {args:?}: {}", String::from_utf8_lossy(&output.stderr)).into());
    }
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

fn install_clean_producer(env: &Env) -> Fallible {
    install_checkpoint_harness(env)?;
    let script = fs::read_to_string(env.bin().join("codex"))?;
    let anchor = "mv answer.tmp answer.bin || exit 1";
    assert!(script.contains(anchor));
    env.install(
        "codex",
        &script.replacen(
            anchor,
            r"mv answer.tmp answer.bin || exit 1
        git add -- answer.bin || exit 1
        git -c user.name=Fixture -c user.email=fixture@example.invalid commit -qm child || exit 1",
            1,
        ),
    )
}

async fn import(client: &Client, path: &Path) -> Fallible<SnapshotId> {
    Ok(client
        .managed_import(
            SystemPath::parse(path.to_str().ok_or("non-UTF-8 path")?)?,
            Vec::new(),
            |_| {},
        )
        .await?
        .snapshot)
}

#[tokio::test(flavor = "multi_thread")]
#[expect(
    clippy::too_many_lines,
    reason = "the live approval and restart sequence is one proof"
)]
async fn e2e_owner_approves_the_clean_git_candidate_and_replays_after_restart() -> Fallible {
    let env = Env::new()?;
    install_clean_producer(&env)?;
    let mut node = Node::new(&env, "a", Wire::TcpTls)?;
    node.start(None)?;
    let client = Client::new(node.state().join("fabric.sock"));

    let repo = env.root.join("original");
    fs::create_dir(&repo)?;
    git(&repo, &["init", "-q", "--initial-branch=main"])?;
    fs::write(repo.join("base.txt"), b"shared base\n")?;
    git(&repo, &["add", "."])?;
    git(&repo, &["commit", "-qm", "shared base"])?;
    let base = import(&client, &repo).await?;
    fs::write(repo.join("target.txt"), b"exact target\n")?;
    git(&repo, &["add", "."])?;
    git(&repo, &["commit", "-qm", "target"])?;
    let target_commit = git(&repo, &["rev-parse", "HEAD"])?;
    let target = import(&client, &repo).await?;
    let child = produce(&env, &node, &client, base, "a", b"answer-a\n").await?;
    let token = child.token();
    let input = ManagedConsumerSelection {
        job: token.job,
        attempt: token.attempt,
        generation: token.generation,
        result: child.result(),
    };
    let selection = ManagedReviewPreviewRequest {
        base,
        target,
        input,
    };
    let preview = Request::ManagedReviewPreview(Box::new(selection));
    let Reply::ManagedReviewPreview(first) = client.call(&preview, |_| {}).await? else {
        return Err("preview returned the wrong reply".into());
    };
    let candidate = first
        .candidate
        .as_ref()
        .ok_or("clean preview has no candidate")?;
    assert_eq!(candidate.target_commit.as_str(), target_commit);
    let checkout = first.directory.as_path().join("checkout");
    assert_eq!(
        candidate.staged_tree.as_str(),
        git(&checkout, &["write-tree"])?
    );
    assert_eq!(git(&checkout, &["show", ":answer.bin"])?, "answer-a");
    // A mutable review directory is for display. Changing its staged tree
    // does not change the verified candidate rebuilt from immutable snapshots.
    fs::write(checkout.join("answer.bin"), b"scratch only\n")?;
    git(&checkout, &["add", "answer.bin"])?;
    assert_ne!(
        candidate.staged_tree.as_str(),
        git(&checkout, &["write-tree"])?
    );
    let Reply::ManagedReviewPreview(other) = client.call(&preview, |_| {}).await? else {
        return Err("second preview returned the wrong reply".into());
    };
    assert_ne!(first.directory, other.directory);
    assert_eq!(other.candidate.as_ref(), Some(candidate));

    let key = OperationKey::parse("approve-git-review")?;
    let request = ManagedReviewApproveRequest {
        operation_key: key.clone(),
        preview: selection,
        candidate: candidate.id,
    };
    let mut moved = request.clone();
    fs::write(repo.join("another.txt"), b"changed target\n")?;
    git(&repo, &["add", "."])?;
    git(&repo, &["commit", "-qm", "advanced target"])?;
    moved.preview.target = import(&client, &repo).await?;
    let denied = client
        .call(
            &Request::ManagedReviewApprove(Box::new(moved.clone())),
            |_| {},
        )
        .await;
    assert!(denied.is_err_and(
        |error| matches!(error, fabric_client::ClientError::Refused(refusal)
        if refusal.reason() == &Reason::BadRequest)
    ));

    fs::write(repo.join("answer.bin"), b"conflicting answer\n")?;
    git(&repo, &["add", "."])?;
    git(&repo, &["commit", "-qm", "conflicting target"])?;
    let conflict_target = import(&client, &repo).await?;
    let changed = ManagedReviewPreviewRequest {
        target: conflict_target,
        ..selection
    };
    let Reply::ManagedReviewPreview(conflicted) = client
        .call(&Request::ManagedReviewPreview(Box::new(changed)), |_| {})
        .await?
    else {
        return Err("conflicted review returned the wrong reply".into());
    };
    assert!(conflicted.candidate.is_none());
    let conflicted_approval =
        Request::ManagedReviewApprove(Box::new(ManagedReviewApproveRequest {
            preview: changed,
            ..request.clone()
        }));
    let denied = client.call(&conflicted_approval, |_| {}).await;
    assert!(denied.is_err_and(
        |error| matches!(error, fabric_client::ClientError::Refused(refusal)
        if refusal.reason() == &Reason::BadRequest)
    ));
    let refs = git(&repo, &["show-ref"])?;

    let argument = format!(
        "{}:{}:{}:{}",
        input.job, input.attempt, input.generation, input.result
    );
    let approve_args = [
        "managed",
        "review-approve",
        "--operation-key",
        key.as_str(),
        "--candidate",
        &candidate.id.to_string(),
        "--base",
        &base.to_string(),
        "--target",
        &target.to_string(),
        "--input",
        &argument,
    ];
    let words = node.run(&approve_args)?;
    assert!(words.status.success(), "{words:?}\n{}", node.log());
    let approved_text = std::str::from_utf8(&words.stdout)?;
    let id = approved_text.trim_end();
    assert_eq!(approved_text, format!("{id}\n"));
    assert!(std::str::from_utf8(&words.stderr)?.contains(&format!("approval {id}")));
    let json_args = [approve_args.as_slice(), &["--json"]].concat();
    let json_reply = node.run(&json_args)?;
    assert!(json_reply.status.success(), "{json_reply:?}");
    assert!(json_reply.stderr.is_empty(), "{json_reply:?}");
    let document: serde_json::Value = serde_json::from_slice(&json_reply.stdout)?;
    assert_eq!(document["outcome"], "unchanged");
    assert_eq!(document["approval"]["approval"], id);
    let approve = Request::ManagedReviewApprove(Box::new(request));
    let Reply::ManagedReviewApprove(stored) = client.call(&approve, |_| {}).await? else {
        return Err("approval returned the wrong reply".into());
    };
    assert_eq!(stored.approval.to_string(), id);
    assert_eq!(stored.candidate, *candidate);
    assert!(stored.replayed);
    let conflict = client
        .call(&Request::ManagedReviewApprove(Box::new(moved)), |_| {})
        .await;
    assert!(conflict.is_err_and(
        |error| matches!(error, fabric_client::ClientError::Refused(refusal)
        if matches!(refusal.reason(), Reason::OperationConflict { .. }))
    ));
    assert_eq!(git(&repo, &["show-ref"])?, refs);

    node.kill()?;
    // Simulate unavailable CAS at restart without changing the approval.
    Store::open(&node.state().join("store"))?.forget(target)?;
    node.start(None)?;
    let Reply::ManagedReviewApprove(replayed) = client.call(&approve, |_| {}).await? else {
        return Err("approval replay returned the wrong reply".into());
    };
    assert_eq!(replayed, stored);
    assert_eq!(client.managed_list(|_| {}).await?.jobs.len(), 1);
    Ok(())
}
