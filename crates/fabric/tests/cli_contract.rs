//! The command-line contract (docs/cli-contract.md), held for every command.
//!
//! Each test walks the real command tree (`fabric::contract::paths`), so a
//! command added later is held to the same rules without a line here: its
//! help must have the layout, its examples must parse, an unknown option
//! must be a usage error with a hint, so must a stray word and an unknown
//! option beside `--version`, a failure under `--json` must be one JSON
//! document on standard error with standard output empty, a key the CLI
//! makes must be in that document, and `NO_COLOR` must take every escape
//! sequence out. `fabric help` is a command of the tree like any other. A
//! command whose
//! required arguments this file has no sample for fails until one is
//! added to `sample`.
//!
//! The binary runs with its own `HOME` and `FABRIC_HOME`, where no node
//! listens, so nothing here reaches a node or the user's files.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "a failed unwrap or a panic inside a test is the test failing"
)]

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use fabric::contract;
use fabric_core::id::NodeId;

const JOB: &str = "01JABCDEFGHJKMNPQRSTVWXYZ0";

fn node() -> String {
    NodeId::from_bytes([7; 32]).to_string()
}

/// A directory where no node listens, kept for the test's run.
struct Sandbox {
    dir: tempfile::TempDir,
}

impl Sandbox {
    fn new() -> Self {
        // Under /tmp so the control socket's path fits a Unix socket.
        let dir = tempfile::Builder::new()
            .prefix("fcc")
            .tempdir_in("/tmp")
            .unwrap();
        for sub in ["home", "state", "repo"] {
            std::fs::create_dir(dir.path().join(sub)).unwrap();
        }
        let private = |path: PathBuf| {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
        };
        private(dir.path().join("home"));
        private(dir.path().join("state"));
        // A portable session that reads, so a command that reads one gets
        // as far as the node: the manifest of a fixture, with no attachment.
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../protocol/psf/v1/cases/valid_workspace_only.json");
        let case: serde_json::Value =
            serde_json::from_slice(&std::fs::read(fixture).unwrap()).unwrap();
        std::fs::create_dir(dir.path().join("psf")).unwrap();
        std::fs::write(
            dir.path().join("psf/manifest.json"),
            case["input"].as_str().unwrap(),
        )
        .unwrap();
        // No test here connects to a machine: `ssh` fails at once.
        std::fs::create_dir(dir.path().join("bin")).unwrap();
        std::os::unix::fs::symlink("/usr/bin/false", dir.path().join("bin/ssh")).unwrap();
        Self { dir }
    }

    fn path(&self, sub: &str) -> PathBuf {
        self.dir.path().join(sub)
    }

    /// `fabric args...` with no node to answer it and a clean color environment.
    fn command(&self, args: &[String]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_fabric"));
        command
            .args(args)
            .env("HOME", self.path("home"))
            .env("FABRIC_HOME", self.path("state"))
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", self.path("bin").display()),
            )
            .env_remove("NO_COLOR")
            .env_remove("FORCE_COLOR")
            .env_remove("CLICOLOR_FORCE")
            .env_remove("CI")
            .env_remove("FABRIC_LOG")
            .env_remove("CLAUDE_CONFIG_DIR")
            // These tests may themselves run inside a Fabric job.
            .env_remove("FABRIC_IN_JOB")
            .env("TERM", "xterm-256color");
        command
    }

    fn run(&self, args: &[String]) -> Output {
        self.command(args).output().unwrap()
    }
}

#[test]
fn codex_runner_keeps_job_output_on_stdout() {
    use std::io::Write;
    use std::process::Stdio;

    let sandbox = Sandbox::new();
    let root = sandbox.path("queue");
    let root = root.to_str().unwrap();
    let thread = "018e23e0-51ca-7a78-bce5-ffde3ddc1f8b";
    let submit = sandbox.run(&words(&[
        "codex-runner",
        "submit",
        "--host=-bad",
        "--thread",
        thread,
        "--workspace",
        sandbox.path("repo").to_str().unwrap(),
        "--prompt",
        "continue",
    ]));
    assert_eq!(submit.status.code(), Some(1));
    assert!(submit.stdout.is_empty());
    assert!(stderr(&submit).contains("expected an SSH alias"));

    let mut accept = sandbox
        .command(&words(&["codex-runner", "accept", "--root", root]))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    if cfg!(target_os = "linux") {
        let meta = serde_json::to_vec(&serde_json::json!({
            "thread": thread, "prompt": "continue",
            "rollouts": [format!("rollout-2026-11-23T00-00-01-{thread}.jsonl")],
        }))
        .unwrap();
        let mut input = accept.stdin.take().unwrap();
        for part in [meta.as_slice(), b"checkpoint", b"thread"] {
            input.write_all(&(part.len() as u64).to_be_bytes()).unwrap();
            input.write_all(part).unwrap();
        }
        drop(input);
    }
    let accepted = accept.wait_with_output().unwrap();
    let serve = sandbox.run(&words(&[
        "codex-runner",
        "serve",
        "--root",
        sandbox.path("empty-queue").to_str().unwrap(),
        "--once",
    ]));
    assert!(serve.stdout.is_empty());

    if cfg!(target_os = "linux") {
        assert!(accepted.status.success(), "{}", stderr(&accepted));
        assert!(accepted.stderr.is_empty());
        assert!(serve.status.success(), "{}", stderr(&serve));
        assert!(serve.stderr.is_empty());
        let job = stdout(&accepted);
        let job = job.trim();
        assert!(job.starts_with("job-") && job.len() == 24);
        let status = sandbox.run(&words(&["codex-runner", "status", "--root", root, job]));
        assert!(status.status.success(), "{}", stderr(&status));
        assert!(status.stderr.is_empty());
        let result: serde_json::Value = serde_json::from_slice(&status.stdout).unwrap();
        assert_eq!(result["job"], job);
        assert_eq!(result["status"], "queued");
    } else {
        for output in [accepted, serve] {
            assert_eq!(output.status.code(), Some(1));
            assert!(output.stdout.is_empty());
            assert!(stderr(&output).contains("the Codex runner requires Linux"));
        }
        let status = sandbox.run(&words(&["codex-runner", "status", "bad-id"]));
        assert_eq!(status.status.code(), Some(1));
        assert!(status.stdout.is_empty());
        assert!(stderr(&status).contains("invalid runner job ID"));
    }
}

