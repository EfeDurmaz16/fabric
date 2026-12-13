//! Direct submissions survive CLI exit and keep conflicting edits independent.
use std::fs;

use crate::placement::answer;
use crate::world::{Env, Fallible, Node, Wire};

#[test]
fn direct_batch_reconnects_and_compares_without_publishing() -> Fallible {
    let env = Env::new()?;
    let mut node = Node::new(&env, "owner", Wire::TcpTls)?;
    env.install_fake_codex()?;
    fs::rename(env.bin().join("codex"), env.bin().join("fixture-codex"))?;
    env.install(
        "codex",
        r#"#!/bin/sh
if [ "$1" = exec ]; then
    # Real codex exec refuses a file snapshot without this flag, and
    # needs workspace writes to produce the requested edits.
    test ! -e .git || exit 41
    test "$2" = --skip-git-repo-check || exit 42
    edit=no
    selected=no
    for arg do
        last=$arg
        if [ "$arg" = 'sandbox_mode="workspace-write"' ]; then edit=yes; fi
        if [ "$arg" = 'model="example-model"' ]; then selected=yes; fi
    done
    test "$selected" = yes || exit 44
    test "$edit" = yes || exit 43
    printf '%s\n' "$last" > hello.txt
fi
exec fixture-codex "$@"
"#,
    )?;
    node.daemon_env("FAKE_CODEX_BURST_DELAY", "0.3".into());
    node.start(None)?;
    let project = env.root.join("source");
    fs::create_dir(&project)?;
    let input = project.join("hello.txt");
    fs::write(&input, "original\n")?;
    let mut args = vec![
        "run",
        "--repo",
        project.to_str().ok_or("path")?,
        "--include",
        "hello.txt",
        "--goal",
        "first",
        "--goal",
        "second",
        "--model",
        "example-model",
        "--operation-key",
        "pilot",
        "--json",
    ];
    args.push("--plan");
    let preview = answer(&node.ok(&args)?)?;
    args.pop();
    assert_eq!(preview["submitted"], false);
    assert_eq!(preview["model"], "example-model");
    assert_eq!(
        answer(&node.ok(&["ps", "--json"])?)?["jobs"],
        serde_json::json!([])
    );
    let admission = answer(&node.ok(&args)?)?;
    assert_eq!(admission["batch"], preview["batch"]);
    let batch = admission["batch"].as_str().ok_or("missing batch")?;
    let prefix = &batch[..12];
    let result = answer(&node.ok(&["ps", prefix, "--watch", "--json"])?)?;
    assert_eq!(result["batch"], batch);
    assert_eq!(result["succeeded"], 2, "{result}");
    assert_eq!(result["jobs"], admission["jobs"]);
    assert_eq!(admission, answer(&node.ok(&args)?)?);
    let diff = answer(&node.ok(&["diff", batch, "--json"])?)?;
    assert_eq!(diff, answer(&node.ok(&["diff", prefix, "--json"])?)?);
    assert_eq!(diff["overlaps"], serde_json::json!(["hello.txt"]), "{diff}");
    for (i, expected) in ["first", "second"].iter().enumerate() {
        let row = &diff["alternatives"][i];
        assert_eq!(row["job"], admission["jobs"][i]);
        assert!(row["changes"].to_string().contains(expected), "{diff}");
    }
    assert_eq!(fs::read_to_string(&input)?, "original\n");
    let mut different = args.clone();
    let i = different
        .iter()
        .position(|arg| *arg == "--model")
        .ok_or("model")?;
    different[i + 1] = "a-different-model";
    node.fails(&different)?;
    fs::write(input, "changed\n")?;
    node.fails(&args)?;
    assert_eq!(
        answer(&node.ok(&["ps", "--json"])?)?["jobs"]
            .as_array()
            .ok_or("jobs")?
            .len(),
        2
    );
    Ok(())
}

#[test]
fn model_selection_is_validated_and_part_of_the_default_batch() -> Fallible {
    let env = Env::new()?;
    let node = Node::new(&env, "owner", Wire::TcpTls)?;
    let project = env.root.join("source");
    fs::create_dir(&project)?;
    fs::write(project.join("hello.txt"), "original\n")?;
    let args = [
        "run",
        "--repo",
        project.to_str().ok_or("path")?,
        "--include",
        "hello.txt",
        "--goal",
        "test",
        "--plan",
        "--json",
    ];
    let preview = |more: &[&str]| answer(&node.ok(&[&args[..], more].concat())?);
    let default = preview(&[])?;
    let first = preview(&["--model", "model-a"])?;
    let second = preview(&["--model", "model-b"])?;
    assert_ne!(first["batch"], second["batch"]);
    assert_ne!(first["batch"], default["batch"]);
    assert_eq!(first["batch"], preview(&["--model", "model-a"])?["batch"]);
    node.fails(&[&args[..], &["--model", "bad name"]].concat())?;
    node.fails(&[&args[..], &["--model", "model-a", "--harness", "claude"]].concat())?;
    Ok(())
}
