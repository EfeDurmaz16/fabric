//! The private edit holds the only steady slot until the approved edit is running.
use std::fs;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::{install_mixed_harness, mixed_pool, project_cli};
use crate::checkpoint_producers::producer_gate;
use crate::placement::write_authority_config;
use crate::world::{Env, Fallible, Node, wait_for};

#[test]
fn automatic_placement_bursts_only_the_eligible_last_goal() -> Fallible {
    run(["Write greetings", "Document greetings"], 1)
}

#[test]
fn automatic_placement_bursts_only_the_eligible_first_goal() -> Fallible {
    run(["Document greetings", "Write greetings"], 0)
}

fn run(goals: [&str; 2], eligible: usize) -> Fallible {
    let env = Env::new()?;
    install_mixed_harness(&env, goals, "local")?;
    let (mut authority, runner, spare) = mixed_pool(&env)?;
    write_authority_config(
        &authority,
        &format!("[runner_slots]\n\"{}\" = 1\n", authority.id),
    )?;
    writeln!(
        fs::OpenOptions::new()
            .append(true)
            .open(authority.state().join("capsule-pool.toml"))?,
        r#"[overflow]
primaries = ["{}"]
max_active_routes = 1
steady_wait_ms = 500
disk_bytes = 4294967296"#,
        runner.id
    )?;
    authority.start(None)?;

    let cli = |args: &[&str]| project_cli(&env, &authority, args);
    let original = cli(&[
        "run",
        "Improve greetings",
        "--agents",
        "2",
        "--model",
        "local",
        "--json",
    ])?;
    let plan = cli(&[
        "run",
        "--from-plan",
        original["digest"].as_str().ok_or("original plan")?,
        "--capsule-auto",
        &runner.id,
        "--eligible-goal",
        &(eligible + 1).to_string(),
        "--replay-safe",
        "--json",
    ])?;
    assert_eq!(plan["goals"], json!(goals));
    assert_eq!(plan["automatic"]["goal_indices"], json!([eligible]));
    assert_eq!(plan["automatic"]["max_starts"], 1);
    let batch = plan["batch"].as_str().ok_or("batch")?;
    let leases = authority.state().join("capsule-pool.leases");
    let receipt = leases.join(format!("{batch}.start"));
    let requests = runner.state().join("requests");
    assert_eq!(cli(&["ps", "--json"])?["jobs"], json!([]));
    assert!(!requests.exists() && !receipt.exists());

    let mut private_gate = producer_gate(&authority, "mixed")?;
    let mut public_gate = producer_gate(&runner, "mixed")?;
    let approve = [
        "run",
        "--approve",
        plan["digest"].as_str().ok_or("approval")?,
        "--json",
    ];
    let submitted = cli(&approve)?;
    assert_eq!(submitted["batch"], batch);
    let jobs = &submitted["jobs"];
    let public = jobs[eligible].as_str().ok_or("public job")?;
    for node in [&authority, &runner] {
        wait_for(&node.state().join("agent-ready"), node.name)
            .map_err(|e| format!("{e}\n{}", authority.log()))?;
    }
    // A process can reach its gate before the authority observes Running.
    // Keep both agents alive until that observation exists for both grants.
    wait_until_running(&env, &authority, batch)?;
    let reservation = fs::read(&receipt)?;
    assert_eq!(cli(&approve)?, submitted);
    private_gate.write_all(b"release\n")?;
    public_gate.write_all(b"release\n")?;
    let result = cli(&["ps", batch, "--watch", "--json"])?;
    assert_eq!(result["succeeded"], 2, "{result}");
    wait_for(
        &leases.join(format!("{}.{public}.released", runner.id)),
        "lease release",
    )?;
    assert!(runner.state().join("stopped").exists());

    assert_eq!(cli(&approve)?, submitted);
    assert_eq!(fs::read(receipt)?, reservation);
    assert_eq!(
        fs::read_to_string(requests)?,
        format!("{} {public}\n", runner.id)
    );
    assert!(!spare.state().join("requests").exists());
    let status = cli(&["ps", batch, "--json"])?;
    assert_eq!(&status["jobs"], jobs);
    assert_eq!(status["outcomes"][1 - eligible]["runner"], authority.id);
    let remote = &status["outcomes"][eligible];
    assert_eq!(remote["runner"], runner.id);
    assert_eq!(remote["cleanup"], "Released", "{status}");
    let reason = remote["route_reason"].as_str().ok_or("route reason")?;
    assert!(reason.contains("approved Capsule"), "{status}");
    assert!(remote["queue_ms"].is_u64(), "{status}");
    assert!(remote["active_ms"].is_u64(), "{status}");
    assert_eq!(remote.get("cost_usd"), Some(&Value::Null));
    review(&env, &authority, batch, jobs, eligible)
}

fn wait_until_running(env: &Env, authority: &Node, batch: &str) -> Fallible {
    let start = Instant::now();
    loop {
        let status = project_cli(env, authority, &["ps", batch, "--json"])?;
        if (0..2).all(|i| status["outcomes"][i]["state"] == "running") {
            return Ok(());
        }
        if start.elapsed() > Duration::from_secs(30) {
            return Err(format!("expected both jobs running: {status}").into());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn review(env: &Env, authority: &Node, batch: &str, jobs: &Value, eligible: usize) -> Fallible {
    let cli = |args: &[&str]| project_cli(env, authority, args);
    let diff = cli(&["diff", batch, "--json"])?;
    assert_eq!(diff["overlaps"], json!([]));
    for (index, path, added) in [
        (eligible, "README.md", "Document greetings\n"),
        (1 - eligible, "src/greet.txt", "Write greetings\n"),
    ] {
        let row = &diff["alternatives"][index];
        assert_eq!(row["job"], jobs[index]);
        assert!(row["input"]["result"].is_string(), "{row}");
        let changes = row["changes"].as_array().ok_or("changes")?;
        assert_eq!(changes.len(), 1, "{row}");
        assert_eq!(changes[0]["path"], path);
        assert_eq!(changes[0]["edit"]["added"], added);
    }

    fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(env.repo.join(".git/fabric-verify"))?
        .write_all(
            br#"test "$(cat src/greet.txt)" = "Write greetings" &&
test "$(cat README.md)" = "Document greetings"
"#,
        )?;
    let first = jobs[0].as_str().ok_or("first job")?;
    let second = jobs[1].as_str().ok_or("second job")?;
    let accept = ["accept", batch, "--job", first, "--job", second, "--json"];
    let preview = cli(&accept)?;
    let pending = preview["digest"].as_str().ok_or("preview digest")?;
    let checked = cli(&[&accept[..], &["--verify", pending]].concat())?;
    assert_eq!(checked["verification"]["status"], "passed");
    assert_eq!(
        fs::read_to_string(env.repo.join("src/greet.txt"))?,
        "hello, world\n"
    );
    assert_eq!(fs::read_to_string(env.repo.join("README.md"))?, "hello\n");
    let passed = checked["digest"].as_str().ok_or("checked digest")?;
    let applied = cli(&[&accept[..], &["--apply", passed]].concat())?;
    assert_eq!(applied["applied"], true);
    assert_eq!(
        fs::read_to_string(env.repo.join("src/greet.txt"))?,
        "Write greetings\n"
    );
    assert_eq!(
        fs::read_to_string(env.repo.join("README.md"))?,
        "Document greetings\n"
    );
    Ok(())
}
