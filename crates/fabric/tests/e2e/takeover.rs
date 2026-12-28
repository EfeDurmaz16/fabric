//! Another machine goes on with the jobs (ADR 0037): laptop manages them,
//! desk is its backup, and both and cloud run them. Three daemons on one
//! host with homes of their own; the agents are stand-ins that wait to be
//! let go, so every loss comes while they work.
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal, kill_process};
use serde_json::{Value, json};

use crate::fleet_restart::{home, machine, waiting_agents};
use crate::placement::answer;
use crate::world::{Env, Fallible, Node, pair};

/// A silent machine is given up after 20 seconds, and starts take some more.
const WITHIN: Duration = Duration::from_mins(2);
/// Longer than a backup that is there says nothing.
const SLEEP: Duration = Duration::from_secs(26);

struct Fleet {
    env: Arc<Env>,
    laptop: Node,
    desk: Node,
    cloud: Node,
    project: PathBuf,
}

fn fleet() -> Fallible<Fleet> {
    let env = waiting_agents()?;
    let laptop = machine(&env, "laptop")?;
    let desk = machine(&env, "desk")?;
    let cloud = machine(&env, "cloud")?;
    pair(&laptop, &desk)?;
    pair(&laptop, &cloud)?;
    pair(&desk, &cloud)?;
    let project = env.root.join("source");
    fs::create_dir(&project)?;
    fs::write(project.join("hello.txt"), "original\n")?;
    let fleet = Fleet {
        env,
        laptop,
        desk,
        cloud,
        project,
    };
    fleet.git(&["init", "-q"])?;
    fleet.git(&["add", "hello.txt"])?;
    fleet.git(&["commit", "-qm", "base"])?;
    Ok(fleet)
}

fn json_of(node: &Node, args: &[&str]) -> Fallible<Value> {
    answer(&node.ok(&[args, &["--json"]].concat())?)
}

