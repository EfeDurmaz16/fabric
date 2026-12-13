//! A scripted local planner exercises the real CLI and daemon without inference.
use std::fs;
use std::os::unix::fs::PermissionsExt;

use crate::placement::answer;
use crate::world::{Env, Fallible, Node, Wire};

fn cli(env: &Env, node: &Node, args: &[&str], success: bool) -> Fallible<String> {
    let out = env
        .command(env.fabric(), node.state())
        .env("SECRET_SENTINEL", "do-not-copy")
        .current_dir(&env.repo)
        .arg("run")
        .args(args)
        .arg("--json")
        .output()?;
    let stdout = String::from_utf8(out.stdout)?;
    let stderr = String::from_utf8(out.stderr)?;
    assert_eq!(out.status.success(), success, "{stdout} {stderr}");
    assert!(!format!("{stdout}{stderr}").contains("do-not-copy"));
    Ok(if success { stdout } else { stderr })
}

const ARGS: &[&str] = &[
    "Improve greetings",
    "--agents",
    "2",
    "--model",
    "planner-test",
];

#[test]
fn preview_then_approve_is_bound_to_the_batch_and_idempotent() -> Fallible {
    let env = Env::new()?;
    let mut node = Node::new(&env, "owner", Wire::TcpTls)?;
    fs::set_permissions(node.state(), fs::Permissions::from_mode(0o700))?;
    env.install_fake_codex()?;
    fs::rename(env.bin().join("codex"), env.bin().join("fixture-codex"))?;
    env.install(
        "codex",
        r#"#!/bin/sh
if [ "$2" != "--sandbox" ]; then exec fixture-codex "$@"; fi
set -eu
test "$1" = exec && test "$3" = read-only || exit 10
test ! -e README.md
test -z "${SECRET_SENTINEL:-}"
test ! -e "$HOME/prompt"
cat >"$HOME/prompt"
grep -q 'Improve greetings' "$HOME/prompt"
grep -q 'src/greet.txt' "$HOME/prompt"
if grep -q 'do-not-copy\|hello, world' "$HOME/prompt"; then exit 11; fi
while [ "$1" != "--output-schema" ]; do shift; done
test -f "$2"
test "$3" = "--output-last-message"
test "$5" = "--model"
test "$6" = "planner-test"
echo '{"goals":["Write greetings","Document greetings"]}' >"$4"
"#,
    )?;
    fs::write(env.repo.join(".env"), "do-not-copy")?;
    let preview = answer(&cli(&env, &node, ARGS, true)?)?;
    assert_eq!(
        preview["goals"],
        serde_json::json!(["Write greetings", "Document greetings"])
    );
    assert_eq!(preview["model"], "planner-test");
    assert_eq!(preview["submitted"], false);
    let digest = preview["digest"].as_str().ok_or("missing digest")?;
    let plan = node.state().join("plans").join(digest);
    assert_eq!(fs::metadata(&plan)?.permissions().mode() & 0o077, 0);
    let bytes = fs::read(&plan)?;
    node.daemon_env("FAKE_CODEX_BURST_DELAY", "0.1".into());
    node.start(None)?;
    let approve = ["--approve", digest];
    fs::write(&plan, "do-not-copy")?;
    cli(&env, &node, &approve, false)?;
    fs::write(&plan, bytes)?;
    for option in [
        "--repo",
        "--harness",
        "--operation-key",
        "--include",
        "--model",
    ] {
        cli(&env, &node, &["--approve", digest, option, "extra"], false)?;
    }
    assert_eq!(
        answer(&node.ok(&["ps", "--json"])?)?["jobs"],
        serde_json::json!([])
    );
    let submission = answer(&cli(&env, &node, &approve, true)?)?;
    assert_eq!(submission["batch"], preview["batch"]);
    assert_eq!(submission["jobs"].as_array().ok_or("jobs")?.len(), 2);
    assert_eq!(submission, answer(&cli(&env, &node, &approve, true)?)?);
    let batch = submission["batch"].as_str().ok_or("missing batch")?;
    let result = answer(&node.ok(&["ps", batch, "--watch", "--json"])?)?;
    assert_eq!(result["succeeded"], 2, "{result}");
    fs::write(env.repo.join("README.md"), "updated")?;
    assert!(
        env.command("git", node.state())
            .current_dir(&env.repo)
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-qam",
                "changed"
            ])
            .status()?
            .success()
    );
    cli(&env, &node, &approve, false)?;
    Ok(())
}

