//! The owner CLI admits real Git checkpoint producers into one consumer job.

use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

use fabric_client::Client;
use fabric_client::api::SystemPath;
use fabric_core::id::{JobId, SnapshotId};
use fabric_core::managed::AcceptedCheckpointPair;

use crate::checkpoint_inputs::{check_provenance, init_git_source};
use crate::checkpoint_producers::{install_checkpoint_harness, produce};
use crate::world::{Env, Fallible, Node, Wire, wait_for};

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

#[tokio::test(flavor = "multi_thread")]
async fn e2e_owner_cli_runs_one_git_consumer_from_two_live_checkpoint_producers() -> Fallible {
    let env = Env::new()?;
    install_git_harness(&env)?;
    let source = env.root.join("base");
    fs::create_dir(&source)?;
    let head = init_git_source(&source)?;
    let mut node = Node::new(&env, "a", Wire::TcpTls)?;
    node.start(None)?;
    let client = Client::new(node.state().join("fabric.sock"));
    let base = client
        .managed_import(
            SystemPath::parse(source.to_str().ok_or("non-UTF-8 base")?)?,
            Vec::new(),
            |_| {},
        )
        .await?
        .snapshot;
    let a = produce(&env, &node, &client, base, "a", b"answer-a\n").await?;
    let b = produce(&env, &node, &client, base, "b", b"answer-b\n").await?;

    // Change the producer's checkout after acceptance. C must read the cut.
    fs::write(
        env.work(&a.token().job.to_string()).join("tracked.txt"),
        b"dirty replacement",
    )?;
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
    ];
    node.ok(&[&["managed", "consumer-plan"], plan.as_slice()].concat())?;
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
    wait_for_success(&node, &client, job).await?;
    check_consumer(&root, base, &head, a, b)?;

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
    let jobs = client.managed_list(|_| {}).await?.jobs;
    assert_eq!(jobs.len(), 3);
    let consumer = jobs
        .iter()
        .find(|state| state.job == job)
        .ok_or("missing Git consumer")?;
    assert_eq!(consumer.attempts.len(), 1);
    assert_eq!(consumer.attempts[0].status, "succeeded");
    assert_eq!(fs::read(source.join("tracked.txt"))?, b"base");
    Ok(())
}
