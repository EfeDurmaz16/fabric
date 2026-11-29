//! A real managed runner reads staged inputs through a standard snapshot job.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::{Duration, Instant};

use fabric_client::Client;
use fabric_client::api::SystemPath;
use fabric_core::harness::HarnessKind;
use fabric_core::id::{JobId, NodeId, SnapshotId};
use fabric_core::managed::{
    AcceptedCheckpointPair, AttemptId, CheckpointAck, Command, CutDigest, DomainError, Envelope,
    ExitOutcome, GrantToken, Intent, JobPolicy, NewIds, Observation, OperationId, OperationKey,
    ResourceRef, RestartPolicy, SourceBinding, StoredResult, TaskId,
};
use fabric_journal::{
    Answer, CheckpointConsumerPlan, CheckpointConsumerState, CheckpointSelection, CommitError,
    FILE_NAME, Journal,
};
use fabric_store::stage_inputs::{CheckpointInputPlan, assemble_checkpoint_consumer_source};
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
        ids(id),
    )?;
    match answer.result {
        StoredResult::Accepted(accepted) => Ok(accepted.job),
        StoredResult::Rejected(reason) => Err(reason.to_string().into()),
    }
}

fn ids(id: u8) -> NewIds {
    NewIds {
        job: JobId::from_bytes([id; 16]),
        task: TaskId::from_bytes([id; 16]),
        attempt: AttemptId::from_bytes([id; 16]),
        operation: OperationId::from_bytes([id; 16]),
        at_ms: u64::from(id),
    }
}

fn operation_conflict<T>(result: Result<T, CommitError>) -> bool {
    result.is_err_and(|error| {
        matches!(
            error,
            CommitError::Domain(DomainError::OperationConflict { .. })
        )
    })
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
async fn e2e_an_atomically_admitted_job_reads_both_checkpoint_inputs_once() -> Fallible {
    run_checkpoint_consumer(false).await
}

#[tokio::test(flavor = "multi_thread")]
async fn e2e_a_managed_snapshot_job_reads_git_worktrees_and_indexes() -> Fallible {
    run_checkpoint_consumer(true).await
}

fn install_consumer(env: &Env, git_source: bool) -> Fallible {
    env.install_fake_codex()?;
    let codex = env.bin().join("codex");
    let script = fs::read_to_string(&codex)?;
    let inspect_git = if git_source {
        r"
  git --git-dir=git-state/a --work-tree=a show :tracked.txt > a.index || exit 1
  git --git-dir=git-state/b --work-tree=b show :tracked.txt > b.index || exit 1
  git --git-dir=git-state/a --work-tree=a rev-parse HEAD > a.head || exit 1
  git --git-dir=git-state/b --work-tree=b rev-parse HEAD > b.head || exit 1
  git --git-dir=git-state/a --work-tree=a ls-files --others --exclude-standard > a.untracked || exit 1
  git --git-dir=git-state/b --work-tree=b ls-files --others --exclude-standard > b.untracked || exit 1
"
    } else {
        ""
    };
    let commands = format!(
        "#!/bin/sh\nif [ \"$1\" = exec ]; then\n{inspect_git}\n  cat a/answer.bin b/answer.bin > combined.tmp || exit 1\n  mv combined.tmp combined.bin || exit 1\nfi\n"
    );
    env.install("codex", &script.replacen("#!/bin/sh\n", &commands, 1))
}

fn git(at: &Path, args: &[&str]) -> Fallible<String> {
    let result = std::process::Command::new("git")
        .args([
            "-c",
            "user.name=Fabric",
            "-c",
            "user.email=fabric@localhost",
        ])
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .current_dir(at)
        .output()?;
    if !result.status.success() {
        return Err(format!("git {args:?}: {}", String::from_utf8_lossy(&result.stderr)).into());
    }
    Ok(String::from_utf8(result.stdout)?)
}

pub(super) fn init_git_source(source: &Path) -> Fallible<String> {
    git(source, &["init", "-q", "--initial-branch=main"])?;
    fs::write(source.join("tracked.txt"), b"base")?;
    fs::write(source.join("run.sh"), b"#!/bin/sh\n")?;
    let script = source.join("run.sh");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755))?;
    git(source, &["add", "."])?;
    git(source, &["commit", "-qm", "base"])?;
    fs::write(source.join(".git/hooks/custom-hook"), b"original hook")?;
    git(
        source,
        &["config", "core.hooksPath", "/tmp/unused-fabric-test-hooks"],
    )?;
    Ok(git(source, &["rev-parse", "HEAD"])?.trim().to_owned())
}

fn stage_git_test_edit(source: &Path, id: u8) -> Fallible {
    fs::write(source.join("tracked.txt"), format!("index {id}"))?;
    git(source, &["add", "tracked.txt"])?;
    fs::write(source.join("tracked.txt"), format!("worktree {id}"))?;
    Ok(())
}

