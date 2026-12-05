//! Real managed attempts publish complete workspace outputs through a live cut.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::process::Command;
use std::time::{Duration, Instant};

use fabric_client::Client;
use fabric_client::api::SystemPath;
use fabric_core::id::{JobId, SnapshotId};
use fabric_core::managed::{AcceptedCheckpointPair, AttemptStatus, GrantToken, ResourceRef};
use fabric_journal::{FILE_NAME, Journal};
use fabric_store::stage_inputs::{CheckpointInputPlan, stage_checkpoint_inputs};
use fabric_store::store::Store;

use crate::world::{Env, Fallible, Node, Wire, wait_for};

#[tokio::test(flavor = "multi_thread")]
async fn e2e_live_producers_cut_complete_outputs_and_exit_on_the_same_grants() -> Fallible {
    let env = Env::new()?;
    install_checkpoint_harness(&env)?;
    let mut node = Node::new(&env, "a", Wire::TcpTls)?;
    node.start(None)?;
    let client = Client::new(node.state().join("fabric.sock"));
    let source = env.root.join("plain-source");
    fs::create_dir(&source)?;
    fs::write(source.join("base.txt"), b"common base\n")?;
    let base = client
        .managed_import(
            SystemPath::parse(source.to_str().ok_or("non-UTF-8 source")?)?,
            Vec::new(),
            |_| {},
        )
        .await?
        .snapshot;

    let a = produce(&env, &node, &client, base, "a", b"answer-a\n").await?;
    let b = produce(&env, &node, &client, base, "b", b"answer-b\n").await?;
    let plan = CheckpointInputPlan {
        base,
        jobs: [a.token().job, b.token().job],
    };
    node.kill()?;
    let store = Store::open(&node.state().join("store"))?;
    let staged = stage_checkpoint_inputs(&store, &env.root, plan, [a, b])?;
    let ordered = if a.token().job < b.token().job {
        [b"answer-a\n", b"answer-b\n"]
    } else {
        [b"answer-b\n", b"answer-a\n"]
    };
    for (dir, expected) in ["a", "b"].into_iter().zip(ordered) {
        let input = staged.root().join(dir);
        assert_eq!(fs::read(input.join("base.txt"))?, b"common base\n");
        assert_eq!(fs::read(input.join("answer.bin"))?, expected);
    }
    Ok(())
}

pub(super) fn install_checkpoint_harness(env: &Env) -> Fallible {
    env.install_fake_codex()?;
    let script = fs::read_to_string(env.bin().join("codex"))?;
    let anchor = r#"[ -z "$FAKE_CODEX_HOLD" ]"#;
    let gated = r#"case "$prompt" in
    produce-a|produce-b)
        printf 'answer-%s\n' "${prompt#produce-}" > answer.tmp || exit 1
        mv answer.tmp answer.bin || exit 1
        # Signal after all workspace writes, including any fixture Git commit.
        # Both the marker and release gate live outside the workspace.
        : > "$FABRIC_HOME/f7-ready-$prompt" || exit 1
        IFS= read -r release < "$FABRIC_HOME/f7-gate-$prompt" || exit 1
        [ "$release" = release ] || exit 1
        exit 0
        ;;
esac
"#;
    assert!(script.contains(anchor));
    env.install(
        "codex",
        &script.replacen(anchor, &format!("{gated}{anchor}"), 1),
    )
}

pub(super) async fn produce(
    env: &Env,
    node: &Node,
    client: &Client,
    base: SnapshotId,
    name: &str,
    expected: &[u8],
) -> Fallible<AcceptedCheckpointPair> {
    produce_on(env, node, node, client, base, name, expected).await
}

pub(super) fn producer_gate(runner: &Node, goal: &str) -> Fallible<File> {
    let gate = runner.state().join(format!("f7-gate-{goal}"));
    if !Command::new("mkfifo").arg(&gate).status()?.success() {
        return Err(format!("could not create release gate {}", gate.display()).into());
    }
    // Holding both ends avoids a blocking writer open if the harness
    // dies early. Only the harness reads from the pipe.
    Ok(OpenOptions::new().read(true).write(true).open(gate)?)
}

