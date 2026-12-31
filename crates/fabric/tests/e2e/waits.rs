//! A follower waits at the node for the end of its jobs instead of polling
//! (`managed_wait`): the end shows at once, also when the node restarts or
//! the worker's link stalls while it waits, and more followers than the node
//! has places leave the node answering everything else.
//!
//! The looks of a follower back off to 5 s. The last line it printed starts
//! that backoff, so 4 s later the next look is more than 3 s away, and an
//! end shown before it came from the wait.

use std::fs;
use std::io::{BufRead as _, BufReader};
use std::process::Child;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use fabric_client::Client;
use rustix::process::{Pid, Signal, kill_process};

use crate::placement::answer;
use crate::world::{Env, Fallible, Node, Wire, finish, pair};

const QUIET: Duration = Duration::from_secs(4);
const SHOWN_WITHIN: Duration = Duration::from_secs(2);

/// Fake Codex that shows a tool start, so the follower stops looking for
/// the first activity every second, and then waits for its exit file.
fn install(env: &Env) -> Fallible {
    env.install_fake_codex()?;
    fs::rename(env.bin().join("codex"), env.bin().join("fixture-codex"))?;
    env.install(
        "codex",
        r#"#!/bin/sh
if [ "$1" = exec ]; then
    echo '{"type":"item.started","item":{"id":"item_0","type":"command_execution","command":"true","status":"in_progress"}}'
fi
exec fixture-codex "$@"
"#,
    )
}

fn submit(env: &Env, node: &Node, key: &str) -> Fallible<(String, String)> {
    let project = env.root.join("source");
    fs::create_dir_all(&project)?;
    fs::write(project.join("hello.txt"), "hello\n")?;
    let admission = answer(&node.ok(&[
        "run",
        "--repo",
        project.to_str().ok_or("path")?,
        "--include",
        "hello.txt",
        "--goal",
        "wait",
        "--operation-key",
        key,
        "--json",
    ])?)?;
    let text = |value: &serde_json::Value| value.as_str().map(str::to_owned).ok_or("no text");
    Ok((text(&admission["batch"])?, text(&admission["jobs"][0])?))
}

/// Starts `ps --watch` and returns once it has been quiet for `QUIET`.
fn follow(node: &Node, batch: &str) -> Fallible<Child> {
    let mut child = node.spawn(&["ps", batch, "--watch"])?;
    let lines = BufReader::new(child.stderr.take().ok_or("no stderr")?);
    let (said, heard) = mpsc::channel();
    std::thread::spawn(move || {
        for line in lines.lines().map_while(Result::ok) {
            let _ = said.send(line);
        }
    });
    let deadline = Instant::now() + Duration::from_mins(1);
    let mut running = false;
    loop {
        match heard.recv_timeout(QUIET) {
            Ok(line) => running |= line.contains("running"),
            Err(mpsc::RecvTimeoutError::Timeout) if running => return Ok(child),
            Err(mpsc::RecvTimeoutError::Timeout) if Instant::now() < deadline => {}
            Err(_) => {
                return Err(format!("the follower showed no running job: {}", node.log()).into());
            }
        }
    }
}

fn release(env: &Env, job: &str) -> Fallible<Instant> {
    let work = env.work(job);
    fs::write(work.join(".fake-codex-exit.new"), "0")?;
    fs::rename(
        work.join(".fake-codex-exit.new"),
        work.join(".fake-codex-exit"),
    )?;
    Ok(Instant::now())
}

fn shown(follower: Child, since: Instant) -> Fallible {
    let output = finish(follower, Duration::from_secs(30))?;
    let took = since.elapsed();
    assert!(output.status.success(), "{output:?}");
    assert!(took < SHOWN_WITHIN, "the end showed after {took:?}");
    Ok(())
}

fn owner(env: &Arc<Env>) -> Fallible<Node> {
    install(env)?;
    let mut node = Node::new(env, "owner", Wire::TcpTls)?;
    node.daemon_env("FAKE_CODEX_TEST_EXIT_FILE", "1".into());
    node.start(None)?;
    Ok(node)
}

