//! M5 acceptance for intent-first placement (ADR 0026) through two real
//! daemons on one host, each with its own state root, paired over the
//! node link: a job submitted from the other node names no machine, and
//! the authority places it from facts both nodes measure now. Covered:
//! two eligible nodes and the recorded decision, no eligible node parks
//! the submit, a secret only one node can resolve, a pin, and a create
//! accepted before a crash that is placed once after the restart.

use std::ffi::OsString;
use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::world::{Env, Fallible, Node, Wire, pair};

/// How long a placement may take to show: one probe round is bound by 5 s.
const PLACED_WITHIN: Duration = Duration::from_secs(20);

/// The `bearer <hex>` line `fabric facade mint` prints.
pub fn bearer(text: &str) -> Fallible<String> {
    text.lines()
        .find_map(|line| line.strip_prefix("bearer "))
        .and_then(|rest| rest.split_whitespace().next())
        .map(str::to_owned)
        .ok_or_else(|| format!("no bearer in:\n{text}").into())
}

/// The JSON a facade command printed.
pub fn answer(text: &str) -> Fallible<Value> {
    let start = text.find('{').ok_or("no JSON in the answer")?;
    Ok(serde_json::from_str(&text[start..])?)
}

/// The authority `a` and the other node `b`, paired, `b` started with
/// `b_env` in its daemon's environment, and a bearer minted on `a`.
fn world(
    env: &std::sync::Arc<Env>,
    b_env: &[(&'static str, &str)],
) -> Fallible<(Node, Node, String)> {
    env.install_fake_codex()?;
    nodes(env, b_env)
}

/// As [`world`], with the `codex` the test installed.
fn nodes(
    env: &std::sync::Arc<Env>,
    b_env: &[(&'static str, &str)],
) -> Fallible<(Node, Node, String)> {
    let mut a = Node::new(env, "a", Wire::TcpTls)?;
    let mut b = Node::new(env, "b", Wire::TcpTls)?;
    for (name, value) in b_env {
        b.daemon_env(name, OsString::from(value));
    }
    a.start(None)?;
    b.start(None)?;
    pair(&b, &a)?;
    let token = bearer(&a.ok(&[
        "facade",
        "mint",
        "--allow",
        "submit,inspect,watch,cancel,checkpoint",
        "--actor",
        "e2e",
        "--ttl-ms",
        "600000",
    ])?)?;
    Ok((a, b, token))
}

/// Submits from `from` to the authority `a` with `policy` flags; the job id.
fn submit(from: &Node, a: &Node, token: &str, key: &str, policy: &[&str]) -> Fallible<String> {
    let mut args = vec![
        "facade",
        "submit",
        "--authority",
        &a.id,
        "--token",
        token,
        "--empty",
        "--goal",
        "place me where I can run",
        "--harness",
        "codex",
        "--operation-key",
        key,
    ];
    args.extend_from_slice(policy);
    let accepted = answer(&from.ok(&args)?)?;
    assert_eq!(accepted["type"], "accepted", "{accepted}");
    Ok(accepted["job"].as_str().ok_or("no job")?.to_owned())
}

/// The inspection from `from` once the job holds a placement.
fn placed(from: &Node, a: &Node, token: &str, job: &str) -> Fallible<Value> {
    let started = Instant::now();
    loop {
        let inspection = answer(&from.ok(&[
            "facade",
            "inspect",
            "--authority",
            &a.id,
            "--token",
            token,
            job,
        ])?)?;
        assert_eq!(inspection["type"], "inspection", "{inspection}");
        if inspection["placements"]
            .as_array()
            .is_some_and(|p| !p.is_empty())
        {
            return Ok(inspection);
        }
        if started.elapsed() > PLACED_WITHIN {
            return Err(format!(
                "no placement within {PLACED_WITHIN:?}: {inspection}\n{}",
                a.log()
            )
            .into());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// The candidate for `node` in a placement.
fn candidate<'a>(placement: &'a Value, node: &str) -> Fallible<&'a Value> {
    placement["candidates"]
        .as_array()
        .ok_or("no candidates")?
        .iter()
        .find(|c| c["node"] == node)
        .ok_or_else(|| format!("{node} is not a candidate: {placement}").into())
}

/// The names of `candidate`'s exclusion reasons; empty when it was eligible.
fn exclusions(candidate: &Value) -> Vec<String> {
    candidate["verdict"]["excluded"]["reasons"]
        .as_array()
        .map(|reasons| {
            reasons
                .iter()
                .map(|r| match r {
                    Value::String(name) => name.clone(),
                    Value::Object(map) => map.keys().next().cloned().unwrap_or_default(),
                    other => other.to_string(),
                })
                .collect()
        })
        .unwrap_or_default()
}

fn eligible(candidate: &Value) -> bool {
    candidate["verdict"].get("eligible").is_some()
}

#[test]
fn e2e_a_placement_plan_explains_why_a_job_stays_parked_without_writing() -> Fallible {
    let env = Env::new()?;
    let (mut a, b, token) = world(&env, &[])?;
    let secret = "PLACEMENT_PREVIEW_FIXTURE_UNSET_941";
    let job = submit(&b, &a, &token, "preview-parked", &["--secret", secret])?;
    let before = placed(&b, &a, &token, &job)?;
    assert_eq!(before["parked"], true, "{before}");

    let result = a.ok(&["--json", "managed", "placement-plan", &job])?;
    let output: Value = serde_json::from_str(&result)?;
    let plan = &output["placement_plan"];
    assert_eq!(plan["job"], job, "{plan}");
    assert_eq!(plan["revision"], before["job"]["revision"], "{plan}");
    assert!(
        plan.get("recommended").is_some_and(Value::is_null),
        "{plan}"
    );
    for id in [&a.id, &b.id] {
        let entry = candidate(plan, id)?;
        assert_eq!(exclusions(entry), ["secret"], "{entry}");
        assert_eq!(
            entry["verdict"]["excluded"]["reasons"][0]["secret"]["name"],
            secret
        );
        assert!(
            entry["measurement"]["free_disk_bytes"].is_string(),
            "{entry}"
        );
    }
    // A second preview sees newly available credentials without re-running placement.
    let secrets = b.state().join("secrets");
    std::fs::create_dir_all(&secrets)?;
    let value = "placement-preview-test-value";
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(secrets.join(secret))?
        .write_all(value.as_bytes())?;
    let result = a.ok(&["--json", "managed", "placement-plan", &job])?;
    assert!(!result.contains(value), "an advert leaked a credential");
    let output: Value = serde_json::from_str(&result)?;
    let plan = &output["placement_plan"];
    assert_eq!(plan["recommended"], b.id, "{plan}");
    let words = a.run(&["managed", "placement-plan", &job])?;
    assert!(words.status.success(), "{words:?}");
    assert!(words.stderr.is_empty(), "{words:?}");
    assert!(String::from_utf8(words.stdout)?.contains(&format!("recommended node: {}", b.id)));
    assert!(eligible(candidate(plan, &b.id)?), "{plan}");
    assert_eq!(exclusions(candidate(plan, &a.id)?), ["secret"], "{plan}");
    assert_eq!(placed(&b, &a, &token, &job)?, before);

    // Drop the open session while keeping a dialable, running peer in the book.
    a.ok(&["node", "add", &b.id, &b.addr()])?;
    a.kill()?;
    a.start(None)?;
    let before: Value = serde_json::from_str(&a.ok(&["--json", "node", "ls"])?)?;
    assert_eq!(before["peers"][0]["node"], b.id, "{before}");
    assert_eq!(before["peers"][0]["connected"], false, "{before}");
    let output: Value =
        serde_json::from_str(&a.ok(&["--json", "managed", "placement-plan", &job])?)?;
    let entry = candidate(&output["placement_plan"], &b.id)?;
    assert_eq!(exclusions(entry), ["no_answer"], "{entry}");
    assert!(
        entry.get("measurement").is_some_and(Value::is_null),
        "{entry}"
    );
    let after: Value = serde_json::from_str(&a.ok(&["--json", "node", "ls"])?)?;
    assert_eq!(after, before, "a preview dialed the disconnected peer");

    // A redundant self-pair produces no peer advert but keeps the authority's measurement.
    a.ok(&["node", "add", &a.id])?;
    let output: Value =
        serde_json::from_str(&a.ok(&["--json", "managed", "placement-plan", &job])?)?;
    let entry = candidate(&output["placement_plan"], &a.id)?;
    assert!(entry["measurement"].is_object(), "{entry}");
    Ok(())
}

#[test]
fn e2e_initial_pin_skips_unrelated_dials_but_preview_reports_all_peers() -> Fallible {
    let env = Env::new()?;
    let (a, b, token) = world(&env, &[])?;
    let mut offline = Node::new(&env, "offline", Wire::TcpTls)?;
    offline.start(None)?;
    offline.kill()?;
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    a.ok(&[
        "node",
        "add",
        &offline.id,
        &listener.local_addr()?.to_string(),
    ])?;

    // The pin cannot waive a secret requirement. Unrelated machines need
    // neither a connection nor the secret name to explain their exclusion.
    let job = submit(
        &b,
        &a,
        &token,
        "pinned-secret",
        &["--pin", &b.id, "--secret", "NEVER_SET_FOR_THIS_PIN"],
    )?;
    let inspection = placed(&b, &a, &token, &job)?;
    let placement = &inspection["placements"][0];
    assert_eq!(inspection["parked"], true);
    assert_eq!(exclusions(candidate(placement, &b.id)?), ["secret"]);
    assert_eq!(exclusions(candidate(placement, &a.id)?), ["pin"]);
    assert_eq!(exclusions(candidate(placement, &offline.id)?), ["pin"]);

    let output: Value =
        serde_json::from_str(&a.ok(&["--json", "managed", "placement-plan", &job])?)?;
    let plan = &output["placement_plan"];
    assert_eq!(exclusions(candidate(plan, &offline.id)?), ["no_answer"]);
    assert_eq!(exclusions(candidate(plan, &a.id)?), ["secret", "pin"]);
    assert_eq!(exclusions(candidate(plan, &b.id)?), ["secret"]);
    assert_eq!(placed(&b, &a, &token, &job)?, inspection);
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    Ok(())
}

#[test]
fn e2e_platform_is_a_hard_requirement_even_for_the_pinned_runner() -> Fallible {
    let env = Env::new()?;
    let (a, b, token) = world(&env, &[])?;
    let os = std::env::consts::OS;
    let arch = std::env::consts::ARCH;
    let mismatch = format!("{os}/other_arch");
    let job = submit(
        &b,
        &a,
        &token,
        "wrong-arch",
        &["--platform", &mismatch, "--pin", &b.id],
    )?;
    let inspection = placed(&b, &a, &token, &job)?;
    assert_eq!(inspection["parked"], true, "{inspection}");
    assert_eq!(inspection["job"]["attempts"], serde_json::json!([]));
    let placement = &inspection["placements"][0];
    let runner = candidate(placement, &b.id)?;
    assert_eq!(exclusions(runner), ["platform"]);
    assert_eq!(
        runner["verdict"]["excluded"]["reasons"][0]["platform"],
        serde_json::json!({"need": {"os": os, "arch": "other_arch"}, "have": {"os": os, "arch": arch}})
    );
    let matching = format!("{os}/{arch}");
    let job = submit(
        &b,
        &a,
        &token,
        "correct-arch",
        &["--platform", &matching, "--pin", &b.id],
    )?;
    let inspection = placed(&b, &a, &token, &job)?;
    assert_eq!(inspection["placements"][0]["chosen"], b.id);
    Ok(())
}

#[test]
fn e2e_a_submit_names_no_machine_and_the_decision_is_recorded() -> Fallible {
    let env = Env::new()?;
    let (a, b, token) = world(&env, &[("FABRIC_SECRET_DEPLOY_KEY", "only-b-has-it")])?;

    // Two eligible nodes: both measured now, both eligible, the first in
    // rank order is the one granted, and the grant names it.
    let job = submit(&b, &a, &token, "submit-any", &[])?;
    let inspection = placed(&b, &a, &token, &job)?;
    let placement = &inspection["placements"][0];
    assert_eq!(placement["kind"], "initial", "{placement}");
    assert_eq!(inspection["parked"], false, "{inspection}");
    assert!(eligible(candidate(placement, &a.id)?), "{placement}");
    assert!(eligible(candidate(placement, &b.id)?), "{placement}");
    let chosen = placement["chosen"].as_str().ok_or("none chosen")?;
    assert_eq!(
        placement["candidates"][0]["node"], chosen,
        "the first ranked wins: {placement}"
    );
    let attempts = inspection["job"]["attempts"].as_array().ok_or("attempts")?;
    assert_eq!(attempts.len(), 1, "{inspection}");
    // Granted, and launched on the chosen node at once since the launch
    // path: the attempt half is e2e_a_submit_runs_on_the_eligible_node_without_naming_it.
    assert!(
        ["granted", "running", "succeeded", "failed"]
            .contains(&attempts[0]["status"].as_str().unwrap_or_default()),
        "{inspection}"
    );
    let events = answer(&b.ok(&[
        "facade",
        "watch",
        "--authority",
        &a.id,
        "--token",
        &token,
        &job,
        "--wait-ms",
        "0",
    ])?)?;
    let granted: Vec<&Value> = events["events"]
        .as_array()
        .ok_or("no events")?
        .iter()
        .filter(|e| e["event"]["kind"] == "attempt_granted")
        .collect();
    assert_eq!(granted.len(), 1, "{events}");
    assert_eq!(
        granted[0]["event"]["node"], chosen,
        "the grant names the chosen node: {events}"
    );
    assert_eq!(
        granted[0]["event"]["attempt"], attempts[0]["attempt"],
        "{events}"
    );

    // A secret only `b` resolves: `a` is excluded naming it, `b` is chosen.
    let job = submit(&b, &a, &token, "submit-secret", &["--secret", "DEPLOY_KEY"])?;
    let inspection = placed(&b, &a, &token, &job)?;
    let placement = &inspection["placements"][0];
    assert_eq!(placement["chosen"], b.id.as_str(), "{placement}");
    assert_eq!(
        exclusions(candidate(placement, &a.id)?),
        ["secret"],
        "{placement}"
    );
    assert!(eligible(candidate(placement, &b.id)?), "{placement}");
    assert!(
        !inspection.to_string().contains("only-b-has-it"),
        "a secret value never leaves the node that holds it"
    );

    // No eligible node: accepted, parked, both exclusions recorded, no attempt.
    let job = submit(
        &b,
        &a,
        &token,
        "submit-parked",
        &["--secret", "NOBODY_HAS_THIS"],
    )?;
    let inspection = placed(&b, &a, &token, &job)?;
    let placement = &inspection["placements"][0];
    assert_eq!(placement["chosen"], Value::Null, "{placement}");
    assert_eq!(inspection["parked"], true, "{inspection}");
    assert_eq!(inspection["job"]["state"], "active", "{inspection}");
    assert_eq!(
        inspection["job"]["attempts"],
        Value::Array(vec![]),
        "{inspection}"
    );
    assert_eq!(
        exclusions(candidate(placement, &a.id)?),
        ["secret"],
        "{placement}"
    );
    assert_eq!(
        exclusions(candidate(placement, &b.id)?),
        ["secret"],
        "{placement}"
    );

    // A pin to each node in turn: the pinned one is chosen, the other is
    // excluded naming the pin, whatever the ranking would have said.
    for (pinned, other, key) in [(&a, &b, "submit-pin-a"), (&b, &a, "submit-pin-b")] {
        let job = submit(&b, &a, &token, key, &["--pin", &pinned.id])?;
        let inspection = placed(&b, &a, &token, &job)?;
        let placement = &inspection["placements"][0];
        assert_eq!(placement["chosen"], pinned.id.as_str(), "{placement}");
        assert_eq!(
            exclusions(candidate(placement, &other.id)?),
            ["pin"],
            "{placement}"
        );
    }
    Ok(())
}

/// The inspection from `from` once the job's newest attempt is `status`.
fn attempt_is(from: &Node, a: &Node, token: &str, job: &str, status: &str) -> Fallible<Value> {
    let started = Instant::now();
    loop {
        let inspection = answer(&from.ok(&[
            "facade",
            "inspect",
            "--authority",
            &a.id,
            "--token",
            token,
            job,
        ])?)?;
        let now = inspection["job"]["attempts"]
            .as_array()
            .and_then(|a| a.last())
            .map(|a| a["status"].clone());
        if now.as_ref().and_then(Value::as_str) == Some(status) {
            return Ok(inspection);
        }
        if started.elapsed() > PLACED_WITHIN {
            return Err(format!(
                "the attempt is not {status} within {PLACED_WITHIN:?}: {inspection}\n{}",
                a.log()
            )
            .into());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// The launch path's half of M5 placement: a job submitted from `b`
/// names no machine, the authority `a` places it, and the attempt starts
/// on the chosen node: `running` in the inspection, its harness process
/// recorded by that node's executor and alive, and nothing of it on the
/// other node.
#[test]
fn e2e_a_submit_runs_on_the_eligible_node_without_naming_it() -> Fallible {
    let env = Env::new()?;
    env.install_fake_codex()?;
    let mut a = Node::new(&env, "a", Wire::TcpTls)?;
    let mut b = Node::new(&env, "b", Wire::TcpTls)?;
    // The fake harness keeps its turn open, as a real one works for a while.
    a.daemon_env("FAKE_CODEX_WAIT", OsString::from("1"));
    b.daemon_env("FAKE_CODEX_WAIT", OsString::from("1"));
    a.start(None)?;
    b.start(None)?;
    pair(&b, &a)?;
    let token = bearer(&a.ok(&[
        "facade",
        "mint",
        "--allow",
        "submit,inspect,watch,cancel,checkpoint",
        "--actor",
        "e2e",
        "--ttl-ms",
        "600000",
    ])?)?;
    let job = submit(&b, &a, &token, "submit-run", &[])?;
    let inspection = attempt_is(&b, &a, &token, &job, "running")?;
    let chosen = inspection["placements"][0]["chosen"]
        .as_str()
        .ok_or("none chosen")?
        .to_owned();
    let attempt = inspection["job"]["attempts"][0]["attempt"]
        .as_str()
        .ok_or("no attempt")?
        .to_owned();
    let (runs_on, other) = if chosen == a.id { (&a, &b) } else { (&b, &a) };
    let records = runs_on.state().join("runs").join("records").join(&attempt);
    let record = std::fs::read_dir(&records)
        .map_err(|e| format!("{}: {e}\n{}", records.display(), runs_on.log()))?
        .flatten()
        .next()
        .ok_or("no launch record on the chosen node")?;
    let record: Value = serde_json::from_slice(&std::fs::read(record.path())?)?;
    assert_eq!(record["class"], "Harness", "{record}");
    let pid = record["pid"].as_u64().ok_or("the record names no pid")?;
    let alive = std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .status()?
        .success();
    assert!(alive, "the harness runs on the chosen node");
    assert!(
        !other
            .state()
            .join("runs")
            .join("records")
            .join(&attempt)
            .exists(),
        "nothing of the attempt runs on the other node"
    );
    // Cancelled from the other node: the live attempt is stopped.
    let cancelled = answer(&b.ok(&[
        "facade",
        "cancel",
        "--authority",
        &a.id,
        "--token",
        &token,
        &job,
        "--operation-key",
        "cancel-run",
    ])?)?;
    assert_eq!(cancelled["type"], "accepted", "{cancelled}");
    attempt_is(&b, &a, &token, &job, "cancelled")?;
    Ok(())
}

#[test]
fn e2e_a_create_accepted_before_a_crash_is_placed_once_after_the_restart() -> Fallible {
    let env = Env::new()?;
    env.install_fake_codex()?;
    let mut a = Node::new(&env, "a", Wire::TcpTls)?;
    let mut b = Node::new(&env, "b", Wire::TcpTls)?;
    a.start(Some("before_placement"))?;
    b.start(None)?;
    pair(&b, &a)?;
    let token = bearer(&a.ok(&[
        "facade",
        "mint",
        "--allow",
        "submit,inspect,watch,cancel,checkpoint",
        "--actor",
        "e2e",
        "--ttl-ms",
        "600000",
    ])?)?;
    let job = submit(&b, &a, &token, "submit-crash", &[])?;
    let started = Instant::now();
    while !a.signal().exists() {
        if started.elapsed() > PLACED_WITHIN {
            return Err(format!("the fault point was not reached:\n{}", a.log()).into());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    // Killed after the commit and before any decision: the submit was
    // answered `accepted`, and nothing was placed.
    a.kill()?;
    a.start(None)?;
    let inspection = placed(&b, &a, &token, &job)?;
    assert_eq!(
        inspection["placements"].as_array().map(Vec::len),
        Some(1),
        "placed once: {inspection}"
    );
    assert_eq!(
        inspection["job"]["attempts"].as_array().map(Vec::len),
        Some(1)
    );
    // A later commit does not place it again.
    a.ok(&[
        "managed",
        "note",
        &job,
        "--question",
        "still one?",
        "--operation-key",
        "note-1",
    ])?;
    std::thread::sleep(Duration::from_millis(300));
    let again = placed(&b, &a, &token, &job)?;
    assert_eq!(
        again["placements"].as_array().map(Vec::len),
        Some(1),
        "{again}"
    );
    Ok(())
}

fn capped_runners(
    env: &std::sync::Arc<Env>,
    names: &[&'static str],
) -> Fallible<(Node, Vec<Node>)> {
    use std::fmt::Write as _;

    env.install_fake_codex()?;
    let mut authority = Node::new(env, "authority", Wire::TcpTls)?;
    let mut runners = Vec::new();
    for name in names {
        let mut runner = Node::new(env, name, Wire::TcpTls)?;
        runner.daemon_env("FAKE_CODEX_TEST_EXIT_FILE", OsString::from("1"));
        runner.daemon_env("FABRIC_SECRET_CAPACITY_POOL", OsString::from("fixture"));
        runner.start(None)?;
        runners.push(runner);
    }
    let mut config = "[runner_slots]\n".to_owned();
    for runner in &runners {
        writeln!(config, "\"{}\" = 1", runner.id)?;
    }
    write_authority_config(&authority, &config)?;
    authority.start(None)?;
    for runner in &runners {
        pair(runner, &authority)?;
        authority.ok(&["node", "add", &runner.id, &runner.addr()])?;
        runner.ok(&["node", "ping", &authority.id])?;
    }
    Ok((authority, runners))
}

fn write_authority_config(authority: &Node, content: &str) -> Fallible {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;

    std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(authority.state().join("authority.toml"))?
        .write_all(content.as_bytes())?;
    Ok(())
}

fn set_fake_codex_exit(env: &Env, job: fabric_core::id::JobId, code: &str) -> Fallible {
    let work = env.work(&job.to_string());
    let temporary = work.join(".fake-codex-exit.new");
    std::fs::write(&temporary, code)?;
    std::fs::rename(temporary, work.join(".fake-codex-exit"))?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn e2e_runner_capacity_waits_across_restart_and_releases_after_failure() -> Fallible {
    race_pinned_submissions(false).await
}

#[tokio::test(flavor = "multi_thread")]
async fn e2e_resource_budget_waits_across_restart_and_releases_after_failure() -> Fallible {
    race_pinned_submissions(true).await
}

fn reservation_pair(env: &std::sync::Arc<Env>, resources: bool) -> Fallible<(Node, Node)> {
    let (mut authority, mut runners) = capped_runners(env, &["runner"])?;
    let runner = runners.pop().ok_or("fixture runner is missing")?;
    if resources {
        authority.kill()?;
        std::fs::write(
            authority.state().join("authority.toml"),
            format!(
                "[runner_resources.{}]\ncpu_millis=2000\nmemory_mib=768\ndisk_bytes=8589934592\n[workload_resources.default]\ncpu_millis=500\nmemory_mib=512\n",
                runner.id
            ),
        )?;
        authority.start(None)?;
        runner.ok(&["node", "ping", &authority.id])?;
    }
    Ok((authority, runner))
}

async fn race_pinned_submissions(resources: bool) -> Fallible {
    use fabric_client::Client;
    use fabric_client::api::{ManagedPolicy, ManagedSource};
    use fabric_client::facade::Submit;
    use fabric_core::harness::HarnessKind;
    use fabric_core::managed::OperationKey;

    let env = Env::new()?;
    let (mut authority, runner) = reservation_pair(&env, resources)?;
    let client = Client::new(authority.state().join("fabric.sock"));
    let request = Submit {
        goal: "finish after the test releases this workspace".into(),
        harness: HarnessKind::Codex,
        acceptance: Vec::new(),
        source: ManagedSource::Empty,
        policy: Some(ManagedPolicy {
            pin: Some(runner.id.parse()?),
            ..ManagedPolicy::default()
        }),
    };
    let a = OperationKey::parse("capacity-a")?;
    let b = OperationKey::parse("capacity-b")?;
    let (a, b) = tokio::join!(
        client.managed_submit(a, request.clone(), |_| {}),
        client.managed_submit(b, request, |_| {}),
    );
    let ids = [a?.job.job, b?.job.job];
    let started = Instant::now();
    let (first, waiting, attempt) =
        loop {
            let states = [
                client.managed_inspect(ids[0], |_| {}).await?,
                client.managed_inspect(ids[1], |_| {}).await?,
            ];
            if authority
                .log()
                .contains("managed placement deferred at runner capacity")
            {
                let candidate =
                    |a: usize, b: usize| {
                        let attempt = states[a].job.attempts.first()?;
                        (attempt.status == "running" && states[b].job.attempts.is_empty())
                            .then_some((ids[a], ids[b], attempt.attempt))
                    };
                if let Some(chosen) = candidate(0, 1).or_else(|| candidate(1, 0)) {
                    break chosen;
                }
            }
            if started.elapsed() > Duration::from_secs(30) {
                return Err(format!(
                    "runner slot did not block one submission: {states:?}\n{}",
                    authority.log()
                )
                .into());
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        };

    authority.kill()?;
    authority.start(None)?;
    runner.ok(&["node", "ping", &authority.id])?;
    let reopened = client.managed_inspect(first, |_| {}).await?;
    assert_eq!(reopened.job.attempts[0].attempt, attempt);
    assert!(
        client
            .managed_inspect(waiting, |_| {})
            .await?
            .job
            .attempts
            .is_empty()
    );

    set_fake_codex_exit(&env, first, "1")?;
    let started = Instant::now();
    let mut admitted = false;
    loop {
        let next = client.managed_inspect(waiting, |_| {}).await?;
        if let Some(woken) = next.job.attempts.first() {
            let winner = client.managed_inspect(first, |_| {}).await?;
            assert_eq!(winner.job.attempts.len(), 1);
            assert_eq!(winner.job.attempts[0].status, "failed");
            assert_eq!(next.job.attempts.len(), 1);
            if woken.status == "running" && !admitted {
                set_fake_codex_exit(&env, waiting, "0")?;
                admitted = true;
            }
            if woken.status == "succeeded" {
                assert!(admitted);
                break;
            }
        }
        if started.elapsed() > Duration::from_secs(30) {
            return Err(format!(
                "release did not admit and finish {waiting}: {next:?}\n{}",
                authority.log()
            )
            .into());
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn e2e_capacity_routes_concurrent_unpinned_jobs_to_two_runners() -> Fallible {
    use fabric_client::Client;
    use fabric_core::managed::OperationKey;

    let env = Env::new()?;
    let (authority, runners) = capped_runners(&env, &["runner-a", "runner-b"])?;
    let client = Client::new(authority.state().join("fabric.sock"));
    let request = pool_request();
    let a = OperationKey::parse("pool-a")?;
    let b = OperationKey::parse("pool-b")?;
    let c = OperationKey::parse("pool-c")?;
    let (a, b, c) = tokio::join!(
        client.managed_submit(a, request.clone(), |_| {}),
        client.managed_submit(b, request.clone(), |_| {}),
        client.managed_submit(c, request, |_| {}),
    );
    let jobs = [a?.job.job, b?.job.job, c?.job.job];
    let started = Instant::now();
    let waiting = loop {
        let mut active = Vec::new();
        let mut pending = Vec::new();
        for job in jobs {
            let state = client.managed_inspect(job, |_| {}).await?;
            assert!(state.job.attempts.len() <= 1, "{state:?}");
            if let Some(attempt) = state.job.attempts.first() {
                if attempt.status == "running" {
                    let chosen = state.placements[0]
                        .chosen
                        .ok_or("placement did not name runner")?;
                    let name = format!("{}.json", attempt.attempt);
                    let placed_on = runners
                        .iter()
                        .find(|r| r.id == chosen.to_string())
                        .ok_or("grant went outside the runner pool")?;
                    assert!(placed_on.state().join("runs/taken").join(name).is_file());
                    active.push((job, chosen));
                }
            } else {
                assert!(state.placements.is_empty(), "pending job wrote a placement");
                pending.push(job);
            }
        }
        if active.len() == 2
            && let [waiting] = pending.as_slice()
            && authority
                .log()
                .contains("managed placement deferred at runner capacity")
        {
            assert_ne!(
                active[0].1, active[1].1,
                "one runner received two live grants"
            );
            for (job, _) in active {
                set_fake_codex_exit(&env, job, "0")?;
            }
            break *waiting;
        }
        if started.elapsed() > Duration::from_secs(30) {
            return Err(format!(
                "two runners did not hold one slot each:\n{}",
                authority.log()
            )
            .into());
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    };
    finish_capacity_pool(&env, &client, jobs, waiting).await
}

async fn finish_capacity_pool(
    env: &Env,
    client: &fabric_client::Client,
    jobs: [fabric_core::id::JobId; 3],
    waiting: fabric_core::id::JobId,
) -> Fallible {
    let mut signalled = false;
    let started = Instant::now();
    loop {
        let mut succeeded = 0;
        for job in jobs {
            let state = client.managed_inspect(job, |_| {}).await?;
            if let Some(attempt) = state.job.attempts.first() {
                assert_eq!(state.job.attempts.len(), 1, "{state:?}");
                if attempt.status == "running" && job == waiting && !signalled {
                    set_fake_codex_exit(env, waiting, "0")?;
                    signalled = true;
                }
                succeeded += usize::from(attempt.status == "succeeded");
            }
        }
        if succeeded == jobs.len() {
            return Ok(());
        }
        if started.elapsed() > Duration::from_secs(30) {
            return Err(format!("pool did not admit and finish waiting job {waiting}").into());
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

#[test]
fn e2e_serve_rejects_invalid_authority_config_before_creating_the_socket() -> Fallible {
    let env = Env::new()?;
    let mut authority = Node::new(&env, "authority", Wire::TcpTls)?;
    let runner = fabric_core::id::NodeId::from_bytes([1; 32]);
    write_authority_config(&authority, &format!("[runner_slots]\n\"{runner}\" = 0\n"))?;
    let error = authority
        .start(None)
        .expect_err("serve accepted zero slots");
    let message = error.to_string();
    assert!(message.contains("authority.toml"), "{message}");
    assert!(message.contains("nonzero"), "{message}");
    assert!(!authority.state().join("fabric.sock").exists());
    assert!(!authority.state().join("node.key").exists());
    Ok(())
}

async fn wait_for_placement_log(node: &Node, message: &str) -> Fallible {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if node.log().contains(message) {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(format!("did not observe {message:?}:\n{}", node.log()).into());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
#[expect(
    clippy::too_many_lines,
    reason = "one two-daemon outage and restart sequence"
)]
async fn e2e_configured_pin_reprobes_an_offline_runner_after_authority_restart() -> Fallible {
    use fabric_client::Client;
    use fabric_client::api::{ManagedPolicy, ManagedSource};
    use fabric_client::facade::Submit;
    use fabric_core::harness::HarnessKind;
    use fabric_core::managed::OperationKey;

    let env = Env::new()?;
    env.install_fake_codex()?;
    let mut authority = Node::new(&env, "authority", Wire::TcpTls)?;
    let mut runner = Node::new(&env, "runner", Wire::TcpTls)?;
    runner.daemon_env("FAKE_CODEX_TEST_EXIT_FILE", OsString::from("1"));
    runner.start(None)?;
    let relay = crate::relay::Relay::start(&env, "pinned-runner", runner.addr().parse()?)?;
    write_authority_config(
        &authority,
        &format!("[runner_slots]\n\"{}\" = 1\n", runner.id),
    )?;
    authority.start(None)?;
    // The relay is the only route the authority knows for this peer. The
    // runner trusts the authority and has no direct address to redial it.
    runner.ok(&["node", "add", &authority.id])?;
    authority.ok(&["node", "add", &runner.id, &relay.addr.to_string()])?;
    authority.ok(&["node", "ping", &runner.id])?;

    let client = Client::new(authority.state().join("fabric.sock"));
    let runner_id = runner.id.parse()?;
    let request = Submit {
        goal: "finish after the test releases this workspace".into(),
        harness: HarnessKind::Codex,
        acceptance: Vec::new(),
        source: ManagedSource::Empty,
        policy: Some(ManagedPolicy {
            pin: Some(runner_id),
            ..ManagedPolicy::default()
        }),
    };
    let first = client
        .managed_submit(
            OperationKey::parse("outage-first")?,
            request.clone(),
            |_| {},
        )
        .await?;
    let first = first.job.job;
    let started = Instant::now();
    loop {
        let state = client.inspect(first, None).await?;
        if state
            .attempts
            .iter()
            .any(|attempt| attempt.status == "running")
        {
            assert_eq!(state.attempts.len(), 1);
            break;
        }
        if started.elapsed() > PLACED_WITHIN {
            return Err(format!("first pinned job did not run: {state:?}").into());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let key = OperationKey::parse("outage-waiter")?;
    let waiting = client
        .managed_submit(key.clone(), request.clone(), |_| {})
        .await?
        .job
        .job;
    let capacity = "managed placement deferred at runner capacity";
    wait_for_placement_log(&authority, capacity).await?;
    assert!(client.inspect(waiting, None).await?.attempts.is_empty());

    relay.pause()?;
    authority.kill()?;
    authority.start(None)?;
    wait_for_placement_log(
        &authority,
        "managed placement deferred for a fresh configured runner probe",
    )
    .await?;
    let deferred = client.inspect(waiting, None).await?;
    assert!(deferred.attempts.is_empty());
    assert!(deferred.inspection.placements.is_empty());
    assert_eq!(deferred.operations[0].status, "accepted");

    relay.resume()?;
    // The fresh probe observes the runner again. Returning to capacity wait
    // before releasing the first attempt proves reconnect retained occupancy.
    wait_for_placement_log(&authority, capacity).await?;
    set_fake_codex_exit(&env, first, "0")?;
    let started = Instant::now();
    let mut release = false;
    loop {
        let state = client.inspect(waiting, None).await?;
        if let Some(attempt) = state.attempts.first() {
            assert_eq!(state.attempts.len(), 1);
            assert_eq!(state.inspection.placements.len(), 1);
            assert_eq!(attempt.node, runner_id);
            if attempt.status == "running" && !release {
                set_fake_codex_exit(&env, waiting, "0")?;
                release = true;
            }
            if attempt.status == "succeeded" {
                break;
            }
        }
        if started.elapsed() > PLACED_WITHIN {
            return Err(format!(
                "pinned waiter did not finish: {state:?}\n{}",
                authority.log()
            )
            .into());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let repeated = client.managed_submit(key, request, |_| {}).await?;
    assert!(repeated.replayed);
    assert_eq!(repeated.job.job, waiting);
    assert_eq!(client.inspect(waiting, None).await?.attempts.len(), 1);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e2e_locality_ranks_snapshot_transfer_in_journal_and_preview() -> Fallible {
    use fabric_client::Client;
    use fabric_client::api::SystemPath;

    let env = Env::new()?;
    let (mut a, b, token) = world(&env, &[])?;
    a.kill()?;
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(a.state().join("authority.toml"))?
        .write_all(
            format!(
                "[locality]\ntransfer_mib_per_second = 1000\nload_unit_ms = 200\n[locality.runner_mib_per_second]\n{} = 1\n",
                b.id
            )
            .as_bytes(),
        )?;
    a.start(None)?;
    b.ok(&["node", "ping", &a.id])?;
    let source = env.root.join("input");
    std::fs::create_dir(&source)?;
    // A small payload above 1 KiB compressed distinguishes B's slow route
    // from the default rate, which rounds up to just one millisecond.
    let payload: Vec<u8> = (0..16384_u32).flat_map(u32::to_le_bytes).collect();
    std::fs::write(source.join("input.txt"), payload)?;
    let client = Client::new(a.state().join("fabric.sock"));
    let base = client
        .managed_import(
            SystemPath::parse(source.to_str().ok_or("input path")?)?,
            Vec::new(),
            |_| {},
        )
        .await?
        .snapshot;
    let submitted = a.ok(&[
        "managed",
        "create",
        "--snapshot",
        &base.to_string(),
        "--goal",
        "read input",
        "--harness",
        "codex",
        "--operation-key",
        "snapshot-locality",
        "--disk-bytes",
        "1048576",
    ])?;
    let job = submitted.lines().next().ok_or("no id")?;
    let recorded = placed(&b, &a, &token, job)?;
    let initial = &recorded["placements"][0];
    let warm = candidate(initial, &a.id)?;
    assert_eq!(
        warm["verdict"]["eligible"]["rank"][0]["locality"]["transfer_ms"], "0",
        "{initial}"
    );
    let cold = candidate(initial, &b.id)?;
    let penalty = cold["verdict"]["eligible"]["rank"][0]["locality"]["transfer_ms"]
        .as_str()
        .ok_or("no transfer estimate")?
        .parse::<u64>()?;
    assert!(penalty > 1, "{initial}");
    let preview = answer(&a.ok(&["--json", "managed", "placement-plan", job])?)?;
    let local = candidate(&preview["placement_plan"], &a.id)?;
    assert_eq!(
        local["verdict"]["eligible"]["rank"][0]["locality"]["transfer_ms"], "0",
        "{preview}"
    );
    Ok(())
}

fn pool_request() -> fabric_client::facade::Submit {
    use fabric_client::api::{ManagedPolicy, ManagedSource, SecretRefWire};
    use fabric_client::facade::Submit;
    use fabric_core::harness::HarnessKind;
    Submit {
        goal: "hold one managed slot until the fixture releases it".into(),
        harness: HarnessKind::Codex,
        acceptance: Vec::new(),
        source: ManagedSource::Empty,
        policy: Some(ManagedPolicy {
            secrets: Some(vec![SecretRefWire {
                name: "CAPACITY_POOL".into(),
                attempt: "any".into(),
                resource_kinds: vec!["node".into()],
            }]),
            ..ManagedPolicy::default()
        }),
    }
}

async fn wait_for_attempt(
    client: &fabric_client::Client,
    job: fabric_core::id::JobId,
    node: &Node,
    status: &str,
) -> Fallible {
    let started = Instant::now();
    loop {
        let state = client.inspect(job, None).await?;
        if let Some(attempt) = state.attempts.first() {
            assert_eq!(state.attempts.len(), 1);
            assert_eq!(state.inspection.placements.len(), 1);
            assert_eq!(attempt.node.to_string(), node.id);
            if attempt.status == status {
                return Ok(());
            }
        }
        if started.elapsed() > PLACED_WITHIN {
            return Err(format!("expected {job} {status} on {}: {state:?}", node.id).into());
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn e2e_idle_peer_takes_waiting_work_without_a_journal_commit() -> Fallible {
    use fabric_client::Client;

    let env = Env::new()?;
    let (authority, runners) = capped_runners(&env, &["busy"])?;
    let busy = &runners[0];
    let client = Client::new(authority.state().join("fabric.sock"));
    let first = submit_queued(&client, "running", pool_request()).await?;
    wait_for_attempt(&client, first, busy, "running").await?;
    let mut pinned = pool_request();
    pinned.policy.as_mut().ok_or("missing policy")?.pin = Some(busy.id.parse()?);
    let fixed = submit_queued(&client, "pinned", pinned).await?;
    let flexible = submit_queued(&client, "flexible", pool_request()).await?;
    let idle = join_after_wait(&env, &authority, flexible).await?;
    wait_for_attempt(&client, flexible, &idle, "running").await?;
    wait_for_attempt(&client, first, busy, "running").await?;
    assert!(client.inspect(fixed, None).await?.attempts.is_empty());
    set_fake_codex_exit(&env, flexible, "0")?;
    wait_for_attempt(&client, flexible, &idle, "succeeded").await?;
    assert!(client.inspect(fixed, None).await?.attempts.is_empty());
    set_fake_codex_exit(&env, first, "0")?;
    wait_for_attempt(&client, first, busy, "succeeded").await?;
    wait_for_attempt(&client, fixed, busy, "running").await?;
    set_fake_codex_exit(&env, fixed, "0")?;
    wait_for_attempt(&client, fixed, busy, "succeeded").await
}

async fn submit_queued(
    client: &fabric_client::Client,
    key: &str,
    request: fabric_client::facade::Submit,
) -> Fallible<fabric_core::id::JobId> {
    use fabric_core::managed::OperationKey;
    Ok(client
        .managed_submit(OperationKey::parse(key)?, request, |_| {})
        .await?
        .job
        .job)
}

async fn join_after_wait(
    env: &std::sync::Arc<Env>,
    authority: &Node,
    flexible: fabric_core::id::JobId,
) -> Fallible<Node> {
    let started = Instant::now();
    loop {
        if authority.log().lines().any(|line| {
            line.contains("managed placement deferred at runner capacity")
                && line.contains(&flexible.to_string())
        }) {
            break;
        }
        if started.elapsed() > PLACED_WITHIN {
            return Err(format!("no capacity wait for flexible job: {}", authority.log()).into());
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    // No submit, exit or other journal change releases the queue here.
    // This worker has no dialable address on the authority.
    let mut idle = Node::new(env, "idle", Wire::TcpTls)?;
    idle.daemon_env("FAKE_CODEX_TEST_EXIT_FILE", OsString::from("1"));
    idle.daemon_env("FABRIC_SECRET_CAPACITY_POOL", OsString::from("fixture"));
    idle.start(None)?;
    pair(&idle, authority)?;
    idle.ok(&["node", "ping", &authority.id])?;
    Ok(idle)
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "opt-in comparison with a second build, two gated turns per run"]
async fn late_runner_makespan() -> Fallible {
    use fabric_client::Client;
    let anchor = std::env::var_os("FABRIC_AB_ANCHOR").ok_or("set FABRIC_AB_ANCHOR")?;
    for side in ["anchor", "candidate", "candidate", "anchor"] {
        let env = if side == "anchor" {
            Env::with_fabric(std::path::PathBuf::from(&anchor), Vec::new())?
        } else {
            Env::new()?
        };
        let (authority, runners) = capped_runners(&env, &["busy"])?;
        let busy = &runners[0];
        let client = Client::new(authority.state().join("fabric.sock"));
        let first = submit_queued(&client, "first", pool_request()).await?;
        wait_for_attempt(&client, first, busy, "running").await?;
        let flexible = submit_queued(&client, "second", pool_request()).await?;
        let idle = join_after_wait(&env, &authority, flexible).await?;
        let start = Instant::now();
        let delay = Duration::from_secs(2);
        let release = async {
            tokio::time::sleep(delay).await;
            set_fake_codex_exit(&env, first, "0")?;
            wait_for_attempt(&client, first, busy, "succeeded").await
        };
        let follow = async {
            let selected = loop {
                let state = client.inspect(flexible, None).await?;
                if let [attempt] = state.attempts.as_slice()
                    && attempt.status == "running"
                {
                    break if attempt.node.to_string() == idle.id {
                        &idle
                    } else {
                        busy
                    };
                }
                if start.elapsed() > PLACED_WITHIN {
                    return Err("queued job did not start".into());
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            };
            let wait = start.elapsed();
            tokio::time::sleep(delay).await;
            set_fake_codex_exit(&env, flexible, "0")?;
            wait_for_attempt(&client, flexible, selected, "succeeded").await?;
            Ok::<_, Box<dyn std::error::Error>>((wait, selected.id == idle.id))
        };
        let ((), (wait, used_idle)) = tokio::try_join!(release, follow)?;
        println!(
            "BACKFILL {}",
            serde_json::json!({
                "build":side, "used_idle":used_idle, "time_to_running_ms":wait.as_millis(),
                "remaining_makespan_ms":start.elapsed().as_millis(), "fixture_service_ms":delay.as_millis()
            })
        );
    }
    Ok(())
}

mod connect;
mod fleet_capsule;
mod overflow;
mod readiness;

#[test]
fn e2e_routing_explains_scarce_capacity_in_preview_and_dispatch() -> Fallible {
    let env = Env::new()?;
    let (mut a, b, token) = world(&env, &[("FABRIC_SECRET_DEPLOY_KEY", "only-b-has-it")])?;
    a.kill()?;
    write_authority_config(
        &a,
        &format!(
            r#"[runner_slots]
"{}" = 4
"{}" = 4
[routing]
strict_price = true
[routing.runners.{}]
estimated_cost_microusd = 9
[routing.runners.{}]
estimated_cost_microusd = 1
scarce = true
"#,
            a.id, b.id, a.id, b.id
        ),
    )?;
    a.start(None)?;
    b.ok(&["node", "ping", &a.id])?;
    for (key, args, expected) in [
        ("flex-a", &[][..], &a.id),
        ("private-a", &["--secret", "DEPLOY_KEY"][..], &b.id),
        ("private-b", &["--secret", "DEPLOY_KEY"][..], &b.id),
        ("flex-b", &[][..], &a.id),
    ] {
        let id = submit(&b, &a, &token, key, args)?;
        let recorded = placed(&b, &a, &token, &id)?;
        let preview = answer(&a.ok(&["managed", "placement-plan", &id, "--json"])?)?;
        let plan = &preview["placement_plan"];
        let actual = &recorded["placements"][0];
        assert_eq!(actual["chosen"], expected.as_str(), "{actual}");
        assert_eq!(plan["recommended"], expected.as_str(), "{plan}");
        for decision in [actual, plan] {
            let route = &candidate(decision, &b.id)?["verdict"]["eligible"]["rank"][0]["routing"];
            assert_eq!(route["scarce"], true, "{decision}");
            assert_eq!(route["estimated_cost_microusd"], "1", "{decision}");
            assert_eq!(route["slots"]["limit"], 4, "{decision}");
        }
    }
    Ok(())
}
