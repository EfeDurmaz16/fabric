//! M5 acceptance for planned continuity through the launch path, two real
//! daemons on one host, paired over the node link: a continue of a live
//! attempt cuts it on its node, places the new attempt where it is
//! pinned, and that node starts it from the cut at the fidelity it can
//! offer, with the work package, and reports what it achieved.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use fabric_client::Client;
use fabric_client::api::{EvidenceRecord, InspectReport, Inspection};
use fabric_core::id::{JobId, NodeId, SnapshotId};

use crate::world::{Env, Fallible, Node, Wire, pair, wait_for};

mod warm;

/// How long a step of the handoff may take to show.
const WITHIN: Duration = Duration::from_secs(40);

/// Waits until `done` holds of the job's inspection from `client`.
async fn until(
    node: &Node,
    client: &Client,
    job: JobId,
    what: &str,
    done: impl Fn(&Inspection) -> bool,
) -> Fallible<Inspection> {
    let started = Instant::now();
    loop {
        let inspection = client.managed_inspect(job, |_| {}).await?;
        if done(&inspection) {
            return Ok(inspection);
        }
        if started.elapsed() > WITHIN {
            return Err(format!("not {what}: {inspection:?}\n{}", node.log()).into());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Whether `node` runs anything of `attempt`: its executor's records.
fn runs(node: &Node, attempt: &str) -> usize {
    std::fs::read_dir(node.state().join("runs").join("records").join(attempt))
        .map_or(0, Iterator::count)
}

#[tokio::test(flavor = "multi_thread")]
#[expect(
    clippy::too_many_lines,
    reason = "the scenario reads best as one script"
)]
async fn e2e_a_planned_handoff_records_child_outcomes_and_the_fidelity_achieved() -> Fallible {
    let env = Env::new()?;
    env.install_fake_codex()?;
    let mut a = Node::new(&env, "a", Wire::TcpTls)?;
    let mut b = Node::new(&env, "b", Wire::TcpTls)?;
    for node in [&mut a, &mut b] {
        node.daemon_env("FAKE_CODEX_HOLD", OsString::from("1"));
        // A home of its own, as on two hosts: the job root differs, so the
        // continuation takes the package.
        let home = env.root.join(format!("home-{}", node.name));
        std::fs::create_dir_all(&home)?;
        node.daemon_env("HOME", home.into_os_string());
    }
    a.start(None)?;
    b.start(None)?;
    // The authority `a` dials `b`, so it can probe, launch and pull there.
    pair(&a, &b)?;
    let client = Client::new(a.state().join("fabric.sock"));
    let made = a.ok(&[
        "managed",
        "create",
        "--empty",
        "--goal",
        "make the tests pass",
        "--harness",
        "codex",
        "--drain-budget",
        "1000",
        "--operation-key",
        "make-1",
    ])?;
    let job: JobId = made.lines().next().ok_or("nothing printed")?.parse()?;
    let first = until(&a, &client, job, "running", |i| {
        i.job.attempts.last().is_some_and(|x| x.status == "running")
    })
    .await?;
    let from = first.job.attempts[0].attempt;
    let primary = first.job.primary_task.to_string();
    let chosen = first.placements[0].chosen.ok_or("none chosen")?.to_string();
    let (here, other) = if chosen == a.id { (&a, &b) } else { (&b, &a) };

    // A test that is still running when the continue cuts the attempt.
    let registered = a.ok(&[
        "managed",
        "register",
        &job.to_string(),
        "--parent",
        &primary,
        "--label",
        "slow test",
        "--class",
        "test",
        "--operation-key",
        "register-1",
        "--",
        "sleep",
        "30",
    ])?;
    let test = registered
        .lines()
        .find_map(|l| l.strip_prefix("task ")?.strip_suffix(" (slow test): open"))
        .ok_or_else(|| format!("no test task in {registered}"))?
        .to_owned();
    let started = Instant::now();
    while runs(here, &from.to_string()) < 2 {
        if started.elapsed() > WITHIN {
            return Err(format!("the test was not spawned:\n{}", here.log()).into());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    // To the other node: its home, and so the job root, is another.
    a.ok(&[
        "managed",
        "continue",
        &job.to_string(),
        "--pin",
        &other.id,
        "--operation-key",
        "continue-1",
    ])?;
    let after = until(&a, &client, job, "continued", |i| {
        !i.continuations.is_empty()
    })
    .await?;
    let continuation = &after.continuations[0];
    assert_eq!(continuation.from, from, "{after:?}");
    assert_eq!(
        continuation.achieved, "new_native_session_with_package",
        "{after:?}"
    );
    let digest = continuation.package.as_deref().ok_or("no package digest")?;
    assert_eq!(digest.len(), 64, "the package digest is shown: {after:?}");
    let new = continuation.attempt;
    assert_ne!(new, from);
    let first_attempt = after
        .job
        .attempts
        .iter()
        .find(|x| x.attempt == from)
        .ok_or("the first attempt is gone")?;
    assert_eq!(first_attempt.status, "checkpointed", "{after:?}");
    let test = after
        .job
        .tasks
        .iter()
        .find(|t| t.task.to_string() == test)
        .ok_or("the test task is gone")?;
    let receipt = test.receipt.as_ref().ok_or("the test has no receipt")?;
    assert_eq!(receipt.status, "interrupted", "never passed: {after:?}");
    assert!(receipt.interrupted);
    assert_eq!(
        test.state, "open",
        "the task stays open for the next attempt"
    );
    // The new attempt runs where the handoff's placement chose, and nothing
    // of the first attempt is left on its node.
    let placed = after.placements.last().ok_or("no handoff placement")?;
    assert_eq!(placed.kind, "planned_handoff", "{after:?}");
    let target = placed.chosen.ok_or("the handoff parked")?.to_string();
    let there = if target == a.id { &a } else { &b };
    until(&a, &client, job, "running again", |i| {
        i.job
            .attempts
            .iter()
            .any(|x| x.attempt == new && x.status == "running")
    })
    .await?;
    assert!(
        runs(there, &new.to_string()) >= 1,
        "there:\n{}\nhere:\n{}\n{after:?}",
        there.log(),
        here.log()
    );
    let started = Instant::now();
    while runs(here, &from.to_string()) > 0 {
        if started.elapsed() > WITHIN {
            return Err(format!("the first attempt was left running:\n{}", here.log()).into());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    a.ok(&[
        "managed",
        "cancel",
        &job.to_string(),
        "--operation-key",
        "cancel-1",
    ])?;
    Ok(())
}

async fn until_report(
    node: &Node,
    client: &Client,
    job: JobId,
    what: &str,
    done: impl Fn(&InspectReport) -> bool,
) -> Fallible<InspectReport> {
    let started = Instant::now();
    loop {
        let report = client.inspect(job, None).await?;
        if done(&report) {
            return Ok(report);
        }
        if started.elapsed() > WITHIN {
            return Err(format!("not {what}: {report:?}\n{}", node.log()).into());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn e2e_a_live_codex_source_survives_a_switch_request() -> Fallible {
    switch_harnesses("codex", "claude", true).await
}

#[tokio::test(flavor = "multi_thread")]
async fn e2e_a_live_claude_source_survives_a_switch_request() -> Fallible {
    switch_harnesses("claude", "codex", false).await
}

#[expect(
    clippy::too_many_lines,
    reason = "the cross-harness scenario follows one job across both machines"
)]
async fn switch_harnesses(
    first_harness: &str,
    next_harness: &str,
    check_refusals: bool,
) -> Fallible {
    let env = Env::new()?;
    env.install_fake_codex()?;
    env.install_fake_claude()?;
    let mut source = Node::new(&env, "source", Wire::TcpTls)?;
    let mut target = Node::new(&env, "target", Wire::TcpTls)?;
    let homes = [env.root.join("home-source"), env.root.join("home-target")];
    for (node, home) in [&mut source, &mut target].into_iter().zip(&homes) {
        std::fs::create_dir_all(home)?;
        node.daemon_env("HOME", home.clone().into_os_string());
        node.daemon_env("FAKE_CODEX_HOLD", OsString::from("1"));
    }
    source.daemon_env("FAKE_CLAUDE_HOLD", OsString::from("1"));
    source.start(None)?;
    target.start(None)?;
    pair(&source, &target)?;
    let client = Client::new(source.state().join("fabric.sock"));
    let goal = "carry the existing workspace";
    let made = source.ok(&[
        "managed",
        "create",
        "--empty",
        "--goal",
        goal,
        "--harness",
        first_harness,
        "--pin",
        &source.id,
        "--operation-key",
        "create-switch",
    ])?;
    let job: JobId = made.lines().next().ok_or("no job")?.parse()?;
    let id = job.to_string();
    let running = until(&source, &client, job, "running", |i| {
        i.job
            .attempts
            .first()
            .is_some_and(|a| a.status == "running")
    })
    .await?;
    let first = running.job.attempts[0].attempt;
    wait_for(
        &homes[0].join(format!("{first_harness}-args")),
        "the source harness turn",
    )?;
    let work = |home: &Path| home.join("fabric").join("jobs").join(&id);
    std::fs::write(
        work(&homes[0]).join("work").join("fixture.txt"),
        "portable content",
    )?;

    let switch = |key: &str, node: &str| {
        source.ok(&[
            "managed",
            "continue",
            &id,
            "--target-harness",
            next_harness,
            "--pin",
            node,
            "--operation-key",
            key,
        ])
    };
    let kept_running = |report: &InspectReport, key| {
        report
            .operations
            .iter()
            .any(|op| op.operation_key == key && op.status == "failed")
            && report.attempts.len() == 1
            && report.attempts[0].status == "running"
    };
    if check_refusals {
        switch("switch-without-ack", &target.id)?;
        until_report(
            &source,
            &client,
            job,
            "refused before the source stopped",
            |report| kept_running(report, "switch-without-ack"),
        )
        .await?;
        assert!(!homes[1].join(format!("{next_harness}-args")).exists());
    }
    source.ok(&[
        "managed",
        "checkpoint",
        &id,
        "--operation-key",
        "switch-cut",
    ])?;
    let checkpoint_for_source =
        |record: &EvidenceRecord| record.kind == "checkpoint_ack" && record.attempt == Some(first);
    let preflight = until_report(&source, &client, job, "acknowledged checkpoint", |report| {
        report.evidence.iter().any(checkpoint_for_source)
    })
    .await?;
    let earlier = &preflight
        .evidence
        .iter()
        .find(|record| checkpoint_for_source(record))
        .ok_or("no preflight checkpoint")?
        .reference;
    if check_refusals {
        let absent = NodeId::from_bytes([0x42; 32]).to_string();
        switch("switch-without-target", &absent)?;
        until_report(
            &source,
            &client,
            job,
            "refused with no eligible target",
            |report| kept_running(report, "switch-without-target"),
        )
        .await?;
    }
    std::fs::write(
        work(&homes[0]).join("work").join("fixture.txt"),
        "updated after preflight checkpoint",
    )?;
    // Keep a descriptor open in the changed workspace. Even an eligible target and
    // an earlier acknowledged checkpoint must not release this running source.
    let writer = std::fs::OpenOptions::new()
        .write(true)
        .open(work(&homes[0]).join("work").join("fixture.txt"))?;
    switch("switch-with-writer", &target.id)?;
    until_report(&source, &client, job, "source remains running", |report| {
        kept_running(report, "switch-with-writer")
    })
    .await?;
    assert!(!homes[1].join(format!("{next_harness}-args")).exists());
    assert_eq!(
        std::fs::read_to_string(work(&homes[0]).join("work").join("fixture.txt"))?,
        "updated after preflight checkpoint"
    );
    drop(writer);
    switch("switch-with-ack", &target.id)?;
    let after = until(&source, &client, job, "continued with the package", |i| {
        !i.continuations.is_empty()
    })
    .await?;
    let cont = &after.continuations[0];
    assert_eq!(after.continuations.len(), 1);
    assert_eq!(cont.from, first);
    assert_ne!(cont.attempt, first);
    assert_eq!(cont.achieved, "new_native_session_with_package");
    let digest = cont
        .package
        .as_deref()
        .ok_or("no recorded package digest")?;
    let report = client.inspect(job, None).await?;
    assert_eq!(report.attempts.len(), 2);
    let departed = &report.attempts[0];
    let next = &report.attempts[1];
    assert_eq!(departed.status, "checkpointed");
    assert_eq!(next.attempt, cont.attempt);
    assert_eq!(next.node.to_string(), target.id);
    assert_eq!(next.generation, departed.generation + 1);
    let switch_operation = report
        .operations
        .iter()
        .find(|operation| operation.operation_key == "switch-with-ack")
        .ok_or("no switch operation")?;
    assert_eq!(next.granted_by, switch_operation.operation);
    assert_eq!(switch_operation.status, "succeeded");
    let final_cut = departed.last_checkpoint.as_deref().ok_or("no final cut")?;
    assert_ne!(final_cut, earlier.as_str());
    assert_eq!(next.initial_checkpoint.as_deref(), Some(final_cut));
    let args = homes[1].join(format!("{next_harness}-args"));
    wait_for(&args, "the target harness turn")?;
    let args = std::fs::read_to_string(args)?;
    if next_harness == "claude" {
        assert!(args.lines().any(|arg| arg == "--session-id"), "{args}");
        assert!(!args.lines().any(|arg| arg == "--resume"), "{args}");
        assert!(!homes[1].join(".codex").exists());
    } else {
        assert_eq!(args.lines().next(), Some("exec"), "{args}");
        assert!(!args.lines().any(|arg| arg == "resume"), "{args}");
        assert!(!homes[1].join(".claude").exists());
    }
    assert!(
        args.contains(goal) && args.contains(&format!("package-{}.json", cont.attempt)),
        "{args}"
    );
    let job_root = work(&homes[1]);
    assert_eq!(
        std::fs::read_to_string(job_root.join("work").join("fixture.txt"))?,
        "updated after preflight checkpoint"
    );
    let bytes = std::fs::read(job_root.join(format!("package-{}.json", cont.attempt)))?;
    let package: serde_json::Value = serde_json::from_slice(&bytes)?;
    assert_eq!(package["intent"]["goal"], goal);
    assert_eq!(package["job"], id);
    assert_eq!(package["workspace"]["bundle_head"], final_cut);
    let mut domain_and_json = b"fabric.managed.package.v1\0".to_vec();
    domain_and_json.extend(bytes);
    assert_eq!(SnapshotId::of(&domain_and_json).to_string(), digest);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn e2e_portable_switch_rejects_a_final_package_without_ending_the_source() -> Fallible {
    portable_fault(Some("before_portable_approval:hold"), "20000", false).await
}

#[tokio::test(flavor = "multi_thread")]
async fn e2e_portable_switch_ignores_an_approval_that_arrives_after_source_resumed() -> Fallible {
    portable_fault(Some("after_portable_approval:hold"), "4000", false).await
}

#[tokio::test(flavor = "multi_thread")]
async fn e2e_portable_switch_replays_a_durable_approval_after_authority_restart() -> Fallible {
    portable_fault(Some("after_portable_approval:hold"), "20000", true).await
}

#[tokio::test(flavor = "multi_thread")]
async fn e2e_portable_switch_does_not_hold_a_source_with_a_running_child() -> Fallible {
    portable_fault(None, "4000", false).await
}

#[expect(
    clippy::too_many_lines,
    reason = "the fault boundary is part of the live handoff scenario"
)]
async fn portable_fault(fault: Option<&str>, budget: &str, restart: bool) -> Fallible {
    let env = Env::new()?;
    env.install_fake_codex()?;
    env.install_fake_claude()?;
    let mut worker = Node::new(&env, "portable-source", Wire::TcpTls)?;
    let mut authority = Node::new(&env, "portable-authority", Wire::TcpTls)?;
    let source_home = env.root.join("portable-source-home");
    let target_home = env.root.join("portable-target-home");
    for (node, home) in [(&mut worker, &source_home), (&mut authority, &target_home)] {
        std::fs::create_dir_all(home)?;
        node.daemon_env("HOME", home.clone().into_os_string());
    }
    worker.daemon_env("FAKE_CODEX_HOLD", OsString::from("1"));
    worker.start(None)?;
    authority.start(fault)?;
    pair(&authority, &worker)?;
    if restart {
        // Restore the source's reporting path after the authority's incoming
        // connection dies. The standard fixture pairs in one direction only.
        worker.ok(&["node", "add", &authority.id, &authority.addr()])?;
    }
    let client = Client::new(authority.state().join("fabric.sock"));
    let made = authority.ok(&[
        "managed",
        "create",
        "--empty",
        "--goal",
        "resume the original turn on rejection",
        "--harness",
        "codex",
        "--pin",
        &worker.id,
        "--drain-budget",
        budget,
        "--operation-key",
        "create-portable",
    ])?;
    let job: JobId = made.lines().next().ok_or("no job")?.parse()?;
    let id = job.to_string();
    let first = until(&authority, &client, job, "source running", |inspection| {
        inspection
            .job
            .attempts
            .first()
            .is_some_and(|attempt| attempt.status == "running")
    })
    .await?;
    let attempt = first.job.attempts[0].attempt;
    wait_for(&source_home.join("codex-args"), "the original Codex turn")?;
    let record = worker
        .state()
        .join("runs")
        .join("records")
        .join(attempt.to_string())
        .join(format!("{}.json", first.job.primary_task));
    let launch_record: serde_json::Value = serde_json::from_slice(&std::fs::read(record)?)?;
    let pid = launch_record["pid"]
        .as_u64()
        .ok_or("no running pid")?
        .to_string();
    let process_state = || -> Fallible<String> {
        let result = std::process::Command::new("ps")
            .args(["-o", "stat=", "-p", &pid])
            .output()?;
        if !result.status.success() {
            return Err("the original process is gone".into());
        }
        Ok(String::from_utf8(result.stdout)?.trim().to_owned())
    };

    authority.ok(&[
        "managed",
        "checkpoint",
        &id,
        "--operation-key",
        "old-checkpoint",
    ])?;
    until_report(
        &authority,
        &client,
        job,
        "previous acknowledgement",
        |report| {
            report
                .evidence
                .iter()
                .any(|entry| entry.kind == "checkpoint_ack")
        },
    )
    .await?;
    if fault.is_none() {
        authority.ok(&[
            "managed",
            "register",
            &id,
            "--parent",
            &first.job.primary_task.to_string(),
            "--class",
            "test",
            "--label",
            "slow child",
            "--operation-key",
            "register-portable-child",
            "--",
            "sleep",
            "30",
        ])?;
        let start = Instant::now();
        while runs(&worker, &attempt.to_string()) < 2 {
            if start.elapsed() > WITHIN {
                return Err(format!("the child did not start: {}", worker.log()).into());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
    authority.ok(&[
        "managed",
        "continue",
        &id,
        "--target-harness",
        "claude",
        "--pin",
        &authority.id,
        "--operation-key",
        "switch-portable",
    ])?;
    let signal = authority.signal();
    if fault.is_some() {
        wait_for(&signal, "portable approval fault")?;
        assert!(
            process_state()?.starts_with('T'),
            "the old grant is held while preparing"
        );
        let pending = client.inspect(job, None).await?;
        assert_eq!(pending.attempts.len(), 1);
        assert!(!target_home.join("claude-args").exists());
    }
    if restart {
        let late_question = "Can this new note change the approved package?";
        authority.ok(&[
            "managed",
            "note",
            &id,
            "--question",
            late_question,
            "--operation-key",
            "note-after-approval",
        ])?;
        authority.kill()?;
        authority.start(None)?;
        let done = until_report(
            &authority,
            &client,
            job,
            "continued after authority replay",
            |report| report.inspection.continuations.len() == 1 && report.attempts.len() == 2,
        )
        .await?;
        assert_eq!(done.attempts[0].attempt, attempt);
        assert_eq!(done.attempts[0].status, "checkpointed");
        assert_eq!(
            done.attempts[1].initial_checkpoint,
            done.attempts[0].last_checkpoint
        );
        wait_for(
            &target_home.join("claude-args"),
            "target after approval replay",
        )?;

        let target_package = target_home
            .join("fabric")
            .join("jobs")
            .join(&id)
            .join(format!("package-{}.json", done.attempts[1].attempt));
        let package = std::fs::read_to_string(target_package)?;
        assert!(
            !package.contains(late_question),
            "the target must get the immutable approved package"
        );
        assert!(
            done.operations
                .iter()
                .any(|op| op.operation_key == "note-after-approval" && op.status == "succeeded")
        );
        return Ok(());
    }
    let reject_package = fault.is_some_and(|point| point.starts_with("before"));
    if reject_package {
        // Populate the exact prepared revision after preflight. Each note
        // fits individually, but the combined work package does not.
        let question = "review scope ".repeat(1250);
        for i in 0..18 {
            authority.ok(&[
                "managed",
                "note",
                &id,
                "--question",
                &question,
                "--operation-key",
                &format!("late-question-{i}"),
            ])?;
        }
        std::fs::remove_file(&signal)?;
    }
    let aborted = until_report(&authority, &client, job, "same source resumed", |report| {
        report
            .operations
            .iter()
            .any(|op| op.operation_key == "switch-portable" && op.status == "failed")
    })
    .await?;
    assert_eq!(aborted.attempts.len(), 1);
    assert_eq!(aborted.attempts[0].attempt, attempt);
    assert_eq!(aborted.attempts[0].status, "running");
    assert!(!process_state()?.starts_with('T'));
    if reject_package {
        assert!(
            authority
                .log()
                .contains("the exact portable work package was refused")
        );
    } else if fault.is_some() {
        // Allow the already-durable approval to produce its late reply.
        std::fs::remove_file(&signal)?;
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(!process_state()?.starts_with('T'));
        assert_eq!(client.inspect(job, None).await?.attempts.len(), 1);
    }
    assert!(!target_home.join("claude-args").exists());
    Ok(())
}

/// Where the rollouts of the fake Codex's threads are under `home`.
fn sessions(home: &Path) -> PathBuf {
    home.join(".codex").join("sessions")
}

/// What a continue achieved, and what the target's harness said and was
/// started with, for one layout.
struct Handoff {
    /// The continuation in the inspection read from the authority.
    achieved: String,
    /// Its package digest, when a package was used.
    package: Option<String>,
    /// The continuation as `fabric managed inspect` printed it.
    printed: String,
    /// The target's fake Codex arguments for the new attempt.
    args: Vec<String>,
    /// What the target's harness answered about the first turn.
    recalled: Option<String>,
}

/// The first turn of a Codex job runs on `b` with `GOAL` as its prompt; a
/// continue pinned to `a` cuts it there and is placed on `a`, which is held
/// before the launch while the test removes every rollout from the home
/// `a` runs with, so the only copy of the session `a` can find is the one
/// in the cut. With `same_layout` both daemons share one home, so the job
/// root and the home are the same paths on both; otherwise each has its own.
#[expect(
    clippy::too_many_lines,
    reason = "the scenario reads best as one script"
)]
async fn hand_off(same_layout: bool) -> Fallible<Handoff> {
    const GOAL: &str = "remember the word heliotrope";
    let env = Env::new()?;
    env.install_fake_codex()?;
    let mut a = Node::new(&env, "a", Wire::TcpTls)?;
    let mut b = Node::new(&env, "b", Wire::TcpTls)?;
    let (home_a, home_b) = if same_layout {
        (env.home.clone(), env.home.clone())
    } else {
        (env.root.join("home-a"), env.root.join("home-b"))
    };
    for (node, home) in [(&mut a, &home_a), (&mut b, &home_b)] {
        node.daemon_env("FAKE_CODEX_HOLD", OsString::from("1"));
        if !same_layout {
            std::fs::create_dir_all(home)?;
            node.daemon_env("HOME", home.clone().into_os_string());
        }
    }
    a.start(None)?;
    b.start(None)?;
    pair(&a, &b)?;
    let client = Client::new(a.state().join("fabric.sock"));
    let made = a.ok(&[
        "managed",
        "create",
        "--empty",
        "--goal",
        GOAL,
        "--harness",
        "codex",
        "--pin",
        &b.id,
        "--drain-budget",
        "1000",
        "--operation-key",
        "make-1",
    ])?;
    let job: JobId = made.lines().next().ok_or("nothing printed")?.parse()?;
    until(&a, &client, job, "running on b", |i| {
        i.job.attempts.last().is_some_and(|x| x.status == "running")
    })
    .await?;
    // The first turn is in its rollout on `b`, and `b` has read the thread
    // the harness named, so the cut captures the session.
    let started = Instant::now();
    while !std::fs::read_to_string(home_b.join("codex-args"))
        .is_ok_and(|args| args.lines().any(|l| l == GOAL))
    {
        if started.elapsed() > WITHIN {
            return Err(format!("the first turn did not run on b:\n{}", b.log()).into());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    tokio::time::sleep(Duration::from_millis(500)).await;

    // `a` is started again held before its next launch: the new attempt's.
    a.kill()?;
    a.start(Some("before_launch:hold"))?;
    a.ok(&[
        "managed",
        "continue",
        &job.to_string(),
        "--pin",
        &a.id,
        "--operation-key",
        "continue-1",
    ])?;
    wait_for(&a.signal(), "the continuation's launch")?;
    for gone in [
        std::fs::remove_dir_all(sessions(&home_a)),
        std::fs::remove_file(home_a.join("codex-args")),
    ] {
        match gone {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
    }
    std::fs::remove_file(a.signal())?;

    let after = until(&a, &client, job, "continued", |i| {
        !i.continuations.is_empty()
    })
    .await?;
    let continuation = &after.continuations[0];
    let new = continuation.attempt;
    until(&a, &client, job, "running on a", |i| {
        i.job
            .attempts
            .iter()
            .any(|x| x.attempt == new && x.status == "running")
    })
    .await?;
    // The harness on `a` has written its turn: the first turn and this one
    // in the resumed thread, this one alone in a new one.
    let turns = if same_layout { 2 } else { 1 };
    let started = Instant::now();
    while user_turns(&sessions(&home_a)) != turns {
        if started.elapsed() > WITHIN {
            return Err(format!("the harness did not run its turn on a:\n{}", a.log()).into());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let printed = a
        .ok(&["managed", "inspect", &job.to_string()])?
        .lines()
        .find(|l| l.starts_with("continuation: "))
        .ok_or("no continuation printed")?
        .to_owned();
    let handoff = Handoff {
        achieved: continuation.achieved.clone(),
        package: continuation.package.clone(),
        printed,
        args: env_args(&home_a)?,
        recalled: std::fs::read_to_string(home_a.join("codex-recalled"))
            .ok()
            .map(|r| r.trim().to_owned()),
    };
    a.ok(&[
        "managed",
        "cancel",
        &job.to_string(),
        "--operation-key",
        "cancel-1",
    ])?;
    Ok(handoff)
}

/// The user turns the rollouts under `dir` hold, in all.
fn user_turns(dir: &Path) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .map(|entry| {
            let path = entry.path();
            if path.is_dir() {
                user_turns(&path)
            } else {
                std::fs::read_to_string(&path).map_or(0, |text| {
                    text.lines()
                        .filter(|l| l.contains(r#""role":"user""#))
                        .count()
                })
            }
        })
        .sum()
}

/// The fake Codex's arguments as it wrote them under `home`.
fn env_args(home: &Path) -> Fallible<Vec<String>> {
    Ok(std::fs::read_to_string(home.join("codex-args"))?
        .lines()
        .map(str::to_owned)
        .collect())
}

#[tokio::test(flavor = "multi_thread")]
async fn e2e_a_native_session_continues_on_a_node_with_the_same_layout() -> Fallible {
    let handoff = hand_off(true).await?;
    assert_eq!(handoff.achieved, "native_session");
    assert_eq!(handoff.package, None, "a native session needs no package");
    assert!(
        handoff.printed.ends_with("at fidelity native_session"),
        "{}",
        handoff.printed
    );
    // The new attempt resumed the thread the first turn ran in, and found
    // the first turn in it: the rollout came back only through the cut.
    assert_eq!(
        handoff.args.get(..3),
        Some(
            &[
                "exec".to_owned(),
                "resume".to_owned(),
                Env::CODEX_THREAD.to_owned()
            ][..]
        ),
        "{:?}",
        handoff.args
    );
    assert_eq!(
        handoff.recalled.as_deref(),
        Some("remember the word heliotrope")
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn e2e_a_continue_on_a_node_with_another_layout_starts_a_new_session_with_the_package()
-> Fallible {
    let handoff = hand_off(false).await?;
    assert_eq!(handoff.achieved, "new_native_session_with_package");
    let digest = handoff.package.as_deref().ok_or("no package digest")?;
    assert_eq!(digest.len(), 64);
    assert!(
        handoff
            .printed
            .contains("at fidelity new_native_session_with_package with package "),
        "{}",
        handoff.printed
    );
    assert!(
        !handoff.args.iter().any(|a| a == "resume"),
        "a new session resumes nothing: {:?}",
        handoff.args
    );
    assert_eq!(
        handoff.recalled, None,
        "no resume asked about the first turn"
    );
    Ok(())
}

mod preempt;

/// A cordon is independent of placement probes and of the job's checkpoint.
/// This uses a real socket and both real daemons, with a scripted Codex turn.
#[tokio::test(flavor = "multi_thread")]
#[expect(
    clippy::too_many_lines,
    reason = "the same attempt crosses both refusals and the successful handoff"
)]
async fn e2e_a_drain_refuses_a_busy_destination_then_relocates_the_exact_attempt() -> Fallible {
    let env = Env::new()?;
    env.install_fake_codex()?;
    let mut a = Node::new(&env, "a", Wire::TcpTls)?;
    let mut b = Node::new(&env, "b", Wire::TcpTls)?;
    for runner in [&mut a, &mut b] {
        runner.daemon_env("FAKE_CODEX_HOLD", OsString::from("1"));
        let home = env.root.join(format!("home-{}", runner.name));
        std::fs::create_dir_all(&home)?;
        runner.daemon_env("HOME", home.into_os_string());
        runner.start(None)?;
    }
    pair(&a, &b)?;
    let client = Client::new(a.state().join("fabric.sock"));
    let made = a.ok(&[
        "managed",
        "create",
        "--empty",
        "--goal",
        "remember the word fern",
        "--harness",
        "codex",
        "--drain-budget",
        "1000",
        "--operation-key",
        "drain-1",
    ])?;
    let job: JobId = made.lines().next().ok_or("missing managed id")?.parse()?;
    let before = until(&a, &client, job, "original running", |i| {
        i.job.attempts.last().is_some_and(|x| x.status == "running")
    })
    .await?;
    let attempt = before.job.attempts[0].attempt;
    let chosen = before.placements[0]
        .chosen
        .ok_or("missing placement")?
        .to_string();
    let (source, target) = if chosen == a.id { (&a, &b) } else { (&b, &a) };
    wait_for(
        &env.root
            .join(format!("home-{}", source.name))
            .join("codex-args"),
        "the first turn",
    )?;
    let movement = [
        "managed",
        "drain",
        &source.id,
        "--attempt",
        &attempt.to_string(),
        "--to",
        &target.id,
    ];
    assert!(
        !a.run(&movement)?.status.success(),
        "the source must be cordoned"
    );
    let output = a.run(&["managed", "drain", &source.id, "--json"])?;
    assert!(output.status.success() && output.stderr.is_empty());
    let value: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(value["drain"]["cordoned"], true);
    assert_eq!(
        value["drain"]["blockers"][0]["attempt"],
        attempt.to_string()
    );
    a.ok(&["managed", "drain", &target.id])?;
    assert!(!a.run(&movement)?.status.success(), "target is cordoned");
    let still = client.managed_status(job, |_| {}).await?;
    assert_eq!(still.attempts.len(), 1);
    assert_eq!(still.attempts[0].status, "running");
    a.ok(&["managed", "drain", &target.id, "--resume"])?;
    assert!(a.ok(&movement)?.contains("handoff requested"));
    let after = until(&a, &client, job, "replacement running", |i| {
        i.job.attempts.len() == 2 && i.job.attempts[1].status == "running"
    })
    .await?;
    assert_eq!(after.job.attempts[0].status, "checkpointed");
    assert!(after.job.attempts[0].snapshot.is_some());
    assert_eq!(
        after.job.attempts[1].initial_checkpoint,
        after.job.attempts[0].snapshot
    );
    assert_eq!(
        after.job.attempts[1].assigned_runner,
        Some(target.id.parse()?)
    );
    assert!(
        !a.run(&movement)?.status.success(),
        "a stale operator cannot move the replacement"
    );
    let report = client
        .managed_drain(
            source.id.parse()?,
            fabric_client::api::DrainAction::Status,
            |_| {},
        )
        .await?;
    assert!(report.cordoned && report.blockers.is_empty() && report.left_out == 0);
    a.ok(&[
        "managed",
        "cancel",
        &job.to_string(),
        "--operation-key",
        "drain-cleanup",
    ])?;
    Ok(())
}
