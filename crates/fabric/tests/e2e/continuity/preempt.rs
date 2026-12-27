//! Exercise the actual single-slot journal guard and native session restore.
use std::fs;
use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt as _;

use fabric_client::Client;
use fabric_core::id::JobId;

use super::until;
use crate::world::{Env, Fallible, Node, Wire, pair, wait_for};

fn fixture(env: &Env) -> Fallible {
    env.install_fake_codex()?;
    let script = fs::read_to_string(env.bin().join("codex"))?;
    let initial = r#"dir="$HOME/.codex/sessions/2026/10/21""#;
    let hold = r#"[ -z "$FAKE_CODEX_HOLD" ]"#;
    assert!(script.contains(initial) && script.contains(hold));
    let script = script.replacen(
        initial,
        &format!(
            r#"if [ "$prompt" = urgent ]; then thread=019f233e-bb33-7342-85fa-f2d33b14368b; fi
if [ "$prompt" = older ]; then thread=019f233e-bb33-7342-85fa-f2d33b14368c; fi
{initial}"#
        ),
        1,
    );
    let phases = r#"if [ -n "$resume" ]; then
  [ "$(cat proof)" = original ] || exit 11
  [ "$(cat "$HOME/codex-recalled")" = batch ] || exit 12
  [ -f "$HOME/urgent-finished" ] || exit 13
  touch "$HOME/resumed" || exit 14
elif [ "$prompt" = batch ]; then
  echo original > proof || exit 15
  echo "$$" > "$HOME/source-pid"
  echo "$file" > "$HOME/source-session"
  if [ -f "$HOME/keep-writer" ]; then exec 3>>"$file"; fi
  touch "$HOME/ready" || exit 16
  if [ -f "$HOME/report-idle" ]; then
    for i in 0 1 2 3 4; do
      echo '{"type":"fabric.activity","state":"idle","background":0,"quiescent":true}'
      if [ "$i" != 4 ]; then sleep 4; fi
    done
  fi
  exec sleep 3600
elif [ "$prompt" = older ]; then
  [ -f "$HOME/resumed" ] || exit 19
  touch "$HOME/older" || exit 20
elif [ "$prompt" = urgent ]; then
  [ ! -f proof ] || exit 17
  until [ -f "$HOME/release" ]; do sleep 0.1; done
  touch "$HOME/urgent-finished" || exit 18
fi
"#;
    env.install(
        "codex",
        &script.replacen(hold, &format!("{phases}{hold}"), 1),
    )
}