fn words(text: &[&str]) -> Vec<String> {
    text.iter().map(|word| (*word).to_owned()).collect()
}

fn joined(path: &[String]) -> String {
    std::iter::once("fabric")
        .chain(path.iter().map(String::as_str))
        .collect::<Vec<_>>()
        .join(" ")
}

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).unwrap()
}

fn stderr(output: &Output) -> String {
    String::from_utf8(output.stderr.clone()).unwrap()
}

/// The command at `path` in the real tree.
fn find(path: &[String]) -> clap::Command {
    let mut at = contract::command();
    for name in path {
        at = at
            .find_subcommand(name)
            .unwrap_or_else(|| panic!("no command {name} in {}", joined(path)))
            .clone();
    }
    at
}

fn is_leaf(path: &[String]) -> bool {
    find(path)
        .get_subcommands()
        .all(|sub| sub.get_name() == "help")
}

/// A value for an argument or placeholder named `id`; a new name fails
/// here until it gets one, so every command stays runnable by this file.
fn sample(id: &str, sandbox: &Sandbox) -> String {
    match id {
        "manifest" | "MANIFEST" => {
            let path = sandbox.path("fleet.toml");
            std::fs::write(
                &path,
                format!(
                    r#"version = 1
operation_key = "test"
base = "{}"
harness = "codex"
goals = ["demo"]
"#,
                    "cd".repeat(32)
                ),
            )
            .unwrap();
            path.display().to_string()
        }
        "name" => "project".to_owned(),
        "branch" => "trial".to_owned(),
        "job" | "jobs" | "JOB" => JOB.to_owned(),
        "node" | "to" | "on" | "peer" | "NODE" | "authority" | "pin_a" | "NODE_A" => node(),
        "pin_b" | "NODE_B" => NodeId::from_bytes([8; 32]).to_string(),
        "MODEL" => "example-model".to_owned(),
        "goal_a" | "TEXT_A" => "try A".to_owned(),
        "goal_b" | "TEXT_B" => "try B".to_owned(),
        "repo" | "path" | "PATH" | "dir" | "workspace" | "cert" | "key" => {
            sandbox.path("repo").display().to_string()
        }
        "goal" | "prompt" | "reason" | "note" | "TEXT" | "label" | "LABEL" | "question" => {
            "demo".to_owned()
        }
        "code" | "CODE" => "fabjoin1example".to_owned(),
        "destination" | "USER@HOST" => "me@box.example".to_owned(),
        "addr" | "HOST:PORT" => "127.0.0.1:7777".to_owned(),
        "operation_key" | "KEY" => "retry-1".to_owned(),
        "REVISION" => "3".to_owned(),
        "candidate" | "CANDIDATE" => "ef".repeat(32),
        "token" | "BEARER" | "batch" | "BATCH" | "DIGEST" => "ab".repeat(32),
        "actor" | "ACTOR" => "e2e".to_owned(),
        "token_id" | "TOKEN_ID" => "01JABCDEFGHJKMNPQRSTVWXYZ1".to_owned(),
        "parent" | "TASK" => "01JABCDEFGHJKMNPQRSTVWXYZ2".to_owned(),
        "attempt" | "ATTEMPT" => "01JABCDEFGHJKMNPQRSTVWXYZ3".to_owned(),
        "generation" | "GENERATION" => "1".to_owned(),
        "request" | "REQUEST" => "ab".repeat(16),
        "urgent" | "child_a" | "JOB_A" => "01JABCDEFGHJKMNPQRSTVWXYZ4".to_owned(),
        "child_b" | "JOB_B" => "01JABCDEFGHJKMNPQRSTVWXYZ5".to_owned(),
        "input_a" | "INPUT_A" => format!(
            "{}:01JABCDEFGHJKMNPQRSTVWXYZ6:1:{}",
            sample("JOB_A", sandbox),
            "ab".repeat(32),
        ),
        "input_b" | "INPUT_B" => format!(
            "{}:01JABCDEFGHJKMNPQRSTVWXYZ7:1:{}",
            sample("JOB_B", sandbox),
            "ef".repeat(32),
        ),
        "base" | "SNAPSHOT" | "VERSION" => "cd".repeat(32),
        "target" => "de".repeat(32),
        "input" | "CHECKPOINT_INPUT" => {
            format!("{JOB}:01JABCDEFGHJKMNPQRSTVWXYZ3:1:{}", "ab".repeat(32))
        }
        "since" | "until" | "TIME" => "2026-11-08".to_owned(),
        "class" => "build".to_owned(),
        "argv" => "true".to_owned(),
        "ttl_ms" => "60000".to_owned(),
        "psf" | "container" | "DIR" | "CONTAINER" => sandbox.path("psf").display().to_string(),
        "OPERATION_APPROVAL" => "01JABCDEFGHJKMNPQRSTVWXYZ3=apr-demo".to_owned(),
        "NAME" => "mac-mini".to_owned(),
        "PROFILE" => "docker".to_owned(),
        "thread" | "THREAD" => "018e23e0-51ca-7a78-bce5-ffde3ddc1f8b".to_owned(),
        "executor" | "EXECUTOR" => "wss://example.vercel.run".to_owned(),
        "cwd" | "CWD" => "/vercel/sandbox/work".to_owned(),
        "host" | "HOST" => "runner.example.invalid".to_owned(),
        "RUNNER_JOB" => "job-example0000000000000".to_owned(),
        "OUTPUT" => sandbox.path("output").display().to_string(),
        "snapshot" => sample("SNAPSHOT", sandbox),
        other => panic!("tests/cli_contract.rs has no sample for {other:?}; add one to `sample`"),
    }
}

