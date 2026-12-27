//! One approved batch, three local nodes and a scripted Codex harness.
use std::fs;
use std::io::Write;
use std::sync::Arc;
use std::time::{Duration, Instant};

use fabric_client::Client;
use fabric_core::id::{JobId, SnapshotId};
use fabric_core::managed::launch::{Report, ReportAnswer, ReportRefusal};
use fabric_core::managed::{Generation, GrantToken, Observation};
use fabric_net::identity::NodeIdentity;
use fabric_net::peers::Peers;
use fabric_net::rpc::Session;
use fabric_net::tcp::TcpTlsTransport;
use fabric_net::transport::Transport;
use fabric_net::wire::VersionText;

use super::{checkpoint, kill_primary, mixed_pool, project_cli, verify};
use crate::checkpoint_producers::producer_gate;
use crate::partition::workspace;
use crate::world::{Env, Fallible, Node, wait_for};

fn install(env: &Env) -> Fallible {
    env.install_fake_codex()?;
    fs::rename(env.bin().join("codex"), env.bin().join("fixture-codex"))?;
    env.install(
        "codex",
        r#"#!/bin/sh
set -eu
if [ "$1" = exec ] && [ "$2" = --sandbox ]; then
    cat >/dev/null
    while [ "$1" != --output-last-message ]; do shift; done
    echo '{"goals":["part0","part1","part2","part3","part4","part5","part6","part7","part8","part9"]}' > "$2"
    exit 0
fi
if [ "$1" = exec ]; then
    for arg do goal=$arg; done
    # A job that started before is told so after its goal.
    goal=$(printf '%s\n' "$goal" | head -n 1)
    case "$FABRIC_HOME/$goal" in
        */authority/part[0-8])
            if [ "$goal" = part0 ]; then
                touch "$FABRIC_HOME/ready"
                IFS= read -r release < "$FABRIC_HOME/f7-gate-local"
            fi
            echo "$goal" > "$goal.txt" ;;
        */burst/part9)
            echo first > part9.txt
            touch "$FABRIC_HOME/ready"
            IFS= read -r release < "$FABRIC_HOME/f7-gate-primary"
            exit 0 ;;
        */spare/part9)
            [ "$(cat part9.txt)" = second ] && [ ! -e after-cut ] || exit 1
            IFS= read -r release < "$FABRIC_HOME/f7-gate-replacement"
            echo recovered > part9.txt
            touch "$FABRIC_HOME/restored" ;;
        *) exit 1 ;;
    esac
    export FAKE_CODEX_BURST_DELAY=0
fi
exec fixture-codex "$@"
"#,
    )
}

// Replay an older snapshot as final output over the same authenticated
// node link, after the replacement has already succeeded.
async fn late_output(
    authority: &Node,
    runner: &Node,
    token: GrantToken,
    snapshot: SnapshotId,
    replacement: Generation,
) -> Fallible {
    let identity = NodeIdentity::load(&runner.state().join("node.key"))?;
    let transport = TcpTlsTransport::bind(
        &identity,
        Peers::open(runner.state().join("peers"))?,
        ([127, 0, 0, 1], 0).into(),
    )?;
    let link = transport
        .connect(authority.id.parse()?, authority.addr().parse()?)
        .await?;
    let deadline = Duration::from_secs(10);
    let session = Session::connect(
        Arc::from(link),
        identity.node_id(),
        VersionText::new("e2e")?,
        deadline,
    )
    .await?;
    let report = Report {
        token,
        observation: Observation::Captured {
            attempt: token.attempt,
            generation: token.generation,
            snapshot,
            cut: token.output_digest(snapshot),
        },
    };
    assert_eq!(
        session.report(report, deadline).await?,
        ReportAnswer::Refused {
            reason: ReportRefusal::Superseded {
                by: Some(replacement)
            },
        }
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ten_goals_recover_the_latest_cut_and_reject_late_output() -> Fallible {
    let env = Env::new()?;
    install(&env)?;
    let (mut authority, runner, spare) = mixed_pool(&env)?;
    let mut local = producer_gate(&authority, "local")?;
    let mut primary = producer_gate(&runner, "primary")?;
    let mut replacement = producer_gate(&spare, "replacement")?;
    authority.start(None)?;
    let cli = |args: &[&str]| project_cli(&env, &authority, args);
    let plan = cli(&[
        "run",
        "--agents",
        "10",
        "--model",
        "local",
        "--capsule-last",
        &runner.id,
        "--capsule-model",
        "cloud",
        "--replay-safe",
        "--json",
        "--",
        "Write ten parts",
    ])?;
    let approve = [
        "run",
        "--approve",
        plan["digest"].as_str().ok_or("plan")?,
        "--json",
    ];
    let submitted = cli(&approve)?;
    let batch = submitted["batch"].as_str().ok_or("batch")?;
    let jobs: [String; 10] = serde_json::from_value(submitted["jobs"].clone())?;
    let local_job: JobId = jobs[0].parse()?;
    let job: JobId = jobs[9].parse()?;
    for node in [&authority, &runner] {
        wait_for(&node.state().join("ready"), node.name)?;
    }
    let first = checkpoint(&authority, &runner, job, 1).await?;
    fs::write(workspace(&runner, job).join("part9.txt"), "second\n")?;
    let second = checkpoint(&authority, &runner, job, 2).await?;
    assert_ne!(first, second);
    kill_primary(&runner, job, &mut primary)?;
    local.write_all(b"release\n")?;

    let client = Client::new(authority.state().join("fabric.sock"));
    let start = Instant::now();
    loop {
        let status = client.managed_status(local_job, |_| {}).await?;
        if status.attempts.len() == 1 && status.attempts[0].status == "succeeded" {
            break;
        }
        if start.elapsed() > Duration::from_secs(30) {
            return Err(format!("local job did not finish: {status:?}").into());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    // Even if recovery is quick, the spare cannot finish ahead of the local job.
    replacement.write_all(b"release\n")?;
    verify(
        &client,
        &authority,
        &runner,
        &spare,
        &[job, local_job],
        second,
    )
    .await?;
    let outcome = cli(&["ps", batch, "--watch", "--json"])?;
    assert_eq!(outcome["succeeded"], 10, "{outcome}");
    assert_eq!(outcome["jobs"], submitted["jobs"]);
    let status = client.managed_status(job, |_| {}).await?;
    let [old, new] = status.attempts.as_slice() else {
        return Err(format!("unexpected attempts: {status:?}").into());
    };
    assert_eq!(new.generation.get(), old.generation.get() + 1);
    let diff = cli(&["diff", batch, "--json"])?;
    for (i, id) in jobs.iter().enumerate() {
        let row = &diff["alternatives"][i];
        assert_eq!(row["job"], *id);
        assert_eq!(
            row["changes"].as_array().ok_or("changes")?.len(),
            1,
            "{row}"
        );
        assert_eq!(row["changes"][0]["path"], format!("part{i}.txt"));
        let expected = if i == 9 {
            "recovered\n".to_owned()
        } else {
            format!("part{i}\n")
        };
        assert_eq!(row["changes"][0]["edit"]["added"], expected, "{row}");
    }
    let token = GrantToken {
        job,
        attempt: old.attempt,
        generation: old.generation,
    };
    late_output(&authority, &runner, token, first, new.generation).await?;
    assert_eq!(cli(&["diff", batch, "--json"])?, diff);
    assert_eq!(cli(&approve)?, submitted);
    Ok(())
}
