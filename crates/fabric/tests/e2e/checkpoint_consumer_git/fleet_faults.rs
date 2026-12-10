//! Two checkpointed Git jobs lose their runners while a separate pinned queue drains.
use super::{
    branch_attempt, create_branch, cut_branch, init_git_source, install_git_harness,
    verify_single_consumer, wait_for_branch, wait_for_success,
};
use crate::checkpoint_producers::producer_gate;
use crate::partition::{isolated_home, workspace};
use crate::world::{Env, Fallible, Node, Wire, pair, wait_for};
use fabric_client::Client;
use fabric_client::api::SystemPath;
use fabric_core::id::{JobId, SnapshotId};
use fabric_core::managed::{AcceptedCheckpointPair, AttemptStatus};
use fabric_journal::{FILE_NAME, Journal};
use serde_json::{Value, json};
use std::fs::{self, File, OpenOptions};
use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::sync::Arc;
use std::time::{Duration, Instant};

fn install(env: &Env) -> Fallible {
    install_git_harness(env)?;
    let script = fs::read_to_string(env.bin().join("codex"))?;
    let anchor = r#"case "$prompt" in"#;
    assert!(script.contains(anchor));
    let fault = r#"case "$prompt" in
    fault-a|fault-b)
        label=${prompt#fault-}
        if [ -f answer.bin ]; then
            [ "$(cat answer.bin)" = "cut-$label" ] || exit 1
            [ "$(git show :tracked.txt)" = "index-$label" ] || exit 1
            [ "$(cat tracked.txt)" = "worktree-$label" ] || exit 1
            printf 'answer-%s\n' "$label" > answer.tmp || exit 1
        else
            printf 'index-%s\n' "$label" > tracked.txt && git add tracked.txt || exit 1
            printf 'worktree-%s\n' "$label" > tracked.txt || exit 1
            printf 'cut-%s\n' "$label" > answer.tmp || exit 1
        fi
        mv answer.tmp answer.bin || exit 1
        touch "$FABRIC_HOME/$prompt-ready" || exit 1
        IFS= read -r release < "$FABRIC_HOME/f7-gate-$prompt" || exit 1
        [ "$release" = release ] || exit 1
        exit 0
        ;;
    healthy-*)
        if [ "$prompt" = healthy-0 ]; then
            touch "$FABRIC_HOME/running" || exit 1
            IFS= read -r release < "$FABRIC_HOME/f7-gate-healthy" || exit 1
            [ "$release" = release ] || exit 1
        fi
        printf '%s\n' "$prompt" > healthy.txt || exit 1
        exit 0
        ;;
esac
"#;
    env.install(
        "codex",
        &script.replacen(anchor, &format!("{fault}{anchor}"), 1),
    )
}

fn permit(node: &Node, name: &str) -> Fallible {
    let dir = node.state().join("secrets");
    fs::create_dir_all(&dir)?;
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(dir.join(name))?;
    writeln!(file, "fixture")?;
    Ok(())
}

fn runner(env: &Arc<Env>, name: &'static str) -> Fallible<Node> {
    let mut node = Node::new(env, name, Wire::TcpTls)?;
    let home = isolated_home(&node);
    fs::create_dir(&home)?;
    node.daemon_env("HOME", home.into_os_string());
    node.daemon_env("FAKE_CODEX_BURST_DELAY", "0".into());
    node.start(None)?;
    Ok(node)
}

struct Branch {
    goal: &'static str,
    cut: AcceptedCheckpointPair,
    old_gate: File,
    new_gate: File,
}

async fn start_branch(
    authority: &Node,
    node: &Node,
    base: SnapshotId,
    goal: &'static str,
    site: &str,
) -> Fallible<Branch> {
    permit(node, site)?;
    let old_gate = producer_gate(node, goal)?;
    let new_gate = producer_gate(authority, goal)?;
    let job = create_branch(
        authority,
        base,
        goal,
        &["--secret", site, "--recovery", "restart_from_acknowledged"],
    )?;
    wait_for(
        &node.state().join(format!("{goal}-ready")),
        "initial Git changes",
    )?;
    let journal = Journal::open(&authority.state().join("managed").join(FILE_NAME))?;
    let token = branch_attempt(&journal, job, node, base).await?;
    let cut = cut_branch(authority, &journal, token, base, &format!("{goal}-initial")).await?;
    permit(authority, site)?;
    Ok(Branch {
        goal,
        cut,
        old_gate,
        new_gate,
    })
}