/// `path` with every positional argument given a sample value, so one
/// more word is one too many; `None` for a command that takes any number.
fn filled(path: &[String], sandbox: &Sandbox) -> Option<Vec<String>> {
    let cmd = find(path);
    let mut args = runnable(path, sandbox);
    for arg in cmd.get_positionals() {
        if arg
            .get_num_args()
            .is_some_and(|range| range.max_values() > 1)
        {
            return None;
        }
        if !arg.is_required_set() {
            args.push(sample(arg.get_id().as_str(), sandbox));
        }
    }
    Some(args)
}

/// Adds `option` to `args`, before a `--` that ends the options if there is one.
fn add_option(args: &mut Vec<String>, option: &str) {
    let at = args
        .iter()
        .position(|arg| arg == "--")
        .unwrap_or(args.len());
    args.insert(at, option.to_owned());
}

/// Takes `option` back out of `args`.
fn remove_option(args: &mut Vec<String>, option: &str) {
    if let Some(at) = args.iter().position(|arg| arg == option) {
        args.remove(at);
    }
}

/// `path` with every required argument given a sample value.
fn runnable(path: &[String], sandbox: &Sandbox) -> Vec<String> {
    let cmd = find(path);
    let mut args = path.to_vec();
    if path == ["run"] {
        args.extend(["--goal".to_owned(), "check".to_owned()]);
    }
    if path == ["init"] {
        args.push("--check".to_owned());
    }
    if path == ["codex-handoff"] {
        args.extend([
            "--executor".to_owned(),
            sample("executor", sandbox),
            "--cwd".to_owned(),
            sample("cwd", sandbox),
        ]);
    }
    // A required group, such as a create's source, is given by its first member.
    let firsts: Vec<&clap::Arg> = cmd
        .get_groups()
        .filter(|group| group.is_required_set())
        .filter_map(|group| group.get_args().next())
        .filter_map(|id| cmd.get_arguments().find(|arg| arg.get_id() == id))
        .collect();
    for arg in cmd
        .get_arguments()
        .filter(|arg| arg.is_required_set())
        .chain(firsts)
    {
        let id = arg.get_id().as_str();
        if let Some(long) = arg.get_long() {
            args.push(format!("--{long}"));
        } else if arg.is_last_set() {
            args.push("--".to_owned());
        }
        if arg.get_action().takes_values() {
            if path == ["workspace", "create"] && id == "path" {
                args.push(sandbox.path("absent").display().to_string());
            } else {
                args.push(sample(id, sandbox));
            }
        }
    }
    args
}

/// The one line of a JSON failure, parsed; panics unless standard error is exactly that.
fn error_document(output: &Output, what: &str) -> serde_json::Value {
    let err = stderr(output);
    assert_eq!(stdout(output), "", "{what}: stdout is not empty");
    assert_eq!(
        err.lines().count(),
        1,
        "{what}: stderr is not one line:\n{err}"
    );
    let doc: serde_json::Value = serde_json::from_str(err.trim_end())
        .unwrap_or_else(|e| panic!("{what}: stderr is not JSON ({e}):\n{err}"));
    for field in ["status", "reason", "message"] {
        assert!(doc[field].is_string(), "{what}: no {field} in {doc}");
    }
    assert!(
        ["error", "action_required"].contains(&doc["status"].as_str().unwrap()),
        "{what}: {doc}"
    );
    doc
}

/// Help: `--help`, `-h` and a group requiring a subcommand print the same layout on stdout and exit 0.
#[test]
fn every_help_has_the_layout_and_prints_on_stdout() {
    let sandbox = Sandbox::new();
    for path in contract::paths() {
        let name = joined(&path);
        let mut asked = path.clone();
        asked.push("--help".to_owned());
        let output = sandbox.run(&asked);
        let help = stdout(&output);
        assert_eq!(output.status.code(), Some(0), "{name} --help");
        assert_eq!(stderr(&output), "", "{name} --help wrote to stderr");
        let mut lines = help.lines();
        let usage = lines.next().unwrap_or_default();
        assert!(
            usage.starts_with(&format!("Usage: {name}")),
            "{name}: the help opens with {usage:?}"
        );
        let summary = lines.next().unwrap_or_default();
        assert!(
            !summary.is_empty() && !summary.starts_with(' ') && !summary.ends_with('.'),
            "{name}: no one-line summary under the usage: {summary:?}"
        );
        assert!(help.contains("\nLearn more: "), "{name}: no Learn more");
        assert!(!help.contains("ADR "), "{name}: help names an internal ADR");
        if path.is_empty() {
            assert!(
                help.contains("\nGlobal Options:\n"),
                "root lists the globals"
            );
            assert!(!help.contains("\nCommands:\n"), "root groups its commands");
            for sub in contract::command().get_subcommands() {
                if sub.get_name() != "help" && !sub.is_hide_set() {
                    assert!(
                        help.contains(&format!("\n  {} ", sub.get_name())),
                        "root help does not list {}",
                        sub.get_name()
                    );
                }
            }
        } else {
            assert!(
                help.contains("\nGlobal Options: See `fabric --help`\n"),
                "{name}: no pointer to the global options"
            );
        }
        if is_leaf(&path) {
            assert!(help.contains("\nExamples:\n"), "{name}: no examples");
        }

        let mut short = path.clone();
        short.push("-h".to_owned());
        assert_eq!(stdout(&sandbox.run(&short)), help, "{name} -h");
        if !path.is_empty() {
            let mut asked = vec!["help".to_owned()];
            asked.extend(path.iter().cloned());
            let output = sandbox.run(&asked);
            assert_eq!(output.status.code(), Some(0), "fabric help {name}");
            assert_eq!(stdout(&output), help, "fabric help {name}");
        }
        // `fabric help` takes the global options as every command does.
        let mut asked = vec!["help".to_owned()];
        asked.extend(path.iter().cloned());
        asked.extend(words(&["--json", "--no-color"]));
        let output = sandbox.run(&asked);
        assert_eq!(output.status.code(), Some(0), "fabric help {name} --json");
        assert_eq!(stdout(&output), help, "fabric help {name} --json");
        if !is_leaf(&path) && find(&path).is_subcommand_required_set() {
            let bare = sandbox.run(&path);
            assert_eq!(bare.status.code(), Some(0), "bare {name}");
            assert_eq!(stdout(&bare), help, "bare {name}");
            assert_eq!(stderr(&bare), "", "bare {name}");
            // An option does not turn a group without a command into an error.
            for option in ["--json", "--no-color", "--non-interactive"] {
                let mut args = path.clone();
                args.push(option.to_owned());
                let output = sandbox.run(&args);
                assert_eq!(output.status.code(), Some(0), "{name} {option}");
                assert_eq!(stdout(&output), help, "{name} {option}");
                assert_eq!(stderr(&output), "", "{name} {option}");
            }
        }
    }
}

