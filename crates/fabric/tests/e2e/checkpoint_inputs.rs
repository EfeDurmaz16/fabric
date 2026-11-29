//! A real managed runner reads staged inputs through a standard snapshot job.

use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

use fabric_client::Client;
use fabric_client::api::{ManagedSource, Reply, Request, SystemPath};
use fabric_core::harness::HarnessKind;
use fabric_core::id::{JobId, NodeId, SnapshotId};
use fabric_core::managed::{
    AcceptedCheckpointPair, AttemptId, CheckpointAck, Command, CutDigest, Envelope, ExitOutcome,
    GrantToken, Intent, JobPolicy, NewIds, Observation, OperationId, OperationKey, ResourceRef,
    RestartPolicy, SourceBinding, StoredResult, TaskId,
};
use fabric_journal::{FILE_NAME, Journal};
use fabric_store::stage_inputs::{CheckpointInputPlan, stage_checkpoint_inputs};
use fabric_store::store::Store;

use crate::world::{Env, Fallible, Node, Wire, wait_for};

fn submit(journal: &mut Journal, id: u8, job: Option<JobId>, command: Command) -> Fallible<JobId> {
    let answer = journal.submit(
        &Envelope {
            key: OperationKey::parse(&format!("seed-{id}"))?,
            job,
            expected: None,
            body: command,
        },
        NewIds {
            job: JobId::from_bytes([id; 16]),
            task: TaskId::from_bytes([id; 16]),
            attempt: AttemptId::from_bytes([id; 16]),
            operation: OperationId::from_bytes([id; 16]),
            at_ms: u64::from(id),
        },
    )?;
    match answer.result {
        StoredResult::Accepted(accepted) => Ok(accepted.job),
        StoredResult::Rejected(reason) => Err(reason.to_string().into()),
    }
}

fn capture_result(
    store: &mut Store,
    source: &Path,
    job: JobId,
    node: NodeId,
) -> Fallible<SnapshotId> {
    let captured = fabric_store::capture::capture(
        store,
        &fabric_store::capture::CaptureRequest {
            root: source,
            job_id: job,
            created_by: node,
            created_at: 1_760_000_000_000,
            parent: None,
            policy: &fabric_store::policy::IgnorePolicy::default(),
            carry_keys: &fabric_store::capture::UnmeasuredKeys,
            harness_state: None,
            env_spec: None,
            allow_large_untracked: false,
        },
    )?;
    Ok(store.publish(&captured.manifest)?)
}

fn seed_result(
    journal: &mut Journal,
    store: &mut Store,
    node: NodeId,
    base: SnapshotId,
    id: u8,
    source: &Path,
) -> Fallible<AcceptedCheckpointPair> {
    let job = submit(
        journal,
        id,
        None,
        Command::CreateJob {
            intent: Intent {
                goal: "produce an independent result".into(),
                harness: HarnessKind::Codex,
                acceptance: Vec::new(),
            },
            source: SourceBinding::Snapshot { snapshot: base },
            policy: JobPolicy::m2_defaults(RestartPolicy::ExplicitOnly),
        },
    )?;
    let task = journal
        .job(job)?
        .ok_or("seeded job is missing")?
        .job
        .primary;
    submit(
        journal,
        id + 1,
        Some(job),
        Command::StartAttempt {
            task,
            resource: ResourceRef::Node { node },
            initial_checkpoint: Some(base),
        },
    )?;
    let attempt = AttemptId::from_bytes([id + 1; 16]);
    let generation = journal
        .job(job)?
        .ok_or("seeded attempt is missing")?
        .job
        .generation;
    let token = GrantToken {
        job,
        attempt,
        generation,
    };

    fs::write(source.join("answer.bin"), [0, id, 255])?;
    let result = capture_result(store, source, job, node)?;
    let cut = CutDigest::from_bytes([id; 32]);
    journal
        .observe(
            &token,
            Some(node),
            &Observation::Captured {
                attempt,
                generation,
                snapshot: result,
                cut,
            },
            u64::from(id) + 2,
        )?
        .map_err(|verdict| format!("capture refused: {verdict:?}"))?;
    journal.acknowledge(
        job,
        &CheckpointAck {
            attempt,
            generation,
            snapshot: result,
            cut,
            manifests: 1,
            chunks: 1,
            bytes: 3,
            fetched_from: node,
        },
        u64::from(id) + 3,
    )?;
    journal
        .observe(
            &token,
            Some(node),
            &Observation::Exited {
                attempt,
                generation,
                outcome: ExitOutcome::Succeeded,
            },
            u64::from(id) + 4,
        )?
        .map_err(|verdict| format!("exit refused: {verdict:?}"))?;
    Ok(journal
        .job(job)?
        .ok_or("seeded result is missing")?
        .accepted_checkpoint_pair(token, base, result)?)
}

