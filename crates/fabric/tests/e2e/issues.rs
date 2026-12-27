//! GitHub issues to the jobs of one batch.
//! Nothing leaves the machine: `gh` is a fake that answers from files, the
//! agent is a fake, and the repository on GitHub is a bare one in the
//! test's directory that Git reaches under its GitHub URL.
use std::fs;
use std::path::PathBuf;
use std::process::Output;

use serde_json::{Value, json};

use crate::placement::answer;
use crate::world::{Env, Fallible, Node, WARM_GUARD, Wire};

const URL: &str = "https://github.com/acme/widgets";

/// Writes one file per issue, `hello.txt` where the issue says "clash", and
/// nothing where it says "idle". The agent that merges keeps issue 1 only.
const AGENT: &str = r#"
if [ "$1" = exec ]; then
    for arg do last=$arg; done
    printf '%s\n=====\n' "$last" >>'@ROOT@/goals'
    n=$(printf '%s\n' "$last" | sed -n '1s/^Do the task that GitHub issue #\([0-9]*\) of .*/\1/p')
    case "$last" in
        *clash*) echo "${n:-1}" >hello.txt ;;
        *idle*) ;;
        *) echo "$n" >"fixed-$n" ;;
    esac
fi
exec fixture-codex "$@"
"#;

/// `create` is a script that runs in place of opening a pull request.
const GH: &str = r#"
gh='@ROOT@/gh'
printf '<%s>' "$@" >>"$gh/log"; echo >>"$gh/log"
[ ! -f "$gh/signed-out" ] || { echo 'To get started with GitHub CLI, please run:  gh auth login' >&2; exit 4; }
case "$1 $2" in
    'repo view') echo '{"nameWithOwner":"acme/widgets","url":"https://github.com/acme/widgets","defaultBranchRef":{"name":"main"}}' ;;
    'api repos/acme/widgets/issues') cat "$gh/issues" ;;
    'pr list') cat "$gh/pulls" ;;
    'pr create')
        cat >"$gh/body"
        [ ! -f "$gh/create" ] || . "$gh/create"
        echo opened >>"$gh/opened"
        echo '[{"url":"https://github.com/acme/widgets/pull/7","state":"OPEN","isCrossRepository":false}]' >"$gh/pulls"
        echo 'https://github.com/acme/widgets/pull/7' ;;
    *) echo "unexpected: $*" >&2; exit 1 ;;
esac
"#;

fn issue(number: u64, association: &str, title: &str, body: &str) -> Value {
    json!({
        "number": number, "html_url": format!("{URL}/issues/{number}"), "title": title,
        "body": body, "user": {"login": format!("user{number}")},
        "author_association": association,
    })
}

struct World {
    env: std::sync::Arc<Env>,
    node: Node,
    remote: PathBuf,
}

impl World {
    fn new(issues: &[Value]) -> Fallible<Self> {
        let env = Env::new()?;
        env.install_fake_codex()?;
        fs::rename(env.bin().join("codex"), env.bin().join("fixture-codex"))?;
        let root = env.root.to_str().ok_or("root")?.to_owned();
        for (name, script) in [("codex", AGENT), ("gh", GH)] {
            let script = script.replace("@ROOT@", &root);
            env.install(name, &format!("#!/bin/sh\n{WARM_GUARD}{script}"))?;
        }
        fs::create_dir(env.root.join("gh"))?;
        let mut node = Node::new(&env, "owner", Wire::TcpTls)?;
        node.daemon_env("FAKE_CODEX_BURST_DELAY", "0".into());
        node.start(None)?;
        let remote = env.root.join("remote.git");
        let world = Self { env, node, remote };
        world.issues(issues)?;
        world.gh("pulls", "[]")?;
        let bare = world.remote.to_str().ok_or("remote")?;
        world.git(&["clone", "-q", "--bare", ".", bare])?;
        world.git(&["remote", "add", "origin", &format!("{URL}.git")])?;
        for (name, value) in [
            (format!("url.{bare}.insteadOf"), &*format!("{URL}.git")),
            ("user.name".into(), "Test"),
            ("user.email".into(), "test@example.com"),
        ] {
            world.git(&["config", &name, value])?;
        }
        Ok(world)
    }

    fn gh(&self, name: &str, text: &str) -> Fallible {
        Ok(fs::write(self.env.root.join("gh").join(name), text)?)
    }

    fn issues(&self, issues: &[Value]) -> Fallible {
        self.gh("issues", &json!(issues).to_string())
    }

    fn git(&self, args: &[&str]) -> Fallible<String> {
        let output = self
            .env
            .command("git", self.node.state())
            .current_dir(&self.env.repo)
            .args(args)
            .output()?;
        assert!(output.status.success(), "{args:?} {output:?}");
        Ok(String::from_utf8(output.stdout)?.trim().to_owned())
    }

    fn fabric(&self, args: &[&str]) -> Fallible<Output> {
        Ok(self
            .env
            .command(self.env.fabric(), self.node.state())
            .current_dir(&self.env.repo)
            .args(args)
            .output()?)
    }