/// Examples: every command has them, and each parses through the real tree
/// once its placeholders are filled in.
#[test]
fn every_example_parses_and_every_leaf_has_one() {
    let sandbox = Sandbox::new();
    let known: BTreeSet<String> = contract::paths()
        .iter()
        .map(|path| path.join(" "))
        .collect();
    for (at, examples) in contract::EXAMPLES {
        assert!(
            known.contains(*at),
            "examples for a command that does not exist: {at:?}"
        );
        for (what, example) in *examples {
            assert!(!what.is_empty(), "{example}: no description");
            let argv: Vec<String> = example
                .split_whitespace()
                .map(
                    |word| match word.strip_prefix('<').and_then(|w| w.strip_suffix('>')) {
                        Some(placeholder) => sample(placeholder, &sandbox),
                        None => word.to_owned(),
                    },
                )
                .collect();
            assert_eq!(argv[0], "fabric", "{example}");
            if let Err(e) = contract::command().try_get_matches_from(&argv) {
                panic!("the example {example:?} does not parse:\n{e}");
            }
        }
    }
    for path in contract::paths() {
        if is_leaf(&path) {
            let key = path.join(" ");
            assert!(
                contract::EXAMPLES.iter().any(|(at, _)| *at == key),
                "{} has no examples in contract::EXAMPLES",
                joined(&path)
            );
        }
    }
}

/// An unknown option is a usage error, exit 2, with the command's help as the hint.
#[test]
fn an_unknown_option_is_a_usage_error_with_a_hint() {
    let sandbox = Sandbox::new();
    for path in contract::paths() {
        let name = joined(&path);
        let mut args = path.clone();
        args.push("--no-such-option".to_owned());
        let output = sandbox.run(&args);
        let err = stderr(&output);
        assert_eq!(output.status.code(), Some(2), "{name}: {err}");
        assert_eq!(stdout(&output), "", "{name}");
        assert!(
            err.starts_with(&format!(
                "Error: Unknown option --no-such-option for {name}."
            )),
            "{name}: {err}"
        );
        assert!(
            err.contains(&format!("\n    {name} --help\n")),
            "{name}: {err}"
        );

        args.push("--json".to_owned());
        let output = sandbox.run(&args);
        assert_eq!(output.status.code(), Some(2), "{name} --json");
        let doc = error_document(&output, &name);
        assert_eq!(doc["reason"], "unknown_option", "{name}: {doc}");
        assert_eq!(
            doc["next"][0]["command"],
            format!("{name} --help"),
            "{name}: {doc}"
        );
    }
}

/// An OTLP endpoint `serve` cannot post to is a usage error before any
/// node starts: an `https` URL, or no URL at all.
#[test]
fn serve_refuses_an_otlp_endpoint_it_cannot_post_to() {
    let sandbox = Sandbox::new();
    for (value, says) in [
        ("https://collector:4318", "https is not supported"),
        ("collector:4318", "not an http://host[:port] URL"),
    ] {
        let mut args = words(&["serve", "--otlp-endpoint", value]);
        let output = sandbox.run(&args);
        let err = stderr(&output);
        assert_eq!(output.status.code(), Some(2), "{value}: {err}");
        assert_eq!(stdout(&output), "", "{value}");
        assert!(err.contains(says), "{value}: {err}");
        args.push("--json".to_owned());
        let output = sandbox.run(&args);
        assert_eq!(output.status.code(), Some(2), "{value} --json");
        let doc = error_document(&output, value);
        assert_eq!(doc["reason"], "invalid_arguments", "{value}: {doc}");
    }
}

/// An audit window that does not read, or ends before it starts, is a
/// usage error before any node is asked.
#[test]
fn audit_export_refuses_a_window_that_is_not_one() {
    let sandbox = Sandbox::new();
    for args in [
        ["audit", "export", "--since", "yesterday"].as_slice(),
        ["audit", "export", "--until", "2026-11-08T25:00:00Z"].as_slice(),
        [
            "audit",
            "export",
            "--since",
            "2026-11-08",
            "--until",
            "2026-11-08",
        ]
        .as_slice(),
    ] {
        let mut args = words(args);
        let output = sandbox.run(&args);
        assert_eq!(
            output.status.code(),
            Some(2),
            "{args:?}: {}",
            stderr(&output)
        );
        assert_eq!(stdout(&output), "", "{args:?}");
        args.push("--json".to_owned());
        let output = sandbox.run(&args);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        let doc = error_document(&output, "audit export");
        assert_eq!(doc["reason"], "invalid_arguments", "{args:?}: {doc}");
    }
}

