//! Jobs that changed the same lines: `fabric accept` hands them to an agent,
//! and a person still approves the one result. The agents are stand-ins.
use std::fs;
use std::os::unix::fs::PermissionsExt;

use serde_json::Value;

use crate::placement::answer;
use crate::world::{Env, Fallible, Node, Wire};

/// A goal is written to hello.txt, or to its own file when it starts with
/// `slot`. A merge follows `$ROOT/merger`, and each one is counted.
const AGENT: &str = r#"#!/bin/sh
if [ "$1" = exec ]; then
    for arg do last=$arg; done
    case "$last" in
        "Several tasks changed"*)
            printf '%s\n---\n' "$last" >> '@ROOT@/merges'
            . '@ROOT@/merger' ;;
        slot*) printf '%s\n' "$last" > "$last" ;;
        *) printf '%s\n' "$last" > hello.txt ;;
    esac
fi
exec fixture-codex "$@"
"#;

const BOTH: &str = "cat fabric-merge/task-1/hello.txt fabric-merge/task-2/hello.txt > hello.txt";

struct World {
    env: std::sync::Arc<Env>,
    node: Node,
}

impl World {
    fn new() -> Fallible<Self> {
        let env = Env::new()?;
        env.install_fake_codex()?;
        fs::rename(env.bin().join("codex"), env.bin().join("fixture-codex"))?;
        let root = env.root.to_str().ok_or("root")?;
        env.install("codex", &AGENT.replace("@ROOT@", root))?;
        let mut node = Node::new(&env, "owner", Wire::TcpTls)?;
        node.daemon_env("FAKE_CODEX_BURST_DELAY", "0".into());
        node.start(None)?;
        Ok(Self { env, node })
    }

    fn merger(&self, script: &str) -> Fallible {
        Ok(fs::write(self.env.root.join("merger"), script)?)
    }

    fn merges(&self) -> Vec<String> {
        let text = fs::read_to_string(self.env.root.join("merges")).unwrap_or_default();
        text.split_terminator("\n---\n")
            .map(str::to_owned)
            .collect()
    }

    fn check(&self, script: &str) -> Fallible {
        let path = self.env.repo.join(".git/fabric-verify");
        fs::write(&path, script)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        Ok(())
    }

    /// Runs one job per goal to its end.
    fn batch(&self, goals: [&str; 2]) -> Fallible<Value> {
        let repo = self.env.repo.to_str().ok_or("repo")?;
        let [a, b] = goals;
        let args = ["run", "--repo", repo, "--goal", a, "--goal", b, "--json"];
        let batch = answer(&self.node.ok(&args)?)?;
        self.node
            .ok(&["ps", batch["batch"].as_str().ok_or("batch")?, "--watch"])?;
        Ok(batch)
    }

    fn accept(&self, batch: &Value, args: &[&str], ok: bool) -> Fallible<String> {
        let output = self
            .env
            .command(self.env.fabric(), self.node.state())
            .current_dir(&self.env.repo)
            .args(["accept", batch["batch"].as_str().ok_or("batch")?, "--all"])
            .args(args)
            .output()?;
        assert_eq!(output.status.success(), ok, "{args:?} {output:?}");
        Ok(String::from_utf8(if ok {
            output.stdout
        } else {
            output.stderr
        })?)
    }
}