#[tokio::test(flavor = "multi_thread")]
async fn e2e_a_managed_snapshot_job_reads_both_staged_checkpoint_inputs_once() -> Fallible {
    let env = Env::new()?;
    env.install_fake_codex()?;
    let codex = env.bin().join("codex");
    let script = fs::read_to_string(&codex)?;
    env.install(
        "codex",
        &script.replacen(
            "#!/bin/sh\n",
            "#!/bin/sh\nif [ \"$1\" = exec ]; then\n  cat a/answer.bin b/answer.bin > combined.tmp || exit 1\n  mv combined.tmp combined.bin || exit 1\nfi\n",
            1,
        ),
    )?;
    let mut node = Node::new(&env, "a", Wire::TcpTls)?;
    node.start(None)?;
    let source = env.root.join("plain-source");
    fs::create_dir(&source)?;
    let source_text = source.to_str().ok_or("non-UTF-8 source")?;
    let client = Client::new(node.state().join("fabric.sock"));
    let base = client
        .managed_import(SystemPath::parse(source_text)?, Vec::new(), |_| {})
        .await?
        .snapshot;
    let node_id = node.id.parse()?;
    node.kill()?;

    let journal_dir = node.state().join("managed");
    fs::create_dir_all(&journal_dir)?;
    let mut journal = Journal::create(&journal_dir.join(FILE_NAME), node_id, 0)?;
    let mut store = Store::open(&node.state().join("store"))?;
    let a = seed_result(&mut journal, &mut store, node_id, base, 1, &source)?;
    let b = seed_result(&mut journal, &mut store, node_id, base, 8, &source)?;
    let staged = stage_checkpoint_inputs(
        &store,
        &env.root,
        CheckpointInputPlan {
            base,
            jobs: [a.token().job, b.token().job],
        },
        [b, a],
    )?;
    drop(journal);
    drop(store);

    node.start(None)?;
    let path = staged.root().to_str().ok_or("non-UTF-8 stage")?;
    let snapshot = client
        .managed_import(SystemPath::parse(path)?, Vec::new(), |_| {})
        .await?
        .snapshot;
    drop(staged);
    let create = Request::ManagedSubmit {
        operation_key: OperationKey::parse("consume-staged-inputs")?,
        goal: "read both checkpoint inputs".to_owned(),
        harness: HarnessKind::Codex,
        acceptance: Vec::new(),
        source: ManagedSource::Snapshot { snapshot },
        policy: None,
    };
    let Reply::ManagedSubmit(made) = client.call(&create, |_| {}).await? else {
        return Err("unexpected consumer submission reply".into());
    };
    assert!(!made.replayed);
    let job = made.job.job;
    let combined = env.work(&job.to_string()).join("combined.bin");
    wait_for(&combined, "the consumer did not read both inputs")?;
    assert_eq!(fs::read(&combined)?, [0, 1, 255, 0, 8, 255]);

    let start = Instant::now();
    loop {
        let status = client.managed_status(job, |_| {}).await?;
        if status
            .attempts
            .iter()
            .any(|attempt| attempt.status == "succeeded")
        {
            break;
        }
        if start.elapsed() > Duration::from_secs(20) {
            return Err(format!("the consumer did not finish: {status:?}\n{}", node.log()).into());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    node.kill()?;
    node.start(None)?;
    let Reply::ManagedSubmit(replayed) = client.call(&create, |_| {}).await? else {
        return Err("unexpected replay reply".into());
    };
    assert!(replayed.replayed);
    assert_eq!(
        (replayed.job.job, replayed.operation),
        (job, made.operation)
    );
    let jobs = client.managed_list(|_| {}).await?.jobs;
    assert_eq!(jobs.len(), 3);
    let downstream = jobs
        .iter()
        .find(|state| state.job == job)
        .ok_or("missing consumer job")?;
    assert_eq!(downstream.attempts.len(), 1);
    assert_eq!(downstream.attempts[0].status, "succeeded");
    Ok(())
}