/// A word no argument takes is a usage error that calls it an argument, not an option.
#[test]
fn a_stray_word_is_a_usage_error_that_names_it() {
    let sandbox = Sandbox::new();
    for path in contract::paths().into_iter().filter(|path| is_leaf(path)) {
        let name = joined(&path);
        let Some(mut args) = filled(&path, &sandbox) else {
            continue;
        };
        args.extend(words(&["stray", "--json"]));
        let output = sandbox.run(&args);
        assert_eq!(output.status.code(), Some(2), "{name} stray");
        let doc = error_document(&output, &name);
        assert_eq!(doc["reason"], "unexpected_argument", "{name}: {doc}");
        assert_eq!(
            doc["message"],
            format!("Unexpected argument stray for {name}."),
            "{name}: {doc}"
        );
    }
}

/// The commands that remove anything: each takes `--yes`, reports only
/// without it, and refuses the inputs of a removal without it as a usage
/// error, so no removal runs on a default.
const REMOVES: &[&[&str]] = &[&["gc"]];

#[test]
fn a_command_that_removes_takes_yes_and_reports_without_it() {
    let sandbox = Sandbox::new();
    for path in REMOVES {
        let path: Vec<String> = path.iter().map(|word| (*word).to_owned()).collect();
        let name = joined(&path);
        let cmd = find(&path);
        let yes = cmd
            .get_arguments()
            .find(|arg| arg.get_long() == Some("yes"))
            .unwrap_or_else(|| panic!("{name} removes and has no --yes"));
        assert!(!yes.is_required_set(), "{name}: --yes is required");
        let mut args = path.clone();
        args.extend(words(&[
            "--approve",
            "01JABCDEFGHJKMNPQRSTVWXYZ3=apr-demo",
            "--worker",
            "/bin/true",
            "--profile",
            "docker",
            "--json",
        ]));
        let output = sandbox.run(&args);
        let doc = error_document(&output, &format!("{name} --approve without --yes"));
        assert_eq!(output.status.code(), Some(2), "{name}: {doc}");
        assert_eq!(stdout(&output), "", "{name}");
    }
}

/// `fabric help` reads no state, so no failure of the state reaches it.
fn does_no_work(path: &[String]) -> bool {
    path == ["help"]
}

/// The commands that read only files and never ask a node, so no node
/// is missing for them; their failure is input that does not read. Those
/// of `skills` succeed without one: tests/skills.rs holds their failure.
fn asks_no_node(path: &[String]) -> bool {
    matches!(path, [group, _] if group == "psf" || group == "skills")
}

/// The command that ends the node, which passes when none runs.
fn wants_no_node(path: &[String]) -> bool {
    path == ["stop"] || path == ["node", "rename"]
}

/// Why the sample of a command fails before it asks a node.
fn sample_fails_locally(path: &[String]) -> Option<&'static str> {
    // The installer did not put the test's binary where it is.
    if path == ["update"] {
        return Some("not_updatable");
    }
    if path == ["uninstall"] {
        return Some("not_uninstallable");
    }
    // The test's `ssh` runs nothing.
    if path == ["add"] {
        return Some("add_failed");
    }
    (path == ["checkpoint-fork"]
        || path == ["accept"]
        || path.first().is_some_and(|name| name == "workspace"))
    .then_some("failed")
}

/// The commands that run a harness; `--json` there is a usage error,
/// because the harness owns standard output.
fn runs_a_harness(path: &[String]) -> bool {
    matches!(path, [group, leaf] if group == "job" && (leaf == "run" || leaf == "resume"))
}

#[test]
fn the_gateway_validates_its_tls_identity_before_announcing_a_listener() {
    let sandbox = Sandbox::new();
    let mut args = runnable(&words(&["gateway"]), &sandbox);
    add_option(&mut args, "--json");
    let output = sandbox.run(&args);
    let doc = error_document(&output, "fabric gateway");
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(doc["reason"], "failed");
    assert!(doc["message"].as_str().unwrap().contains("certificate"));
}

/// A failure under `--json`: standard output empty, standard error one
/// JSON document; in words, standard output empty and an `Error:` line.
fn mints_operation_key(path: &[String]) -> bool {
    path != ["run"]
        && find(path)
            .get_arguments()
            .any(|arg| arg.get_id() == "operation_key" && !arg.is_required_set())
}

/// Commands whose sample lacks what they would read or ask for: a join
/// has no code on standard input, and the others need a terminal or a host.
fn misses_input(path: &[String]) -> bool {
    path == ["join"]
        || path == ["demo", "herdr"]
        || path.first().is_some_and(|name| name == "codex-runner")
}

