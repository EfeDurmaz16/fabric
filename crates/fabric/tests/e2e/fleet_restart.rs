//! A batch on two machines: it spreads over both and over both agents, and
//! when one machine dies its jobs start again on the other. Two daemons on
//! one host with homes of their own; the agents are stand-ins that wait to
//! be let go, so the loss always comes while they work.
use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::placement::answer;
use crate::world::{Env, Fallible, Node, Wire, pair};

/// Ten seconds of silence, ten more of patience, a probe and a launch.
const RESTARTED_WITHIN: Duration = Duration::from_mins(1);

struct Pair {
    env: Arc<Env>,
    owner: Node,
    other: Node,
    project: PathBuf,
}

pub(crate) fn home(env: &Env, name: &str) -> PathBuf {
    env.root.join(format!("home-{name}"))
}

/// Agents that write which machine ran them and then wait for `release`.
pub(crate) fn waiting_agents() -> Fallible<Arc<Env>> {
    let env = Env::new()?;
    env.install_fake_codex()?;
    env.install_fake_claude()?;
    for name in ["codex", "claude"] {
        fs::rename(
            env.bin().join(name),
            env.bin().join(format!("fixture-{name}")),
        )?;
        env.install(
            name,
            &format!(
                r#"#!/bin/sh
if [ "$1" = exec ] || [ "$1" = -p ]; then
    for arg do last=$arg; done
    # A job that started before is told so after its goal.
    last=$(printf '%s\n' "$last" | head -n 1)
    printf '%s by {name} on %s\n' "$last" "${{HOME##*/home-}}" > "$last.txt"
    while [ ! -f "$HOME/release" ]; do sleep 0.1; done
fi
exec fixture-{name} "$@"
"#
            ),
        )?;
    }
    Ok(env)
}

/// A running machine with a home of its own.
pub(crate) fn machine(env: &Arc<Env>, name: &'static str) -> Fallible<Node> {
    let mut node = Node::new(env, name, Wire::TcpTls)?;
    let home = home(env, name);
    fs::create_dir(&home)?;
    node.daemon_env("HOME", home.into_os_string());
    node.daemon_env("FAKE_CODEX_BURST_DELAY", "0.1".into());
    node.start(None)?;
    Ok(node)
}

fn two_machines() -> Fallible<Pair> {
    let env = waiting_agents()?;
    let owner = machine(&env, "owner")?;
    let other = machine(&env, "other")?;
    pair(&owner, &other)?;
    let project = env.root.join("source");
    fs::create_dir(&project)?;
    fs::write(project.join("hello.txt"), "original\n")?;
    Ok(Pair {
        env,
        owner,
        other,
        project,
    })
}

impl Pair {
    fn run(&self, more: &[&str]) -> Fallible<Value> {
        let project = self.project.to_str().ok_or("project")?;
        let base = ["run", "--repo", project, "--include", "hello.txt", "--json"];
        answer(&self.owner.ok(&[&base[..], more].concat())?)
    }

    fn inspect(&self, job: &str) -> Fallible<Value> {
        answer(&self.owner.ok(&["managed", "inspect", job, "--json"])?)
    }

    fn release(&self, name: &str) -> Fallible {
        Ok(fs::write(home(&self.env, name).join("release"), "")?)
    }