#[test]
fn malformed_plans_and_ambiguous_invocations_never_submit() -> Fallible {
    let env = Env::new()?;
    let node = Node::new(&env, "owner", Wire::TcpTls)?;
    fs::set_permissions(node.state(), fs::Permissions::from_mode(0o700))?;
    env.install(
        "codex",
        r#"#!/bin/sh
set -eu
cat >/dev/null
echo do-not-copy >&2
echo do-not-copy
while [ "$1" != "--output-last-message" ]; do shift; done
cp "$HOME/answer" "$2"
"#,
    )?;
    for reply in [
        "do-not-copy",
        r#"{"goals":["one"]}"#,
        r#"{"goals":["one","one"]}"#,
        r#"{"goals":["one","two"],"command":"do-not-copy"}"#,
        r#"{"goals":["one","two\u001b"]}"#,
        r#"{"goals":["one","--model"]}"#,
    ] {
        fs::write(env.home.join("answer"), reply)?;
        cli(&env, &node, ARGS, false)?;
    }
    fs::write(env.home.join("answer"), r#"{"goals":["one","two"]}"#)?;
    for args in [
        &["objective", "--agents", "11"][..],
        &["--agents", "2"],
        &["objective", "--agents", "2", "--plan"],
        &["objective", "--agents", "2", "--follow"],
        &["objective", "--agents", "2", "--repo", "other"],
        &["objective", "--agents", "2", "--harness", "claude"],
        &["objective", "--agents", "2", "--goal", "extra"],
        &["--approve", "../outside"],
        &["--approve", "digest", "--model", "override"],
    ] {
        cli(&env, &node, args, false)?;
    }
    assert!(!node.state().join("plans").exists());
    Ok(())
}

#[test]
fn configured_model_is_pinned_through_approval_and_rejection_never_fans_out() -> Fallible {
    let env = Env::new()?;
    let mut node = Node::new(&env, "owner", Wire::TcpTls)?;
    fs::set_permissions(node.state(), fs::Permissions::from_mode(0o700))?;
    env.install_fake_codex()?;
    fs::rename(env.bin().join("codex"), env.bin().join("fixture-codex"))?;
    env.install(
        "codex",
        r#"#!/bin/sh
set -eu
if [ "$1" = exec ] && [ "$2" = --sandbox ]; then
    cat >/dev/null
    while [ "$1" != --output-last-message ]; do shift; done
    echo '{"goals":["Write greetings","Document greetings"]}' > "$2"
    if [ "$3" = - ]; then exit 0; fi
    test "$3" = --model
    if [ "$4" = rejected ]; then
        echo do-not-copy >&2
        echo do-not-copy > "$HOME/attempted"
        exit 1
    fi
    test "$4" = planner-test
    exit 0
fi
if [ "$1" = exec ]; then
    selected=no
    for arg do
        if [ "$arg" = 'model="planner-test"' ]; then selected=yes; fi
    done
    test "$selected" = yes
fi
exec fixture-codex "$@"
"#,
    )?;
    let config = env.home.join(".codex/config.toml");
    fs::create_dir_all(env.home.join(".codex"))?;
    fs::write(&config, "model = 'rejected'")?;
    let args = &ARGS[..3];
    cli(&env, &node, args, false)?;
    assert!(env.home.join("attempted").exists());
    assert!(!node.state().join("plans").exists());
    fs::write(&config, "")?;
    let unpinned = answer(&cli(&env, &node, args, true)?)?;
    assert!(unpinned["model"].is_null());
    fs::write(&config, "model = 'rejected'")?;
    // An explicit model takes precedence. Selecting the same model via
    // config must yield the same fingerprint and approved plan.
    let explicit = answer(&cli(&env, &node, ARGS, true)?)?;
    fs::write(&config, "model = 'planner-test'")?;
    let preview = answer(&cli(&env, &node, args, true)?)?;
    assert_eq!(preview["model"], "planner-test");
    assert_eq!(preview, explicit);
    fs::write(&config, "model = 'changed-since-preview'")?;
    node.daemon_env("FAKE_CODEX_BURST_DELAY", "0.1".into());
    node.start(None)?;
    let stale = unpinned["digest"].as_str().ok_or("missing digest")?;
    cli(&env, &node, &["--approve", stale], false)?;
    let digest = preview["digest"].as_str().ok_or("missing digest")?;
    fs::write(&config, "model_provider = 'other'")?;
    cli(&env, &node, &["--approve", digest], false)?;
    assert_eq!(
        answer(&node.ok(&["ps", "--json"])?)?["jobs"],
        serde_json::json!([])
    );
    fs::write(&config, "model = 'changed-since-preview'")?;
    let submission = answer(&cli(&env, &node, &["--approve", digest], true)?)?;
    let batch = submission["batch"].as_str().ok_or("batch")?;
    let result = answer(&node.ok(&["ps", batch, "--watch", "--json"])?)?;
    assert_eq!(result["succeeded"], 2, "{result}");
    Ok(())
}

#[test]
fn capsule_last_requires_consent_and_binds_the_route_to_the_plan() -> Fallible {
    use fabric_core::id::NodeId;
    let env = Env::new()?;
    let mut node = Node::new(&env, "owner", Wire::TcpTls)?;
    fs::set_permissions(node.state(), fs::Permissions::from_mode(0o700))?;
    env.install(
        "codex",
        r#"#!/bin/sh
set -eu
test "$1" = exec || exit 1
cat >/dev/null
touch "$HOME/planned"
while [ "$1" != "--output-last-message" ]; do shift; done
echo '{"goals":["Write greetings","Document greetings"]}' > "$2"
"#,
    )?;
    let primary = NodeId::from_bytes([1; 32]).to_string();
    let other = NodeId::from_bytes([2; 32]).to_string();
    let route = [
        "--capsule-last",
        primary.as_str(),
        "--capsule-model",
        "cloud",
        "--replay-safe",
    ];
    for incomplete in [
        &route[..4],
        &route[2..],
        &["--capsule-last", &primary, "--replay-safe"][..],
    ] {
        cli(&env, &node, &[ARGS, incomplete].concat(), false)?;
    }
    for bad in [
        &["objective", "--agents", "1"][..],
        &["--goal", "manual"],
        &["manifest.toml"],
    ] {
        cli(&env, &node, &[bad, &route].concat(), false)?;
    }
    assert!(!env.home.join("planned").exists());

    let default_route = answer(&cli(&env, &node, ARGS, true)?)?;
    assert!(default_route.get("capsule").is_none());
    let preview = |flags: &[&str]| answer(&cli(&env, &node, &[ARGS, flags].concat(), true)?);
    let plan = preview(&route)?;
    assert_eq!(plan["model"], "planner-test");
    assert_eq!(
        plan["capsule"],
        serde_json::json!({
            "primary":primary, "model":"cloud", "goal_index":1, "replay_safe":true
        })
    );
    let mut moved = route;
    moved[1] = &other;
    let mut changed = route;
    changed[3] = "another";
    for variant in [default_route, preview(&moved)?, preview(&changed)?] {
        assert_ne!(plan["digest"], variant["digest"]);
        assert_ne!(plan["batch"], variant["batch"]);
    }
    let digest = plan["digest"].as_str().ok_or("missing digest")?;
    let path = node.state().join("plans").join(digest);
    let mut stored: serde_json::Value = serde_json::from_slice(&fs::read(&path)?)?;
    stored["capsule"]["primary"] = serde_json::json!(other);
    fs::write(path, serde_json::to_vec(&stored)?)?;
    node.start(None)?;
    cli(&env, &node, &["--approve", digest], false)?;
    assert_eq!(
        answer(&node.ok(&["ps", "--json"])?)?["jobs"],
        serde_json::json!([])
    );
    Ok(())
}

pub(super) fn scoped_inputs(env: &Env, docs_index: usize) -> Fallible<serde_json::Value> {
    let file = env.repo.join(".git/fabric-scope.json");
    let mut paths = [["src/greet.txt"], ["README.md"]];
    paths.swap(docs_index, 1);
    let scope = serde_json::json!({"goals": paths});
    fs::write(&file, serde_json::to_vec(&scope)?)?;
    fs::set_permissions(file, fs::Permissions::from_mode(0o600))?;
    Ok(scope)
}

fn install_single_preview(env: &Env) -> Fallible {
    env.install_fake_codex()?;
    fs::rename(env.bin().join("codex"), env.bin().join("fixture-codex"))?;
    env.install(
        "codex",
        r#"#!/bin/sh
if [ "$2" != "--sandbox" ]; then
    if [ "$1" = exec ] && [ -f "$HOME/escape" ]; then
        printf 'outside scope' > extra.txt || exit 1
    fi
    exec fixture-codex "$@"
fi
set -eu
cat >/dev/null
test ! -e "$HOME/no-replan"
while [ "$1" != "--output-last-message" ]; do shift; done
echo '{"goals":["Write greetings","Document greetings"]}' > "$2"
"#,
    )?;
    Ok(())
}

#[test]
fn automatic_placement_binds_an_exact_goal_set_without_replanning() -> Fallible {
    use fabric_core::id::NodeId;
    let env = Env::new()?;
    let mut node = Node::new(&env, "owner", Wire::TcpTls)?;
    fs::set_permissions(node.state(), fs::Permissions::from_mode(0o700))?;
    install_single_preview(&env)?;
    scoped_inputs(&env, 1)?;
    let primary = NodeId::from_bytes([1; 32]).to_string();
    let other = NodeId::from_bytes([2; 32]).to_string();
    let route = [
        "--capsule-auto",
        &primary,
        "--eligible-goal",
        "1",
        "--replay-safe",
    ];
    for bad in [
        &route[..4],
        &route[2..],
        &["--capsule-auto", &primary, "--replay-safe"],
        &[&route[..], &["--eligible-goal", "1"]].concat(),
        &[&route[..], &["--eligible-goal", "3"]].concat(),
        &[
            &route[..],
            &["--capsule-last", &primary, "--capsule-model", "other"],
        ]
        .concat(),
    ] {
        cli(&env, &node, &[ARGS, bad].concat(), false)?;
    }
    cli(&env, &node, &[&ARGS[..3], &route].concat(), false)?;
    let preview = |args: &[&str]| answer(&cli(&env, &node, args, true)?);
    let plain = preview(ARGS)?;
    let auto = preview(&[ARGS, &route].concat())?;
    assert_eq!(
        auto["automatic"],
        serde_json::json!({
            "primary": primary, "model":"planner-test", "goal_indices":[0], "max_starts":1, "replay_safe":true
        })
    );
    assert_eq!(auto["submitted"], false);
    assert_eq!(auto["goals"], plain["goals"]);
    assert!(
        auto["files"]
            .as_array()
            .ok_or("files")?
            .iter()
            .any(|f| f == "src/greet.txt")
    );
    fs::write(env.home.join("no-replan"), "")?;
    let from = ["--from-plan", plain["digest"].as_str().ok_or("digest")?];
    let bind = |flags: &[&str]| preview(&[&from[..], flags].concat());
    assert_eq!(auto, bind(&route)?);
    let mut second = route;
    second[3] = "2";
    let mut changed = route;
    changed[1] = &other;
    let both = bind(&[&second[..], &["--eligible-goal", "1"]].concat())?;
    assert_eq!(both["automatic"]["goal_indices"], serde_json::json!([0, 1]));
    assert_eq!(
        both,
        bind(&[&route[..], &["--eligible-goal", "2"]].concat())?
    );
    for variant in [&plain, &bind(&changed)?, &bind(&second)?, &both] {
        assert_ne!(variant["batch"], auto["batch"]);
        assert_ne!(variant["digest"], auto["digest"]);
    }
    let digest = auto["digest"].as_str().ok_or("digest")?;
    cli(
        &env,
        &node,
        &[&["--from-plan", digest][..], &route].concat(),
        false,
    )?;
    check_missing_pool(
        &env,
        &mut node,
        digest,
        auto["batch"].as_str().ok_or("batch")?,
    )
}

fn check_missing_pool(env: &Env, node: &mut Node, digest: &str, batch: &str) -> Fallible {
    let path = node.state().join("plans").join(digest);
    let bytes = fs::read(&path)?;
    let mut changed: serde_json::Value = serde_json::from_slice(&bytes)?;
    changed["automatic"]["max_starts"] = 2.into();
    fs::write(&path, serde_json::to_vec(&changed)?)?;
    node.daemon_env("FAKE_CODEX_BURST_DELAY", "0.1".into());
    node.start(None)?;
    let approve = ["--approve", digest];
    cli(env, node, &approve, false)?;
    assert_eq!(
        answer(&node.ok(&["ps", "--json"])?)?["jobs"],
        serde_json::json!([])
    );
    fs::write(&path, bytes)?;
    // The restricted goal is submitted first, even though it is second in
    // the plan. A missing pool cannot redirect the approved overflow job.
    cli(env, node, &approve, false)?;
    cli(env, node, &approve, false)?;
    let index: serde_json::Value =
        serde_json::from_slice(&fs::read(node.state().join("batches").join(batch))?)?;
    assert_eq!(index["jobs"].as_array().ok_or("jobs")?.len(), 2);
    assert!(index["jobs"][0].is_null());
    assert!(index["jobs"][1].is_string());
    let all = answer(&node.ok(&["ps", "--json"])?)?;
    assert_eq!(all["jobs"], serde_json::json!([index["jobs"][1]]));
    for args in [
        &["ps", batch][..],
        &["ps", batch, "--watch"],
        &["diff", batch],
    ] {
        assert!(node.fails(args)?.contains("batch admission incomplete"));
    }
    Ok(())
}

#[test]
fn automatic_scope_is_required_and_cannot_be_widened_after_preview() -> Fallible {
    let env = Env::new()?;
    let mut node = Node::new(&env, "owner", Wire::TcpTls)?;
    install_single_preview(&env)?;
    fs::set_permissions(node.state(), fs::Permissions::from_mode(0o700))?;
    let primary = fabric_core::id::NodeId::from_bytes([1; 32]).to_string();
    let route = [
        "--capsule-auto",
        &primary,
        "--eligible-goal",
        "2",
        "--replay-safe",
    ];
    let args = [ARGS, &route].concat();
    let denied = cli(&env, &node, &args, false)?;
    assert!(denied.contains("scope"), "{denied}");
    scoped_inputs(&env, 1)?;
    let policy = env.repo.join(".git/fabric-scope.json");
    for invalid in [
        r#"{"goals":[["README.md"]]}"#,
        r#"{"goals":[["src/greet.txt"],["../private"]]}"#,
        r#"{"goals":[["src/greet.txt"],["README.md","README.md"]]}"#,
        r#"{"goals":[["src/greet.txt"],["missing.txt"]]}"#,
    ] {
        fs::write(&policy, invalid)?;
        cli(&env, &node, &args, false)?;
    }
    scoped_inputs(&env, 1)?;
    let preview = answer(&cli(&env, &node, &args, true)?)?;
    let digest = preview["digest"].as_str().ok_or("approval")?;
    fs::write(
        &policy,
        r#"{"goals":[["src/greet.txt"],["README.md","package.json"]]}"#,
    )?;
    let revised = answer(&cli(&env, &node, &args, true)?)?;
    assert_ne!(preview["batch"], revised["batch"]);
    assert_ne!(preview["digest"], revised["digest"]);
    node.start(None)?;
    let denied = cli(&env, &node, &["--approve", digest], false)?;
    assert!(denied.contains("scope changed"), "{denied}");
    assert_eq!(
        answer(&node.ok(&["ps", "--json"])?)?["jobs"],
        serde_json::json!([])
    );
    Ok(())
}

#[test]
fn scoped_agent_cannot_add_an_unapproved_file_to_the_checkout() -> Fallible {
    let env = Env::new()?;
    let mut node = Node::new(&env, "owner", Wire::TcpTls)?;
    fs::set_permissions(node.state(), fs::Permissions::from_mode(0o700))?;
    install_single_preview(&env)?;
    scoped_inputs(&env, 1)?;
    fs::write(env.home.join("escape"), "")?;
    node.daemon_env("FAKE_CODEX_BURST_DELAY", "0.1".into());
    node.start(None)?;
    let plan = answer(&cli(&env, &node, ARGS, true)?)?;
    let digest = plan["digest"].as_str().ok_or("digest")?;
    let submitted = answer(&cli(&env, &node, &["--approve", digest], true)?)?;
    let batch = submitted["batch"].as_str().ok_or("batch")?;
    let first = submitted["jobs"][0].as_str().ok_or("job")?;
    let result = answer(&node.ok(&["ps", batch, "--watch", "--json"])?)?;
    assert_eq!(result["succeeded"], 2, "{result}");
    let out = env
        .command(env.fabric(), node.state())
        .current_dir(&env.repo)
        .args(["accept", &batch[..12], "--job", first, "--json"])
        .output()?;
    assert!(!out.status.success(), "{out:?}");
    let error = String::from_utf8(out.stderr)?;
    assert!(error.contains("outside the approved goal scope"), "{error}");
    assert!(!env.repo.join("extra.txt").try_exists()?);
    Ok(())
}