/// Two failures every command can meet: a state directory that is not an
/// absolute path, before any work, and no node to answer.
#[test]
fn a_failure_is_one_document_under_json_and_stdout_stays_empty() {
    let sandbox = Sandbox::new();
    let held_here = |path: &Vec<String>| is_leaf(path) && path[0] != "skills";
    for path in contract::paths().into_iter().filter(held_here) {
        let name = joined(&path);
        let mut args = runnable(&path, &sandbox);
        let harness = runs_a_harness(&path);
        let mints_a_key = mints_operation_key(&path);

        // A relative state directory fails every command before it does anything.
        add_option(&mut args, "--json");
        let output = sandbox
            .command(&args)
            .env("FABRIC_HOME", "state")
            .output()
            .unwrap();
        if does_no_work(&path) {
            assert_eq!(output.status.code(), Some(0), "{name}");
            continue;
        }
        let doc = error_document(&output, &format!("{name} (relative FABRIC_HOME)"));
        if harness {
            assert_eq!(output.status.code(), Some(2), "{name}: {doc}");
            assert_eq!(doc["reason"], "invalid_arguments", "{name}: {doc}");
        } else {
            assert_eq!(output.status.code(), Some(1), "{name}: {doc}");
            assert_eq!(doc["reason"], "failed", "{name}: {doc}");
        }

        if path == ["codex-handoff"] {
            let output = sandbox.run(&args);
            let doc = error_document(&output, &name);
            assert_eq!(output.status.code(), Some(2), "{name}: {doc}");
            assert_eq!(doc["reason"], "invalid_arguments", "{name}: {doc}");
            remove_option(&mut args, "--json");
            let output = sandbox.run(&args);
            assert_eq!(output.status.code(), Some(1), "{name}");
            assert!(stdout(&output).is_empty(), "{name}");
            assert!(
                stderr(&output).contains("expected the executor capability token on stdin"),
                "{name}"
            );
            continue;
        }

        if let Some(reason) = sample_fails_locally(&path) {
            let doc = error_document(&sandbox.run(&args), &name);
            assert_eq!(doc["reason"], reason, "{name}: {doc}");
            continue;
        }
        // These commands can start, or are done, without a daemon.
        if path == ["serve"] || path == ["gateway"] || path == ["dashboard"] || wants_no_node(&path)
        {
            continue;
        }
        if misses_input(&path) {
            let output = sandbox.run(&args);
            let doc = error_document(&output, &name);
            assert_eq!(output.status.code(), Some(2), "{name}: {doc}");
            assert_eq!(doc["reason"], "invalid_arguments", "{name}: {doc}");
            continue;
        }
        // A command that asks no node fails on input that does not read.
        if asks_no_node(&path) {
            let mut args = path.clone();
            args.push(sandbox.path("repo").display().to_string());
            args.push("--json".to_owned());
            let output = sandbox.run(&args);
            let doc = error_document(&output, &format!("{name} (not a container)"));
            assert_eq!(output.status.code(), Some(1), "{name}: {doc}");
            assert_eq!(doc["reason"], "invalid_container", "{name}: {doc}");
            args.pop();
            let output = sandbox.run(&args);
            assert_eq!(stdout(&output), "", "{name}: stdout is not empty");
            assert!(stderr(&output).starts_with("Error: "), "{name}");
            continue;
        }
        let output = sandbox.run(&args);
        let doc = error_document(&output, &format!("{name} (no node)"));
        if harness {
            assert_eq!(output.status.code(), Some(2), "{name}: {doc}");
        } else {
            assert_eq!(output.status.code(), Some(80), "{name}: {doc}");
            assert_eq!(doc["reason"], "no_daemon", "{name}: {doc}");
            assert_eq!(doc["next"][0]["command"], "fabric init", "{name}: {doc}");
        }
        assert_eq!(
            doc["data"]["operation_key"].is_string(),
            mints_a_key,
            "{name}: {doc}"
        );

        remove_option(&mut args, "--json");
        let output = sandbox.run(&args);
        let err = stderr(&output);
        assert_eq!(stdout(&output), "", "{name}: stdout is not empty");
        assert_eq!(output.status.code(), Some(80), "{name}: {err}");
        // Context printed before the failure, such as a fresh operation key, stays above it.
        let failure = err.find("Error: ").map_or("", |at| &err[at..]);
        assert!(
            failure.starts_with("Error: No Fabric node is running for this user.\n")
                && (failure.len() == err.len() || err[..err.len() - failure.len()].ends_with('\n')),
            "{name}: {err}"
        );
        assert!(
            err.contains("\n  Start one:\n    fabric init\n"),
            "{name}: {err}"
        );
    }
}

/// Color: forced color shows, and `NO_COLOR` or `--no-color` takes every
/// escape sequence out of both streams.
#[test]
fn no_color_removes_every_escape_sequence() {
    let sandbox = Sandbox::new();
    let escapes = |output: &Output| output.stdout.contains(&0x1b) || output.stderr.contains(&0x1b);
    for path in contract::paths().into_iter().filter(|path| is_leaf(path)) {
        if path == ["serve"] || path == ["dashboard"] {
            continue;
        }
        let name = joined(&path);
        let mut args = runnable(&path, &sandbox);
        if path == ["codex-runner", "serve"] {
            // A valid runner would keep serving on Linux. Exercise its local error path.
            args.extend(words(&["--root", "relative"]));
        }
        let forced = sandbox
            .command(&args)
            .env("FORCE_COLOR", "1")
            .output()
            .unwrap();
        // Only an error is colored; `fabric help` does not fail, and a
        // command that asks no node succeeds on its sample.
        if !does_no_work(&path) && !asks_no_node(&path) && !wants_no_node(&path) {
            assert!(escapes(&forced), "{name}: FORCE_COLOR shows no color");
        }
        let off = sandbox
            .command(&args)
            .env("FORCE_COLOR", "1")
            .env("NO_COLOR", "1")
            .output()
            .unwrap();
        assert!(!escapes(&off), "{name}: NO_COLOR left an escape sequence");
        let mut flagged = args.clone();
        add_option(&mut flagged, "--no-color");
        let off = sandbox
            .command(&flagged)
            .env("FORCE_COLOR", "1")
            .output()
            .unwrap();
        assert!(!escapes(&off), "{name}: --no-color left an escape sequence");
        let mut help = path.clone();
        help.push("--help".to_owned());
        let help = sandbox
            .command(&help)
            .env("NO_COLOR", "1")
            .output()
            .unwrap();
        assert!(!escapes(&help), "{name}: help kept color under NO_COLOR");
    }
}

