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
    node.kill()?;
    verify_producer_files(&env, &node, base, [a, b], b"common base\n")
}

fn verify_producer_files(
    env: &Env,
    node: &Node,
    base: SnapshotId,
    [a, b]: [AcceptedCheckpointPair; 2],
    expected_base: &[u8],
) -> Fallible {
    let plan = CheckpointInputPlan {
        base,
        jobs: [a.token().job, b.token().job],
    };
    let store = Store::open(&node.state().join("store"))?;
    let staged = stage_checkpoint_inputs(&store, &env.root, plan, [a, b])?;
    let ordered = if a.token().job < b.token().job {
        [b"answer-a\n", b"answer-b\n"]
    } else {
        [b"answer-b\n", b"answer-a\n"]
    };
    for (dir, expected) in ["a", "b"].into_iter().zip(ordered) {
        let input = staged.root().join(dir);
        assert_eq!(fs::read(input.join("base.txt"))?, expected_base);
        assert_eq!(fs::read(input.join("answer.bin"))?, expected);
    }
    Ok(())
}

pub(super) fn install_checkpoint_harness(env: &Env) -> Fallible {
    env.install_fake_codex()?;
    let script = fs::read_to_string(env.bin().join("codex"))?;
    let anchor = r#"[ -z "$FAKE_CODEX_HOLD" ]"#;
    let gated = r#"# A job that started before is told so after its goal.
prompt=$(printf '%s\n' "$prompt" | head -n 1)
case "$prompt" in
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

async fn produce_on(
    env: &Env,
    authority: &Node,
    runner: &Node,
    client: &Client,
    base: SnapshotId,
    name: &str,
    expected: &[u8],
) -> Fallible<AcceptedCheckpointPair> {
    let goal = format!("produce-{name}");
    let release = producer_gate(runner, &goal)?;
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
    finish_producer(
        env,
        authority,
        client,
        base,
        Producer {
            runner,
            job,
            goal: &goal,
            release,
            expected,
        },
    )
    .await
}

pub(super) struct Producer<'a> {
    pub runner: &'a Node,
    pub job: JobId,
    pub goal: &'a str,
    pub release: File,
    pub expected: &'a [u8],
}

