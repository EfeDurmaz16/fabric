//! Opt-in hedge of one fixed, pure sort. The scheduler still gives each
//! managed job only one live grant. Nothing accepts a caller's command.
use super::{branch_attempt, cut_branch, wait_for_branch};
use crate::checkpoint_producers::producer_gate;
use crate::checkpoint_review::review;
use crate::partition::{isolated_home, workspace};
use crate::world::{Env, Fallible, Node, Wire, alive, pair, read_pid, wait_for};
use fabric_client::Client;
use fabric_client::api::{ManagedReviewStatus, SystemPath};
use fabric_core::id::SnapshotId;
use fabric_core::managed::{AcceptedCheckpointPair, AttemptStatus};
use fabric_journal::{FILE_NAME, Journal};
use std::fs::{self, File};
use std::io::{ErrorKind, Write};
use std::path::Path;
use std::time::Duration;
use tempfile::NamedTempFile;

const SORTED: &[u8] = b"ant\nbee\nbee\nyak\n";
const LIMIT: Duration = Duration::from_secs(30);

// Publish just the bytes verified by the coordinator, never a path into
// the worker. A late writer cannot replace the winner even after restart.
fn publish(root: &Path, evidence: &str, bytes: &[u8]) -> Fallible<bool> {
    if bytes != SORTED {
        return Ok(false);
    }
    let mut staging = NamedTempFile::new_in(root)?;
    writeln!(staging, "{evidence}")?;
    staging.write_all(bytes)?;
    staging.as_file().sync_all()?;
    match staging.persist_noclobber(root.join("winner")) {
        Ok(_) => {
            File::open(root)?.sync_all()?;
            Ok(true)
        }
        Err(err) if err.error.kind() == ErrorKind::AlreadyExists => Ok(false),
        Err(err) => Err(err.into()),
    }
}

#[test]
fn wrong_bytes_and_concurrent_late_writers_cannot_replace_a_winner() -> Fallible {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    assert!(!publish(root, "invalid", b"ant\nbee\nyak\n")?);
    assert!(!root.join("winner").exists());
    std::thread::scope(|s| {
        let first = s.spawn(|| publish(root, "first", SORTED).unwrap());
        let second = s.spawn(|| publish(root, "second", SORTED).unwrap());
        assert_ne!(first.join().unwrap(), second.join().unwrap());
    });
    let winner = fs::read(root.join("winner"))?;
    assert!(!publish(root, "late", SORTED)?);
    assert_eq!(fs::read(root.join("winner"))?, winner);
    Ok(())
}

fn install(env: &Env) -> Fallible {
    env.install_fake_codex()?;
    let script = fs::read_to_string(env.bin().join("codex"))?;
    let guard = r#"[ -z "$FAKE_CODEX_HOLD" ]"#;
    assert!(script.contains(guard));
    let sort = r#"[ "$prompt" = fixture-sort ] || exit 1
LC_ALL=C sort words > sorted || exit 1
if [ -f "$FABRIC_HOME/corrupt" ]; then printf "ant\nbee\nyak\n" > sorted || exit 1; fi
echo "$$" > "$FABRIC_HOME/sort-pid" || exit 1
if [ ! -f "$FABRIC_HOME/slow" ]; then
    : > "$FABRIC_HOME/sort-ready" || exit 1
fi
IFS= read -r release < "$FABRIC_HOME/f7-gate-sort" || exit 1
[ "$release" = release ] || exit 1
exit 0
"#;
    env.install("codex", &script.replacen(guard, sort, 1))
}

struct CopyJob {
    checkpoint: AcceptedCheckpointPair,
    gate: File,
    pid: i32,
}

async fn start(authority: &Node, worker: &Node, base: SnapshotId, key: &str) -> Fallible<CopyJob> {
    let gate = producer_gate(worker, "sort")?;
    let job = authority
        .ok(&[
            "managed",
            "create",
            "--snapshot",
            &base.to_string(),
            "--goal",
            "fixture-sort",
            "--harness",
            "codex",
            "--pin",
            &worker.id,
            "--operation-key",
            key,
            "--disk-bytes",
            "1048576",
        ])?
        .lines()
        .next()
        .ok_or("missing sort job")?
        .parse()?;
    let journal = Journal::open(&authority.state().join("managed").join(FILE_NAME))?;
    let token = branch_attempt(&journal, job, worker, base).await?;
    let pid = read_pid(&worker.state().join("sort-pid"))?;
    let checkpoint = cut_branch(authority, &journal, token, base, &format!("cut-{key}")).await?;
    Ok(CopyJob {
        checkpoint,
        gate,
        pid,
    })
}