fn check_git_consumer(root: &Path, expected_head: &str) -> Fallible {
    assert_eq!(
        fs::read_to_string(root.join("git-layout.manifest"))?,
        "fabric-checkpoint-git-sidecars-v1\na git-state/a\nb git-state/b\n"
    );
    for (label, value) in [("a", 1), ("b", 8)] {
        assert_eq!(
            fs::read_to_string(root.join(format!("{label}.index")))?,
            format!("index {value}")
        );
        assert_eq!(
            fs::read_to_string(root.join(format!("{label}/tracked.txt")))?,
            format!("worktree {value}")
        );
        assert_eq!(
            fs::read_to_string(root.join(format!("{label}.head")))?.trim(),
            expected_head
        );
        assert_eq!(
            fs::read_to_string(root.join(format!("{label}.untracked")))?.trim(),
            "answer.bin"
        );
        assert_ne!(
            fs::metadata(root.join(format!("{label}/run.sh")))?
                .permissions()
                .mode()
                & 0o100,
            0
        );
        assert!(!root.join(format!("{label}/.git")).exists());
        assert!(!root.join(format!("git-state/{label}/hooks")).exists());
        let config = fs::read_to_string(root.join(format!("git-state/{label}/config")))?;
        assert!(!config.to_lowercase().contains("hookspath"));
    }
    Ok(())
}

pub(super) fn check_provenance(
    root: &Path,
    base: SnapshotId,
    a: AcceptedCheckpointPair,
    b: AcceptedCheckpointPair,
) -> Fallible {
    let provenance = fs::read_to_string(root.join("inputs.manifest"))?;
    let entry = |label: &str, pair: AcceptedCheckpointPair| {
        let token = pair.token();
        format!(
            "{label} {} {} {} {}\n",
            token.job,
            token.attempt,
            token.generation.get(),
            pair.result()
        )
    };
    assert_eq!(
        provenance,
        format!(
            "fabric-checkpoint-inputs-v1\nbase {base}\n{}{}",
            entry("a", a),
            entry("b", b)
        )
    );
    Ok(())
}