fn wait_for_producer_ready(runner: &Node, goal: &str, job: JobId) -> Fallible {
    let ready = runner.state().join(format!("f7-ready-{goal}"));
    wait_for(&ready, "the producer did not finish its workspace writes")
        .map_err(|error| format!("{error} for {job} on {}\n{}", runner.id, runner.log()).into())
}

pub(super) async fn produce_on(
    env: &Env,
    authority: &Node,
    runner: &Node,
    client: &Client,
    base: SnapshotId,
    name: &str,
    expected: &[u8],
) -> Fallible<AcceptedCheckpointPair> {
    let runner_id = runner.id.parse()?;
    let goal = format!("produce-{name}");
    let mut release = producer_gate(runner, &goal)?;
    let base_text = base.to_string();
    let mut create = vec![
        "managed",
        "create",
        "--snapshot",
        &base_text,
        "--goal",
        &goal,
        "--harness",
        "codex",
        // The fixture writes a few files and does not exercise disk placement.
        "--disk-bytes",
        "1048576",
        "--operation-key",
        &goal,
    ];
    if authority.id != runner.id {
        create.extend(["--pin", &runner.id]);
    }
    let made = authority.ok(&create)?;
    let job: JobId = made.lines().next().ok_or("producer job missing")?.parse()?;
    let output = env.work(&job.to_string()).join("answer.bin");
    wait_for_producer_ready(runner, &goal, job)?;
    assert_eq!(fs::read(&output)?, expected);
    let start = Instant::now();
    let token = loop {
        let status = client.managed_status(job, |_| {}).await?;
        if let [attempt] = status.attempts.as_slice()
            && attempt.status == "running"
        {
            break GrantToken {
                job,
                attempt: attempt.attempt,
                generation: attempt.generation,
            };
        }
        if start.elapsed() > Duration::from_secs(20) {
            return Err(format!("producer did not start: {status:?}\n{}", authority.log()).into());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    authority.ok(&[
        "managed",
        "checkpoint",
        &job.to_string(),
        "--operation-key",
        &format!("cut-{goal}"),
    ])?;
    let journal = Journal::open(&authority.state().join("managed").join(FILE_NAME))?;
    let start = Instant::now();
    let pair = loop {
        let state = journal.job(job)?.ok_or("producer job missing")?;
        assert_eq!(state.job.generation, token.generation);
        let attempt = state
            .attempt(token.attempt)
            .ok_or("producer attempt missing")?;
        assert_eq!(attempt.status, AttemptStatus::Running);
        assert_eq!(attempt.resource, ResourceRef::Node { node: runner_id });
        if let [checkpoint] = state.checkpoints.as_slice()
            && let Some(ack) = &checkpoint.ack
        {
            assert_eq!(ack.fetched_from, runner_id);
            break state.accepted_checkpoint_pair(token, base, checkpoint.snapshot)?;
        }
        if start.elapsed() > Duration::from_secs(20) {
            return Err(format!(
                "producer cut was not acknowledged: {state:?}\n{}",
                authority.log()
            )
            .into());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    release.write_all(b"release\n")?;

    let start = Instant::now();
    loop {
        let state = journal.job(job)?.ok_or("producer job missing")?;
        assert_eq!(state.job.generation, token.generation);
        let [attempt] = state.attempts.as_slice() else {
            return Err(format!("unexpected producer attempts: {state:?}").into());
        };
        assert_eq!(attempt.id, token.attempt);
        if attempt.status == AttemptStatus::Succeeded {
            assert_eq!(
                state.accepted_checkpoint_pair(token, base, pair.result())?,
                pair
            );
            assert_eq!(fs::read(output)?, expected);
            return Ok(pair);
        }
        if start.elapsed() > Duration::from_secs(20) {
            return Err(format!("producer did not succeed: {state:?}\n{}", authority.log()).into());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}