#[test]
fn e2e_a_follower_shows_the_end_before_its_next_look() -> Fallible {
    let env = Env::new()?;
    let node = owner(&env)?;
    let (batch, job) = submit(&env, &node, "end")?;
    let follower = follow(&node, &batch)?;
    shown(follower, release(&env, &job)?)
}

/// A managing machine and the worker that gets every job.
fn with_worker(env: &Arc<Env>) -> Fallible<(Node, Node)> {
    let authority = owner(env)?;
    let mut worker = Node::new(env, "worker", Wire::TcpTls)?;
    worker.daemon_env("FAKE_CODEX_TEST_EXIT_FILE", "1".into());
    worker.start(None)?;
    pair(&worker, &authority)?;
    authority.ok(&["node", "add", &worker.id, &worker.addr()])?;
    authority.ok(&["managed", "drain", &authority.id])?;
    Ok((authority, worker))
}

#[test]
fn e2e_a_follower_that_waits_shows_the_end_after_a_node_restart() -> Fallible {
    let env = Env::new()?;
    let (mut authority, _worker) = with_worker(&env)?;
    let (batch, job) = submit(&env, &authority, "restart")?;
    let follower = follow(&authority, &batch)?;
    authority.kill()?;
    authority.start(None)?;
    release(&env, &job)?;
    let output = finish(follower, Duration::from_mins(1))?;
    assert!(output.status.success(), "{output:?}\n{}", authority.log());
    Ok(())
}

#[test]
fn e2e_a_follower_that_waits_shows_an_end_the_link_held_back() -> Fallible {
    let env = Env::new()?;
    let (authority, worker) = with_worker(&env)?;
    let (batch, job) = submit(&env, &authority, "link")?;
    let follower = follow(&authority, &batch)?;
    let pid =
        Pid::from_raw(i32::try_from(worker.daemon_pid().ok_or("no worker")?)?).ok_or("pid")?;
    // The worker answers nothing while the agent ends.
    kill_process(pid, Signal::STOP)?;
    release(&env, &job)?;
    std::thread::sleep(Duration::from_secs(1));
    kill_process(pid, Signal::CONT)?;
    shown(follower, Instant::now())
}

#[tokio::test(flavor = "multi_thread")]
async fn e2e_more_waiting_followers_than_places_leave_the_node_answering() -> Fallible {
    let env = Env::new()?;
    let node = owner(&env)?;
    let (_, job) = submit(&env, &node, "crowd")?;
    let client = Client::new(node.state().join("fabric.sock"));
    let id = job.parse()?;
    // Other jobs stay quiet, so only this job's end moves its mark.
    let deadline = Instant::now() + Duration::from_secs(30);
    let running = |a: &fabric_client::api::ManagedAttempt| a.status == "running";
    while !client
        .managed_inspect(id, |_| {})
        .await?
        .job
        .attempts
        .iter()
        .any(running)
    {
        assert!(Instant::now() < deadline, "{}", node.log());
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let seen = client.managed_wait(&[], None, 0).await?.changes;
    let crowd: Vec<_> = (0..100)
        .map(|_| {
            let client = client.clone();
            tokio::spawn(async move {
                let from = Instant::now();
                let waited = client.managed_wait(&[id], Some(seen), 60_000).await;
                (waited.map(|waited| waited.changed), from.elapsed())
            })
        })
        .collect();
    tokio::time::sleep(Duration::from_secs(1)).await;
    let from = Instant::now();
    client.managed_inspect(id, |_| {}).await?;
    let (_, other) = submit(&env, &node, "beside")?;
    node.ok(&["managed", "cancel", &other])?;
    assert!(
        from.elapsed() < Duration::from_secs(8),
        "{:?}",
        from.elapsed()
    );
    node.ok(&["managed", "cancel", &job])?;
    let (mut told, mut turned_away) = (0, 0);
    for waiter in crowd {
        let (changed, took) = waiter.await?;
        // No place: answered at once, and that client polls.
        if changed? {
            told += 1;
        } else {
            assert!(took < Duration::from_secs(1), "{took:?}");
            turned_away += 1;
        }
    }
    assert_eq!((told, turned_away), (64, 36));
    Ok(())
}
