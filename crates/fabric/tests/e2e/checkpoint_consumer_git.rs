//! The owner CLI admits Git checkpoints from two runner daemons into one consumer job.

mod fleet_faults;

use std::fs;
use std::io::Write;
use std::path::Path;
use std::time::{Duration, Instant};

use fabric_client::Client;
use fabric_client::api::{CheckpointConsumerInputWire, CheckpointConsumerWire, SystemPath};
use fabric_core::id::{JobId, SnapshotId};
use fabric_core::managed::{
    AcceptedCheckpointPair, AttemptStatus, CheckpointPairError, GrantToken, ManagedState,
    ResourceRef, SourceBinding,
};
use fabric_journal::{FILE_NAME, Journal};

use crate::checkpoint_inputs::{check_provenance, init_git_source};
use crate::checkpoint_producers::{branch_producers, install_checkpoint_harness, producer_gate};
use crate::partition::{SITE, isolated_home, provision, workspace};
use crate::world::{Env, Fallible, Node, Wire, pair, wait_for};

fn install_git_harness(env: &Env) -> Fallible {
    install_checkpoint_harness(env)?;
    let script = fs::read_to_string(env.bin().join("codex"))?;
    let producer = "    produce-a|produce-b)";
    let consumer = r#"case "$prompt" in
    consume-git)
        [ -f inputs.manifest ] && [ -f git-layout.manifest ] || exit 1
        for label in a b; do
            [ -x "$label/run.sh" ] && [ ! -e "$label/.git" ] || exit 1
            git --git-dir="git-state/$label" --work-tree="$label" show :tracked.txt > "$label.index" || exit 1
            git --git-dir="git-state/$label" --work-tree="$label" rev-parse HEAD > "$label.head" || exit 1
            git --git-dir="git-state/$label" --work-tree="$label" ls-files --others --exclude-standard > "$label.untracked" || exit 1
        done
        cat a/answer.bin b/answer.bin > combined.tmp || exit 1
        mv combined.tmp combined.bin || exit 1
        exit 0
        ;;"#;
    assert!(script.contains(producer));
    let script = script.replacen(
        producer,
        r#"    produce-a|produce-b)
        printf 'index-%s\n' "${prompt#produce-}" > tracked.txt || exit 1
        git add tracked.txt || exit 1
        printf 'worktree-%s\n' "${prompt#produce-}" > tracked.txt || exit 1"#,
        1,
    );
    let dispatch = "case \"$prompt\" in";
    assert!(script.contains(dispatch));
    env.install("codex", &script.replacen(dispatch, consumer, 1))
}

fn input_arg(pair: AcceptedCheckpointPair) -> String {
    let token = pair.token();
    format!(
        "{}:{}:{}:{}",
        token.job,
        token.attempt,
        token.generation,
        pair.result()
    )
}

fn check_consumer(
    root: &Path,
    base: SnapshotId,
    head: &str,
    a: AcceptedCheckpointPair,
    b: AcceptedCheckpointPair,
) -> Fallible {
    let (pairs, names) = if a.token().job < b.token().job {
        ([a, b], ["a", "b"])
    } else {
        ([b, a], ["b", "a"])
    };
    check_provenance(root, base, pairs[0], pairs[1])?;
    let combined = format!("answer-{}\nanswer-{}\n", names[0], names[1]);
    assert_eq!(fs::read_to_string(root.join("combined.bin"))?, combined);
    for (label, name) in ["a", "b"].into_iter().zip(names) {
        assert_eq!(
            fs::read_to_string(root.join(format!("{label}.index")))?,
            format!("index-{name}\n")
        );
        assert_eq!(
            fs::read_to_string(root.join(format!("{label}/tracked.txt")))?,
            format!("worktree-{name}\n")
        );
        assert_eq!(
            fs::read_to_string(root.join(format!("{label}.head")))?.trim(),
            head
        );
        assert_eq!(
            fs::read_to_string(root.join(format!("{label}.untracked")))?.trim(),
            "answer.bin"
        );
    }
    Ok(())
}