/// `--version` at any depth prints the version alone, and `{ "version" }` with `--json`.
#[test]
fn the_version_prints_alone_at_any_depth() {
    let sandbox = Sandbox::new();
    let version = env!("CARGO_PKG_VERSION");
    for path in contract::paths() {
        let name = joined(&path);
        for flag in ["--version", "-v"] {
            let mut args = path.clone();
            args.push(flag.to_owned());
            let output = sandbox.run(&args);
            assert_eq!(output.status.code(), Some(0), "{name} {flag}");
            assert_eq!(stdout(&output), format!("{version}\n"), "{name} {flag}");
            assert_eq!(stderr(&output), "", "{name} {flag}");
        }
        let mut args = path.clone();
        args.extend(words(&["--version", "--json"]));
        let output = sandbox.run(&args);
        let doc: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
        assert_eq!(doc, serde_json::json!({ "version": version }), "{name}");

        // `--version` stands in for missing input, never for invalid input.
        let mut args = path.clone();
        args.extend(words(&["--version", "--no-such-option"]));
        let output = sandbox.run(&args);
        assert_eq!(
            output.status.code(),
            Some(2),
            "{name} --version --no-such-option"
        );
        assert_eq!(stdout(&output), "", "{name} --version --no-such-option");
    }
}

/// docs/reference/cli.md is the help of every command as it is now. One
/// writer makes the page, scripts/docs/cli-reference.sh, and CI runs it
/// too; this runs it against the binary under test so `cargo test` holds it.
#[test]
fn the_command_reference_is_up_to_date() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let output = std::process::Command::new("sh")
        .arg(root.join("scripts/docs/cli-reference.sh"))
        .arg("--check")
        .current_dir(&root)
        .env("DOCS_CLI", env!("CARGO_BIN_EXE_fabric"))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "docs/reference/cli.md is out of date; run scripts/docs/cli-reference.sh\n{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn bare_demo_is_local_and_does_not_require_consent() {
    let sandbox = Sandbox::new();
    let output = sandbox.run(&["--non-interactive".into(), "demo".into()]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(stdout(&output).contains("BUILD_CACHE"));
    assert!(stderr(&output).is_empty());
    let output = sandbox.run(&["demo".into(), "--json".into()]);
    let doc = error_document(&output, "demo");
    assert_eq!(doc["reason"], "invalid_arguments");
}

#[test]
fn herdr_demo_requires_interactive_consent() {
    let sandbox = Sandbox::new();
    for mode in ["--non-interactive", "--json"] {
        let output = sandbox.run(&["demo".into(), "herdr".into(), mode.into()]);
        assert_eq!(output.status.code(), Some(2));
        if mode == "--json" {
            let doc = error_document(&output, "demo herdr");
            assert_eq!(doc["reason"], "invalid_arguments");
            assert!(doc["message"].as_str().unwrap().contains("confirm charges"));
        } else {
            assert!(stdout(&output).is_empty());
            assert!(stderr(&output).contains("confirm charges"));
        }
    }
}

#[test]
fn herdr_requires_a_trusted_driver_and_literal_goals() {
    let sandbox = Sandbox::new();
    let driver = sandbox.path("trusted driver.py");
    std::fs::write(
        &driver,
        "import sys\nprint(sys.argv[1])\nfor goal in sys.argv[2:]: print(goal)\nsys.exit(17)\n",
    )
    .unwrap();
    let command = || {
        let mut cmd = sandbox.command(&[]);
        cmd.env("FABRIC_HERDR_DRIVER", &driver).args([
            "run",
            "--herdr",
            "config file.json",
            "--goal",
            "fix $(echo unsafe)",
        ]);
        cmd
    };
    let output = command().output().unwrap();
    assert_eq!(output.status.code(), Some(17), "{output:?}");
    assert_eq!(output.stdout, b"config file.json\nfix $(echo unsafe)\n");
    let pair = command().args(["--goal", "again"]).output().unwrap();
    assert_eq!(pair.status.code(), Some(17));
    assert_eq!(
        pair.stdout,
        b"config file.json\nfix $(echo unsafe)\nagain\n"
    );
    for extra in [
        &["--goal", "again", "--goal", "third"][..],
        &["--goal", " "],
        &["--plan"],
        &["--follow"],
        &["--json"],
        &["--model", "other"],
        &["--repo", "."],
    ] {
        let rejected = command().args(extra).output().unwrap();
        assert_eq!(rejected.status.code(), Some(2), "{rejected:?}");
        assert!(rejected.stdout.is_empty());
    }
    let rejected = command()
        .env("FABRIC_HERDR_DRIVER", "driver.py")
        .output()
        .unwrap();
    assert_eq!(rejected.status.code(), Some(2));
}

/// The commands that run inside a Fabric job: they read, or leave a note.
/// Written out here so that widening the list is a change someone reviews.
const RUNS_IN_A_JOB: &[&str] = &[
    "help",
    "doctor",
    "init",
    "gc",
    "ps",
    "diff",
    "inspect",
    "audit export",
    "checkpoint-fork",
    "psf inspect",
    "psf verdicts",
    "node id",
    "node ls",
    "node ping",
    "job status",
    "job ls",
    "job log",
    "job import",
    "managed status",
    "managed ls",
    "managed inspect",
    "managed placement-plan",
    "managed note",
    "facade inspect",
    "facade watch",
    "workspace create",
    "workspace save",
    "workspace history",
    "workspace restore",
    "workspace fork",
    "codex-runner status",
];