#[test]
fn an_agent_merges_conflicting_jobs_once_and_a_person_applies_it() -> Fallible {
    let world = World::new()?;
    let hello = world.env.repo.join("hello.txt");
    let batch = world.batch(["first", "second"])?;

    // Without leave to start one, a conflict is refused as before.
    world.merger(BOTH)?;
    let refusal = world.accept(&batch, &["--no-merge"], false)?;
    assert!(refusal.contains("conflicting job edits"), "{refusal}");
    assert_eq!(world.merges().len(), 0);

    let preview = answer(&world.accept(&batch, &["--json"], true)?)?;
    assert_eq!(preview["files"], serde_json::json!(["hello.txt"]));
    assert_eq!(preview["merge"]["files"], serde_json::json!(["hello.txt"]));
    assert_eq!(preview["merge"]["one_sided"], serde_json::json!({}));
    let patch = preview["patch"].as_str().ok_or("patch")?;
    assert!(
        patch.contains("+first") && patch.contains("+second"),
        "{patch}"
    );
    assert!(!hello.exists(), "a preview changed the checkout");
    let [asked] = &world.merges()[..] else {
        return Err("expected one merge".into());
    };
    for said in [
        "Task 1: first",
        "Task 2: second",
        "- hello.txt: changed by task 1, changed by task 2",
    ] {
        assert!(asked.contains(said), "{said:?} is missing from {asked}");
    }

    // The same outputs find the same merge, with or without leave to start.
    let again = answer(&world.accept(&batch, &["--json", "--no-merge"], true)?)?;
    assert_eq!(again["digest"], preview["digest"]);
    let digest = preview["digest"].as_str().ok_or("digest")?;
    world.accept(&batch, &["--apply", &"0".repeat(64)], false)?;
    world.accept(&batch, &["--apply", digest], true)?;
    assert_eq!(fs::read_to_string(&hello)?, "first\nsecond\n");
    assert!(!world.env.repo.join("fabric-merge").exists());
    assert_eq!(world.merges().len(), 1, "a second agent ran");
    Ok(())
}

#[test]
fn a_merge_that_keeps_one_side_is_named_and_one_that_never_works_goes_to_a_person() -> Fallible {
    let world = World::new()?;
    let batch = world.batch(["first", "second"])?;
    world.merger("cp fabric-merge/task-2/hello.txt hello.txt")?;
    let preview = answer(&world.accept(&batch, &["--json"], true)?)?;
    assert_eq!(preview["merge"]["one_sided"]["hello.txt"], batch["jobs"][1]);
    let text = world.accept(&batch, &[], true)?;
    assert!(text.contains("Check that nothing is missing"), "{text}");

    let batch = world.batch(["third", "fourth"])?;
    world.merger(":")?;
    let refusal = world.accept(&batch, &[], false)?;
    assert!(refusal.contains("agents could not merge"), "{refusal}");
    assert!(refusal.contains("fabric diff"), "{refusal}");
    assert_eq!(world.merges().len(), 3, "each merge gets one more try");
    world.accept(&batch, &[], false)?;
    assert_eq!(world.merges().len(), 3, "a third agent ran");
    assert!(!world.env.repo.join("hello.txt").exists());
    Ok(())
}

#[test]
fn a_combination_that_fails_the_owners_check_is_repaired_by_an_agent() -> Fallible {
    let world = World::new()?;
    let batch = world.batch(["slot1", "slot2"])?;
    world.check("test -f slot1 && test -f slot2 && test -f joined")?;
    world.merger("touch joined")?;

    // Approval of one exact result never turns into another result.
    let text = answer(&world.accept(&batch, &["--json"], true)?)?;
    assert_eq!(text["merge"], Value::Null);
    let pending = text["digest"].as_str().ok_or("digest")?;
    world.accept(&batch, &["--verify", pending], false)?;
    assert_eq!(world.merges().len(), 0);

    let checked = answer(&world.accept(&batch, &["--verify", "--json"], true)?)?;
    assert_eq!(checked["verification"]["status"], "passed");
    assert_eq!(
        checked["files"],
        serde_json::json!(["joined", "slot1", "slot2"])
    );
    assert!(!world.env.repo.join("slot1").exists());
    let digest = checked["digest"].as_str().ok_or("digest")?;
    world.accept(&batch, &["--apply", digest], true)?;
    for name in ["joined", "slot1", "slot2"] {
        assert!(world.env.repo.join(name).exists(), "{name} is missing");
    }
    let [asked] = &world.merges()[..] else {
        return Err("expected one repair".into());
    };
    assert!(asked.contains("check fails on the result"), "{asked}");
    Ok(())
}