async fn wait_for_success(node: &Node, client: &Client, job: JobId) -> Fallible {
    let start = Instant::now();
    loop {
        let status = client.managed_status(job, |_| {}).await?;
        if let [attempt] = status.attempts.as_slice()
            && attempt.status == "succeeded"
        {
            return Ok(());
        }
        if start.elapsed() > Duration::from_secs(20) {
            return Err(format!("Git consumer did not succeed: {status:?}\n{}", node.log()).into());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn check_inspection(
    node: &Node,
    client: &Client,
    job: JobId,
    base: SnapshotId,
    a: AcceptedCheckpointPair,
    b: AcceptedCheckpointPair,
) -> Fallible<CheckpointConsumerWire> {
    let mut inputs = [a, b].map(|checkpoint| {
        let token = checkpoint.token();
        CheckpointConsumerInputWire {
            job: token.job,
            attempt: token.attempt,
            generation: token.generation,
            result: checkpoint.result(),
        }
    });
    inputs.sort_unstable_by_key(|input| input.job);
    let provenance = client
        .managed_inspect(job, |_| {})
        .await?
        .checkpoint_consumer
        .ok_or("missing Git consumer provenance")?;
    assert_eq!(provenance.base, base);
    assert_eq!(provenance.inputs, inputs);
    let journal = Journal::open(&node.state().join("managed").join(FILE_NAME))?;
    let consumer = journal.job(job)?.ok_or("missing Git consumer job")?;
    assert_eq!(
        consumer.job.source,
        SourceBinding::Snapshot {
            snapshot: provenance.source,
        }
    );
    Ok(provenance)
}

#[tokio::test(flavor = "multi_thread")]
async fn e2e_owner_cli_runs_one_git_consumer_from_two_runner_daemons() -> Fallible {
    let env = Env::new()?;
    install_git_harness(&env)?;
    let source = env.root.join("base");
    fs::create_dir(&source)?;
    let head = init_git_source(&source)?;
    let mut node = Node::new(&env, "authority", Wire::TcpTls)?;
    let mut runner_a = Node::new(&env, "runner-a", Wire::TcpTls)?;
    let mut runner_b = Node::new(&env, "runner-b", Wire::TcpTls)?;
    node.start(None)?;
    runner_a.start(None)?;
    runner_b.start(None)?;
    pair(&node, &runner_a)?;
    pair(&node, &runner_b)?;
    assert_ne!(runner_a.id, runner_b.id);
    assert_ne!(
        runner_a.daemon_pid().ok_or("A daemon missing")?,
        runner_b.daemon_pid().ok_or("B daemon missing")?,
    );
    let client = Client::new(node.state().join("fabric.sock"));
    let base = client
        .managed_import(
            SystemPath::parse(source.to_str().ok_or("non-UTF-8 base")?)?,
            Vec::new(),
            |_| {},
        )
        .await?
        .snapshot;
    let [a, b] = branch_producers(&env, &node, &runner_a, &runner_b, &client, base).await?;

    runner_a.kill()?;
    runner_b.kill()?;
    verify_single_consumer(&env, &mut node, base, &head, [a, b], &[], 0).await
}

#[tokio::test(flavor = "multi_thread")]
#[expect(
    clippy::too_many_lines,
    reason = "the outage and recovery timeline reads as one scenario"
)]
async fn e2e_recovers_one_git_producer_while_the_other_runs_then_admits_once() -> Fallible {
    let env = Env::new()?;
    install_branching_harness(&env)?;
    let source = env.root.join("base");
    fs::create_dir(&source)?;
    let head = init_git_source(&source)?;
    let mut authority = Node::new(&env, "authority", Wire::TcpTls)?;
    let mut runner_a = Node::new(&env, "runner-a", Wire::TcpTls)?;
    let mut runner_b = Node::new(&env, "runner-b", Wire::TcpTls)?;
    authority.start(None)?;
    for runner in [&mut runner_a, &mut runner_b] {
        let home = isolated_home(runner);
        fs::create_dir(&home)?;
        runner.daemon_env("HOME", home.into_os_string());
        runner.start(None)?;
        pair(&authority, runner)?;
    }
    provision(&runner_a)?;
    let client = Client::new(authority.state().join("fabric.sock"));
    let base = client
        .managed_import(
            SystemPath::parse(source.to_str().ok_or("non-UTF-8 base")?)?,
            Vec::new(),
            |_| {},
        )
        .await?
        .snapshot;
    let mut first_a_gate = producer_gate(&runner_a, "branch-a")?;
    let mut resume_a_gate = producer_gate(&authority, "branch-a-resume")?;
    let mut next_a_gate = producer_gate(&authority, "branch-a")?;
    let mut progress_b_gate = producer_gate(&runner_b, "branch-b-progress")?;
    let mut finish_b_gate = producer_gate(&runner_b, "branch-b")?;

    let a = create_branch(
        &authority,
        base,
        "branch-a",
        &["--secret", SITE, "--recovery", "restart_from_acknowledged"],
    )?;
    let b = create_branch(&authority, base, "branch-b", &["--pin", &runner_b.id])?;
    let a_source = workspace(&runner_a, a);
    let b_source = workspace(&runner_b, b);
    wait_for(&a_source.join("answer.bin"), "A's pre-recovery write")?;
    wait_for(&b_source.join("answer.bin"), "B's initial write")?;
    assert_eq!(
        fs::read(a_source.join("answer.bin"))?,
        b"a-before-recovery\n"
    );
    assert_eq!(fs::read(b_source.join("answer.bin"))?, b"b-before-outage\n");
    let journal = Journal::open(&authority.state().join("managed").join(FILE_NAME))?;
    let initial_a = branch_attempt(&journal, a, &runner_a, base).await?;
    let initial_b = branch_attempt(&journal, b, &runner_b, base).await?;
    let stale = cut_branch(&authority, &journal, initial_a, base, "before-loss").await?;

    // This write is deliberately after the cut. It must stay on the lost runner.
    fs::write(a_source.join("answer.bin"), b"unprotected local edit\n")?;
    provision(&authority)?;
    let a_target = env.work(&a.to_string());
    assert!(!a_target.exists());
    runner_a.kill()?;
    assert!(runner_a.daemon_pid().is_none());
    progress_b_gate.write_all(b"release\n")?;
    wait_for(
        &runner_b.state().join("branch-b-progress"),
        "B's progress after A's worker died",
    )?;
    assert_eq!(
        branch_attempt(&journal, b, &runner_b, base).await?,
        initial_b
    );
    // Let the orphaned fixture exit without publishing any further work.
    first_a_gate.write_all(b"release\n")?;

    resume_a_gate.write_all(b"release\n")?;
    let recovered = branch_attempt(&journal, a, &authority, stale.result()).await?;
    assert!(recovered.generation > initial_a.generation);
    let recovered_state = journal.job(a)?.ok_or("missing recovered A")?;
    assert_eq!(recovered_state.attempts.len(), 2);
    assert_eq!(
        recovered_state
            .attempt(initial_a.attempt)
            .ok_or("missing old attempt")?
            .status,
        AttemptStatus::Superseded {
            by: Some(recovered.generation)
        },
    );
    wait_for(
        &authority.state().join("branch-a-restored"),
        "A restoring its checkpoint",
    )?;
    assert_eq!(fs::read(a_target.join("answer.bin"))?, b"answer-a\n");
    assert_eq!(
        fs::read(a_source.join("answer.bin"))?,
        b"unprotected local edit\n"
    );
    assert_eq!(fs::read(b_source.join("answer.bin"))?, b"answer-b\n");
    assert_eq!(
        branch_attempt(&journal, b, &runner_b, base).await?,
        initial_b
    );
    let result_a = cut_branch(&authority, &journal, recovered, base, "after-restore").await?;
    let result_b = cut_branch(&authority, &journal, initial_b, base, "after-a-loss").await?;
    assert_eq!(
        journal
            .job(a)?
            .ok_or("missing recovered A")?
            .accepted_recovered_checkpoint_pair(recovered, result_b.result(), result_a.result()),
        Err(CheckpointPairError::WrongBase),
    );
    next_a_gate.write_all(b"release\n")?;
    finish_b_gate.write_all(b"release\n")?;
    for token in [recovered, initial_b] {
        wait_for_branch(&journal, token.job, Duration::from_secs(20), |state| {
            (state.job.generation == token.generation
                && state.attempt(token.attempt)?.status == AttemptStatus::Succeeded)
                .then_some(())
        })
        .await?;
    }

    runner_b.kill()?;
    verify_single_consumer(
        &env,
        &mut authority,
        base,
        &head,
        [result_a, result_b],
        &[stale],
        0,
    )
    .await
}

fn install_branching_harness(env: &Env) -> Fallible {
    install_git_harness(env)?;
    let script = fs::read_to_string(env.bin().join("codex"))?;
    let anchor = "case \"$prompt\" in";
    let branching = r#"case "$prompt" in
    branch-a)
        if [ -f answer.bin ]; then
            IFS= read -r release < "$FABRIC_HOME/f7-gate-branch-a-resume" || exit 1
            [ "$release" = release ] || exit 1
            [ "$(cat answer.bin)" = a-before-recovery ] || exit 1
            [ "$(git show :tracked.txt)" = index-a ] || exit 1
            [ "$(cat tracked.txt)" = worktree-a ] || exit 1
            printf 'answer-a\n' > answer.tmp && mv answer.tmp answer.bin || exit 1
            touch "$FABRIC_HOME/branch-a-restored" || exit 1
        else
            printf 'index-a\n' > tracked.txt && git add tracked.txt || exit 1
            printf 'worktree-a\n' > tracked.txt || exit 1
            printf 'a-before-recovery\n' > answer.tmp && mv answer.tmp answer.bin || exit 1
        fi
        ;;
    branch-b)
        printf 'index-b\n' > tracked.txt && git add tracked.txt || exit 1
        printf 'worktree-b\n' > tracked.txt || exit 1
        printf 'b-before-outage\n' > answer.tmp && mv answer.tmp answer.bin || exit 1
        IFS= read -r release < "$FABRIC_HOME/f7-gate-branch-b-progress" || exit 1
        [ "$release" = release ] || exit 1
        printf 'answer-b\n' > answer.tmp && mv answer.tmp answer.bin || exit 1
        touch "$FABRIC_HOME/branch-b-progress" || exit 1
        ;;