async fn run_checkpoint_consumer(git_source: bool) -> Fallible {
    let env = Env::new()?;
    install_consumer(&env, git_source)?;
    let mut node = Node::new(&env, "a", Wire::TcpTls)?;
    node.start(None)?;
    let source = env.root.join("plain-source");
    fs::create_dir(&source)?;
    let head = git_source.then(|| init_git_source(&source)).transpose()?;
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
    if git_source {
        stage_git_test_edit(&source, 1)?;
    }
    let a = seed_result(&mut journal, &mut store, node_id, base, 1, &source)?;
    if git_source {
        stage_git_test_edit(&source, 8)?;
    }
    let b = seed_result(&mut journal, &mut store, node_id, base, 8, &source)?;
    let consumer = Consumer::new(base, a, b)?;
    let (made, snapshot) = consumer.admit(&mut journal, &mut store, node_id)?;
    let StoredResult::Accepted(ref created) = made.result else {
        return Err("consumer create was rejected".into());
    };
    let job = created.job;
    drop(journal);
    drop(store);
    node.start(None)?;
    let combined = env.work(&job.to_string()).join("combined.bin");
    wait_for(&combined, "the consumer did not read both inputs")?;
    assert_eq!(fs::read(&combined)?, [0, 1, 255, 0, 8, 255]);
    if let Some(head) = head {
        check_git_consumer(&env.work(&job.to_string()), &head)?;
    }
    check_provenance(&env.work(&job.to_string()), base, a, b)?;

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
    consumer.verify_replay(
        &mut Journal::open(&journal_dir.join(FILE_NAME))?,
        &made,
        job,
        snapshot,
        node_id,
    )?;
    node.start(None)?;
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

struct Consumer {
    key: OperationKey,
    plan: CheckpointConsumerPlan,
    pairs: [AcceptedCheckpointPair; 2],
}

impl Consumer {
    fn new(
        base: SnapshotId,
        a: AcceptedCheckpointPair,
        b: AcceptedCheckpointPair,
    ) -> Fallible<Self> {
        Ok(Self {
            key: OperationKey::parse("consume-staged-inputs")?,
            plan: CheckpointConsumerPlan {
                base,
                children: [b.token().job, a.token().job],
                intent: Intent {
                    goal: "read both checkpoint inputs".to_owned(),
                    harness: HarnessKind::Codex,
                    acceptance: Vec::new(),
                },
                policy: JobPolicy::m2_defaults(RestartPolicy::ExplicitOnly),
            },
            pairs: [a, b],
        })
    }

    fn admit(
        &self,
        journal: &mut Journal,
        store: &mut Store,
        node: NodeId,
    ) -> Fallible<(Answer, SnapshotId)> {
        let Self { key, plan, pairs } = self;
        assert!(matches!(
            journal.admit_checkpoint_consumer(key, plan, *pairs, plan.base, ids(20)),
            Err(CommitError::ConsumerUnreserved { .. })
        ));
        journal.reserve_checkpoint_consumer(key, plan)?;
        let collision = self.normal_create(plan.base);
        assert!(operation_conflict(journal.submit(&collision, ids(22))));
        assert!(operation_conflict(journal.record_request(key, &[5; 32])));
        assert!(operation_conflict(journal.reserve_checkpoint_consumer(
            &OperationKey::parse("seed-1")?,
            plan
        )));

        let selected = [pairs[1], pairs[0]].map(CheckpointSelection::from);
        let CheckpointConsumerState::Prepare(verified) =
            journal.checkpoint_consumer(key, plan, selected)?
        else {
            return Err("consumer exists before its first admission".into());
        };
        let staging = CheckpointInputPlan {
            base: plan.base,
            jobs: plan.children,
        };
        let create_ids = ids(20);
        let (snapshot, pairs) = assemble_checkpoint_consumer_source(
            store,
            staging,
            verified,
            create_ids.job,
            node,
            create_ids.at_ms,
        )?
        .into_parts();
        let made = journal.admit_checkpoint_consumer(key, plan, pairs, snapshot, create_ids)?;
        assert!(!made.replayed);
        let operation = journal.operation(key)?.ok_or("missing create operation")?;
        assert_eq!(
            operation.status,
            fabric_core::managed::OperationStatus::Accepted
        );
        assert_eq!(journal.jobs()?.len(), 3);

        // A racing preparation may publish another snapshot. It replays the
        // originally bound answer even if its unused snapshot differs.
        let (unused, alternative) =
            assemble_checkpoint_consumer_source(store, staging, verified, ids(21).job, node, 21)?
                .into_parts();
        assert_ne!(snapshot, unused);
        let replayed =
            journal.admit_checkpoint_consumer(key, plan, alternative, unused, ids(21))?;
        assert!(replayed.replayed);
        assert_eq!(replayed.bytes, made.bytes);
        Ok((made, snapshot))
    }

    fn normal_create(&self, snapshot: SnapshotId) -> Envelope<Command> {
        Envelope {
            key: self.key.clone(),
            job: None,
            expected: None,
            body: Command::CreateJob {
                intent: self.plan.intent.clone(),
                source: SourceBinding::Snapshot { snapshot },
                policy: self.plan.policy.clone(),
            },
        }
    }

    fn verify_replay(
        &self,
        journal: &mut Journal,
        made: &Answer,
        job: JobId,
        snapshot: SnapshotId,
        node: NodeId,
    ) -> Fallible {
        let Self { key, plan, pairs } = self;
        let selected = pairs.map(CheckpointSelection::from);
        let fork = OperationKey::parse("stale-before-admission")?;
        journal.reserve_checkpoint_consumer(&fork, plan)?;
        let CheckpointConsumerState::Prepare(prepared) =
            journal.checkpoint_consumer(&fork, plan, selected)?
        else {
            return Err("stale test unexpectedly admitted".into());
        };
        let child = pairs[0].token().job;
        let task = journal.job(child)?.ok_or("missing child")?.job.primary;
        submit(
            journal,
            25,
            Some(child),
            Command::StartAttempt {
                task,
                resource: ResourceRef::Node { node },
                initial_checkpoint: None,
            },
        )?;
        assert!(matches!(
            journal.admit_checkpoint_consumer(&fork, plan, prepared, snapshot, ids(26)),
            Err(CommitError::ConsumerInput { job, .. }) if job == child
        ));
        assert!(journal.operation(&fork)?.is_none());
        assert!(operation_conflict(
            journal.submit(&self.normal_create(snapshot), ids(27))
        ));
        let mut changed = plan.clone();
        changed.intent.goal.push('!');
        assert!(operation_conflict(
            journal.checkpoint_consumer(key, &changed, selected)
        ));
        changed = plan.clone();
        changed.children[0] = ids(28).job;
        assert!(operation_conflict(
            journal.checkpoint_consumer(key, &changed, selected)
        ));
        let changed = CheckpointSelection {
            result: plan.base,
            ..selected[0]
        };
        assert!(operation_conflict(journal.checkpoint_consumer(
            key,
            plan,
            [changed, selected[1]]
        )));
        let CheckpointConsumerState::Admitted(replayed) =
            journal.checkpoint_consumer(key, plan, [selected[1], selected[0]])?
        else {
            return Err("consumer did not replay after restart".into());
        };
        assert!(replayed.replayed);
        assert_eq!(replayed.bytes, made.bytes);
        assert_eq!(
            journal.job(job)?.ok_or("missing consumer")?.job.source,
            SourceBinding::Snapshot { snapshot },
        );
        journal.verify()?;
        Ok(())
    }
}
