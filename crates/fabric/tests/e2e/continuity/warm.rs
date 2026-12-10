//! A complete planned handoff. The source and destination are already up,
//! with separate homes and jobs. Only the model is scripted.

use std::fs;
use std::io::Write as _;
use std::path::Path;
use std::time::{Duration, Instant};

use fabric_client::Client;
use fabric_core::id::JobId;
use serde_json::json;

use super::{WITHIN, runs, until};
use crate::world::{Env, Fallible, Node, WARM_GUARD, Wire, pair, wait_for};

/// Measure the first time the destination tree has the exact bytes,
/// then the first time the destination harness has read those bytes.
/// The script writes outside the workspace, so a checkpoint cannot
/// satisfy both checks by copying the source file.
fn observe(
    start: Instant,
    input: &Path,
    response: &Path,
    expected: &[u8],
) -> Fallible<(u128, u128)> {
    let mut ready = None;
    loop {
        if ready.is_none() && fs::read(input).is_ok_and(|b| b == expected) {
            ready = Some(start.elapsed().as_micros());
        }
        if let Some(restored) = ready
            && fs::read(response).is_ok_and(|b| b == expected)
        {
            return Ok((restored, start.elapsed().as_micros()));
        }
        if start.elapsed() > WITHIN {
            return Err(format!("handoff timed out, restore observation in us: {ready:?}").into());
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn create(source: &Node, index: u8) -> Fallible<JobId> {
    let made = source.ok(&[
        "managed",
        "create",
        "--empty",
        "--goal",
        "carry the challenge",
        "--harness",
        "codex",
        "--pin",
        &source.id,
        "--drain-budget",
        "1000",
        "--operation-key",
        &format!("create-{index}"),
    ])?;
    Ok(made.lines().next().ok_or("missing job")?.parse()?)
}

async fn trial(
    source: &Node,
    dest: &Node,
    client: &Client,
    homes: &[std::path::PathBuf; 2],
    index: u8,
) -> Fallible {
    let job = create(source, index)?;
    let id = job.to_string();
    let first = until(source, client, job, "running", |i| {
        i.job
            .attempts
            .first()
            .is_some_and(|a| a.status == "running")
    })
    .await?;
    let old = first.job.attempts[0].attempt;
    let held = homes[0].join("codex-initial-held");
    wait_for(&held, "source turn")?;
    fs::remove_file(held)?;
    let input = |home: &Path| home.join("fabric/jobs").join(&id).join("work/challenge");
    let response = homes[1].join("observed");
    let bytes = vec![index; 64 * 1024];
    fs::write(input(&homes[0]), &bytes)?;
    let target = input(&homes[1]);
    assert!(!target.exists() && !response.exists());

    let start = Instant::now();
    source.ok(&[
        "managed",
        "continue",
        &id,
        "--pin",
        &dest.id,
        "--operation-key",
        &format!("continue-{index}"),
    ])?;
    let ack = start.elapsed().as_micros();
    let (restored, executed) = observe(start, &target, &response, &bytes)?;
    let after = until(source, client, job, "continued", |i| {
        i.continuations.first().is_some_and(|c| {
            i.job
                .attempts
                .iter()
                .any(|a| a.attempt == c.attempt && a.status == "running")
        })
    })
    .await?;
    let confirmed = start.elapsed().as_micros();
    let c = &after.continuations[0];
    assert_eq!(after.continuations.len(), 1);
    assert_eq!(after.job.attempts.len(), 2);
    assert_eq!(c.from, old);
    assert_ne!(c.attempt, old);
    assert_eq!(c.achieved, "new_native_session_with_package");
    assert_eq!(c.package.as_deref().ok_or("missing package")?.len(), 64);
    assert!(
        after
            .job
            .attempts
            .iter()
            .any(|a| a.attempt == old && a.status == "checkpointed")
    );
    let chosen = after
        .placements
        .last()
        .and_then(|p| p.chosen)
        .ok_or("no target")?;
    assert_eq!(chosen.to_string(), dest.id);
    assert_eq!(runs(source, &old.to_string()), 0);
    assert_eq!(runs(dest, &c.attempt.to_string()), 1);
    source.ok(&[
        "managed",
        "cancel",
        &id,
        "--operation-key",
        &format!("cancel-{index}"),
    ])?;
    until(source, client, job, "released", |_| {
        runs(dest, &c.attempt.to_string()) == 0
    })
    .await?;
    fs::remove_file(response)?;
    writeln!(
        std::io::stdout().lock(),
        "WARM_MOVE {}",
        json!({
            "trial": index, "input_bytes": bytes.len(), "cli_return_us": ack,
            "restored_us": restored, "executed_us": executed, "confirmed_us": confirmed,
        })
    )?;
    Ok(())
}

#[tokio::test]
#[ignore = "twenty measured handoffs on paired daemons"]
async fn warm_managed_handoff() -> Fallible {
    let env = Env::new()?;
    // On macOS the fixture PATH omits /usr/sbin. Keep the executor's
    // workspace writer scan active as well as the Codex rollout guard.
    let lsof = fabric_harness::codex::Codex::lsof().ok_or("lsof is required")?;
    std::os::unix::fs::symlink(lsof, env.bin().join("lsof"))?;
    env.install_fake_codex()?;
    fs::rename(env.bin().join("codex"), env.bin().join("scripted-codex"))?;
    env.install(
        "codex",
        &format!(
            "#!/bin/sh\n{WARM_GUARD}\
         if [ \"$1\" = exec ] && [ -f challenge ]; then\n\
           cat challenge > \"$HOME/observed\" || exit 1\n\
         fi\n\
         exec scripted-codex \"$@\"\n"
        ),
    )?;
    let homes = [env.root.join("source-home"), env.root.join("dest-home")];
    let mut a = Node::new(&env, "source", Wire::TcpTls)?;
    let mut b = Node::new(&env, "dest", Wire::TcpTls)?;
    a.daemon_env("FAKE_CODEX_HOLD_INITIAL", "1".into());
    b.daemon_env("FAKE_CODEX_HOLD", "1".into());
    for (node, home) in [&mut a, &mut b].into_iter().zip(&homes) {
        fs::create_dir_all(home)?;
        node.daemon_env("HOME", home.clone().into_os_string());
        node.start(None)?;
    }
    pair(&a, &b)?;
    let client = Client::new(a.state().join("fabric.sock"));
    for index in 1..=20 {
        trial(&a, &b, &client, &homes, index).await?;
        // The standalone fake reports one fixed thread UUID. Keep the next
        // job independent, without reusing the previous trial's transcript.
        for home in &homes {
            let sessions = home.join(".codex/sessions");
            if sessions.exists() {
                fs::rename(sessions, home.join(format!("archived-{index}")))?;
            }
        }
    }
    Ok(())
}