esac
case "$prompt" in
    branch-a|branch-b)
        IFS= read -r release < "$FABRIC_HOME/f7-gate-$prompt" || exit 1
        [ "$release" = release ] || exit 1
        exit 0
        ;;
esac
"#;
    assert!(script.contains(anchor));
    env.install(
        "codex",
        &script.replacen(anchor, &format!("{branching}{anchor}"), 1),
    )
}

fn create_branch(
    authority: &Node,
    base: SnapshotId,
    name: &str,
    policy: &[&str],
) -> Fallible<JobId> {
    let base = base.to_string();
    let mut args = vec![
        "managed",
        "create",
        "--snapshot",
        &base,
        "--goal",
        name,
        "--harness",
        "codex",
        "--disk-bytes",
        "1048576",
        "--operation-key",
        name,
    ];
    args.extend_from_slice(policy);
    Ok(authority
        .ok(&args)?
        .lines()
        .next()
        .ok_or("branch job missing")?
        .parse()?)
}

async fn wait_for_branch<T>(
    journal: &Journal,
    job: JobId,
    limit: Duration,
    ready: impl Fn(&ManagedState) -> Option<T>,
) -> Fallible<T> {
    let start = Instant::now();
    loop {
        let state = journal.job(job)?.ok_or("producer job missing")?;
        if let Some(value) = ready(&state) {
            return Ok(value);
        }
        if start.elapsed() > limit {
            return Err(
                format!("branch did not reach expected state after {limit:?}: {state:?}").into(),
            );
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn branch_attempt(
    journal: &Journal,
    job: JobId,
    runner: &Node,
    from: SnapshotId,
) -> Fallible<GrantToken> {
    let resource = ResourceRef::Node {
        node: runner.id.parse()?,
    };
    wait_for_branch(journal, job, Duration::from_mins(1), |state| {
        let attempt = state.attempts.last()?;
        (attempt.status == AttemptStatus::Running
            && attempt.resource == resource
            && attempt.initial_checkpoint == Some(from))
        .then_some(GrantToken {
            job,
            attempt: attempt.id,
            generation: attempt.generation,
        })
    })
    .await
}

async fn cut_branch(
    authority: &Node,
    journal: &Journal,
    token: GrantToken,
    base: SnapshotId,
    key: &str,
) -> Fallible<AcceptedCheckpointPair> {
    authority.ok(&[
        "managed",
        "checkpoint",
        &token.job.to_string(),
        "--operation-key",
        key,
    ])?;
    wait_for_branch(journal, token.job, Duration::from_secs(20), |state| {
        let result = state.checkpoints.iter().find_map(|checkpoint| {
            (checkpoint.attempt == token.attempt && checkpoint.generation == token.generation)
                .then_some(checkpoint.ack.as_ref()?.snapshot)
        })?;
        state
            .accepted_recovered_checkpoint_pair(token, base, result)
            .ok()
    })
    .await
}

async fn verify_single_consumer(
    env: &Env,
    node: &mut Node,
    base: SnapshotId,
    head: &str,
    [a, b]: [AcceptedCheckpointPair; 2],
    stale: &[AcceptedCheckpointPair],
    bystanders: usize,
) -> Fallible {
    let client = Client::new(node.state().join("fabric.sock"));
    // Change the producer's checkout after acceptance. C must read the cut.
    fs::write(
        env.work(&a.token().job.to_string()).join("tracked.txt"),
        b"dirty replacement",
    )?;
    let authority_id = node.id.clone();
    let plan = [
        "--operation-key",
        "owner-git-consumer",
        "--base",
        &base.to_string(),
        "--child-a",
        &a.token().job.to_string(),
        "--child-b",
        &b.token().job.to_string(),
        "--disk-bytes",
        "1048576",
        "--goal",
        "consume-git",
        "--harness",
        "codex",
        "--pin",
        &authority_id,
    ];
    node.ok(&[&["managed", "consumer-plan"], plan.as_slice()].concat())?;
    let previous = 2 + bystanders;
    assert_eq!(client.managed_list(|_| {}).await?.jobs.len(), previous);
    for &stale in stale {
        let other = if stale.token().job == a.token().job {
            b
        } else {
            a
        };
        let inputs = [
            "--input-a",
            &input_arg(stale),
            "--input-b",
            &input_arg(other),
        ];
        let refusal =
            node.fails(&[&["managed", "consumer-admit"], plan.as_slice(), &inputs].concat())?;
        assert!(
            refusal.contains("not the current successful primary attempt"),
            "{refusal}"
        );
        assert_eq!(client.managed_list(|_| {}).await?.jobs.len(), previous);
    }
    let admit = |a: AcceptedCheckpointPair, b: AcceptedCheckpointPair| -> Fallible<JobId> {
        let inputs = ["--input-a", &input_arg(a), "--input-b", &input_arg(b)];
        let created =
            node.ok(&[&["managed", "consumer-admit"], plan.as_slice(), &inputs].concat())?;
        Ok(created
            .lines()
            .next()
            .ok_or("missing Git consumer job")?
            .parse()?)
    };
    let job = admit(a, b)?;
    let root = env.work(&job.to_string());
    wait_for(&root.join("combined.bin"), "C reading both Git inputs")?;
    wait_for_success(node, &client, job).await?;
    check_consumer(&root, base, head, a, b)?;
    let provenance = check_inspection(node, &client, job, base, a, b).await?;

    node.kill()?;
    node.start(None)?;
    let inputs = ["--input-a", &input_arg(b), "--input-b", &input_arg(a)];
    let replay = node.ok(&[&["managed", "consumer-admit"], plan.as_slice(), &inputs].concat())?;
    assert_eq!(
        replay
            .lines()
            .next()
            .ok_or("missing Git replay job")?
            .parse::<JobId>()?,
        job
    );
    assert_eq!(
        check_inspection(node, &client, job, base, a, b).await?,
        provenance
    );
    let jobs = client.managed_list(|_| {}).await?.jobs;
    assert_eq!(jobs.len(), previous + 1);
    let consumer = jobs
        .iter()
        .find(|state| state.job == job)
        .ok_or("missing Git consumer")?;
    assert_eq!(consumer.attempts.len(), 1);
    assert_eq!(consumer.attempts[0].status, "succeeded");
    assert_eq!(fs::read(env.root.join("base/tracked.txt"))?, b"base");
    Ok(())
}

mod speculation;