async fn finish(
    authority: &Node,
    journal: &Journal,
    worker: &Node,
    mut copy: CopyJob,
    root: &Path,
) -> Fallible<bool> {
    let pair = copy.checkpoint;
    let token = pair.token();
    copy.gate.write_all(b"release\n")?;
    wait_for_branch(journal, token.job, LIMIT, |s| {
        (s.attempt(token.attempt)?.status == AttemptStatus::Succeeded).then_some(())
    })
    .await?;
    // Make a workspace read provably wrong. The actual review must still pass.
    fs::write(
        workspace(worker, token.job).join("sorted"),
        b"changed after capture",
    )?;
    let preview = review(authority, pair, pair.base())?;
    assert_eq!(preview.status, ManagedReviewStatus::Ready);
    let result = fs::read(preview.directory.as_path().join("child/sorted"))?;
    let evidence = format!(
        "{} {} {} {} {}",
        pair.base(),
        token.job,
        token.attempt,
        token.generation.get(),
        pair.result()
    );
    let accepted = publish(root, &evidence, &result)?;
    if accepted {
        assert!(fs::read(root.join("winner"))?.starts_with(evidence.as_bytes()));
    }
    Ok(accepted)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Scenario {
    Fast,
    Straggler,
    CorruptReplica,
}

async fn run(scenario: Scenario) -> Fallible {
    let slow = scenario != Scenario::Fast;
    let env = Env::new()?;
    install(&env)?;
    let mut authority = Node::new(&env, "authority", Wire::TcpTls)?;
    let mut first = Node::new(&env, "first", Wire::TcpTls)?;
    let mut other = Node::new(&env, "other", Wire::TcpTls)?;
    authority.start(None)?;
    for worker in [&mut first, &mut other] {
        let home = isolated_home(worker);
        fs::create_dir(&home)?;
        worker.daemon_env("HOME", home.into_os_string());
        worker.start(None)?;
        pair(&authority, worker)?;
    }
    let client = Client::new(authority.state().join("fabric.sock"));
    let source = env.root.join("input");
    fs::create_dir(&source)?;
    fs::write(source.join("words"), b"bee\nyak\nant\nbee\n")?;
    let base = client
        .managed_import(
            SystemPath::parse(source.to_str().ok_or("input path")?)?,
            Vec::new(),
            |_| {},
        )
        .await?
        .snapshot;
    if slow {
        fs::write(first.state().join("slow"), b"")?;
    }
    let primary = start(&authority, &first, base, "primary").await?;
    let journal = Journal::open(&authority.state().join("managed").join(FILE_NAME))?;
    let ready = first.state().join("sort-ready");
    let delay = Duration::from_millis(250);
    let started = std::time::Instant::now();
    while !ready.exists() && started.elapsed() < delay {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    if ready.exists() {
        assert!(!slow);
        assert!(finish(&authority, &journal, &first, primary, &env.root).await?);
        assert_eq!(client.managed_list(|_| {}).await?.jobs.len(), 1);
        return Ok(());
    }
    assert!(slow && started.elapsed() >= delay && alive(primary.pid));
    if scenario == Scenario::CorruptReplica {
        fs::write(other.state().join("corrupt"), b"")?;
    }
    let backup = start(&authority, &other, base, "replica").await?;
    wait_for(&other.state().join("sort-ready"), "replica ready")?;
    assert!(alive(primary.pid) && alive(backup.pid));
    assert_ne!(
        primary.checkpoint.token().job,
        backup.checkpoint.token().job
    );
    if !finish(&authority, &journal, &other, backup, &env.root).await? {
        assert!(scenario == Scenario::CorruptReplica);
        assert!(!env.root.join("winner").exists());
        assert!(alive(primary.pid));
        assert!(finish(&authority, &journal, &first, primary, &env.root).await?);
        return Ok(());
    }
    assert!(scenario == Scenario::Straggler);
    let winner = fs::read(env.root.join("winner"))?;
    let token = primary.checkpoint.token();
    authority.ok(&[
        "managed",
        "cancel",
        &token.job.to_string(),
        "--operation-key",
        "cancel-loser",
    ])?;
    wait_for_branch(&journal, token.job, LIMIT, |s| {
        (s.attempt(token.attempt)?.status == AttemptStatus::Cancelled && !alive(primary.pid))
            .then_some(())
    })
    .await?;
    // Even a real, previously acknowledged result cannot pass the review
    // path after cancellation, and a late local publish cannot clobber it.
    let Err(refusal) = review(&authority, primary.checkpoint, base) else {
        return Err("cancelled result passed review".into());
    };
    assert!(
        refusal
            .to_string()
            .contains("current successful primary attempt"),
        "{refusal}"
    );
    assert!(!publish(&env.root, "late-primary", SORTED)?);
    assert_eq!(fs::read(env.root.join("winner"))?, winner);
    assert_eq!(client.managed_list(|_| {}).await?.jobs.len(), 2);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "opt-in hedging experiment with fixed sort, scripted harness and local daemons"]
async fn e2e_hedge_only_a_straggler_and_publish_one_verified_sort() -> Fallible {
    run(Scenario::Fast).await?;
    run(Scenario::Straggler).await?;
    run(Scenario::CorruptReplica).await
}