/// Asks `node` until `done` holds for the answer.
fn until(node: &Node, args: &[&str], what: &str, done: impl Fn(&Value) -> bool) -> Fallible<Value> {
    let started = Instant::now();
    loop {
        let said = json_of(node, args)?;
        if done(&said) {
            return Ok(said);
        }
        if started.elapsed() > WITHIN {
            return Err(format!("{what}: {said:#}\n{}", node.log()).into());
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn all_jobs(said: &Value, state: &str) -> bool {
    said["outcomes"]
        .as_array()
        .is_some_and(|jobs| !jobs.is_empty() && jobs.iter().all(|job| job["state"] == state))
}

impl Fleet {
    fn run(&self, on: &Node, goals: &[&str]) -> Fallible<String> {
        let project = self.project.to_str().ok_or("project")?;
        let mut args = vec!["run", "--repo", project];
        for goal in goals {
            args.extend(["--goal", goal]);
        }
        let admission = json_of(on, &args)?;
        Ok(admission["batch"].as_str().ok_or("batch")?.to_owned())
    }

    /// What `on` says when it does not take a job.
    fn refused(&self, on: &Node, goal: &str) -> Fallible<String> {
        let project = self.project.to_str().ok_or("project")?;
        on.fails(&["run", "--repo", project, "--goal", goal])
    }

    fn git(&self, args: &[&str]) -> Fallible {
        let mut git = self.env.command("git", self.laptop.state());
        git.current_dir(&self.project).args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
        ]);
        let output = git.args(args).output()?;
        if output.status.success() {
            return Ok(());
        }
        Err(format!("git {args:?}: {output:?}").into())
    }

    /// Takes the result of `job` into desk's own checkout of the project.
    fn accept_on_desk(&self, batch: &str, job: &str) -> Fallible<String> {
        let checkout = self.env.root.join("checkout");
        self.git(&["clone", "-q", ".", checkout.to_str().ok_or("checkout")?])?;
        let accept = |more: &[&str]| -> Fallible<Value> {
            let mut fabric = self.env.command(self.env.fabric(), self.desk.state());
            let args = ["accept", batch, "--job", job, "--json"];
            let output = fabric
                .current_dir(&checkout)
                .args(args)
                .args(more)
                .output()?;
            if output.status.success() {
                return answer(&String::from_utf8(output.stdout)?);
            }
            Err(format!("accept {more:?}: {output:?}").into())
        };
        let preview = accept(&[])?;
        accept(&["--apply", preview["digest"].as_str().ok_or("digest")?])?;
        // The stand-in writes one file, named by its goal.
        let file = preview["files"][0].as_str().ok_or("files")?;
        Ok(fs::read_to_string(checkout.join(file))?)
    }

    fn release(&self, name: &str) -> Fallible {
        Ok(fs::write(home(&self.env, name).join("release"), "")?)
    }

    /// desk has the list as it is, with every file of it.
    fn copied(&self, after_ms: u64) -> Fallible {
        until(&self.laptop, &["backup"], "a copy on desk", |said| {
            let backup = &said["backup"]["backup"];
            backup["files_missing"] == 0
                && backup["copied_at_ms"]
                    .as_u64()
                    .is_some_and(|at| at >= after_ms)
        })
        .map(drop)
    }
}

fn now_ms() -> Fallible<u64> {
    let since = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?;
    Ok(u64::try_from(since.as_millis())?)
}

fn signal(node: &Node, signal: Signal) -> Fallible {
    let pid = node.daemon_pid().ok_or("it does not run")?;
    let pid = Pid::from_raw(i32::try_from(pid)?).ok_or("pid")?;
    Ok(kill_process(pid, signal)?)
}

/// laptop answers, so its list as it is now goes to desk: also the job it
/// got a moment ago, and what it finished before desk was its backup.
#[test]
fn a_manager_that_answers_hands_over_every_job() -> Fallible {
    let fleet = fleet()?;
    let said = fleet.desk.fails(&["takeover", "--yes"])?;
    assert!(said.contains("keeps no copy"), "{said}");
    for name in ["laptop", "desk", "cloud"] {
        fleet.release(name)?;
    }
    let done = fleet.run(&fleet.laptop, &["early", "bird"])?;
    until(&fleet.laptop, &["ps", &done], "the first batch", |said| {
        all_jobs(said, "succeeded")
    })?;
    for name in ["laptop", "desk", "cloud"] {
        fs::remove_file(home(&fleet.env, name).join("release"))?;
    }

    let chosen = json_of(&fleet.laptop, &["backup", &fleet.desk.id])?;
    let backup = &chosen["backup"]["backup"];
    assert_eq!(backup["node"], json!(fleet.desk.id), "{chosen}");
    assert!(backup["copied_at_ms"].is_u64(), "no first copy: {chosen}");
    assert!(backup["cannot_reach"].is_null(), "{chosen}");
    fleet.copied(0)?;

    let late = fleet.run(&fleet.laptop, &["one", "two", "three"])?;
    until(&fleet.laptop, &["ps", &late], "all running", |said| {
        all_jobs(said, "running")
    })?;
    // Without a yes it says what it would do, and does nothing.
    let said = fleet.desk.fails(&["takeover"])?;
    assert!(said.contains("needs a yes"), "{said}");
    assert!(said.contains("so no job is lost"), "{said}");
    assert!(
        said.contains("3 jobs are not finished. 3 run now"),
        "{said}"
    );
    let last = fleet.run(&fleet.laptop, &["at the last moment"])?;

    let taken = json_of(&fleet.desk, &["takeover", "--yes"])?;
    assert_eq!(taken["takeover"]["how"], "planned", "{taken}");
    assert_eq!(taken["takeover"]["unfinished"], 4, "{taken}");
    let said = fleet.refused(&fleet.laptop, "too late")?;
    assert!(said.contains(&fleet.desk.id), "{said}");
    let said = json_of(&fleet.laptop, &["backup"])?;
    assert_eq!(said["backup"]["managed_by"], json!(fleet.desk.id));

    for name in ["laptop", "desk", "cloud"] {
        fleet.release(name)?;
    }
    for batch in [&done, &late, &last] {
        until(&fleet.desk, &["ps", batch], "the batch on desk", |said| {
            all_jobs(said, "succeeded")
        })?;
        // The result itself is there, also of a job that ended before.
        let diff = json_of(&fleet.desk, &["diff", batch])?;
        let results = diff["alternatives"].as_array().ok_or("alternatives")?;
        for result in results {
            let changes = result["changes"].to_string();
            assert!(changes.contains("by codex on "), "{diff}");
        }
    }
    let first = json_of(&fleet.desk, &["ps", &done])?;
    let job = first["outcomes"][0]["job"].as_str().ok_or("job")?;
    let accepted = fleet.accept_on_desk(&done, job)?;
    assert!(accepted.contains("by codex on "), "{accepted}");
    Ok(())
}

/// laptop is frozen, as a closed lid freezes it, and desk goes on with the
/// copy. laptop wakes, thinks for a moment that it still manages the jobs,
/// hears that it does not and stops what it runs.
#[test]
fn a_manager_that_wakes_up_after_a_takeover_stops() -> Fallible {
    let mut fleet = fleet()?;
    json_of(&fleet.laptop, &["backup", &fleet.desk.id])?;
    let batch = fleet.run(&fleet.laptop, &["one", "two", "three"])?;
    let before = until(&fleet.laptop, &["ps", &batch], "all running", |said| {
        all_jobs(said, "running")
    })?;
    fleet.copied(now_ms()?)?;
    signal(&fleet.laptop, Signal::STOP)?;

    let taken = json_of(&fleet.desk, &["takeover", "--yes"])?;
    assert_eq!(taken["takeover"]["how"], "lost", "{taken}");
    assert_eq!(taken["takeover"]["restarting_count"], 3, "{taken}");
    // Every job starts again, on a machine that is there.
    let after = until(&fleet.desk, &["ps", &batch], "running again", |said| {
        all_jobs(said, "running")
            && said["outcomes"].as_array().is_some_and(|jobs| {
                jobs.iter()
                    .all(|job| job["runner"] != json!(fleet.laptop.id))
            })
    })?;
    assert_ne!(before["outcomes"], after["outcomes"]);

    signal(&fleet.laptop, Signal::CONT)?;
    until(&fleet.laptop, &["backup"], "laptop hears of it", |said| {
        said["backup"]["managed_by"] == json!(fleet.desk.id)
    })?;
    // Its agents would finish at once now, and nothing they did counts.
    fleet.release("laptop")?;
    fleet.release("desk")?;
    fleet.release("cloud")?;
    until(&fleet.desk, &["ps", &batch], "done on desk", |said| {
        all_jobs(said, "succeeded")
    })?;
    let diff = json_of(&fleet.desk, &["diff", &batch])?;
    let changes = diff["alternatives"].to_string();
    assert_eq!(changes.matches("by codex on ").count(), 3, "{diff}");
    assert!(!changes.contains("on laptop"), "{diff}");

    // It stays so after a restart, and the jobs can come back.
    fleet.laptop.kill()?;
    fleet.laptop.start(None)?;
    let said = json_of(&fleet.laptop, &["backup"])?;
    assert_eq!(said["backup"]["managed_by"], json!(fleet.desk.id), "{said}");
    json_of(&fleet.desk, &["backup", &fleet.laptop.id])?;
    let back = json_of(&fleet.laptop, &["takeover", "--yes"])?;
    assert_eq!(back["takeover"]["how"], "planned", "{back}");
    let again = json_of(&fleet.laptop, &["ps", &batch])?;
    assert!(all_jobs(&again, "succeeded"), "{again}");
    let more = fleet.run(&fleet.laptop, &["and one more"])?;
    until(&fleet.laptop, &["ps", &more], "a job after it", |said| {
        all_jobs(said, "succeeded")
    })?;
    drop(fleet.cloud);
    Ok(())
}

/// laptop is off while desk takes over. Its person gives a job as soon as it
/// is on again, and desk needs a moment to answer: the job is refused with
/// the name of desk, and not taken by a list that nobody goes on with.
#[test]
fn a_job_given_right_after_the_start_waits_for_the_backup() -> Fallible {
    let mut fleet = fleet()?;
    json_of(&fleet.laptop, &["backup", &fleet.desk.id])?;
    fleet.copied(0)?;
    fleet.laptop.kill()?;
    let taken = json_of(&fleet.desk, &["takeover", "--yes"])?;
    assert_eq!(taken["takeover"]["how"], "lost", "{taken}");

    signal(&fleet.desk, Signal::STOP)?;
    fleet.laptop.start(None)?;
    let said = std::thread::scope(|scope| {
        let desk = scope.spawn(|| {
            std::thread::sleep(Duration::from_secs(1));
            signal(&fleet.desk, Signal::CONT).map_err(|e| e.to_string())
        });
        let said = fleet.refused(&fleet.laptop, "too late");
        desk.join().map_err(|_| "desk was not let go")??;
        said
    })?;
    assert!(said.contains(&fleet.desk.id), "{said}");
    Ok(())
}

/// laptop sleeps with no job running, so nothing tells it at once that desk
/// took over. The first job given after it woke is refused.
#[test]
fn a_job_given_right_after_the_wake_waits_for_the_backup() -> Fallible {
    let fleet = fleet()?;
    json_of(&fleet.laptop, &["backup", &fleet.desk.id])?;
    fleet.copied(0)?;
    signal(&fleet.laptop, Signal::STOP)?;
    let slept = Instant::now();
    let taken = json_of(&fleet.desk, &["takeover", "--yes"])?;
    assert_eq!(taken["takeover"]["how"], "lost", "{taken}");
    std::thread::sleep(SLEEP.saturating_sub(slept.elapsed()));
    signal(&fleet.laptop, Signal::CONT)?;
    let said = fleet.refused(&fleet.laptop, "too late")?;
    assert!(said.contains(&fleet.desk.id), "{said}");
    Ok(())
}

/// laptop is off while desk takes over. Choosing or ending a backup there
/// would take the jobs back from desk, so desk is asked before that too.
#[test]
fn a_replaced_manager_does_not_take_the_jobs_back_by_its_backup() -> Fallible {
    let mut fleet = fleet()?;
    json_of(&fleet.laptop, &["backup", &fleet.desk.id])?;
    fleet.copied(0)?;
    fleet.laptop.kill()?;
    json_of(&fleet.desk, &["takeover", "--yes"])?;

    signal(&fleet.desk, Signal::STOP)?;
    fleet.laptop.start(None)?;
    std::thread::scope(|scope| {
        let desk = scope.spawn(|| {
            std::thread::sleep(Duration::from_secs(1));
            signal(&fleet.desk, Signal::CONT).map_err(|e| e.to_string())
        });
        let said = fleet.laptop.ok(&["backup", "--off"]);
        desk.join().map_err(|_| "desk was not let go")??;
        said
    })?;
    for node in [&fleet.laptop, &fleet.desk] {
        let said = json_of(node, &["backup"])?;
        let by = &said["backup"]["managed_by"];
        let elsewhere = node.id != fleet.desk.id;
        assert_eq!(*by == json!(fleet.desk.id), elsewhere, "{said}");
    }
    fleet.run(&fleet.desk, &["desk still manages"])?;
    Ok(())
}

/// desk took over and is off when laptop wakes, and so is every machine that
/// heard of it. laptop takes one job, and asks on until desk tells it.
#[test]
fn a_backup_that_comes_back_late_is_still_heard() -> Fallible {
    let mut fleet = fleet()?;
    json_of(&fleet.laptop, &["backup", &fleet.desk.id])?;
    fleet.copied(0)?;
    signal(&fleet.laptop, Signal::STOP)?;
    let slept = Instant::now();
    json_of(&fleet.desk, &["takeover", "--yes"])?;
    fleet.desk.kill()?;
    fleet.cloud.kill()?;
    std::thread::sleep(SLEEP.saturating_sub(slept.elapsed()));
    signal(&fleet.laptop, Signal::CONT)?;
    fleet.run(&fleet.laptop, &["taken while desk is away"])?;
    fleet.desk.start(None)?;

    until(&fleet.laptop, &["backup"], "laptop hears of it", |said| {
        said["backup"]["managed_by"] == json!(fleet.desk.id)
    })?;
    let said = fleet.refused(&fleet.laptop, "too late")?;
    assert!(said.contains(&fleet.desk.id), "{said}");
    Ok(())
}

/// laptop is silent long enough to count as lost, and comes back while desk
/// still waits for cloud. It may take jobs from then on, so desk does not go
/// on with the copy it has.
#[test]
fn a_manager_that_comes_back_during_a_takeover_is_not_lost() -> Fallible {
    let fleet = fleet()?;
    json_of(&fleet.laptop, &["backup", &fleet.desk.id])?;
    fleet.copied(0)?;
    for node in [&fleet.laptop, &fleet.cloud] {
        signal(node, Signal::STOP)?;
    }
    let (said, batch) = std::thread::scope(|scope| {
        let desk = scope.spawn(|| {
            let said = fleet.desk.fails(&["takeover", "--yes"]);
            said.map_err(|e| e.to_string())
        });
        // `--yes` looks first and then does it, and the second time counts.
        // cloud holds it up for 10 more seconds.
        let lost = "the last manager does not answer";
        while fleet.desk.log().matches(lost).count() < 2 && !desk.is_finished() {
            std::thread::sleep(Duration::from_millis(100));
        }
        signal(&fleet.laptop, Signal::CONT)?;
        fleet
            .laptop
            .ok(&["node", "ping", &fleet.desk.id, "--json"])?;
        let batch = fleet.run(&fleet.laptop, &["one more"])?;
        let said = desk.join().map_err(|_| "the takeover did not end")??;
        Ok::<_, Box<dyn std::error::Error>>((said, batch))
    })?;
    assert!(said.contains("answers again"), "{said}");
    signal(&fleet.cloud, Signal::CONT)?;
    let said = json_of(&fleet.laptop, &["backup"])?;
    assert!(said["backup"]["managed_by"].is_null(), "{said}");
    let taken = json_of(&fleet.desk, &["takeover", "--yes"])?;
    assert_eq!(taken["takeover"]["how"], "planned", "{taken}");
    json_of(&fleet.desk, &["ps", &batch])?;
    Ok(())
}

/// desk is off when laptop starts. The first job waits for it a few seconds
/// and is then taken, the next one does not wait, and what only reads never
/// does.
#[test]
fn a_backup_that_is_off_holds_up_one_job_for_a_moment() -> Fallible {
    let mut fleet = fleet()?;
    json_of(&fleet.laptop, &["backup", &fleet.desk.id])?;
    fleet.copied(0)?;
    fleet.laptop.kill()?;
    // Frozen and not ended: a machine that is off refuses nothing, and so
    // every try to reach it takes as long as it may.
    signal(&fleet.desk, Signal::STOP)?;
    fleet.laptop.start(None)?;
    let timed = |args: &dyn Fn() -> Fallible| -> Fallible<Duration> {
        let started = Instant::now();
        args()?;
        Ok(started.elapsed())
    };
    let read = timed(&|| json_of(&fleet.laptop, &["ps"]).map(drop))?;
    let first = timed(&|| fleet.run(&fleet.laptop, &["first"]).map(drop))?;
    let next = timed(&|| fleet.run(&fleet.laptop, &["next"]).map(drop))?;
    signal(&fleet.desk, Signal::CONT)?;
    let waits = Duration::from_secs(10);
    assert!(read < waits, "a read waited for {read:?}");
    assert!(first >= waits, "the first job did not wait: {first:?}");
    assert!(first < waits * 3, "the first job waited for {first:?}");
    assert!(next < waits, "the next job waited for {next:?}");
    Ok(())
}

/// desk gives jobs of its own, so it cannot take over laptop's as well: a
/// machine manages one list. Another machine can be the backup instead,
/// and then desk's copy counts no more.
#[test]
fn a_backup_with_jobs_of_its_own_says_so_and_can_be_replaced() -> Fallible {
    let fleet = fleet()?;
    json_of(&fleet.laptop, &["backup", &fleet.desk.id])?;
    fleet.copied(0)?;
    let own = fleet.run(&fleet.desk, &["desk's own"])?;
    until(&fleet.desk, &["ps", &own], "desk's job runs", |said| {
        all_jobs(said, "running")
    })?;
    let said = fleet.desk.fails(&["takeover", "--yes"])?;
    assert!(said.contains("unfinished jobs of its own (1)"), "{said}");
    until(&fleet.laptop, &["backup"], "laptop knows of it", |said| {
        said["backup"]["backup"]["own_unfinished"] == 1
    })?;

    json_of(&fleet.laptop, &["backup", &fleet.cloud.id])?;
    fleet.copied(0)?;
    let batch = fleet.run(&fleet.laptop, &["after the change"])?;
    let said = json_of(&fleet.laptop, &["backup"])?;
    assert_eq!(said["backup"]["backup"]["node"], json!(fleet.cloud.id));
    fleet.release("desk")?;
    until(&fleet.desk, &["ps", &own], "desk's job ends", |said| {
        all_jobs(said, "succeeded")
    })?;
    let said = fleet.desk.fails(&["takeover", "--yes"])?;
    assert!(
        said.contains("another backup") || said.contains("keeps no copy"),
        "{said}"
    );
    let taken = json_of(&fleet.cloud, &["takeover", "--yes"])?;
    assert_eq!(taken["takeover"]["how"], "planned", "{taken}");
    json_of(&fleet.cloud, &["ps", &batch])?;
    Ok(())
}

/// laptop's disk lost the list. laptop is there and says that it knows no
/// backup, and what desk keeps is all that is left of the jobs.
#[test]
fn a_manager_that_lost_its_list_leaves_the_copy() -> Fallible {
    let mut fleet = fleet()?;
    json_of(&fleet.laptop, &["backup", &fleet.desk.id])?;
    let batch = fleet.run(&fleet.laptop, &["one"])?;
    until(&fleet.laptop, &["ps", &batch], "it runs", |said| {
        all_jobs(said, "running")
    })?;
    fleet.copied(now_ms()?)?;
    fleet.laptop.kill()?;
    fs::remove_dir_all(fleet.laptop.state().join("managed"))?;
    fleet.laptop.start(None)?;

    let said = fleet.laptop.fails(&["backup", &fleet.desk.id])?;
    assert!(said.contains("keeps a list of jobs"), "{said}");
    let said = fleet.desk.fails(&["takeover", "--yes"])?;
    assert!(said.contains("fabric stop"), "{said}");
    fleet.laptop.kill()?;
    let taken = json_of(&fleet.desk, &["takeover", "--yes"])?;
    assert_eq!(taken["takeover"]["how"], "lost", "{taken}");
    for name in ["desk", "cloud"] {
        fleet.release(name)?;
    }
    until(&fleet.desk, &["ps", &batch], "done on desk", |said| {
        all_jobs(said, "succeeded")
    })?;
    Ok(())
}

/// desk is away when laptop ends its choice, so it still holds a signature
/// that lets it take over. laptop has a job of its own running.
fn ended_while_desk_was_away() -> Fallible<(Fleet, String)> {
    let mut fleet = fleet()?;
    json_of(&fleet.laptop, &["backup", &fleet.desk.id])?;
    fleet.copied(0)?;
    fleet.desk.kill()?;
    let said = json_of(&fleet.laptop, &["backup", "--off"])?;
    assert!(said["backup"]["backup"].is_null(), "{said}");
    let batch = fleet.run(&fleet.laptop, &["still laptop's"])?;
    until(&fleet.laptop, &["ps", &batch], "its job runs", |said| {
        all_jobs(said, "running")
    })?;
    Ok((fleet, batch))
}

/// cloud heard of it, and desk asks cloud before it takes over.
#[test]
fn a_backup_that_was_ended_hears_so_from_any_machine() -> Fallible {
    let (mut fleet, _) = ended_while_desk_was_away()?;
    signal(&fleet.laptop, Signal::STOP)?;
    fleet.desk.start(None)?;
    let said = fleet.desk.fails(&["takeover", "--yes"]);
    signal(&fleet.laptop, Signal::CONT)?;
    let said = said?;
    assert!(said.contains("another backup or none"), "{said}");
    Ok(())
}

/// desk reaches nobody, so it takes over. When the machines meet again
/// laptop is the one that manages the jobs, because its word came later.
#[test]
fn a_backup_that_was_ended_loses_to_the_manager() -> Fallible {
    let (mut fleet, batch) = ended_while_desk_was_away()?;
    signal(&fleet.laptop, Signal::STOP)?;
    signal(&fleet.cloud, Signal::STOP)?;
    fleet.desk.start(None)?;
    let taken = json_of(&fleet.desk, &["takeover", "--yes"]);
    signal(&fleet.cloud, Signal::CONT)?;
    signal(&fleet.laptop, Signal::CONT)?;
    assert_eq!(taken?["takeover"]["how"], "lost");
    until(&fleet.desk, &["backup"], "desk hears of laptop", |said| {
        said["backup"]["managed_by"] == json!(fleet.laptop.id)
    })?;
    for name in ["laptop", "desk", "cloud"] {
        fleet.release(name)?;
    }
    until(&fleet.laptop, &["ps", &batch], "laptop goes on", |said| {
        all_jobs(said, "succeeded")
    })?;
    Ok(())
}