async fn restored(
    authority: &Node,
    journal: &Journal,
    base: SnapshotId,
    branch: &mut Branch,
) -> Fallible<AcceptedCheckpointPair> {
    let old = branch.cut.token();
    let next = branch_attempt(journal, old.job, authority, branch.cut.result()).await?;
    assert!(next.generation > old.generation);
    wait_for(
        &authority.state().join(format!("{}-ready", branch.goal)),
        "recovered Git changes",
    )?;
    let result = cut_branch(
        authority,
        journal,
        next,
        base,
        &format!("{}-result", branch.goal),
    )
    .await?;
    branch.new_gate.write_all(b"release\n")?;
    wait_for_branch(journal, old.job, Duration::from_secs(20), |state| {
        (state.attempt(next.attempt)?.status == AttemptStatus::Succeeded).then_some(())
    })
    .await?;
    let state = journal.job(old.job)?.ok_or("missing job")?;
    assert_eq!(state.attempts.len(), 2);
    assert_eq!(
        state.attempt(old.attempt).ok_or("missing attempt")?.status,
        AttemptStatus::Superseded {
            by: Some(next.generation)
        }
    );
    Ok(result)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "opt-in fleet fault injection with four local daemons"]
async fn two_workers_lost_during_fleet_burst() -> Fallible {
    let env = Env::new()?;
    install(&env)?;
    let source = env.root.join("base");
    fs::create_dir(&source)?;
    let head = init_git_source(&source)?;
    let mut authority = Node::new(&env, "authority", Wire::TcpTls)?;
    authority.daemon_env("FAKE_CODEX_BURST_DELAY", "0".into());
    let mut a = runner(&env, "runner-a")?;
    let mut b = runner(&env, "runner-b")?;
    let healthy = runner(&env, "healthy")?;
    writeln!(
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(authority.state().join("authority.toml"))?,
        "[runner_slots]\n\"{}\" = 1",
        healthy.id
    )?;
    authority.start(None)?;
    for node in [&a, &b, &healthy] {
        pair(&authority, node)?;
    }
    let client = Client::new(authority.state().join("fabric.sock"));
    let base = client
        .managed_import(
            SystemPath::parse(source.to_str().ok_or("non-UTF-8 path")?)?,
            vec![],
            |_| {},
        )
        .await?
        .snapshot;
    let mut left = start_branch(&authority, &a, base, "fault-a", "SITE_A").await?;
    let mut right = start_branch(&authority, &b, base, "fault-b", "SITE_B").await?;
    let journal = Journal::open(&authority.state().join("managed").join(FILE_NAME))?;
    let mut gate = producer_gate(&healthy, "healthy")?;
    let path = env.root.join("fleet.toml");
    let goals: Vec<_> = (0..8).map(|i| format!("healthy-{i}")).collect();
    fs::write(
        &path,
        format!(
            "version = 1\noperation_key = \"healthy\"\nbase = \"{base}\"\nharness = \"codex\"\nrunners = [\"{}\"]\ngoals = {}\n",
            healthy.id,
            json!(goals)
        ),
    )?;
    let args = ["run", path.to_str().ok_or("non-UTF-8 path")?, "--json"];
    let reply: Value = serde_json::from_str(&authority.ok(&args)?)?;
    let ids: Vec<String> = serde_json::from_value(reply["jobs"].clone())?;
    assert_eq!(ids.len(), goals.len());
    wait_for(&healthy.state().join("running"), "bystander start")?;
    let discarded = b"uncut edit\n";
    for (node, branch) in [(&a, &left), (&b, &right)] {
        fs::write(
            workspace(node, branch.cut.token().job).join("answer.bin"),
            discarded,
        )?;
    }
    assert!(a.daemon_pid().is_some() && b.daemon_pid().is_some());
    let start = Instant::now();
    a.kill()?;
    b.kill()?;
    left.old_gate.write_all(b"release\n")?;
    right.old_gate.write_all(b"release\n")?;
    gate.write_all(b"release\n")?;
    let (first, second) = tokio::try_join!(
        restored(&authority, &journal, base, &mut left),
        restored(&authority, &journal, base, &mut right)
    )?;
    let elapsed = start.elapsed();
    for (name, goal) in ids.iter().zip(&goals) {
        let job: JobId = name.parse()?;
        wait_for_success(&authority, &client, job).await?;
        assert_eq!(
            fs::read_to_string(workspace(&healthy, job).join("healthy.txt"))?.trim(),
            goal
        );
    }
    assert_eq!(reply, serde_json::from_str::<Value>(&authority.ok(&args)?)?);
    verify_single_consumer(
        &env,
        &mut authority,
        base,
        &head,
        [first, second],
        &[left.cut, right.cut],
        ids.len(),
    )
    .await?;
    println!(
        "FLEET_FAULT_REPORT {}",
        json!({
            "machines": 1, "daemons": 4, "scripted": true,
            "workers_killed": 2, "recovered": 2, "healthy": ids.len(),
            "stale_inputs_refused": 2, "consumer_attempts": 1,
            "kill_to_both_results_ms": elapsed.as_millis(),
            "discarded_edit_bytes": discarded.len() * 2, "lost_work_ms": null
        })
    );
    Ok(())
}
