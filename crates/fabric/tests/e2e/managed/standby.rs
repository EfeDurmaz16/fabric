//! The local writer can disappear without surrendering its kernel
//! lock (a stalled process). Only actual exit permits succession.

use std::fs;
use std::process::{Child, Stdio};
use std::time::{Duration, Instant};

use fabric_core::id::NodeId;
use rustix::process::{Pid, Signal, kill_process};

use super::{create, started};
use crate::world::{Env, Fallible, Node, Wire};

struct Guard(Child);

impl Drop for Guard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn arm(env: &Env, node: &Node) -> Fallible<Guard> {
    let path = env.root.join("standby.log");
    let mut guard = Guard(
        env.command(env.fabric(), node.state())
            .args([
                "serve",
                "--standby-for",
                &node.id,
                "--listen",
                &node.addr(),
                "--wire",
                "tcp-tls",
            ])
            .stderr(fs::File::create(&path)?)
            .stdout(Stdio::null())
            .spawn()?,
    );
    let start = Instant::now();
    loop {
        let log = fs::read_to_string(&path)?;
        if log.contains("standby armed") {
            return Ok(guard);
        }
        if guard.0.try_wait()?.is_some() || start.elapsed() > Duration::from_secs(20) {
            return Err(format!("standby failed to arm: {log}").into());
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn e2e_standby_refuses_a_partition_then_recovers_the_last_commit_after_kill() -> Fallible {
    let env = Env::new()?;
    let (mut node, client, repo) = started(&env)?;
    let first = create(&client, &repo, "before", "first").await??;
    let mut standby = arm(&env, &node)?;
    let last = create(&client, &repo, "after", "last").await??;
    let pid = Pid::from_raw(i32::try_from(node.daemon_pid().ok_or("no daemon")?)?).ok_or("pid")?;
    kill_process(pid, Signal::STOP)?;
    let socket = node.state().join("fabric.sock");
    fs::remove_file(&socket)?;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!socket.exists(), "the standby took over without the lock");
    assert!(standby.0.try_wait()?.is_none());
    node.kill()?;
    let start = Instant::now();
    while !node.run(&["node", "id"])?.status.success() {
        if standby.0.try_wait()?.is_some() || start.elapsed() > Duration::from_secs(20) {
            return Err(fs::read_to_string(env.root.join("standby.log"))?.into());
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(
        node.ok(&["node", "id"])?.lines().next(),
        Some(node.id.as_str())
    );
    for (key, goal, record) in [("before", "first", first), ("after", "last", last)] {
        let replay = create(&client, &repo, key, goal).await??;
        assert!(replay.replayed);
        assert_eq!(
            (replay.job.job, replay.operation),
            (record.job.job, record.operation)
        );
    }
    assert_eq!(client.managed_list(|_| {}).await?.jobs.len(), 2);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn e2e_standby_never_bootstraps_or_accepts_replaced_state() -> Fallible {
    let env = Env::new()?;
    let empty = Node::new(&env, "empty", Wire::TcpTls)?;
    let wrong = NodeId::from_bytes([77; 32]).to_string();
    empty.fails(&["serve", "--standby-for", &wrong])?;
    assert!(!empty.state().join("node.key").exists());
    assert!(!empty.state().join("daemon.lock").exists());
    let (mut node, client, repo) = started(&env)?;
    create(&client, &repo, "existing", "job").await??;
    assert!(
        node.fails(&["serve", "--standby-for", &wrong])?
            .contains("unexpected standby authority")
    );
    let mut standby = arm(&env, &node)?;
    let path = node.state().join("node.key");
    fs::rename(&path, env.root.join("original"))?;
    fs::copy(env.root.join("original"), &path)?;
    node.kill()?;
    let start = Instant::now();
    while standby.0.try_wait()?.is_none() {
        assert!(start.elapsed() < Duration::from_secs(20));
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        fs::read_to_string(env.root.join("standby.log"))?.contains("state changed while waiting")
    );
    assert!(
        node.fails(&["serve", "--standby-for", &node.id])?
            .contains("requires an active local authority")
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn e2e_standby_refuses_a_foreign_journal_before_recovery() -> Fallible {
    let env = Env::new()?;
    let (mut node, client, repo) = started(&env)?;
    create(&client, &repo, "before", "retained").await??;
    node.kill()?;
    // Simulate an operator restoring the wrong database. Keep a writer
    // lock through arming, then release it exactly as process exit does.
    let lock = fs::File::open(node.state().join("daemon.lock"))?;
    lock.lock()?;
    let path = node.state().join("managed");
    fs::rename(&path, env.root.join("saved"))?;
    fs::create_dir(&path)?;
    let journal = path.join(fabric_journal::FILE_NAME);
    // A writable open would migrate this old journal before refusing it.
    let original = include_bytes!("../../../../fabric-journal/tests/fixtures/v1.sqlite");
    fs::write(&journal, original)?;
    let mut standby = arm(&env, &node)?;
    drop(lock);
    let start = Instant::now();
    while standby.0.try_wait()?.is_none() {
        assert!(start.elapsed() < Duration::from_secs(20));
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let log = fs::read_to_string(env.root.join("standby.log"))?;
    assert!(
        log.contains("journal belongs to another authority"),
        "{log}"
    );
    assert_eq!(fs::read(&journal)?.as_slice(), original.as_slice());
    Ok(())
}