    /// Polls every job until `done` holds for its attempts.
    fn until(
        &self,
        jobs: &[String],
        what: &str,
        done: impl Fn(&[Value]) -> bool,
    ) -> Fallible<Vec<Vec<Value>>> {
        let started = Instant::now();
        loop {
            let mut all = Vec::new();
            for job in jobs {
                let found = self.inspect(job)?;
                let attempts = found["job"]["job"]["attempts"]
                    .as_array()
                    .ok_or_else(|| format!("no attempts: {found}"))?;
                all.push(attempts.clone());
            }
            if all.iter().all(|attempts| done(attempts)) {
                return Ok(all);
            }
            if started.elapsed() > RESTARTED_WITHIN {
                return Err(format!(
                    "{what}: {all:#?}\nowner:\n{}\nother:\n{}",
                    self.owner.log(),
                    self.other.log()
                )
                .into());
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}

fn jobs(admission: &Value) -> Fallible<Vec<String>> {
    admission["jobs"]
        .as_array()
        .ok_or("jobs")?
        .iter()
        .map(|id| Ok(id.as_str().ok_or("job")?.to_owned()))
        .collect()
}

fn runner(attempt: &Value) -> String {
    attempt["assigned_runner"]
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

#[test]
fn a_batch_uses_both_machines_and_survives_the_loss_of_one() -> Fallible {
    let mut pair = two_machines()?;
    let goals = [
        "--goal",
        "one",
        "--goal",
        "two",
        "--goal",
        "three",
        "--goal",
        "four",
        "--harness",
        "claude,codex",
    ];
    let admission = pair.run(&goals)?;
    let batch = admission["batch"].as_str().ok_or("batch")?.to_owned();
    let ids = jobs(&admission)?;
    let first = pair.until(&ids, "all jobs running", |attempts| {
        attempts.len() == 1 && attempts[0]["status"] == "running"
    })?;
    let mut spread = BTreeMap::new();
    for attempts in &first {
        *spread.entry(runner(&attempts[0])).or_insert(0) += 1;
    }
    assert_eq!(
        spread,
        BTreeMap::from([(pair.owner.id.clone(), 2), (pair.other.id.clone(), 2)]),
        "the batch did not spread evenly"
    );

    pair.other.kill()?;
    let after = pair.until(&ids, "every job running on the owner", |attempts| {
        attempts
            .last()
            .is_some_and(|a| a["status"] == "running" && runner(a) == pair.owner.id)
    })?;
    for (before, after) in first.iter().zip(&after) {
        let lost = runner(&before[0]) == pair.other.id;
        assert_eq!(after.len(), if lost { 2 } else { 1 }, "{after:?}");
        if lost {
            assert_eq!(after[0]["status"], "superseded");
        }
    }

    // The lost machine comes back and its agents would finish at once. The
    // job already belongs to the owner, so nothing it did counts.
    pair.release("other")?;
    pair.other.start(None)?;
    pair.release("owner")?;
    let done = answer(&pair.owner.ok(&["ps", &batch, "--watch", "--json"])?)?;
    assert_eq!(done["succeeded"], 4, "{done}");
    let last = pair.until(&ids, "finished", |_| true)?;
    for (after, last) in after.iter().zip(&last) {
        assert_eq!(after.len(), last.len(), "a job ran again: {last:?}");
    }
    let diff = answer(&pair.owner.ok(&["diff", &batch, "--json"])?)?;
    for (i, by) in [
        "one by claude",
        "two by codex",
        "three by claude",
        "four by codex",
    ]
    .iter()
    .enumerate()
    {
        let changes = diff["alternatives"][i]["changes"].to_string();
        // Each machine signs its edit, so the late one would show here.
        let by = format!("{by} on owner");
        assert!(changes.contains(&by), "goal {i}: {changes}");
    }
    // Sending the same command again finds the same batch.
    assert_eq!(pair.run(&goals)?, admission);
    Ok(())
}

#[test]
fn a_job_with_no_restart_waits_for_a_person() -> Fallible {
    let mut pair = two_machines()?;
    let goals = ["--goal", "one", "--goal", "two"];
    let admission = pair.run(&[&goals[..], &["--no-restart"]].concat())?;
    assert_ne!(
        admission["batch"],
        pair.run(&[&goals[..], &["--plan"]].concat())?["batch"]
    );
    let ids = jobs(&admission)?;
    let first = pair.until(&ids, "both running", |attempts| {
        attempts.len() == 1 && attempts[0]["status"] == "running"
    })?;
    pair.other.kill()?;
    let lost: Vec<String> = ids
        .iter()
        .zip(&first)
        .filter(|(_, attempts)| runner(&attempts[0]) == pair.other.id)
        .map(|(id, _)| id.clone())
        .collect();
    assert_eq!(lost.len(), 1, "{first:?}");
    pair.until(&lost, "the lost job unknown", |attempts| {
        attempts[0]["status"] == "unknown"
    })?;
    // Well past the time a restart takes.
    std::thread::sleep(Duration::from_secs(14));
    let still = pair.until(&lost, "still unknown", |_| true)?;
    assert_eq!(still[0].len(), 1, "{still:?}");
    assert_eq!(still[0][0]["status"], "unknown");
    pair.release("owner")?;
    pair.release("other")
}