/// An agent inside a Fabric job can read, and cannot start jobs, add
/// machines, stop the node or apply a patch by accident. A command added
/// later is refused there until it is listed.
#[test]
fn inside_a_job_only_the_listed_commands_run() {
    let sandbox = Sandbox::new();
    let mut ran = BTreeSet::new();
    for path in contract::paths().into_iter().filter(|path| is_leaf(path)) {
        let name = joined(&path);
        let mut args = runnable(&path, &sandbox);
        if !runs_a_harness(&path) {
            add_option(&mut args, "--json");
        }
        let output = sandbox
            .command(&args)
            .env("FABRIC_IN_JOB", "1")
            // Whatever is not refused stops here, before it does anything.
            .env("FABRIC_HOME", "state")
            .output()
            .unwrap();
        if !stderr(&output).contains("inside a Fabric job") {
            ran.insert(path.join(" "));
            continue;
        }
        assert_eq!(output.status.code(), Some(1), "{name}");
        assert_eq!(stdout(&output), "", "{name}");
        if !runs_a_harness(&path) {
            let doc = error_document(&output, &name);
            assert_eq!(doc["reason"], "inside_job", "{name}: {doc}");
            assert_eq!(doc["next"][0]["command"], "fabric ps", "{name}: {doc}");
            assert_eq!(doc["retryable"], false, "{name}: {doc}");
        }
    }
    let listed: BTreeSet<String> = RUNS_IN_A_JOB.iter().map(|n| (*n).to_owned()).collect();
    assert_eq!(ran, listed);
}

/// `init` and `gc` read by default or on request; what changes the machine
/// is refused inside a job.
#[test]
fn inside_a_job_init_only_checks_and_gc_only_reports() {
    let sandbox = Sandbox::new();
    for args in [&["init"][..], &["gc", "--yes"]] {
        let output = sandbox
            .command(&words(args))
            .env("FABRIC_IN_JOB", "1")
            // Were it not refused, it would stop here and start no node.
            .env("FABRIC_HOME", "state")
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1), "{args:?}");
        assert!(
            stderr(&output).contains("inside a Fabric job"),
            "{args:?}: {}",
            stderr(&output)
        );
    }
}

/// `--llms` lists every command once, and after a command describes its
/// arguments. Both come from the definitions the parser runs on.
#[test]
fn llms_lists_every_command_and_describes_the_arguments_of_each() {
    let sandbox = Sandbox::new();
    let llms = |path: &[&str]| -> serde_json::Value {
        let output = sandbox.run(&[words(path), words(&["--llms", "--json"])].concat());
        assert_eq!(output.status.code(), Some(0), "{path:?}: {output:?}");
        assert_eq!(stderr(&output), "", "{path:?}");
        serde_json::from_str(&stdout(&output)).unwrap()
    };
    let names = |doc: &serde_json::Value| -> Vec<String> {
        let commands = doc["commands"].as_array().unwrap();
        commands
            .iter()
            .map(|c| c["command"].as_str().unwrap().to_owned())
            .collect()
    };
    let leaves: Vec<String> = contract::paths()
        .into_iter()
        // `psf verdicts` is hidden, from the help as well.
        .filter(|path| is_leaf(path) && path.join(" ") != "psf verdicts")
        .map(|path| format!("fabric {}", path.join(" ")))
        .collect();
    assert_eq!(names(&llms(&[])), leaves);
    let group: Vec<String> = leaves
        .iter()
        .filter(|name| name.starts_with("fabric node "))
        .cloned()
        .collect();
    assert_eq!(names(&llms(&["node"])), group);

    // Without `--json` the list is one line per command, for a small context.
    let output = sandbox.run(&words(&["--llms"]));
    let text = stdout(&output);
    assert_eq!(text.lines().count(), leaves.len());
    for (line, name) in text.lines().zip(&leaves) {
        assert!(line.starts_with(name.as_str()), "{line}");
    }

    // A command's missing arguments are no error here, and nothing runs.
    let ping = llms(&["node", "ping"]);
    assert_eq!(ping["title"], "fabric node ping");
    assert_eq!(ping["required"], serde_json::json!(["node"]));
    assert_eq!(ping["properties"]["node"]["type"], "string");
    assert_eq!(ping["properties"]["node"]["x-cli"], "<NODE>");
    let run = llms(&["run"]);
    let goal = &run["properties"]["goal"];
    assert_eq!(goal["type"], "array", "{goal}");
    assert_eq!(goal["items"]["type"], "string", "{goal}");
    assert_eq!(goal["x-cli"], "--goal <TEXT>", "{goal}");
    assert_eq!(run["properties"]["plan"]["type"], "boolean");
    assert_eq!(run["properties"]["agents"]["type"], "integer");
    assert!(
        goal["x-conflicts-with"]
            .as_array()
            .unwrap()
            .contains(&"approve".into())
    );
    let wire = &llms(&["serve"])["properties"]["wire"];
    assert!(wire["enum"].as_array().unwrap().len() > 1, "{wire}");
    assert!(wire["default"].is_string(), "{wire}");
    let allow = &llms(&["facade", "mint"])["properties"]["allow"];
    assert_eq!(allow["default"], serde_json::json!(["inspect", "watch"]));
    // Declared on `question` alone, and it holds on both sides.
    let answer = &llms(&["managed", "note"])["properties"]["answer"];
    let conflicts = answer["x-conflicts-with"].as_array().unwrap();
    assert!(conflicts.contains(&"question".into()), "{answer}");
    // One of several, which `required` cannot say.
    let note = llms(&["managed", "note"]);
    let one = serde_json::json!([
        { "required": ["question"] },
        { "required": ["decision"] },
        { "required": ["answer"] },
    ]);
    assert_eq!(note["anyOf"], one, "{note}");

    // As with `--version`, invalid input still fails.
    let output = sandbox.run(&words(&["job", "mvoe", "--llms"]));
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(stdout(&output), "");
}
