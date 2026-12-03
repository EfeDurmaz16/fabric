//! Real owner-only admission from two live, acknowledged producer results.

use std::fs;
use std::time::{Duration, Instant};

use fabric_client::Client;
use fabric_client::api::{
    API_VERSION, Answer, Hello, HelloAnswer, ManagedConsumerAdmitRequest, ManagedConsumerPlan,
    ManagedConsumerSelection, ManagedSource, Reason, Reply, Request, SystemPath,
};
use fabric_core::harness::HarnessKind;
use fabric_core::id::JobId;
use fabric_core::managed::{AcceptedCheckpointPair, OperationKey};

use crate::checkpoint_producers::{install_checkpoint_harness, produce};
use crate::world::{Env, Fallible, Node, Wire, text, wait_for};

fn selection(pair: AcceptedCheckpointPair) -> ManagedConsumerSelection {
    let token = pair.token();
    ManagedConsumerSelection {
        job: token.job,
        attempt: token.attempt,
        generation: token.generation,
        result: pair.result(),
    }
}

fn install_harness(env: &Env) -> Fallible {
    install_checkpoint_harness(env)?;
    let script = fs::read_to_string(env.bin().join("codex"))?;
    let anchor = "case \"$prompt\" in";
    assert!(script.contains(anchor));
    env.install(
        "codex",
        &script.replacen(
            anchor,
            r#"case "$prompt" in
    consume-owned)
        [ -f inputs.manifest ] || exit 1
        [ ! -e a/dirty.txt ] && [ ! -e b/dirty.txt ] || exit 1
        cat a/answer.bin b/answer.bin > combined.tmp || exit 1
        mv combined.tmp combined.bin || exit 1
        exit 0
        ;;"#,
            1,
        ),
    )
}

fn cli_input(input: ManagedConsumerSelection) -> String {
    format!(
        "{}:{}:{}:{}",
        input.job, input.attempt, input.generation, input.result
    )
}

fn cli_json(node: &Node, args: &[&str]) -> Fallible<serde_json::Value> {
    let output = node.run(&[args, &["--json"]].concat())?;
    assert!(output.status.success(), "{}", text(&output));
    assert!(output.stderr.is_empty(), "{}", text(&output));
    let stdout = String::from_utf8(output.stdout)?;
    assert_eq!(stdout.lines().count(), 1, "{stdout}");
    Ok(serde_json::from_str(&stdout)?)
}

