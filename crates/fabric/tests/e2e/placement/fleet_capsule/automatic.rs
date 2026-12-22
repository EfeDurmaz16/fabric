//! The private edit holds the only steady slot until the approved edit is running.
use std::fs;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use super::{install_mixed_harness, mixed_pool, project_cli};
use crate::checkpoint_producers::producer_gate;
use crate::partition::workspace;
use crate::placement::write_authority_config;
use crate::world::{Env, Fallible, Node, wait_for};

#[tokio::test]
async fn automatic_placement_bursts_only_the_eligible_last_goal() -> Fallible {
    run(["Write greetings", "Document greetings"], 1, false).await
}

#[tokio::test]
async fn automatic_placement_bursts_only_the_eligible_first_goal() -> Fallible {
    run(["Document greetings", "Write greetings"], 0, false).await
}

#[tokio::test]
async fn automatic_placement_recovers_on_the_steady_runner_after_one_paid_start() -> Fallible {
    run(["Write greetings", "Document greetings"], 1, true).await
}

async fn recover(
    authority: &Node,
    runner: &Node,
    id: fabric_core::id::JobId,
    gate: &mut fs::File,
) -> Fallible {
    let cut = super::checkpoint(authority, runner, id, 1).await?;
    super::kill_primary(runner, id, gate)?;
    let client = fabric_client::Client::new(authority.state().join("fabric.sock"));
    let start = Instant::now();
    loop {
        let job = client.managed_status(id, |_| {}).await?;
        if let [old, new] = job.attempts.as_slice()
            && new.status == "succeeded"
        {
            assert_eq!(old.status, "superseded");
            assert_eq!(old.assigned_runner, Some(runner.id.parse()?));
            assert_eq!(new.assigned_runner, Some(authority.id.parse()?));
            assert_eq!(new.generation.get(), old.generation.get() + 1);
            assert_eq!(new.initial_checkpoint, Some(cut));
            assert!(authority.state().join("restored").exists());
            return Ok(());
        }
        if start.elapsed() > Duration::from_mins(1) {
            return Err(format!("recovery incomplete: {job:?}\n{}", authority.log()).into());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn run(goals: [&str; 2], eligible: usize, lose_primary: bool) -> Fallible {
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
    if eligible == 0 {
        writeln!(
            fs::OpenOptions::new()
                .append(true)
                .open(authority.state().join("capsule-pool.toml"))?,
            r#"forecast_file = "forecast.json""#
        )?;
        authority.daemon_env("FABRIC_LOG", "info".into());
    }
    authority.start(None)?;

    let cli = |args: &[&str]| project_cli(&env, &authority, args);
    let plan = preview(&env, &runner, goals, eligible, None, cli)?;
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
    if eligible == 0 {
        await_forecast_gate(&authority, batch, &requests, &receipt)?;
    }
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
    let private = jobs[1 - eligible].as_str().ok_or("private job")?;
    check_exports(&env, &authority, &runner, private, public)?;
    let reservation = fs::read(&receipt)?;
    assert_eq!(cli(&approve)?, submitted);
    private_gate.write_all(b"release\n")?;
    if lose_primary {
        recover(&authority, &runner, public.parse()?, &mut public_gate).await?;
    } else {
        public_gate.write_all(b"release\n")?;
    }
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
    assert_eq!(remote["cleanup"], "Released", "{status}");
    let reason = remote["route_reason"].as_str().ok_or("route reason")?;
    if lose_primary {
        assert_eq!(remote["runner"], authority.id);
        assert_eq!(reason, "Replacement after runner loss");
    } else {
        assert_eq!(remote["runner"], runner.id);
        assert!(reason.contains("approved Capsule"), "{status}");
    }
    assert!(remote["queue_ms"].is_u64(), "{status}");
    assert!(remote["active_ms"].is_u64(), "{status}");
    assert_eq!(remote.get("cost_usd"), Some(&Value::Null));
    review(&env, &authority, batch, jobs, eligible)
}

// The first goal's fixture mirrors scripts/fleet_forecast.py without a
// Python runtime. Missing observations must not spend the only lease. A
// matching refresh should wake the same job without another submission.
fn await_forecast_gate(
    authority: &Node,
    batch: &str,
    requests: &std::path::Path,
    receipt: &std::path::Path,
) -> Fallible {
    let start = Instant::now();
    while !authority.log().contains("missing_or_invalid") {
        if start.elapsed() > Duration::from_secs(30) {
            return Err(format!("expected forecast gate: {}", authority.log()).into());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(!requests.exists() && !receipt.exists());
    let forecast = json!({
        "schema": 1, "batch_id": batch, "goal_index": 1, "model": "local",
        "observed_at_ms": SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis(),
        "valid_for_ms": 60_000, "comparable": true, "min_savings_ms": 1_000,
        "trusted_slot_ms": 30_000, "private_remaining_ms": 30_000,
        "local_ms": [18_000, 19_000, 20_000], "cloud_ms": [9_000, 10_000, 11_000],
        "estimated_cost_microusd": 4_000, "max_estimated_capsule_microusd": 5_000
    });
    let mut tmp = tempfile::NamedTempFile::new_in(authority.state())?;
    tmp.write_all(&serde_json::to_vec(&forecast)?)?;
    tmp.persist(authority.state().join("forecast.json"))?;
    Ok(())
}

fn preview(
    env: &Env,
    runner: &Node,
    goals: [&str; 2],
    eligible: usize,
    policy: Option<&str>,
    cli: impl Fn(&[&str]) -> Fallible<Value>,
) -> Fallible<Value> {
    let original = cli(&[
        "run",
        "Improve greetings",
        "--agents",
        "2",
        "--model",
        "local",
        "--json",
    ])?;
    // Narrow an existing preview without calling the planner again. Exercise
    // both a pool-selected route and an explicit primary.
    let scope = crate::planner::scoped_inputs(env, eligible)?;
    let mut args = vec![
        "run",
        "--from-plan",
        original["digest"].as_str().ok_or("original plan")?,
        "--capsule-auto",
    ];
    if eligible == 1 {
        args.push(&runner.id);
    }
    let number = (eligible + 1).to_string();
    args.extend([
        "--eligible-goal",
        number.as_str(),
        "--replay-safe",
        "--json",
    ]);
    if let Some(name) = policy {
        args.extend(["--policy", name]);
    }
    let plan = cli(&args)?;
    assert_eq!(plan["automatic"]["primary"], runner.id);
    assert_eq!(plan["goals"], json!(goals));
    assert_eq!(plan["scope"], scope);
    assert_eq!(plan["automatic"]["goal_indices"], json!([eligible]));
    assert_eq!(plan["automatic"]["max_starts"], 1);
    Ok(plan)
}

// Probe the real workspaces before either agent exits. A sparse checkout
// would hide the canary from ls but still expose the original Git blob.
fn check_exports(
    env: &Env,
    authority: &Node,
    runner: &Node,
    private: &str,
    public: &str,
) -> Fallible {
    let git = |dir: &std::path::Path, args: &[&str]| {
        env.command("git", authority.state())
            .current_dir(dir)
            .args(args)
            .output()
    };
    let canary = git(&env.repo, &["rev-parse", "HEAD:package.json"])?;
    assert!(canary.status.success());
    let oid = String::from_utf8(canary.stdout)?;
    let lookup = ["cat-file", "-e", oid.trim()];
    assert!(git(&env.repo, &lookup)?.status.success());
    for (dir, allowed, forbidden) in [
        (env.work(private), "src/greet.txt", "README.md"),
        (
            workspace(runner, public.parse()?),
            "README.md",
            "src/greet.txt",
        ),
    ] {
        assert!(dir.join(allowed).is_file(), "{}", dir.display());
        assert!(!dir.join(forbidden).try_exists()?);
        assert!(!dir.join("package.json").try_exists()?);
        assert!(!git(&dir, &lookup)?.status.success(), "{}", dir.display());
    }
    Ok(())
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
    assert_ne!(
        diff["alternatives"][0]["base"],
        diff["alternatives"][1]["base"]
    );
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
            br#"test "$(cat package.json)" = '{"name": "fixture", "version": "1.0.0"}' &&
test "$(cat src/greet.txt)" = "Write greetings" &&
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
    let apply = [&accept[..], &["--apply", passed]].concat();
    fs::remove_file(env.repo.join(".git/fabric-scope.json"))?;
    let stale = env
        .command(env.fabric(), authority.state())
        .current_dir(&env.repo)
        .args(&apply)
        .output()?;
    assert!(!stale.status.success(), "{stale:?}");
    assert!(String::from_utf8(stale.stderr)?.contains("scope"));
    assert_eq!(fs::read_to_string(env.repo.join("README.md"))?, "hello\n");
    crate::planner::scoped_inputs(env, eligible)?;
    let applied = cli(&apply)?;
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

// Compare real CLI dispatch under identical one-slot saturation. Use a timed
// fixture instead of the two-runner barrier so serial execution can finish.
#[test]
#[ignore = "local wall-clock experiment with a scripted harness and Capsule actuator"]
fn compare_overflow_policies() -> Fallible {
    for (policy, seeds) in [
        ("auto-cost", 0),
        ("auto-balance", 0),
        ("auto-performance", 0),
        ("auto-balance", 3),
    ] {
        let env = Env::new()?;
        let goals = ["Write greetings", "Document greetings"];
        install_mixed_harness(&env, goals, "local")?;
        let (mut authority, runner, spare) = mixed_pool(&env)?;
        for node in [&authority, &runner] {
            fs::write(node.state().join("timed"), "")?;
        }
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
steady_wait_ms = 5000
disk_bytes = 4294967296"#,
            runner.id
        )?;
        authority.daemon_env("FABRIC_LOG", "info".into());
        authority.start(None)?;
        let cli = |args: &[&str]| project_cli(&env, &authority, args);
        seed_history(&env, &runner, goals, seeds, cli)?;
        fs::write(
            env.home.join("goals"),
            serde_json::to_vec(&json!({"goals":goals}))?,
        )?;
        let plan = preview(&env, &runner, goals, 1, Some(policy), cli)?;
        let batch = plan["batch"].as_str().ok_or("batch")?;
        let start = Instant::now();
        let submitted = cli(&[
            "run",
            "--approve",
            plan["digest"].as_str().ok_or("digest")?,
            "--json",
        ])?;
        let status = loop {
            let status = cli(&["ps", batch, "--json"])?;
            if status["outcomes"][0]["state"] == "succeeded"
                && status["outcomes"][1]["state"] == "succeeded"
            {
                break status;
            }
            if start.elapsed() > Duration::from_secs(20) {
                return Err(format!("batch timeout {status}").into());
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        let elapsed = start.elapsed().as_millis();
        if policy == "auto-balance" {
            for line in authority
                .log()
                .lines()
                .filter(|line| line.contains("automatic balance decision"))
                .take(1)
            {
                eprintln!("{line}");
            }
        }
        let burst = status["outcomes"][1]["runner"] == runner.id;
        assert_eq!(status["outcomes"][0]["runner"], authority.id);
        assert!(!spare.state().join("requests").exists());
        let requests = runner.state().join("requests");
        if burst {
            wait_for(&runner.state().join("stopped"), "release")?;
            assert_eq!(fs::read_to_string(requests)?.lines().count(), 1);
        } else {
            assert!(!requests.exists());
        }
        review(&env, &authority, batch, &submitted["jobs"], 1)?;
        println!(
            "{}",
            json!({"seeds":seeds,"policy":policy,"elapsed_ms":elapsed,"simulated_paid_starts":u8::from(burst),"eligible_queue_ms":status["outcomes"][1]["queue_ms"],"eligible_active_ms":status["outcomes"][1]["active_ms"]})
        );
    }
    Ok(())
}

fn seed_history(
    env: &Env,
    runner: &Node,
    goals: [&str; 2],
    seeds: usize,
    cli: impl Fn(&[&str]) -> Fallible<serde_json::Value> + Copy,
) -> Fallible {
    for seed in 0..seeds {
        let warm = format!("Write greetings {seed}");
        let warm_goals = [warm.as_str(), goals[1]];
        fs::write(
            env.home.join("goals"),
            serde_json::to_vec(&json!({"goals":warm_goals}))?,
        )?;
        let warm_plan = preview(env, runner, warm_goals, 1, Some("auto-performance"), cli)?;
        cli(&[
            "run",
            "--approve",
            warm_plan["digest"].as_str().ok_or("digest")?,
            "--json",
        ])?;
        let warm_result = cli(&[
            "ps",
            warm_plan["batch"].as_str().ok_or("batch")?,
            "--watch",
            "--json",
        ])?;
        assert_eq!(warm_result["succeeded"], 2);
        wait_for(&runner.state().join("stopped"), "release")?;
        fs::remove_file(runner.state().join("stopped"))?;
        fs::remove_file(runner.state().join("requests"))?;
    }
    Ok(())
}
