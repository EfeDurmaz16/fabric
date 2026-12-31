//! What a coding agent meets when it uses the `fabric` command itself.
use std::fs;

use crate::placement::answer;
use crate::world::{Env, Fallible, Node, Wire};

/// An agent a job runs can read Fabric's state and cannot start more jobs,
/// through the environment a real launch gives it.
#[test]
fn an_agent_in_a_job_reads_the_fleet_and_starts_no_job() -> Fallible {
    let env = Env::new()?;
    let mut node = Node::new(&env, "owner", Wire::TcpTls)?;
    env.install_fake_codex()?;
    fs::rename(env.bin().join("codex"), env.bin().join("fixture-codex"))?;
    let fabric = env.fabric().display().to_string();
    env.install(
        "codex",
        &format!(
            r#"#!/bin/sh
if [ "$1" = exec ]; then
    '{fabric}' ps --json > "$HOME/ps.json" 2>&1
    '{fabric}' run --repo . --include hello.txt --goal again --json > "$HOME/run.json" 2>&1
fi
exec fixture-codex "$@"
"#
        ),
    )?;
    node.start(None)?;
    let project = env.root.join("source");
    fs::create_dir(&project)?;
    fs::write(project.join("hello.txt"), "original\n")?;
    let repo = project.to_str().ok_or("path")?;
    let submit = [
        "run",
        "--repo",
        repo,
        "--include",
        "hello.txt",
        "--goal",
        "first",
        "--json",
    ];
    let batch = answer(&node.ok(&submit)?)?["batch"].clone();
    node.ok(&["ps", batch.as_str().ok_or("batch")?, "--watch", "--json"])?;

    let read = answer(&fs::read_to_string(env.home.join("ps.json"))?)?;
    assert_eq!(read["jobs"].as_array().ok_or("jobs")?.len(), 1, "{read}");
    let refused = answer(&fs::read_to_string(env.home.join("run.json"))?)?;
    assert_eq!(refused["reason"], "inside_job", "{refused}");
    let jobs = answer(&node.ok(&["ps", "--json"])?)?["jobs"].clone();
    assert_eq!(jobs.as_array().ok_or("jobs")?.len(), 1, "{jobs}");
    Ok(())
}

/// From a plan to an applied patch, an agent needs only the command each
/// answer names. The same lines reach a person on standard error.
#[test]
fn every_answer_of_a_batch_names_the_command_that_comes_next() -> Fallible {
    let env = Env::new()?;
    let mut node = Node::new(&env, "owner", Wire::TcpTls)?;
    env.install_fake_codex()?;
    fs::rename(env.bin().join("codex"), env.bin().join("fixture-codex"))?;
    env.install(
        "codex",
        "#!/bin/sh\n[ \"$1\" = exec ] && echo done > hello.txt\nexec fixture-codex \"$@\"\n",
    )?;
    node.start(None)?;
    let project = env.root.join("source");
    fs::create_dir(&project)?;
    fs::write(project.join("hello.txt"), "original\n")?;
    let here = |program: &std::path::Path, args: &[String]| -> Fallible<std::process::Output> {
        let output = env
            .command(program, node.state())
            .current_dir(&project)
            .args(args)
            .output()?;
        assert!(output.status.success(), "{args:?}: {output:?}");
        Ok(output)
    };
    for args in [
        "init -q",
        "add hello.txt",
        "-c user.name=T -c user.email=t@example.com commit -qm base",
    ] {
        let args: Vec<_> = args.split(' ').map(str::to_owned).collect();
        here("git".as_ref(), &args)?;
    }

    let words = |text: &str| text.split(' ').map(str::to_owned).collect::<Vec<_>>();
    let mut args = words("run --goal change --plan --json");
    let mut ran = Vec::new();
    loop {
        let doc: serde_json::Value = serde_json::from_slice(&here(env.fabric(), &args)?.stdout)?;
        ran.push(args[0].clone());
        let Some(next) = doc["next"][0]["argv"].as_array() else {
            assert_eq!(doc["applied"], true, "{doc}");
            break;
        };
        assert!(ran.len() < 7, "{ran:?}");
        args = next
            .iter()
            .skip(1)
            .filter_map(|word| word.as_str().map(str::to_owned))
            .collect();
        if !args.iter().any(|word| word == "--json") {
            args.push("--json".into());
        }
    }
    assert_eq!(ran, ["run", "run", "ps", "diff", "accept", "accept"]);
    assert_eq!(fs::read_to_string(project.join("hello.txt"))?, "done\n");

    // The answer alone stays on standard output.
    here("git".as_ref(), &words("restore hello.txt"))?;
    let output = here(env.fabric(), &words("run --goal again"))?;
    assert_eq!(String::from_utf8(output.stdout)?.lines().count(), 1);
    let notes = String::from_utf8(output.stderr)?;
    assert!(notes.contains("run:\n  fabric ps "), "{notes}");
    assert!(notes.trim_end().ends_with(" --watch"), "{notes}");
    Ok(())
}

/// A standalone job: made, then run; suspended, then resumed.
#[test]
fn a_new_job_names_the_command_that_runs_it() -> Fallible {
    let env = Env::new()?;
    let mut node = Node::new(&env, "owner", Wire::TcpTls)?;
    env.install_fake_codex()?;
    node.start(None)?;
    let repo = env.root.join("source");
    fs::create_dir(&repo)?;
    let git = env
        .command("git", node.state())
        .args(["init", "-q"])
        .arg(&repo)
        .status()?;
    assert!(git.success());
    let new = [
        "job",
        "new",
        "--repo",
        repo.to_str().ok_or("path")?,
        "--goal",
        "change",
        "--harness",
        "codex",
        "--json",
    ];
    let made = answer(&node.ok(&new)?)?;
    let job = made["job"]["job"].as_str().ok_or("job")?;
    assert_eq!(
        made["next"][0]["command"],
        format!("fabric job run {job}"),
        "{made}"
    );
    let suspended = answer(&node.ok(&["job", "suspend", job, "--json"])?)?;
    assert_eq!(
        suspended["next"][0]["command"],
        format!("fabric job resume {job}"),
        "{suspended}"
    );
    Ok(())
}