fn submit(authority: &Node, runner: &Node, name: &str, exports: bool) -> Fallible<JobId> {
    let mut args = vec![
        "managed",
        "create",
        "--empty",
        "--harness",
        "codex",
        "--goal",
        name,
        "--pin",
        &runner.id,
        "--operation-key",
        name,
        "--drain-budget",
        "20000",
    ];
    if exports {
        args.extend(["--export", "proof"]);
    }
    let job = authority.ok(&args)?;
    Ok(job.lines().next().ok_or("missing job")?.parse()?)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e2e_owner_yields_a_slot_to_one_urgent_job_and_resumes() -> Fallible {
    scenario(Case::Yield).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e2e_owner_yields_nothing_with_a_declared_export() -> Fallible {
    scenario(Case::Export).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e2e_failed_native_capture_keeps_the_source_pid_and_session_live() -> Fallible {
    scenario(Case::Writer).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e2e_cordoned_runner_refuses_preemption_before_holding_the_source() -> Fallible {
    scenario(Case::Cordon).await
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Case {
    Cordon,
    Yield,
    Quiet,
    Export,
    Writer,
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "real time idle window and Python 3 required"]
async fn e2e_quiet_wrapper_yields_one_slot_and_restores_the_native_session() -> Fallible {
    scenario(Case::Quiet).await
}

fn request_idle_yield(authority: &Node, args: &[&str], generation: u64) -> Fallible {
    use std::path::Path;
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts");
    let bin = Path::new(env!("CARGO_BIN_EXE_fabric"))
        .parent()
        .ok_or("missing Fabric binary directory")?;
    let mut path = vec![bin.to_path_buf()];
    path.extend(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    ));
    let output = std::process::Command::new("python3")
        .arg("-B")
        .arg(root.join("fleet_activity.py"))
        .args([
            "--job",
            args[2],
            "--attempt",
            args[4],
            "--generation",
            &generation.to_string(),
            "--preempt-for",
            args[6],
            "--trust-runner",
            "--replay-safe",
            "--samples",
            "20",
            "--idle-ms",
            "15000",
        ])
        .env_remove("FABRIC_IN_JOB")
        .env("FABRIC_HOME", authority.state())
        .env("PATH", std::env::join_paths(path)?)
        .output()?;
    assert!(output.status.success(), "{output:?}");
    let report: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(report["preemption"], "requested");
    assert!(
        report["observed_idle_streak_ms"]
            .as_u64()
            .ok_or("missing idle streak")?
            >= 15000
    );
    Ok(())
}

fn configure(authority: &Node, runner: &Node) -> Fallible {
    let mut cfg = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(authority.state().join("authority.toml"))?;
    writeln!(cfg, "[runner_slots]\n\"{}\" = 1", runner.id)?;
    writeln!(
        cfg,
        "[runner_resources.{}]\ncpu_millis=1000\nmemory_mib=512\ngpus=1\ndisk_bytes=4294967296",
        runner.id
    )?;
    writeln!(
        cfg,
        "[workload_resources.default]\ncpu_millis=1000\nmemory_mib=512\ngpus=1"
    )?;
    Ok(())
}

fn reject_invalid_inputs(authority: &Node, args: &[&str; 9]) -> Fallible {
    let batch_text = args[2];
    assert!(!authority.run(&args[..7])?.status.success());
    let mut wrong = *args;
    wrong[6] = batch_text;
    assert!(!authority.run(&wrong)?.status.success());
    let mut stale = *args;
    stale[4] = "01JABCDEFGHJKMNPQRSTVWXYZ3";
    let text = authority.fails(&stale)?;
    assert!(text.contains("named primary attempt"), "{text}");
    assert!(
        authority
            .fails(&[
                "managed",
                "continue",
                batch_text,
                "--operation-key",
                "preempt-v1:forged"
            ])?
            .contains("reserved")
    );
    Ok(())
}

async fn scenario(case: Case) -> Fallible {
    let exports = case == Case::Export;
    let env = Env::new()?;
    fixture(&env)?;
    let mut authority = Node::new(&env, "owner", Wire::TcpTls)?;
    let mut runner = Node::new(&env, "worker", Wire::TcpTls)?;
    let home = env.root.join("worker-home");
    fs::create_dir(&home)?;
    if case == Case::Writer {
        fs::write(home.join("keep-writer"), "yes")?;
    }
    if case == Case::Quiet {
        fs::write(home.join("report-idle"), "yes")?;
        runner.daemon_env("FABRIC_ACTIVITY_HINTS", "1".into());
    }
    runner.daemon_env("HOME", home.clone().into_os_string());
    runner.start(None)?;
    configure(&authority, &runner)?;
    authority.start(None)?;
    pair(&authority, &runner)?;
    let client = Client::new(authority.state().join("fabric.sock"));
    let batch = submit(&authority, &runner, "batch", exports)?;
    wait_for(&home.join("ready"), "first session")?;
    let before = until(&authority, &client, batch, "batch running", |i| {
        i.job
            .attempts
            .first()
            .is_some_and(|a| a.status == "running")
    })
    .await?;
    // An older pinned create must not take the freed slot before the
    // beneficiary or the batch regrant.
    let older = submit(&authority, &runner, "older", false)?;
    let urgent = submit(&authority, &runner, "urgent", false)?;
    let from = before.job.attempts[0].attempt;
    let batch_text = batch.to_string();
    let from_text = from.to_string();
    let urgent_text = urgent.to_string();
    let args = [
        "managed",
        "preempt",
        &batch_text,
        "--attempt",
        &from_text,
        "--urgent",
        &urgent_text,
        "--replay-safe",
        "--json",
    ];
    reject_invalid_inputs(&authority, &args)?;
    assert!(
        client
            .managed_status(urgent, |_| {})
            .await?
            .attempts
            .is_empty()
    );
    if exports || case == Case::Cordon {
        if case == Case::Cordon {
            authority.ok(&["managed", "drain", &runner.id])?;
        }
        let text = authority.fails(&args)?;
        let expected = if exports { "export" } else { "draining" };
        assert!(text.contains(expected), "{text}");
        let unchanged = client.managed_inspect(batch, |_| {}).await?;
        assert_eq!(unchanged.job.attempts[0].status, "running");
        assert!(unchanged.continuations.is_empty());
        return Ok(());
    }
    if case == Case::Writer {
        return verify_rollback(&authority, &client, &home, batch, urgent, &args).await;
    }
    if case == Case::Quiet {
        request_idle_yield(&authority, &args, before.job.generation.get())?;
    }
    let accepted = authority.run(&args)?;
    assert!(
        accepted.status.success() && accepted.stderr.is_empty(),
        "{accepted:?}"
    );
    let first: serde_json::Value = serde_json::from_slice(&accepted.stdout)?;
    verify(&authority, &client, &home, batch, urgent, &args, &first).await?;
    until(&authority, &client, older, "older create unblocked", |i| {
        !i.job.attempts.is_empty()
    })
    .await?;
    wait_for(&home.join("older"), "older create after regrant")?;
    Ok(())
}

async fn verify_rollback(
    authority: &Node,
    client: &Client,
    home: &std::path::Path,
    batch: JobId,
    urgent: JobId,
    args: &[&str],
) -> Fallible {
    let pid = fs::read_to_string(home.join("source-pid"))?;
    let session = fs::read_to_string(home.join("source-session"))?;
    let original = fs::read(session.trim())?;
    let attempt = client.managed_inspect(batch, |_| {}).await?.job.attempts[0].attempt;
    authority.ok(args)?;
    super::until_report(authority, client, batch, "capture refusal", |r| {
        r.operations
            .iter()
            .any(|op| op.operation_key.starts_with("preempt-v1:") && op.status == "failed")
    })
    .await?;
    let process = std::process::Command::new("ps")
        .args(["-p", pid.trim(), "-o", "stat=,comm="])
        .output()?;
    let status = String::from_utf8(process.stdout)?;
    assert!(
        process.status.success() && status.contains("sleep"),
        "{status}"
    );
    assert!(!status.trim_start().starts_with(['T', 'Z']), "{status}");
    assert_eq!(fs::read(session.trim())?, original);
    let source = client.managed_inspect(batch, |_| {}).await?;
    assert_eq!(source.job.attempts.len(), 1);
    assert_eq!(source.job.attempts[0].attempt, attempt);
    assert_eq!(source.job.attempts[0].status, "running");
    assert!(
        client
            .managed_status(urgent, |_| {})
            .await?
            .attempts
            .is_empty()
    );
    Ok(())
}

async fn verify(
    authority: &Node,
    client: &Client,
    home: &std::path::Path,
    batch: JobId,
    urgent: JobId,
    args: &[&str],
    first: &serde_json::Value,
) -> Fallible {
    let from = client.managed_inspect(batch, |_| {}).await?.job.attempts[0].attempt;
    until(authority, client, urgent, "urgent running", |i| {
        i.job
            .attempts
            .first()
            .is_some_and(|a| a.status == "running")
    })
    .await?;
    let cut = client.managed_inspect(batch, |_| {}).await?;
    assert_eq!(cut.job.attempts.len(), 1);
    assert_eq!(cut.job.attempts[0].status, "checkpointed");
    let snapshot = cut.job.attempts[0].snapshot.ok_or("missing checkpoint")?;
    assert!(!home.join("resumed").exists());
    fs::write(home.join("release"), "go")?;
    until(authority, client, urgent, "urgent complete", |i| {
        i.job.attempts[0].status == "succeeded"
    })
    .await?;
    let after = until(authority, client, batch, "batch resumed", |i| {
        i.job
            .attempts
            .last()
            .is_some_and(|a| a.status == "succeeded")
    })
    .await?;
    assert!(home.join("resumed").is_file());
    assert_eq!(after.job.attempts.len(), 2);
    assert_eq!(after.job.attempts[1].initial_checkpoint, Some(snapshot));
    assert_eq!(after.continuations[0].from, from);
    assert_eq!(after.continuations[0].achieved, "native_session");
    let replay: serde_json::Value = serde_json::from_str(&authority.ok(args)?)?;
    assert!(first["operation"]["operation"].is_string());
    assert_eq!(
        first["operation"]["operation"],
        replay["operation"]["operation"]
    );
    assert_eq!(replay["operation"]["replayed"], true, "{replay}");
    Ok(())
}