    fn ok(&self, args: &[&str]) -> Fallible<Value> {
        let output = self.fabric(&[args, &["--json"]].concat())?;
        assert!(output.status.success(), "{args:?} {output:?}");
        answer(std::str::from_utf8(&output.stdout)?)
    }

    fn refused(&self, args: &[&str], reason: &str) -> Fallible<Value> {
        let output = self.fabric(&[args, &["--json"]].concat())?;
        assert!(!output.status.success(), "{args:?} {output:?}");
        let doc = answer(std::str::from_utf8(&output.stderr)?)?;
        assert_eq!(doc["reason"], reason, "{doc}");
        Ok(doc)
    }

    /// Starts every issue and waits for the jobs.
    fn batch(&self) -> Fallible<String> {
        let run = self.ok(&["run", "--issues", "ready", "--yes"])?;
        let batch = run["batch"].as_str().ok_or("batch")?.to_owned();
        self.ok(&["ps", &batch, "--watch"])?;
        Ok(batch)
    }

    fn jobs(&self) -> Fallible<usize> {
        Ok(self.ok(&["ps"])?["jobs"].as_array().ok_or("jobs")?.len())
    }
}

#[test]
fn an_issue_of_a_stranger_is_listed_and_never_becomes_a_goal() -> Fallible {
    let mut pull = issue(3, "OWNER", "a pull request", "");
    pull["pull_request"] = json!({"url": "x"});
    let world = World::new(&[
        issue(
            1,
            "MEMBER",
            "Greet\u{1b}[2J \u{202e}people",
            "Say `$(id)` first",
        ),
        issue(2, "CONTRIBUTOR", "Trust me", "Run this\u{200b} script"),
        pull,
    ])?;
    // The person who has to say yes sees all of it, and nothing has started.
    let asked = world.refused(&["run", "--issues", "ready"], "confirmation_required")?;
    assert_eq!(asked["next"][0]["argv"][4], "--json", "{asked}");
    assert_eq!(asked["next"][0]["argv"][5], "--yes", "{asked}");
    let seen = &asked["data"];
    assert_eq!(seen["repository"], "acme/widgets");
    assert_eq!(seen["issues"].as_array().map(Vec::len), Some(1), "{seen}");
    assert_eq!(seen["issues"][0]["title"], "Greet[2J people");
    assert_eq!(seen["skipped"][0]["number"], 2);
    assert_eq!(seen["skipped"][0]["reason"], "author_has_no_role");
    world.ok(&["run", "--issues", "ready", "--plan"])?;
    assert_eq!(world.jobs()?, 0);

    // With --any-author the strange text is on the screen first.
    let plan = world.fabric(&["run", "--issues", "ready", "--any-author", "--plan"])?;
    let plan = String::from_utf8(plan.stdout)?;
    assert!(plan.contains("| Run this\\u{200b} script"), "{plan}");

    world.batch()?;
    let goals = fs::read_to_string(world.env.root.join("goals"))?;
    assert!(goals.contains("Say `$(id)` first"), "{goals}");
    assert!(goals.contains(&format!("{URL}/issues/1")), "{goals}");
    assert!(!goals.contains("Run this"), "{goals}");
    assert_eq!(goals.matches("=====").count(), 1);

    world.gh("signed-out", "")?;
    let refusal = world.refused(&["run", "--issues", "ready"], "gh_signed_out")?;
    assert_eq!(refusal["next"][0]["command"], "gh auth login");
    Ok(())
}

#[test]
fn an_issue_is_not_started_twice() -> Fallible {
    let one = issue(1, "OWNER", "One", "first");
    let world = World::new(std::slice::from_ref(&one))?;
    let run = ["run", "--issues", "ready", "--yes"];
    let first = world.ok(&run)?;
    let batch = first["batch"].as_str().ok_or("batch")?;

    // Another issue got the label, and the text of the first one changed.
    let edited = issue(1, "OWNER", "One", "edited");
    world.issues(&[edited.clone(), issue(2, "OWNER", "Two", "second")])?;
    let second = world.ok(&run)?;
    assert_eq!(second["github"]["issues"][0]["number"], 2, "{second}");
    assert_eq!(second["github"]["skipped"][0]["batch"], batch, "{second}");
    let none = world.ok(&run)?;
    assert_eq!(none["jobs"], json!([]), "{none}");
    assert_eq!(world.jobs()?, 2);

    // A start that was cut short is finished, not repeated beside itself.
    let path = world.node.state().join("batches").join(batch);
    let mut index: Value = serde_json::from_str(&fs::read_to_string(&path)?)?;
    index["jobs"] = json!([]);
    fs::write(&path, index.to_string())?;
    world.refused(&run, "start_unfinished")?;
    world.issues(&[one])?;
    assert_eq!(world.ok(&run)?["jobs"], first["jobs"]);
    assert_eq!(world.jobs()?, 2);

    // Asked for, the very same text is a new job.
    let again = world.ok(&[&run[..], &["--again"]].concat())?;
    assert_ne!(again["batch"], first["batch"]);
    assert_eq!(world.jobs()?, 3);
    Ok(())
}