pub(super) async fn finish_producer(
    env: &Env,
    authority: &Node,
    client: &Client,
    base: SnapshotId,
    producer: Producer<'_>,
) -> Fallible<AcceptedCheckpointPair> {
    let Producer {
        runner,
        job,
        goal,
        mut release,
        expected,
    } = producer;
    let runner_id = runner.id.parse()?;
    let output = env.work(&job.to_string()).join("answer.bin");
    wait_for_producer_ready(runner, goal, job)?;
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

pub(super) async fn branch_producers(
    env: &Env,
    node: &Node,
    runner_a: &Node,
    runner_b: &Node,
    client: &Client,
    base: SnapshotId,
) -> Fallible<[AcceptedCheckpointPair; 2]> {
    let release_a = producer_gate(runner_a, "produce-a")?;
    let release_b = producer_gate(runner_b, "produce-b")?;
    let base_text = base.to_string();
    let submit = [
        "--json",
        "managed",
        "branch",
        "--base",
        &base_text,
        "--operation-key",
        "branch-producers",
        "--goal-a",
        "produce-a",
        "--goal-b",
        "produce-b",
        "--pin-a",
        runner_a.id.as_str(),
        "--pin-b",
        runner_b.id.as_str(),
        "--harness",
        "codex",
        "--disk-bytes",
        "1048576",
    ];
    let mut duplicate_runner = submit;
    let pin_b = duplicate_runner
        .iter()
        .position(|argument| *argument == "--pin-b")
        .ok_or("missing pin flag")?
        + 1;
    duplicate_runner[pin_b] = &runner_a.id;
    node.fails(&duplicate_runner)?;
    assert!(client.managed_list(|_| {}).await?.jobs.is_empty());
    let json = node.run(&submit)?;
    assert!(json.status.success(), "{}", crate::world::text(&json));
    assert!(json.stderr.is_empty(), "{}", crate::world::text(&json));
    let first: serde_json::Value = serde_json::from_slice(&json.stdout)?;
    let words = node.run(&submit[1..])?;
    assert!(words.status.success(), "{}", crate::world::text(&words));
    let a = first["a"].as_str().ok_or("missing job A")?;
    let b = first["b"].as_str().ok_or("missing job B")?;
    assert_eq!(String::from_utf8(words.stdout)?, format!("{a}\n{b}\n"));
    let replay: serde_json::Value = serde_json::from_str(&node.ok(&submit)?)?;
    assert_eq!(first, replay);
    assert_eq!(first["base"], base_text);
    let job_a = first["a"].as_str().ok_or("missing job A")?.parse()?;
    let job_b = first["b"].as_str().ok_or("missing job B")?.parse()?;
    assert_ne!(job_a, job_b);

    // Each fixture stays behind its own gate. Both writes must be visible
    // while neither job has been released, proving that they overlap.
    wait_for(
        &runner_a.state().join("f7-ready-produce-a"),
        "A's ready marker",
    )?;
    wait_for(
        &runner_b.state().join("f7-ready-produce-b"),
        "B's ready marker",
    )?;

    let mut changed = submit;
    let goal_b = changed
        .iter()
        .position(|argument| *argument == "--goal-b")
        .ok_or("missing goal flag")?
        + 1;
    changed[goal_b] = "produce-a";
    let refused = node.run(&changed)?;
    assert!(!refused.status.success());
    assert!(refused.stdout.is_empty());
    let failure: serde_json::Value = serde_json::from_slice(&refused.stderr)?;
    assert_eq!(failure["data"]["submitted_a"], first["a"]);
    assert_eq!(failure["data"]["operation_key"], "branch-producers");
    let a = finish_producer(
        env,
        node,
        client,
        base,
        Producer {
            runner: runner_a,
            job: job_a,
            goal: "produce-a",
            release: release_a,
            expected: b"answer-a\n",
        },
    )
    .await?;
    let b = finish_producer(
        env,
        node,
        client,
        base,
        Producer {
            runner: runner_b,
            job: job_b,
            goal: "produce-b",
            release: release_b,
            expected: b"answer-b\n",
        },
    )
    .await?;

    Ok([a, b])
}

#[tokio::test(flavor = "multi_thread")]
async fn e2e_branch_reports_partial_admission_without_duplicate_a() -> Fallible {
    use fabric_client::api::SystemPath;
    use fabric_core::id::{ChunkId, NodeId};

    let env = Env::new()?;
    let mut authority = Node::new(&env, "branch-authority", Wire::TcpTls)?;
    let runner_a = NodeId::from_bytes([17; 32]).to_string();
    let runner_b = NodeId::from_bytes([18; 32]).to_string();
    authority.start(None)?;
    let client = Client::new(authority.state().join("fabric.sock"));
    let source = env.root.join("plain");
    fs::create_dir(&source)?;
    fs::write(source.join("base.txt"), "shared snapshot")?;
    let base = client
        .managed_import(
            SystemPath::parse(source.to_str().ok_or("non-UTF-8 base")?)?,
            Vec::new(),
            |_| {},
        )
        .await?
        .snapshot
        .to_string();
    // Force B to refuse at admission using a key already bound to another job.
    // The offline pins keep both jobs at the admission boundary.
    let occupied_b = format!("managed-branch-v1:{}:b", ChunkId::of(b"partial"));
    authority.ok(&[
        "managed",
        "create",
        "--snapshot",
        &base,
        "--goal",
        "previous B",
        "--pin",
        &runner_b,
        "--operation-key",
        &occupied_b,
    ])?;
    let submit = [
        "--json",
        "managed",
        "branch",
        "--base",
        &base,
        "--operation-key",
        "partial",
        "--pin-a",
        &runner_a,
        "--goal-a",
        "A",
        "--pin-b",
        &runner_b,
        "--goal-b",
        "B",
    ];
    let refusal = |args: &[&str]| -> Fallible<serde_json::Value> {
        let response = authority.run(args)?;
        assert!(!response.status.success());
        assert!(response.stdout.is_empty());
        Ok(serde_json::from_slice(&response.stderr)?)
    };
    let first = refusal(&submit)?;
    let admitted_a = first["data"]["submitted_a"]
        .as_str()
        .ok_or("missing partial A")?;
    assert_eq!(first["data"]["operation_key"], "partial");
    assert_eq!(refusal(&submit)?["data"]["submitted_a"], admitted_a);
    let mut changed_b = submit;
    *changed_b.last_mut().ok_or("missing goal B")? = "modified B";
    assert_eq!(refusal(&changed_b)?["data"]["submitted_a"], admitted_a);
    let jobs = client.managed_list(|_| {}).await?.jobs;
    assert_eq!(jobs.len(), 2, "one earlier B and one durable A");
    assert!(jobs.iter().any(|job| job.job.to_string() == admitted_a));
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn e2e_fleet_replays_admitted_jobs() -> Fallible {
    use fabric_core::id::NodeId;

    let env = Env::new()?;
    let mut node = Node::new(&env, "fleet", Wire::TcpTls)?;
    node.start(None)?;
    let client = Client::new(node.state().join("fabric.sock"));
    let source = env.root.join("source");
    fs::create_dir(&source)?;
    fs::write(source.join("base.txt"), "base")?;
    let base = client
        .managed_import(
            SystemPath::parse(source.to_str().ok_or("non-UTF-8 source")?)?,
            Vec::new(),
            |_| {},
        )
        .await?
        .snapshot;
    let manifest = env.root.join("fleet.toml");
    let path = manifest.to_str().ok_or("non-UTF-8 path")?;
    let write = |goals: &str| {
        fs::write(
            &manifest,
            format!(
                r#"version = 1
operation_key = "retry"
base = "{base}"
harness = "codex"
runners = ["{}", "{}"]
goals = [{goals}]
"#,
                NodeId::from_bytes([17; 32]),
                NodeId::from_bytes([18; 32])
            ),
        )
    };
    let args = ["run", path, "--json"];
    write(r#""first", " ""#)?;
    assert!(!node.run(&args)?.status.success());
    assert!(client.managed_list(|_| {}).await?.jobs.is_empty());

    // Seed the exact prefix an interrupted client leaves behind.
    write(r#""first""#)?;
    let first = node.ok(&["run", path])?;
    node.kill()?;
    node.start(None)?;
    write(r#""first", "second", "first""#)?;
    let output = node.run(&args)?;
    assert!(output.status.success(), "{output:?}");
    assert!(output.stderr.is_empty());
    let result: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(result["base"], base.to_string());
    let jobs = result["jobs"].as_array().ok_or("missing jobs")?;
    assert_eq!(jobs.len(), 3);
    assert_eq!(jobs[0], first.trim());
    assert_ne!(jobs[0], jobs[2]);
    assert_eq!(node.run(&args)?.stdout, output.stdout);

    write(r#""first", "changed", "third""#)?;
    let refusal = node.run(&args)?;
    assert!(!refusal.status.success());
    assert!(refusal.stdout.is_empty());
    let error: serde_json::Value = serde_json::from_slice(&refusal.stderr)?;
    assert_eq!(error["data"]["jobs"], serde_json::json!([first.trim()]));
    assert_eq!(error["data"]["operation_key"], "retry");
    assert_eq!(client.managed_list(|_| {}).await?.jobs.len(), 3);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn e2e_direct_fleet_acknowledges_local_and_remote_outputs_before_success() -> Fallible {
    let env = Env::new()?;
    install_checkpoint_harness(&env)?;
    let mut owner = Node::new(&env, "a", Wire::TcpTls)?;
    let mut peer = Node::new(&env, "b", Wire::TcpTls)?;
    owner.start(None)?;
    peer.start(None)?;
    crate::world::pair(&owner, &peer)?;
    let source = env.root.join("source");
    fs::create_dir(&source)?;
    fs::write(source.join("base.txt"), b"base")?;
    let base = Client::new(owner.state().join("fabric.sock"))
        .managed_import(
            SystemPath::parse(source.to_str().ok_or("non-UTF-8 source")?)?,
            Vec::new(),
            |_| {},
        )
        .await?
        .snapshot;

    let mut jobs = Vec::new();
    for (i, (runner, goal)) in [(&owner, "produce-a"), (&peer, "produce-b")]
        .into_iter()
        .enumerate()
    {
        let gate = producer_gate(runner, goal)?;
        let id = owner.ok(&[
            "managed",
            "create",
            "--snapshot",
            &base.to_string(),
            "--goal",
            goal,
            "--harness",
            "codex",
            "--pin",
            &runner.id,
            "--disk-bytes",
            "1048576",
            "--operation-key",
            &format!("direct-fleet-v1:{}:{i}", "ab".repeat(32)),
        ])?;
        let job = id.lines().next().ok_or("missing job")?.parse()?;
        wait_for_producer_ready(runner, goal, job)?;
        jobs.push((job, runner.id.parse::<fabric_core::id::NodeId>()?, gate));
    }
    for (_, _, gate) in &mut jobs {
        gate.write_all(b"release\n")?;
    }
    let journal = Journal::open(&owner.state().join("managed").join(FILE_NAME))?;
    let mut pairs = Vec::new();
    for (job, node, _) in jobs {
        let start = Instant::now();
        loop {
            let state = journal.job(job)?.ok_or("missing producer")?;
            let [attempt] = state.attempts.as_slice() else {
                return Err("expected one attempt".into());
            };
            if attempt.status == AttemptStatus::Succeeded {
                let token = GrantToken {
                    job,
                    attempt: attempt.id,
                    generation: attempt.generation,
                };
                let [capture] = state.checkpoints.as_slice() else {
                    return Err("missing final capture".into());
                };
                assert_eq!(capture.cut, token.output_digest(capture.snapshot));
                assert_eq!(
                    capture.ack.as_ref().ok_or("missing ack")?.fetched_from,
                    node
                );
                pairs.push(state.accepted_checkpoint_pair(token, base, capture.snapshot)?);
                break;
            }
            if attempt.status == AttemptStatus::Failed || start.elapsed() > Duration::from_secs(25)
            {
                return Err(format!(
                    "no final output: {state:?}\n{}\n{}",
                    owner.log(),
                    peer.log()
                )
                .into());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
    peer.kill()?;
    owner.kill()?;
    let [a, b] = pairs.as_slice() else {
        return Err("expected two results".into());
    };
    verify_producer_files(&env, &owner, base, [*a, *b], b"base")
}
