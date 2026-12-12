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
    for arg do
        last=$arg
        if [ "$arg" = 'sandbox_mode="workspace-write"' ]; then edit=yes; fi
    done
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
        "--operation-key",
        "pilot",
        "--json",
    ];
    args.push("--plan");
    let preview = answer(&node.ok(&args)?)?;
    args.pop();
    assert_eq!(preview["submitted"], false);
    assert_eq!(
        answer(&node.ok(&["ps", "--json"])?)?["jobs"],
        serde_json::json!([])
    );
    let admission = answer(&node.ok(&args)?)?;
    assert_eq!(admission["batch"], preview["batch"]);
    let batch = admission["batch"].as_str().ok_or("missing batch")?;
    let result = answer(&node.ok(&["ps", batch, "--watch", "--json"])?)?;
    assert_eq!(result["succeeded"], 2, "{result}");
    assert_eq!(result["jobs"], admission["jobs"]);
    assert_eq!(admission, answer(&node.ok(&args)?)?);
    let diff = answer(&node.ok(&["diff", batch, "--json"])?)?;
    assert_eq!(diff["overlaps"], serde_json::json!(["hello.txt"]), "{diff}");
    for (i, expected) in ["first", "second"].iter().enumerate() {
        let row = &diff["alternatives"][i];
        assert_eq!(row["job"], admission["jobs"][i]);
        assert!(row["changes"].to_string().contains(expected), "{diff}");
    }
    assert_eq!(fs::read_to_string(&input)?, "original\n");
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