async fn refuse_supplied_source(client: &Client, request: &Request) -> Fallible {
    use fabric_client::frame;
    use tokio::net::UnixStream;

    let mut socket = UnixStream::connect(client.socket()).await?;
    frame::write(
        &mut socket,
        &Hello {
            api: API_VERSION,
            client: "owner-admission-proof".to_owned(),
        },
    )
    .await?;
    assert!(matches!(
        frame::read(&mut socket).await?,
        Some(HelloAnswer::Welcome(_))
    ));
    let mut raw = serde_json::to_value(request)?;
    raw["source"] = serde_json::json!({
        "kind": "snapshot",
        "snapshot": "aa".repeat(32)
    });
    frame::write(&mut socket, &raw).await?;
    assert!(matches!(
        frame::read(&mut socket).await?,
        Some(Answer::Refused { refusal }) if refusal.reason() == &Reason::BadRequest
            && refusal.message().contains("unknown field") && refusal.message().contains("source")
    ));
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[expect(
    clippy::too_many_lines,
    reason = "the live admission and restart sequence is one proof"
)]
async fn e2e_owner_reserves_admits_and_replays_a_consumer_from_two_live_results() -> Fallible {
    let env = Env::new()?;
    install_harness(&env)?;
    let mut node = Node::new(&env, "a", Wire::TcpTls)?;
    node.start(None)?;
    let client = Client::new(node.state().join("fabric.sock"));
    let path = env.root.join("base");
    fs::create_dir(&path)?;
    fs::write(path.join("base.txt"), b"common base\n")?;
    let base = client
        .managed_import(
            SystemPath::parse(path.to_str().ok_or("non-UTF-8 base")?)?,
            Vec::new(),
            |_| {},
        )
        .await?
        .snapshot;
    let a = produce(&env, &node, &client, base, "a", b"answer-a\n").await?;
    let b = produce(&env, &node, &client, base, "b", b"answer-b\n").await?;
    // A producer's live workspace can change after acceptance. Only its
    // acknowledged snapshot is eligible and is copied into the consumer.
    let dirty_dir = env.work(&a.token().job.to_string());
    fs::write(dirty_dir.join("answer.bin"), b"dirty replacement\n")?;
    fs::write(
        dirty_dir.join("dirty.txt"),
        b"not in the acknowledged snapshot\n",
    )?;
    let dirty = client
        .managed_import(
            SystemPath::parse(dirty_dir.to_str().ok_or("non-UTF-8 workspace")?)?,
            Vec::new(),
            |_| {},
        )
        .await?
        .snapshot;

    let key = OperationKey::parse("owner-consumer")?;
    let mut request = ManagedConsumerAdmitRequest {
        operation_key: key.clone(),
        plan: ManagedConsumerPlan {
            child_a: a.token().job,
            child_b: b.token().job,
            base,
            goal: "consume-owned".into(),
            harness: HarnessKind::Codex,
            acceptance: Vec::new(),
            policy: None,
        },
        inputs: [selection(a), selection(b)],
    };
    let call_admit = |request: &ManagedConsumerAdmitRequest| {
        Request::ManagedConsumerAdmit(Box::new(request.clone()))
    };
    let refusal = client.call(&call_admit(&request), |_| {}).await;
    assert!(
        refusal.is_err_and(|e| matches!(e, fabric_client::ClientError::Refused(r)
        if r.reason() == &Reason::BadRequest))
    );

    let base_s = base.to_string();
    let a_s = a.token().job.to_string();
    let b_s = b.token().job.to_string();
    let plan_flags = [
        "--operation-key",
        key.as_str(),
        "--base",
        &base_s,
        "--child-a",
        &a_s,
        "--child-b",
        &b_s,
        "--goal",
        "consume-owned",
        "--harness",
        "codex",
    ];
    let plan = [&["managed", "consumer-plan"], plan_flags.as_slice()].concat();
    let planned = node.run(&plan)?;
    assert!(planned.status.success(), "{}", text(&planned));
    assert!(planned.stdout.is_empty(), "{}", text(&planned));
    assert_eq!(cli_json(&node, &plan)?["outcome"], "reserved");
    tokio::time::timeout(
        Duration::from_secs(5),
        refuse_supplied_source(&client, &call_admit(&request)),
    )
    .await??;
    let ordinary = Request::ManagedSubmit {
        operation_key: key.clone(),
        goal: "ordinary create".into(),
        harness: HarnessKind::Codex,
        acceptance: Vec::new(),
        source: ManagedSource::Snapshot { snapshot: base },
        policy: None,
    };
    let collision = client.call(&ordinary, |_| {}).await;
    assert!(
        collision.is_err_and(|e| matches!(e, fabric_client::ClientError::Refused(refusal)
        if matches!(refusal.reason(), fabric_client::api::Reason::OperationConflict { .. })))
    );

    let original = request.inputs[0];
    request.inputs[0].result = dirty;
    let refusal = client.call(&call_admit(&request), |_| {}).await;
    assert!(
        refusal.is_err_and(|e| matches!(e, fabric_client::ClientError::Refused(r)
        if r.reason() == &Reason::BadRequest))
    );
    request.inputs[0] = original;
    assert_eq!(client.managed_list(|_| {}).await?.jobs.len(), 2);

    let inputs = [
        "--input-a",
        &cli_input(request.inputs[0]),
        "--input-b",
        &cli_input(request.inputs[1]),
    ];
    let admit = [
        &["managed", "consumer-admit"],
        plan_flags.as_slice(),
        &inputs,
    ]
    .concat();
    let created = node.run(&admit)?;
    assert!(created.status.success(), "{}", text(&created));
    let stdout = String::from_utf8(created.stdout)?;
    assert_eq!(stdout.lines().count(), 1, "{stdout}");
    let job: JobId = stdout.trim_end().parse()?;
    let admitted = cli_json(&node, &admit)?;
    assert_eq!(admitted["outcome"], "unchanged");
    assert_eq!(admitted["operation"]["job"]["job"], job.to_string());
    let combined = env.work(&job.to_string()).join("combined.bin");
    wait_for(&combined, "the live consumer did not read both checkpoints")?;
    let expected = if request.inputs[0].job < request.inputs[1].job {
        b"answer-a\nanswer-b\n"
    } else {
        b"answer-b\nanswer-a\n"
    };
    assert_eq!(fs::read(&combined)?, expected);
    let start = Instant::now();
    loop {
        let status = client.managed_status(job, |_| {}).await?;
        if let [attempt] = status.attempts.as_slice()
            && attempt.status == "succeeded"
        {
            break;
        }
        if start.elapsed() > Duration::from_secs(20) {
            return Err(
                format!("owner consumer did not finish: {status:?}\n{}", node.log()).into(),
            );
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    let Reply::ManagedConsumerAdmit(first) = client.call(&call_admit(&request), |_| {}).await?
    else {
        return Err("admission returned the wrong reply".into());
    };
    node.kill()?;
    node.start(None)?;
    request.inputs.reverse();
    let Reply::ManagedConsumerAdmit(replay) = client.call(&call_admit(&request), |_| {}).await?
    else {
        return Err("admission replay returned the wrong reply".into());
    };
    assert!(first.replayed && replay.replayed);
    assert_eq!((replay.job.job, replay.operation), (job, first.operation));
    assert_eq!(replay.job.attempts.len(), 1);
    assert_eq!(client.managed_list(|_| {}).await?.jobs.len(), 3);
    Ok(())
}
