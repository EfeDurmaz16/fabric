//! The command-line contract, in one place (docs/cli-contract.md).
//!
//! Every rule a script or an agent can depend on is enforced here rather
//! than in each command: the global options and how they resolve into the
//! run's modes, the help layout, the usage errors, the one shape every
//! failure takes in words and in JSON, the exit code of each failure class,
//! and where an answer goes. The commands only say what they answer.
//!
//! The rules come from the Vercel CLI design guidelines
//! (<https://vercel.com/design/cli>); docs/cli-contract.md traces each one,
//! `tests/cli_contract.rs` walks every command against them, and the e2e
//! test `streams` holds every answer against a live node.

use std::ffi::OsString;
use std::fmt::Write as _;
use std::io::{IsTerminal, Write};

use clap::error::{ContextKind, ContextValue, ErrorKind};
use clap::{Arg, ArgAction, ArgMatches, ColorChoice, Command, CommandFactory};
use fabric_client::ClientError;
use fabric_client::api::RefusalKind;
use serde_json::{Map, Value, json};

use crate::{Cli, Refused};

/// Where the command reference lives; each command's help ends with its anchor.
pub(crate) const REFERENCE: &str =
    "https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md";

/// The exit code of a usage error or of missing input.
pub(crate) const USAGE_EXIT: u8 = 2;

/// The exit code of a command that found no node to answer it, the socket
/// missing or left behind by a node that is gone (ADR 0016, Exit codes).
pub(crate) const NO_DAEMON_EXIT: u8 = 80;

/// The options every command takes at any depth: id, long name, short name and summary.
const GLOBALS: &[(&str, &str, Option<char>, &str)] = &[
    (
        "debug",
        "debug",
        Some('d'),
        "Print diagnostic detail on stderr",
    ),
    (
        "json",
        "json",
        None,
        "Print the result as one JSON document on stdout, and a failure as one JSON line on stderr",
    ),
    ("no_color", "no-color", None, "Disable color"),
    (
        "non_interactive",
        "non-interactive",
        None,
        "Never prompt; fail with the input or approval needed instead",
    ),
    (
        "llms",
        "llms",
        None,
        "List the commands for a coding agent; after a command, print its arguments as a JSON Schema",
    ),
    ("version", "version", Some('v'), "Print the version"),
];

/// Whether `arg` is `--help` or one of the options every command takes.
pub(crate) fn is_global(arg: &Arg) -> bool {
    arg.get_id() == "help" || GLOBALS.iter().any(|&(id, ..)| arg.get_id() == id)
}

/// The examples of the command at `path`, such as `fabric job move`.
pub(crate) fn examples(path: &str) -> Vec<&'static str> {
    let key = path.strip_prefix("fabric ").unwrap_or_default();
    EXAMPLES
        .iter()
        .filter(|(at, _)| *at == key)
        .flat_map(|(_, examples)| examples.iter().map(|(_, example)| *example))
        .collect()
}

/// How the root help groups the commands: in the order a user meets them.
const GROUPS: &[(&str, &[&str])] = &[
    (
        "Set up a node",
        &[
            "init",
            "stop",
            "backup",
            "takeover",
            "invite",
            "join",
            "add",
            "connect",
            "serve",
            "node",
            "doctor",
            "gc",
            "demo",
            "update",
            "uninstall",
        ],
    ),
    (
        "Work on jobs",
        &[
            "job",
            "checkpoint-fork",
            "workspace",
            "psf",
            "codex-handoff",
            "codex-runner",
        ],
    ),
    (
        "Managed jobs",
        &[
            "run",
            "ps",
            "diff",
            "accept",
            "dashboard",
            "managed",
            "facade",
            "gateway",
            "inspect",
            "audit",
        ],
    ),
    ("Use Fabric from a coding agent", &["skills"]),
];

/// The examples each command's help shows, by command path. A placeholder
/// is `<UPPER_CASE>`; `tests/cli_contract.rs` fills each one in and parses
/// every example through the real command tree.
pub const EXAMPLES: &[(&str, &[(&str, &str)])] = &[
    (
        "",
        &[
            ("Run a node on this machine", "fabric serve"),
            (
                "Make a job from a repository",
                "fabric job new --repo <PATH> --goal <TEXT>",
            ),
            (
                "Move a job to a paired node",
                "fabric job move <JOB> --to <NODE>",
            ),
        ],
    ),
    (
        "workspace create",
        &[(
            "Save a new workspace",
            "fabric workspace create project --path <PATH>",
        )],
    ),
    (
        "workspace save",
        &[(
            "Save changes against the exact head",
            "fabric workspace save project --base <VERSION> --path <PATH>",
        )],
    ),
    (
        "workspace history",
        &[("List saved versions", "fabric workspace history project")],
    ),
    (
        "workspace restore",
        &[(
            "Restore a version to a fresh path",
            "fabric workspace restore project --revision <VERSION> --path <PATH>",
        )],
    ),
    (
        "workspace fork",
        &[(
            "Start an independent branch",
            "fabric workspace fork project --revision <VERSION> --branch trial",
        )],
    ),
    (
        "workspace accept",
        &[(
            "Accept an exact branch version",
            "fabric workspace accept project --base <VERSION> --branch trial --candidate <CANDIDATE>",
        )],
    ),
    (
        "checkpoint-fork",
        &[(
            "Restore two workspace copies in a new directory",
            "fabric checkpoint-fork <SNAPSHOT> --parent <PATH>",
        )],
    ),
    (
        "codex-runner submit",
        &[(
            "Submit a saved thread to a running SSH host",
            "fabric codex-runner submit --host <HOST> --thread <THREAD> --workspace <PATH> --prompt <TEXT>",
        )],
    ),
    (
        "codex-runner accept",
        &[(
            "Receive a submission on the runner",
            "fabric codex-runner accept",
        )],
    ),
    (
        "codex-runner serve",
        &[(
            "Process jobs on the runner",
            "fabric codex-runner serve --worker <PATH>",
        )],
    ),
    (
        "codex-runner status",
        &[(
            "Read the runner's durable job state",
            "fabric codex-runner status <RUNNER_JOB>",
        )],
    ),
    (
        "codex-handoff",
        &[
            (
                "Run a saved thread in a new Vercel Sandbox and save the result",
                "fabric codex-handoff --thread <THREAD> --workspace <PATH> --output <OUTPUT> --prompt <TEXT>",
            ),
            (
                "Continue a saved thread on a prepared executor, with its token on stdin",
                "fabric codex-handoff --thread <THREAD> --executor <EXECUTOR> --cwd <CWD> --prompt <TEXT>",
            ),
        ],
    ),
    (
        "serve",
        &[(
            "Run the node, listening on one port",
            "fabric serve --listen 0.0.0.0:7777",
        )],
    ),
    (
        "gateway",
        &[(
            "Serve the delegated facade on loopback",
            "fabric gateway --authority <NODE> --cert <PATH> --key <PATH>",
        )],
    ),
    ("demo", &[("Try local placement", "fabric demo")]),
    (
        "demo herdr",
        &[("Try Mac and Linux workers", "fabric demo herdr")],
    ),
    ("init", &[("Check the local worker", "fabric init --check")]),
    (
        "update",
        &[
            ("Update to the newest release", "fabric update"),
            ("Only look for a newer release", "fabric update --check"),
        ],
    ),
    (
        "uninstall",
        &[
            ("Remove Fabric and keep its data", "fabric uninstall"),
            ("Remove the data too", "fabric uninstall --delete-state"),
        ],
    ),
    (
        "invite",
        &[
            ("Let another machine join this one", "fabric invite"),
            (
                "Name the address the other machine uses",
                "fabric invite --addr <HOST:PORT>",
            ),
            ("Stop listening for other machines", "fabric invite --close"),
        ],
    ),
    (
        "add",
        &[
            (
                "See what it would do there",
                "fabric add <USER@HOST> --plan",
            ),
            ("Add the server", "fabric add <USER@HOST>"),
        ],
    ),
    (
        "join",
        &[
            (
                "Join with the code fabric invite printed",
                "fabric join <CODE>",
            ),
            (
                "Type the code instead, out of the shell history",
                "fabric join",
            ),
        ],
    ),
    (
        "connect",
        &[("Check a paired worker", "fabric connect <NODE>")],
    ),
    (
        "doctor",
        &[
            ("Print this node's facts", "fabric doctor"),
            (
                "Check the local Codex catalog",
                "fabric doctor --model <MODEL>",
            ),
            (
                "Check a move before making it",
                "fabric doctor --peer <NODE> --job <JOB>",
            ),
        ],
    ),
    (
        "gc",
        &[
            ("Report what crashed work left", "fabric gc"),
            ("Remove what the report lists", "fabric gc --yes"),
            (
                "Remove a provider resource with an approval for it",
                "fabric gc --yes --approve <OPERATION_APPROVAL> --worker <PATH> --profile <PROFILE>",
            ),
        ],
    ),
    (
        "node id",
        &[("Read this node's id in a script", "fabric node id")],
    ),
    (
        "node add",
        &[
            (
                "Pair a node this one can dial",
                "fabric node add <NODE> <HOST:PORT>",
            ),
            (
                "Pair a node behind a NAT that dials in",
                "fabric node add <NODE>",
            ),
        ],
    ),
    ("stop", &[("Stop this machine's node", "fabric stop")]),
    (
        "backup",
        &[
            (
                "Keep a copy of the jobs on another machine",
                "fabric backup <NODE>",
            ),
            ("See how old the copy is", "fabric backup"),
        ],
    ),
    (
        "takeover",
        &[(
            "Go on here with the jobs of a machine that is gone",
            "fabric takeover",
        )],
    ),
    (
        "node rm",
        &[("Stop trusting a machine", "fabric node rm <NODE>")],
    ),
    (
        "node ls",
        &[("List the paired nodes as JSON", "fabric node ls --json")],
    ),
    (
        "node rename",
        &[("Name a machine", "fabric node rename <NODE> <NAME>")],
    ),
    (
        "node ping",
        &[("Ping a paired node", "fabric node ping <NODE>")],
    ),
    (
        "job new",
        &[
            (
                "Make a job and keep its id",
                "fabric job new --repo <PATH> --goal <TEXT>",
            ),
            (
                "Make a job for Codex",
                "fabric job new --repo <PATH> --goal <TEXT> --harness codex",
            ),
        ],
    ),
    (
        "job run",
        &[
            ("Run the job in this terminal", "fabric job run <JOB>"),
            (
                "Run one turn in a script",
                "fabric job run <JOB> --prompt <TEXT> --headless",
            ),
        ],
    ),
    (
        "job suspend",
        &[("Suspend the job here", "fabric job suspend <JOB>")],
    ),
    (
        "job resume",
        &[
            ("Resume a job here", "fabric job resume <JOB>"),
            (
                "Pull a job from the node that holds it",
                "fabric job resume <JOB> --on <NODE>",
            ),
        ],
    ),
    (
        "job move",
        &[
            (
                "Move the job to a paired node",
                "fabric job move <JOB> --to <NODE>",
            ),
            (
                "Move it past the refusals a human waived",
                "fabric job move <JOB> --to <NODE> --force",
            ),
        ],
    ),
    (
        "job steal",
        &[
            ("See what a steal would do", "fabric job steal <JOB>"),
            (
                "Take the job when its owner is gone for good",
                "fabric job steal <JOB> --force --reason <TEXT>",
            ),
        ],
    ),
    (
        "job status",
        &[("Read the job's state", "fabric job status <JOB>")],
    ),
    (
        "job ls",
        &[("List the jobs as JSON", "fabric job ls --json")],
    ),
    (
        "job log",
        &[("Read the job's ledger", "fabric job log <JOB>")],
    ),
    (
        "job approve",
        &[(
            "Approve the work with a note",
            "fabric job approve <JOB> --note <TEXT>",
        )],
    ),
    (
        "job reject",
        &[(
            "Reject the work with a note",
            "fabric job reject <JOB> --note <TEXT>",
        )],
    ),
    (
        "job repair",
        &[("Settle a forked job", "fabric job repair <JOB>")],
    ),
    (
        "job export",
        &[
            (
                "Keep the workspace at the root as a snapshot",
                "fabric job export <JOB>",
            ),
            (
                "Keep an orphan workspace",
                "fabric job export <JOB> --path <PATH>",
            ),
            (
                "Write the job as a portable session and keep its digest",
                "fabric job export <JOB> --psf <DIR>",
            ),
        ],
    ),
    (
        "job import",
        &[(
            "Check a portable session against this node",
            "fabric job import --psf <DIR>",
        )],
    ),
    (
        "psf inspect",
        &[(
            "Read a portable session's digest and fidelity",
            "fabric psf inspect <CONTAINER>",
        )],
    ),
    (
        "psf verdicts",
        &[(
            "Print the verdicts of the format's fixture set",
            "fabric psf verdicts <DIR>",
        )],
    ),
    (
        "managed create",
        &[(
            "Make a managed job under a key a retry can reuse",
            "fabric managed create --repo <PATH> --goal <TEXT> --operation-key <KEY>",
        )],
    ),
    (
        "managed review-approve",
        &[(
            "Approve the exact clean Git candidate returned by a preview",
            "fabric managed review-approve --operation-key <KEY> --base <SNAPSHOT> --target <SNAPSHOT> --input <CHECKPOINT_INPUT> --candidate <CANDIDATE>",
        )],
    ),
    (
        "managed cancel",
        &[(
            "Cancel a managed job at a known revision",
            "fabric managed cancel <JOB> --expected-revision <REVISION>",
        )],
    ),
    (
        "managed note",
        &[
            (
                "Record a decision and why",
                "fabric managed note <JOB> --decision <TEXT> --reason <TEXT>",
            ),
            (
                "Leave a question open",
                "fabric managed note <JOB> --question <TEXT>",
            ),
        ],
    ),
    (
        "managed register",
        &[(
            "Register a test task under a task of the job",
            "fabric managed register <JOB> --parent <TASK> --label <TEXT> --class test -- cargo test",
        )],
    ),
    (
        "managed checkpoint",
        &[(
            "Cut the live attempt and let it go on",
            "fabric managed checkpoint <JOB>",
        )],
    ),
    (
        "managed continue",
        &[(
            "Continue the job on a named node",
            "fabric managed continue <JOB> --pin <NODE>",
        )],
    ),
    (
        "managed preempt",
        &[(
            "Yield to a queued job after checking replay safety",
            "fabric managed preempt <JOB> --attempt <ATTEMPT> --urgent <JOB> --replay-safe",
        )],
    ),
    (
        "managed supersede",
        &[(
            "Take the grant from the job's unknown attempt",
            "fabric managed supersede <JOB> --reason <TEXT>",
        )],
    ),
    (
        "managed review-preview",
        &[(
            "Review one acknowledged result against an exact target snapshot",
            "fabric managed review-preview --base <SNAPSHOT> --target <SNAPSHOT> --input <CHECKPOINT_INPUT>",
        )],
    ),
    (
        "managed recover",
        &[
            (
                "Recover the unknown attempt from the newest acknowledged checkpoint",
                "fabric managed recover <JOB>",
            ),
            (
                "Recover a named attempt from a named checkpoint",
                "fabric managed recover <JOB> --attempt <ATTEMPT> --from <SNAPSHOT>",
            ),
        ],
    ),
    (
        "dashboard",
        &[("Open a local project dashboard", "fabric dashboard")],
    ),
    (
        "accept",
        &[
            ("Preview an edit", "fabric accept <BATCH> --job <JOB>"),
            (
                "Open one draft pull request for a batch of issues",
                "fabric accept <BATCH> --all --pr <DIGEST>",
            ),
        ],
    ),
    (
        "diff",
        &[("Compare verified results", "fabric diff <BATCH>")],
    ),
    (
        "ps",
        &[
            ("List managed attempts", "fabric ps"),
            ("Watch a batch", "fabric ps <BATCH> --watch"),
        ],
    ),
    (
        "run",
        &[
            (
                "Ask Codex to plan two jobs for review",
                "fabric run <TEXT> --agents 2",
            ),
            (
                "Plan two tasks from Git HEAD",
                "fabric run --goal <TEXT_A> --goal <TEXT_B> --plan",
            ),
            (
                "Choose a Codex model",
                "fabric run --goal <TEXT> --model <MODEL>",
            ),
            (
                "Show the GitHub issues with a label as jobs",
                "fabric run --issues <LABEL> --plan",
            ),
            ("Check routes offline", "fabric run <MANIFEST> --plan"),
            (
                "Submit every goal from a fleet manifest",
                "fabric run <MANIFEST>",
            ),
            (
                "Submit and follow the fleet",
                "fabric run <MANIFEST> --follow",
            ),
        ],
    ),
    (
        "managed branch",
        &[(
            "Start alternative jobs from one snapshot on two runners",
            "fabric managed branch --base <SNAPSHOT> --operation-key <KEY> --pin-a <NODE_A> --goal-a <TEXT_A> --pin-b <NODE_B> --goal-b <TEXT_B>",
        )],
    ),
    (
        "managed consumer-plan",
        &[(
            "Reserve one downstream job for two checkpoint producers",
            "fabric managed consumer-plan --operation-key <KEY> --child-a <JOB_A> --child-b <JOB_B> --base <SNAPSHOT> --goal <TEXT>",
        )],
    ),
    (
        "managed consumer-admit",
        &[(
            "Run the reserved job with both acknowledged checkpoints",
            "fabric managed consumer-admit --operation-key <KEY> --child-a <JOB_A> --child-b <JOB_B> --base <SNAPSHOT> --goal <TEXT> --input-a <INPUT_A> --input-b <INPUT_B>",
        )],
    ),
    (
        "managed inspect",
        &[(
            "Read the job's placements and continuations",
            "fabric managed inspect <JOB>",
        )],
    ),
    (
        "managed permission",
        &[
            (
                "Deny one pending request on this authority",
                "fabric managed permission <JOB> --attempt <ATTEMPT> --generation <GENERATION> --request <REQUEST> --deny",
            ),
            (
                "Allow that exact request once",
                "fabric managed permission <JOB> --attempt <ATTEMPT> --generation <GENERATION> --request <REQUEST> --allow-once",
            ),
        ],
    ),
    (
        "inspect",
        &[
            (
                "Read a managed job's whole state as JSON",
                "fabric inspect <JOB> --json",
            ),
            (
                "Read one attempt of the job",
                "fabric inspect <JOB> --attempt <ATTEMPT> --json",
            ),
        ],
    ),
    (
        "audit export",
        &[
            (
                "Export one week of the journal as JSON lines",
                "fabric audit export --since 2026-11-01 --until 2026-11-08",
            ),
            (
                "Export everything as one JSON document",
                "fabric audit export --json",
            ),
        ],
    ),
    (
        "managed drain",
        &[
            (
                "Stop new grants and list blocking attempts",
                "fabric managed drain <NODE> --json",
            ),
            (
                "Move one running attempt after checking the target",
                "fabric managed drain <NODE> --attempt <ATTEMPT> --to <NODE>",
            ),
            (
                "Read the remaining blockers",
                "fabric managed drain <NODE> --status",
            ),
            (
                "Allow new grants again",
                "fabric managed drain <NODE> --resume",
            ),
        ],
    ),
    (
        "managed placement-plan",
        &[(
            "Explain initial runner eligibility as JSON",
            "fabric managed placement-plan <JOB> --json",
        )],
    ),
    (
        "managed import",
        &[(
            "Capture a directory into a snapshot",
            "fabric managed import <PATH>",
        )],
    ),
    (
        "managed status",
        &[("Read a managed job", "fabric managed status <JOB>")],
    ),
    (
        "managed ls",
        &[("List the managed jobs", "fabric managed ls")],
    ),
    (
        "facade mint",
        &[(
            "Mint a token that works for an hour",
            "fabric facade mint --actor <ACTOR> --ttl-ms 3600000",
        )],
    ),
    (
        "facade revoke",
        &[("Revoke a token", "fabric facade revoke <TOKEN_ID>")],
    ),
    (
        "facade submit",
        &[(
            "Submit a job from nothing to an authority",
            "fabric facade submit --authority <NODE> --token <BEARER> --empty --goal <TEXT>",
        )],
    ),
    (
        "facade inspect",
        &[(
            "Inspect a job at its authority",
            "fabric facade inspect --authority <NODE> --token <BEARER> <JOB>",
        )],
    ),
    (
        "facade watch",
        &[(
            "Wait up to 20 seconds for the job's next events",
            "fabric facade watch --authority <NODE> --token <BEARER> <JOB> --wait-ms 20000",
        )],
    ),
    (
        "facade cancel",
        &[(
            "Cancel a job at its authority",
            "fabric facade cancel --authority <NODE> --token <BEARER> <JOB>",
        )],
    ),
    (
        "facade checkpoint",
        &[(
            "Checkpoint a job at its authority",
            "fabric facade checkpoint --authority <NODE> --token <BEARER> <JOB>",
        )],
    ),
    (
        "facade continue",
        &[(
            "Continue a job on a named node",
            "fabric facade continue --authority <NODE> --token <BEARER> <JOB> --pin <NODE>",
        )],
    ),
    (
        "skills add",
        &[
            (
                "Read the skill before adding it",
                "fabric skills add --plan",
            ),
            ("Add it for this user", "fabric skills add"),
        ],
    ),
    (
        "skills rm",
        &[("Remove what Fabric wrote", "fabric skills rm")],
    ),
    (
        "help",
        &[("Print the help of a command", "fabric help job move")],
    ),
];

/// The full command tree with the contract's help layout, examples and
/// global options on every command.
#[must_use]
pub fn command() -> Command {
    whole(ColorChoice::Auto)
}

/// [`command`] in `color`, which clap carries to every command when it
/// builds the tree, so it is set before.
///
/// Every command of [`Cli`] defers its arguments (`#[command(defer = true)]`)
/// until clap builds it; this tree is built whole first, so the help
/// layout sees every argument.
fn whole(color: ColorChoice) -> Command {
    fn every(cmd: Command) -> Command {
        options(cmd, true).mut_subcommands(every)
    }
    let root = Cli::command()
        .disable_version_flag(true)
        .help_expected(true)
        .color(color)
        // `fabric help <path>` prints exactly what `fabric <path> --help`
        // does. It takes the global options and `--help` like every other
        // command.
        .subcommand(
            Command::new("help")
                .about("Print the help of a command")
                .arg(
                    Arg::new("command")
                        .num_args(0..)
                        .value_name("COMMAND")
                        .help("The command, such as `job move`"),
                ),
        );
    let mut root = every(root);
    root.build();
    decorate(root, &[])
}

/// The command tree a run parses `argv` with: the arguments, options and
/// settings of [`command`] on the commands `argv` names, without the help
/// text, the templates and the examples. For a known command group, skip
/// unrelated groups entirely. Clap builds a leaf's arguments on entry.
/// Global options go on the commands the words name.
///
/// A parse that enters a command this walk did not name finds no global
/// option there, so it can only refuse more than [`command`] does, never
/// accept more or read a word otherwise: a refusal starts again on
/// [`command`] ([`parse_and_render`]), which answers it.
fn parsing_command(argv: &[OsString]) -> Command {
    // Derive defers leaf arguments but still builds all siblings of nested
    // subcommands. Use the same derived group and the same root flags.
    fn group<S: clap::Subcommand>(name: &'static str) -> Command {
        let required = |name| {
            Command::new(name)
                .subcommand_required(true)
                .arg_required_else_help(true)
        };
        required("fabric").subcommand(S::augment_subcommands(required(name)))
    }

    fn command_index(words: &[OsString]) -> Option<usize> {
        words.iter().position(|word| {
            !word.as_encoded_bytes().starts_with(b"-") || word.as_encoded_bytes() == b"--"
        })
    }

    /// The options on `cmd`, and on the command below it that the first
    /// word that is not an option names, and so on down.
    fn named(cmd: Command, words: &[OsString]) -> Command {
        let cmd = options(cmd, false);
        let Some(at) = command_index(words) else {
            return cmd;
        };
        let Some(name) = cmd
            .find_subcommand(&words[at])
            .map(|sub| sub.get_name().to_owned())
        else {
            return cmd;
        };
        cmd.mut_subcommand(name, |sub| named(sub, &words[at + 1..]))
    }
    let words = argv.get(1..).unwrap_or_default();
    let root = match command_index(words).and_then(|i| words[i].to_str()) {
        Some("job") => group::<crate::JobCommand>("job"),
        Some("node") => group::<crate::NodeCommand>("node"),
        Some("managed") => group::<crate::managed::ManagedCommand>("managed"),
        Some("workspace") => group::<crate::workspace::Command>("workspace"),
        Some("facade") => group::<crate::managed::FacadeCommand>("facade"),
        Some("psf") => group::<crate::psf::PsfCommand>("psf"),
        Some("skills") => group::<crate::skills::Command>("skills"),
        Some("audit") => group::<crate::audit::AuditCommand>("audit"),
        Some("demo") => group::<crate::demo::Demo>("demo").mut_subcommand("demo", |cmd| {
            cmd.subcommand_required(false).arg_required_else_help(false)
        }),
        Some("codex-runner") => group::<crate::codex_runner::RunnerCommand>("codex-runner"),
        _ => Cli::command().disable_version_flag(true).subcommand(
            Command::new("help").defer(|help| help.arg(Arg::new("command").num_args(0..))),
        ),
    };
    named(root, words)
}

/// What changes what parses, on one command: the settings, `--help` and
/// the global options, with their summaries when `described`.
fn options(cmd: Command, described: bool) -> Command {
    let mut help = Arg::new("help")
        .short('h')
        .long("help")
        // `-h` and `--help` print the same text.
        .action(ArgAction::HelpShort);
    if described {
        help = help
            .help("Print help")
            .help_heading("Global Options")
            .display_order(0);
    }
    let mut cmd = cmd
        .disable_help_subcommand(true)
        .disable_help_flag(true)
        .arg(help);
    for &(id, long, short, summary) in GLOBALS {
        // A flag as `SetTrue` parses it, without its default: clap records
        // a default `false` for every flag of every command a parse enters,
        // and these are on all of them.
        let mut arg = Arg::new(id)
            .long(long)
            .action(ArgAction::Set)
            .num_args(0)
            .default_missing_value("true")
            .value_parser(clap::value_parser!(bool));
        if let Some(short) = short {
            arg = arg.short(short);
        }
        if described {
            arg = arg
                .help(summary)
                .help_heading("Global Options")
                .display_order(0);
        }
        cmd = cmd.arg(arg);
    }
    cmd
}

/// Every command path below the root, depth first in help order, the
/// root as the empty path; `help` is one of them, held to the same rules.
#[must_use]
pub fn paths() -> Vec<Vec<String>> {
    fn walk(cmd: &Command, at: &[String], out: &mut Vec<Vec<String>>) {
        out.push(at.to_vec());
        for sub in cmd.get_subcommands() {
            let mut below = at.to_vec();
            below.push(sub.get_name().to_owned());
            walk(sub, &below, out);
        }
    }
    let mut out = Vec::new();
    walk(&command(), &[], &mut out);
    out
}

/// The help `fabric <path> --help` prints when standard output is not a terminal.
#[must_use]
pub fn help(path: &[String]) -> String {
    let argv = std::iter::once("fabric".to_owned())
        .chain(path.iter().cloned())
        .chain(std::iter::once("--help".to_owned()));
    match command().try_get_matches_from(argv) {
        Err(e) if e.kind() == ErrorKind::DisplayHelp => e.render().to_string(),
        _ => String::new(),
    }
}

/// Applies the help layout to `cmd`, built, at `path` below the root, and
/// to every command under it.
fn decorate(cmd: Command, path: &[&str]) -> Command {
    let root = path.is_empty();
    // The tree is built, so an argument changes in place: `mut_arg` would
    // move it and leave clap's index of the options stale.
    let mut cmd = cmd
        .mut_args(|arg| {
            let global = is_global(&arg);
            // Options sort by long name: one display order for all of them.
            // A global option is shown in the root help; every other help
            // points there.
            let hidden = arg.is_hide_set() || (global && !root);
            arg.display_order(0).hide(hidden)
        })
        .help_template(if root {
            root_template()
        } else {
            "{usage-heading} {usage}\n{about}\n\n{all-args}{after-help}".to_owned()
        })
        .after_help(after_help(path, root));
    let names: Vec<String> = cmd
        .get_subcommands()
        .map(|sub| sub.get_name().to_owned())
        .collect();
    for name in names {
        let mut below: Vec<&str> = path.to_vec();
        below.push(&name);
        let below: Vec<&str> = below.clone();
        cmd = cmd.mut_subcommand(&name, |sub| decorate(sub, &below));
    }
    cmd
}

/// The root help: usage and summary, the commands grouped by workflow, the global options.
fn root_template() -> String {
    let cli = Cli::command();
    let width = GROUPS
        .iter()
        .flat_map(|(_, names)| names.iter())
        .map(|name| name.len())
        .max()
        .unwrap_or(0);
    let mut groups = String::new();
    for (heading, names) in GROUPS {
        let _ = writeln!(groups, "{heading}:");
        for name in *names {
            let about = cli
                .find_subcommand(name)
                .and_then(Command::get_about)
                .map(ToString::to_string)
                .unwrap_or_default();
            let _ = writeln!(groups, "  {name:width$}  {about}");
        }
        groups.push('\n');
    }
    format!(
        "{{usage-heading}} {{usage}}\n{{about}}\n\n{groups}Global Options:\n{{options}}\n{{after-help}}"
    )
}

/// What follows the options in a command's help: the pointer to the
/// global options, the examples, and where to learn more.
fn after_help(path: &[&str], root: bool) -> String {
    let key = path.join(" ");
    let mut text = String::new();
    if !root {
        text.push_str("Global Options: See `fabric --help`\n");
    }
    if let Some((_, examples)) = EXAMPLES.iter().find(|(at, _)| *at == key) {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str("Examples:\n");
        for (n, (what, example)) in examples.iter().enumerate() {
            if n > 0 {
                text.push('\n');
            }
            let _ = write!(text, "  {what}\n    {example}\n");
        }
    }
    if !text.is_empty() {
        text.push('\n');
    }
    let anchor = if root {
        String::new()
    } else {
        format!("#fabric-{}", path.join("-"))
    };
    let _ = write!(text, "Learn more: {REFERENCE}{anchor}");
    text
}

/// The global options as one run resolved them.
#[derive(Debug, Clone, Copy, Default)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each is one independent option, as the user gave it"
)]
pub(crate) struct Globals {
    pub(crate) debug: bool,
    pub(crate) json: bool,
    pub(crate) no_color: bool,
    pub(crate) non_interactive: bool,
    pub(crate) llms: bool,
    pub(crate) version: bool,
}

/// The command path a parse reached, such as `fabric job status`.
fn reached(matches: &ArgMatches) -> String {
    let mut path = "fabric".to_owned();
    let mut at = matches;
    while let Some((name, sub)) = at.subcommand() {
        path.push(' ');
        path.push_str(name);
        at = sub;
    }
    path
}

impl Globals {
    /// Prints what `--version` or `--llms` asks for in place of a run of
    /// the command at `path`; `None` when neither is there.
    fn answered(self, path: &str) -> Option<std::process::ExitCode> {
        if !self.version && !self.llms {
            return None;
        }
        let modes = Modes::resolve(self, &process_env);
        Some(if self.version {
            version(modes)
        } else {
            crate::llms::print(path, modes)
        })
    }

    /// The options set at any depth of `matches`.
    fn from_matches(matches: &ArgMatches) -> Self {
        let mut globals = Self::default();
        let mut at = Some(matches);
        while let Some(matches) = at {
            let flag = |id: &str| matches.try_get_one::<bool>(id).ok().flatten() == Some(&true);
            globals.debug |= flag("debug");
            globals.json |= flag("json");
            globals.no_color |= flag("no_color");
            globals.non_interactive |= flag("non_interactive");
            globals.llms |= flag("llms");
            globals.version |= flag("version");
            at = matches.subcommand().map(|(_, sub)| sub);
        }
        globals
    }

    /// The options a parse that stops at the first error has seen, so a
    /// usage error still answers in the format and color the run asked for.
    /// Also returns the command path that parse reached, such as `fabric job status`.
    /// `cmd` is not built yet, so `ignore_errors` reaches every command of it.
    fn lenient(cmd: Command, argv: &[OsString]) -> (Self, String) {
        let parsed = cmd.ignore_errors(true).try_get_matches_from(argv);
        let path = parsed
            .as_ref()
            .map_or_else(|_| "fabric".to_owned(), reached);
        let globals = parsed
            .map(|matches| Self::from_matches(&matches))
            .unwrap_or_default()
            .or_written(argv);
        (globals, path)
    }

    /// The options of a command line that is only global options, each
    /// word one option, as a parse of it at the root sees them; else `None`.
    fn only(argv: &[OsString]) -> Option<Self> {
        let mut globals = Self::default();
        for word in argv.iter().skip(1) {
            let &(id, ..) = GLOBALS.iter().find(|&&(_, long, short, _)| {
                word.to_str().is_some_and(|word| {
                    word.strip_prefix("--") == Some(long)
                        || short.is_some_and(|short| {
                            word.strip_prefix('-').is_some_and(|rest| {
                                rest.len() == short.len_utf8() && rest.starts_with(short)
                            })
                        })
                })
            })?;
            match id {
                "debug" => globals.debug = true,
                "json" => globals.json = true,
                "no_color" => globals.no_color = true,
                "non_interactive" => globals.non_interactive = true,
                "llms" => globals.llms = true,
                _ => globals.version = true,
            }
        }
        Some(globals)
    }

    /// A parse that stops at an unknown option never reaches the options
    /// after it; for the format of the error alone, `--json` anywhere
    /// before `--` counts, and `--no-color` too.
    fn or_written(mut self, argv: &[OsString]) -> Self {
        let before_end = argv.iter().skip(1).take_while(|arg| *arg != "--");
        for arg in before_end {
            self.json |= arg == "--json";
            self.no_color |= arg == "--no-color";
        }
        self
    }
}

/// How one run prints and asks, resolved once from the options, the
/// environment and the terminals (docs/cli-contract.md, Modes).
#[derive(Debug, Clone, Copy)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "the guide resolves each mode independently of the others"
)]
pub(crate) struct Modes {
    /// `--json`: one document on stdout, a failure as one line on stderr.
    pub(crate) json: bool,
    /// May prompt: not `--json`, not `--non-interactive`, not in CI, and
    /// standard input and standard error are terminals.
    pub(crate) interactive: bool,
    /// Standard error is a terminal that renders glyphs.
    pub(crate) rich: bool,
    /// Standard error may carry color.
    pub(crate) color: bool,
    /// Standard output is a terminal, so a JSON document is indented.
    pub(crate) stdout_tty: bool,
    /// Help on standard output may carry color: the same precedence as
    /// `color`, for standard output.
    pub(crate) help_color: bool,
    /// `--debug`.
    pub(crate) debug: bool,
}

impl Modes {
    fn resolve(globals: Globals, env: &dyn Fn(&str) -> Option<OsString>) -> Self {
        let stderr_tty = std::io::stderr().is_terminal();
        let dumb = env("TERM").is_some_and(|term| term == "dumb");
        let ci = env("CI").is_some_and(|ci| !ci.is_empty());
        Self {
            json: globals.json,
            interactive: !globals.json
                && !globals.non_interactive
                && !ci
                // Not `std::io::stdin()`: its first use allocates the
                // buffer of a reader this run may never read with.
                && rustix::termios::isatty(rustix::stdio::stdin())
                && stderr_tty,
            rich: stderr_tty && !dumb,
            color: color(globals.no_color, env, stderr_tty && !dumb),
            stdout_tty: std::io::stdout().is_terminal(),
            help_color: color(
                globals.no_color,
                env,
                std::io::stdout().is_terminal() && !dumb,
            ),
            debug: globals.debug,
        }
    }
}

/// Whether a stream may carry color: `--no-color`, then a nonempty
/// `NO_COLOR`, then `FORCE_COLOR` (`0` is off), then whether the stream is
/// a terminal that renders it.
fn color(no_color: bool, env: &dyn Fn(&str) -> Option<OsString>, detected: bool) -> bool {
    if no_color || env("NO_COLOR").is_some_and(|value| !value.is_empty()) {
        return false;
    }
    match env("FORCE_COLOR") {
        Some(value) if value == "0" => false,
        Some(_) => true,
        None => detected,
    }
}

fn process_env(name: &str) -> Option<OsString> {
    std::env::var_os(name)
}

/// One run: its modes and what it was asked, for the failure that may end it.
pub(crate) struct Run {
    pub(crate) modes: Modes,
    /// The arguments, for a recovery command that repeats them.
    argv: Vec<OsString>,
    /// Whether the command that runs takes `--force`.
    force: bool,
}

/// What `main` does with the command line: run a command, or exit at once.
pub(crate) enum Parsed {
    Run(Box<Cli>, Run),
    Exit(std::process::ExitCode),
}

/// Frequent client operations need only a job id and sometimes one value.
/// Avoid faulting in the command tree for these unambiguous forms. Leave
/// global options, overrides, ambiguous values and all diagnostics to clap.
fn simple_job(words: &[OsString]) -> Option<crate::JobCommand> {
    use crate::JobCommand as Job;
    let [_, group, action, args @ ..] = words else {
        return None;
    };
    if group != "job" {
        return None;
    }
    let action = action.to_str()?;
    if action == "ls" && args.is_empty() {
        return Some(Job::Ls);
    }
    let (id, args) = args.split_first()?;
    let job = id.to_str()?.parse().ok()?;
    let value = |flag: &str| match args {
        [key, text] if key == flag => text.to_str().filter(|s| !s.starts_with('-')),
        _ => None,
    };
    Some(match action {
        "status" if args.is_empty() => Job::Status { job },
        "log" if args.is_empty() => Job::Log { job },
        "repair" if args.is_empty() => Job::Repair { job },
        "suspend" if args.is_empty() => Job::Suspend { job },
        "move" => Job::Move {
            job,
            to: value("--to")?.parse().ok()?,
            force: false,
        },
        "approve" | "reject" => {
            let note = if args.is_empty() {
                String::new()
            } else {
                value("--note")?.to_owned()
            };
            if action == "approve" {
                Job::Approve { job, note }
            } else {
                Job::Reject { job, note }
            }
        }
        "run" | "resume" => {
            let (headless, fields) = match args {
                [key, rest @ ..] if key == "--headless" => (true, rest),
                [rest @ .., key] if key == "--headless" => (true, rest),
                _ => (false, args),
            };
            let prompt = match fields {
                [] if !headless => None,
                [key, text] if key == "--prompt" && !text.as_encoded_bytes().starts_with(b"-") => {
                    Some(text.to_str()?.to_owned())
                }
                _ => return None,
            };
            if action == "run" {
                Job::Run {
                    job,
                    prompt,
                    headless,
                    yes: false,
                    ignore_silent_peer: false,
                }
            } else {
                Job::Resume {
                    job,
                    prompt,
                    headless,
                    on: None,
                    harness: None,
                    force: false,
                    yes: false,
                    ignore_silent_peer: false,
                }
            }
        }
        _ => return None,
    })
}

/// Keep the full client command tree out of a long lived daemon. Only
/// accept plain listen and wire pairs with the same typed parsers as clap.
/// Leave global flags, standby, telemetry and every error to the full parser.
fn simple_serve(words: &[OsString]) -> Option<crate::ServeArgs> {
    use clap::ValueEnum;

    let [_, command, args @ ..] = words else {
        return None;
    };
    if command != "serve" {
        return None;
    }
    let mut listen = None;
    let mut wire = None;
    let mut pairs = args.chunks_exact(2);
    for pair in &mut pairs {
        let value = pair[1].to_str()?;
        match pair[0].to_str()? {
            "--listen" if listen.is_none() => listen = Some(value),
            "--wire" if wire.is_none() => wire = Some(crate::Wire::from_str(value, false).ok()?),
            _ => return None,
        }
    }
    if !pairs.remainder().is_empty() {
        return None;
    }
    Some(crate::ServeArgs {
        listen: listen.unwrap_or(crate::DEFAULT_LISTEN).parse().ok()?,
        wire: wire.unwrap_or(crate::Wire::Auto),
        standby_for: None,
        otlp_endpoint: None,
        at_login: false,
    })
}

/// Parses `argv` under the contract: help and version print and exit 0, a
/// usage error prints in the run's format and exits 2.
///
/// Simple daemon, job and version calls need no command tree. Other runs build it
/// without its help layout ([`parsing_command`]) and parse once, as a
/// plain `Cli::parse` does. Help, a usage error or a command that needs
/// [`command`] starts again on the whole tree ([`parse_and_render`]), which
/// accepts and refuses the same arguments, so those answer as before.
pub(crate) fn parse(argv: Vec<OsString>) -> Parsed {
    use clap::FromArgMatches;
    // Leave all combinations to clap, including duplicate flags and help.
    if let [_, flag] = argv.as_slice()
        && matches!(flag.to_str(), Some("--version" | "-v"))
    {
        return Parsed::Exit(version(Modes::resolve(Globals::default(), &process_env)));
    }
    if let Some(args) = simple_serve(&argv) {
        return Parsed::Run(
            Box::new(Cli {
                command: crate::Command::Serve(args),
            }),
            Run::of(Globals::default(), argv, false),
        );
    }
    if let Some(job) = simple_job(&argv) {
        let force = matches!(
            job,
            crate::JobCommand::Move { .. } | crate::JobCommand::Resume { .. }
        );
        return Parsed::Run(
            Box::new(Cli {
                command: crate::Command::Job(job),
            }),
            Run::of(Globals::default(), argv, force),
        );
    }
    let mut cmd = parsing_command(&argv);
    let mut matches = match cmd.try_get_matches_from_mut(&argv) {
        Ok(matches) => matches,
        // `--version` and `--llms` stand in for the command's missing
        // input; see `parse_and_render`.
        Err(e)
            if matches!(
                e.kind(),
                ErrorKind::MissingRequiredArgument
                    | ErrorKind::MissingSubcommand
                    | ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand
            ) =>
        {
            // The lenient parse runs on a tree not yet built: clap carries
            // `ignore_errors` to the commands below only when it builds them.
            let (early, reached) = Globals::only(&argv).map_or_else(
                || Globals::lenient(parsing_command(&argv), &argv),
                |early| (early, "fabric".to_owned()),
            );
            if let Some(code) = early.answered(&reached) {
                return Parsed::Exit(code);
            }
            return parse_and_render(argv);
        }
        Err(_) => return parse_and_render(argv),
    };
    let globals = Globals::from_matches(&matches);
    // What `parse_and_render` resolves from its lenient parse, which sees
    // what this parse saw when it succeeds.
    if let Some(code) = globals.or_written(&argv).answered(&reached(&matches)) {
        return Parsed::Exit(code);
    }
    if matches.subcommand_name() == Some("help") {
        return parse_and_render(argv);
    }
    let force = takes_force(&cmd, &matches);
    // Match the narrow parser above on the way out too. Ordinary job
    // commands only need the derived job decoder, including its defaults.
    let decoded = if matches.subcommand_name() == Some("job") {
        let Some((_, mut inner)) = matches.remove_subcommand() else {
            return parse_and_render(argv);
        };
        crate::JobCommand::from_arg_matches_mut(&mut inner).map(|job| Cli {
            command: crate::Command::Job(job),
        })
    } else {
        Cli::from_arg_matches_mut(&mut matches)
    };
    let Ok(cli) = decoded else {
        return parse_and_render(argv);
    };
    Parsed::Run(Box::new(cli), Run::of(globals, argv, force))
}

/// The command a parse of `cmd` ran: the deepest one `matches` names.
fn leaf<'a>(cmd: &'a Command, matches: &ArgMatches) -> &'a Command {
    let mut leaf = cmd;
    let mut at = matches;
    while let Some((name, sub)) = at.subcommand() {
        let Some(next) = leaf.find_subcommand(name) else {
            break;
        };
        leaf = next;
        at = sub;
    }
    leaf
}

/// Whether the command a parse of `cmd` ran takes `--force`.
fn takes_force(cmd: &Command, matches: &ArgMatches) -> bool {
    leaf(cmd, matches)
        .get_arguments()
        .any(|arg| arg.get_id() == "force")
}

impl Run {
    /// A run that parsed: its modes, its arguments and whether its command takes `--force`.
    fn of(globals: Globals, argv: Vec<OsString>, force: bool) -> Self {
        Self {
            modes: Modes::resolve(globals, &process_env),
            argv,
            force,
        }
    }
}

/// [`parse`] on the whole tree, for a run that prints help or an error.
fn parse_and_render(argv: Vec<OsString>) -> Parsed {
    use clap::FromArgMatches;
    // The parsing tree names the commands the whole tree would reach.
    let (early, reached) = Globals::lenient(parsing_command(&argv), &argv);
    let modes = Modes::resolve(early, &process_env);
    let color = if early.no_color || process_env("NO_COLOR").is_some_and(|value| !value.is_empty())
    {
        ColorChoice::Never
    } else {
        ColorChoice::Auto
    };
    let mut cmd = whole(color);
    let failed =
        |error: clap::Error| -> Parsed { Parsed::Exit(clap_exit(&error, modes, &reached)) };
    let matches = match cmd.try_get_matches_from_mut(&argv) {
        Ok(matches) => matches,
        // `--version` and `--llms` stand in for the command's missing
        // input, and for nothing else: an unknown option or an invalid
        // value still fails.
        Err(e) => {
            let missing = matches!(
                e.kind(),
                ErrorKind::MissingRequiredArgument
                    | ErrorKind::MissingSubcommand
                    | ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand
            );
            return match missing.then(|| early.answered(&reached)).flatten() {
                Some(code) => Parsed::Exit(code),
                None => failed(e),
            };
        }
    };
    let globals = Globals::from_matches(&matches);
    if let Some(code) = globals.or_written(&argv).answered(&reached) {
        return Parsed::Exit(code);
    }
    if let Some(("help", asked)) = matches.subcommand() {
        let path: Vec<String> = asked
            .get_many::<String>("command")
            .into_iter()
            .flatten()
            .cloned()
            .collect();
        return Parsed::Exit(help_of(&path, modes));
    }
    let cli = match Cli::from_arg_matches(&matches) {
        Ok(cli) => cli,
        Err(e) => return failed(e),
    };
    let force = takes_force(&cmd, &matches);
    Parsed::Run(Box::new(cli), Run::of(globals, argv, force))
}

/// `fabric help <path>`: the help of the command at `path`, or a usage
/// error naming the first word that is not a command.
fn help_of(path: &[String], modes: Modes) -> std::process::ExitCode {
    let mut argv: Vec<OsString> = vec!["fabric".into()];
    argv.extend(path.iter().map(OsString::from));
    argv.push("--help".into());
    let cmd = command();
    let reached = std::iter::once("fabric")
        .chain(path.iter().map(String::as_str))
        .collect::<Vec<_>>()
        .join(" ");
    match cmd.try_get_matches_from(argv) {
        Err(e) => clap_exit(&e, modes, &reached),
        Ok(_) => std::process::ExitCode::SUCCESS,
    }
}

/// `--version`: the version alone, or `{ "version" }` with `--json`.
fn version(modes: Modes) -> std::process::ExitCode {
    let version = env!("CARGO_PKG_VERSION");
    let text = if modes.json {
        json!({ "version": version }).to_string()
    } else {
        version.to_owned()
    };
    let _ = writeln!(std::io::stdout().lock(), "{text}");
    std::process::ExitCode::SUCCESS
}

/// Help on stdout with exit 0, a group without a command included; any
/// other parse failure as a usage error.
fn clap_exit(error: &clap::Error, modes: Modes, reached: &str) -> std::process::ExitCode {
    match error.kind() {
        // A group with options and no command, such as `fabric job --json`,
        // prints its help as a bare group does: an option never turns it
        // into an error.
        ErrorKind::MissingSubcommand => {
            let group: Vec<String> = usage_path(error, reached)
                .split_whitespace()
                .skip(1)
                .map(str::to_owned)
                .collect();
            help_of(&group, modes)
        }
        ErrorKind::DisplayHelp | ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand => {
            let help = error.render();
            let text = if modes.help_color {
                help.ansi().to_string()
            } else {
                help.to_string()
            };
            let mut stdout = std::io::stdout().lock();
            let _ = stdout.write_all(text.as_bytes());
            let _ = stdout.flush();
            std::process::ExitCode::SUCCESS
        }
        ErrorKind::DisplayVersion => version(modes),
        _ => {
            usage_failure(error, reached).print(modes);
            std::process::ExitCode::from(USAGE_EXIT)
        }
    }
}

/// The command path a clap error's usage line names, such as `fabric
/// job status`, else `reached`, the path the parse got to.
fn usage_path(error: &clap::Error, reached: &str) -> String {
    let Some(ContextValue::StyledStr(usage)) = error.get(ContextKind::Usage) else {
        return reached.to_owned();
    };
    let usage = usage.to_string();
    let words: Vec<&str> = usage
        .trim_start_matches("Usage:")
        .split_whitespace()
        .take_while(|word| !word.starts_with(['<', '[', '-']))
        .collect();
    if words.is_empty() {
        reached.to_owned()
    } else {
        words.join(" ")
    }
}

fn context_text(error: &clap::Error, kind: ContextKind) -> Option<String> {
    match error.get(kind)? {
        ContextValue::String(text) => Some(text.clone()),
        ContextValue::Strings(texts) => texts.first().cloned(),
        ContextValue::StyledStr(text) => Some(text.to_string()),
        ContextValue::StyledStrs(texts) => texts.first().map(ToString::to_string),
        _ => None,
    }
}

/// A parse failure as a usage error, with the one suggestion clap has and
/// the help command to read.
fn usage_failure(error: &clap::Error, reached: &str) -> Failure {
    let path = usage_path(error, reached);
    let invalid = context_text(error, ContextKind::InvalidArg);
    let (reason, headline, action_required) = match error.kind() {
        // clap's one kind covers an unknown option and a stray positional word.
        ErrorKind::UnknownArgument => match invalid.as_deref() {
            Some(word) if !word.starts_with('-') => (
                "unexpected_argument",
                format!("Unexpected argument {word} for {path}."),
                false,
            ),
            word => (
                "unknown_option",
                format!("Unknown option {} for {path}.", word.unwrap_or("?")),
                false,
            ),
        },
        ErrorKind::InvalidSubcommand => (
            "unknown_command",
            format!(
                "Unknown command {} for {path}.",
                context_text(error, ContextKind::InvalidSubcommand)
                    .as_deref()
                    .unwrap_or("?")
            ),
            false,
        ),
        ErrorKind::MissingRequiredArgument
            if path == "fabric run" && invalid.as_deref() == Some("<MANIFEST>") =>
        {
            (
                "missing_argument",
                "Pass a fleet manifest or use --goal for each task.".to_owned(),
                true,
            )
        }
        ErrorKind::MissingRequiredArgument => (
            "missing_argument",
            format!(
                "Can't run {path} without {}.",
                invalid.as_deref().unwrap_or("a required argument")
            ),
            true,
        ),
        _ => {
            let rendered = error.render().to_string();
            let first = rendered
                .lines()
                .next()
                .unwrap_or_default()
                .trim_start_matches("error: ");
            (
                "invalid_arguments",
                format!("Can't run {path}: {first}."),
                false,
            )
        }
    };
    let suggestion = context_text(error, ContextKind::SuggestedSubcommand)
        .or_else(|| context_text(error, ContextKind::SuggestedArg));
    let mut rows = Vec::new();
    if let Some(suggestion) = &suggestion {
        rows.push(("Did you mean".to_owned(), suggestion.clone()));
    }
    let help = format!("{path} --help");
    Failure {
        reason: reason.to_owned(),
        exit: USAGE_EXIT,
        action_required,
        headline,
        rows,
        next: Some(Next::text("See its usage", &help, None)),
        data: suggestion.map(|suggestion| json!({ "suggestion": suggestion })),
        retryable: None,
        user_action_required: false,
    }
}

/// A recovery command: what it is for, the command, and when to use it.
#[derive(Debug, Clone)]
pub(crate) struct Next {
    label: String,
    argv: Vec<String>,
    when: Option<String>,
}

impl Next {
    /// A command given as text whose words split on spaces, placeholders included.
    pub(crate) fn text(label: &str, command: &str, when: Option<String>) -> Self {
        Self {
            label: label.to_owned(),
            argv: command.split_whitespace().map(str::to_owned).collect(),
            when,
        }
    }

    /// The command of `run` again, without `option`.
    pub(crate) fn again_without(run: &Run, option: &str, label: &str, when: &str) -> Self {
        let mut argv = run.again();
        argv.retain(|arg| arg != option);
        Self {
            label: label.to_owned(),
            argv,
            when: Some(when.to_owned()),
        }
    }

    fn command(&self) -> String {
        self.argv
            .iter()
            .map(|word| shell_word(word))
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// What it is for, and the command, safe to print.
    pub(crate) fn lines(&self) -> [String; 2] {
        let command = self.command();
        let command = fabric_client::sentences::printable(&command);
        [self.label.clone(), command.into_owned()]
    }

    /// The entry of a document's `next`.
    pub(crate) fn document(&self) -> Value {
        let mut entry = Map::new();
        entry.insert("command".to_owned(), Value::from(self.command()));
        entry.insert("argv".to_owned(), Value::from(self.argv.as_slice()));
        if let Some(when) = &self.when {
            entry.insert("when".to_owned(), Value::from(when.as_str()));
        }
        Value::Object(entry)
    }
}

/// `word` quoted for a POSIX shell when it needs to be; a placeholder stays as it is.
fn shell_word(word: &str) -> String {
    let plain = !word.is_empty()
        && word
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./:=@%+,<>".contains(c));
    if plain {
        word.to_owned()
    } else {
        format!("'{}'", word.replace('\'', "'\\''"))
    }
}

/// A failure in the one shape every command uses (docs/cli-contract.md, Errors).
#[derive(Debug)]
pub(crate) struct Failure {
    /// The stable `snake_case` reason, from the node's registry or the CLI's own.
    pub(crate) reason: String,
    pub(crate) exit: u8,
    /// Blocked before any effect, and input or approval would let it run.
    pub(crate) action_required: bool,
    /// What failed and the known cause.
    pub(crate) headline: String,
    /// Context and identifiers, as label and value.
    pub(crate) rows: Vec<(String, String)>,
    pub(crate) next: Option<Next>,
    /// Resolved context for a program.
    pub(crate) data: Option<Value>,
    pub(crate) retryable: Option<bool>,
    pub(crate) user_action_required: bool,
}

impl Failure {
    /// The human error, on standard error:
    ///
    /// ```text
    /// Error: <headline>
    ///   <Label>         <value>
    ///
    ///   <Recovery>:
    ///     <command>
    /// ```
    fn human(&self, modes: Modes) -> String {
        let prefix = match (modes.rich, modes.color) {
            (true, true) => "\x1b[31m\u{2717}\x1b[0m".to_owned(),
            (true, false) => "\u{2717}".to_owned(),
            (false, true) => "\x1b[31mError:\x1b[0m".to_owned(),
            (false, false) => "Error:".to_owned(),
        };
        let printable = |text: &str| fabric_client::sentences::printable(text).into_owned();
        let mut out = format!("{prefix} {}\n", printable(&self.headline));
        for (label, value) in &self.rows {
            let _ = writeln!(out, "  {label:<16}{}", printable(value));
        }
        if let Some(next) = &self.next {
            let [label, command] = next.lines();
            let _ = write!(out, "\n  {label}:\n    {command}\n");
        }
        out
    }

    /// The error document: one line, with the fields that apply.
    fn document(&self) -> Value {
        let mut doc = Map::new();
        doc.insert(
            "status".to_owned(),
            Value::from(if self.action_required {
                "action_required"
            } else {
                "error"
            }),
        );
        doc.insert("reason".to_owned(), Value::from(self.reason.as_str()));
        doc.insert(
            "message".to_owned(),
            Value::from(fabric_client::sentences::printable(&self.headline).into_owned()),
        );
        if let Some(next) = &self.next {
            doc.insert("next".to_owned(), Value::Array(vec![next.document()]));
        }
        if let Some(data) = &self.data {
            doc.insert("data".to_owned(), data.clone());
        }
        if let Some(retryable) = self.retryable {
            doc.insert("retryable".to_owned(), Value::from(retryable));
        }
        if self.user_action_required {
            doc.insert("userActionRequired".to_owned(), Value::from(true));
        }
        Value::Object(doc)
    }

    /// Prints the failure on standard error, in the run's format.
    pub(crate) fn print(&self, modes: Modes) {
        let text = if modes.json {
            format!("{}\n", self.document())
        } else {
            self.human(modes)
        };
        let mut stderr = std::io::stderr().lock();
        let _ = stderr.write_all(text.as_bytes());
        let _ = stderr.flush();
    }
}

/// Asks on the terminal. Anything but one of `words` is a no.
pub(crate) fn confirm(question: &str, words: &[&str]) -> anyhow::Result<bool> {
    let mut stderr = std::io::stderr();
    write!(stderr, "{question} ")?;
    stderr.flush()?;
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    Ok(words.contains(&answer.trim()))
}

/// Asks `question` where a person can answer. Elsewhere it refuses with
/// `refusal` and what the yes is for, and `--yes` is the way on.
pub(crate) fn consent(
    run: &Run,
    question: &str,
    refusal: &str,
    data: impl FnOnce() -> Value,
) -> anyhow::Result<bool> {
    if run.modes.interactive {
        return confirm(question, &["y", "Y", "yes", "Yes", "YES"]);
    }
    let mut refused = Refused::local(
        RefusalKind::NeedsForce,
        "confirmation_required",
        refusal.to_owned(),
    );
    refused.data = Some(data());
    Err(refused.into())
}

/// The commands a sentence names in backticks: `fabric ...` ones, and the
/// sign-in of the GitHub CLI.
fn named_commands(message: &str) -> Vec<String> {
    message
        .split('`')
        .skip(1)
        .step_by(2)
        .filter(|quoted| quoted.starts_with("fabric ") || *quoted == "gh auth login")
        .map(str::to_owned)
        .collect()
}

impl Run {
    /// Where a command's own lines go in this run: standard error, or nowhere under `--json`.
    pub(crate) fn notes(&self) -> crate::Notes {
        if self.modes.json {
            crate::Notes::Silent
        } else {
            crate::Notes::Stderr
        }
    }

    /// The same command again.
    fn again(&self) -> Vec<String> {
        let mut argv: Vec<String> = self
            .argv
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        if let Some(first) = argv.first_mut() {
            "fabric".clone_into(first);
        }
        argv
    }

    /// The same command again with `option` added.
    fn again_with(&self, option: &str) -> Vec<String> {
        let mut argv = self.again();
        if !argv.iter().any(|arg| arg == option) {
            argv.push(option.to_owned());
        }
        argv
    }

    /// The same command again with `option` set to `value`.
    fn again_with_value(&self, option: &str, value: &str) -> Vec<String> {
        let mut argv = self.again_with(option);
        argv.push(value.to_owned());
        argv
    }

    /// The failure an error that ended the command is.
    pub(crate) fn failure(&self, error: &anyhow::Error) -> Failure {
        if let Some(batch) = error.downcast_ref::<crate::managed::AdmissionFailure>() {
            use crate::managed::Submitted;
            let mut failure = self.failure(&batch.error);
            let empty = match &batch.submitted {
                Submitted::Branch(job) => job.is_none(),
                Submitted::Fleet(jobs) | Submitted::Direct(jobs) => jobs.is_empty(),
            };
            if empty && failure.reason != "unknown_outcome" {
                return failure;
            }
            let mut data = match failure.data.take() {
                Some(Value::Object(data)) => data,
                Some(other) => Map::from_iter([("detail".to_owned(), other)]),
                None => Map::new(),
            };
            let (field, label) = if matches!(batch.submitted, Submitted::Direct(_)) {
                ("batch", "Batch")
            } else {
                ("operation_key", "Operation key")
            };
            data.insert(field.to_owned(), json!(batch.key));
            failure.rows.push((label.to_owned(), batch.key.clone()));
            match &batch.submitted {
                Submitted::Branch(job) => {
                    if let Some(job) = job {
                        data.insert("submitted_a".to_owned(), json!(job.to_string()));
                        failure.rows.push(("Branch A".to_owned(), job.to_string()));
                    }
                    if failure.reason == "unknown_outcome" {
                        failure
                            .headline
                            .push_str(". Repeat the pair with the same key and arguments");
                    }
                }
                Submitted::Direct(jobs) => {
                    data.insert("jobs".to_owned(), json!(jobs));
                    failure
                        .rows
                        .push(("Acknowledged jobs".to_owned(), jobs.join(" ")));
                    failure
                        .headline
                        .push_str(". Retry with the same project, goals and options");
                }
                Submitted::Fleet(jobs) => {
                    data.insert("jobs".to_owned(), json!(jobs));
                    failure
                        .rows
                        .push(("Acknowledged jobs".to_owned(), jobs.join(" ")));
                    failure
                        .headline
                        .push_str(". Retry with the same fleet manifest");
                }
            }
            failure.data = Some(Value::Object(data));
            return failure;
        }
        if let Some(keyed) = error.downcast_ref::<Keyed>() {
            return self.keyed(keyed);
        }
        if let Some(failure) = error.downcast_ref::<Usage>() {
            return Failure {
                reason: "invalid_arguments".to_owned(),
                exit: USAGE_EXIT,
                action_required: false,
                headline: failure.0.clone(),
                rows: Vec::new(),
                next: Some(Next::text(
                    "See its usage",
                    &format!("{} --help", self.path()),
                    None,
                )),
                data: None,
                retryable: None,
                user_action_required: false,
            };
        }
        if let Some(refused) = error.downcast_ref::<Refused>() {
            return self.refused(refused);
        }
        if let Some(client) = error.downcast_ref::<ClientError>() {
            return client_failure(client);
        }
        Failure {
            reason: "failed".to_owned(),
            exit: 1,
            action_required: false,
            headline: format!("{error:#}"),
            rows: Vec::new(),
            next: None,
            data: None,
            retryable: None,
            user_action_required: false,
        }
    }

    /// The command path of this run, such as `fabric job move`.
    pub(crate) fn path(&self) -> String {
        let mut path = vec!["fabric".to_owned()];
        let cmd = command();
        let mut at = &cmd;
        for arg in self.argv.iter().skip(1) {
            match at.find_subcommand(arg) {
                Some(sub) => {
                    path.push(arg.to_string_lossy().into_owned());
                    at = sub;
                }
                None if arg.as_encoded_bytes().starts_with(b"-") => {}
                None => break,
            }
        }
        path.join(" ")
    }

    /// A failure under an operation key the CLI made: every such failure
    /// carries the key, and one whose outcome is unknown offers the same
    /// command under it, which the node answers without running it twice.
    fn keyed(&self, keyed: &Keyed) -> Failure {
        let mut failure = self.failure(&keyed.error);
        let key = Value::from(keyed.key.as_str());
        failure.data = Some(match failure.data.take() {
            Some(Value::Object(mut data)) => {
                data.insert("operation_key".to_owned(), key);
                Value::Object(data)
            }
            None => json!({ "operation_key": key }),
            Some(other) => json!({ "operation_key": key, "detail": other }),
        });
        failure
            .rows
            .push(("Operation key".to_owned(), keyed.key.clone()));
        if failure.reason == "unknown_outcome" {
            failure.next = Some(Next {
                label: "Run it again under the same key".to_owned(),
                argv: self.again_with_value("--operation-key", &keyed.key),
                when: Some(
                    "Safe to repeat: the node answers a key it has seen with its first answer"
                        .to_owned(),
                ),
            });
        }
        failure
    }

    fn refused(&self, refused: &Refused) -> Failure {
        let named = named_commands(&refused.message);
        let needs = refused.refusal == RefusalKind::NeedsForce;
        let next = if refused.code == "confirmation_required" {
            Some(Next {
                label: "Approve and run again".to_owned(),
                argv: self.again_with("--yes"),
                when: Some(
                    match self.path().as_str() {
                        "fabric uninstall" => "Only after a human approves: removes the files the message names",
                        "fabric add" => "Only after a human approves: makes the changes in data.plan on that machine and pairs it",
                        "fabric run" => "Only after a human approves: starts one agent run for each issue listed",
                        "fabric accept" => "Only after a human approves: pushes a branch and opens a draft pull request on GitHub",
                        "fabric takeover" => "Only after a human approves: this machine manages the jobs from then on, and the ones in data.plan start again",
                        _ => "Only after a human approves: runs the setup steps this node has not run for the job",
                    }
                    .to_owned(),
                ),
            })
        } else if refused.code == "peer_silent" {
            Some(Next {
                label: "Run it here all the same".to_owned(),
                argv: self.again_with("--ignore-silent-peer"),
                when: Some(
                    "Only when you know the job does not run on that node: two copies would run until the nodes meet".to_owned(),
                ),
            })
        } else if let Some(command) = named.first() {
            Some(Next::text("To continue, run", command, None))
        } else if needs && self.force {
            Some(Next {
                label: "Waive the refusal and run again".to_owned(),
                argv: self.again_with("--force"),
                when: Some(
                    "Only after a human approves: waives the refusals that can be waived"
                        .to_owned(),
                ),
            })
        } else {
            None
        };
        Failure {
            reason: refused.code.clone(),
            exit: crate::refusal_exit(refused.refusal),
            action_required: needs,
            headline: refused.message.clone(),
            rows: Vec::new(),
            next,
            data: refused.data.clone(),
            // A second run finds what the first one left on GitHub.
            retryable: Some(matches!(
                refused.code.as_str(),
                "push_failed" | "pull_request_failed"
            )),
            user_action_required: needs,
        }
    }
}

/// A client error that is not a refusal, as a failure.
fn client_failure(error: &ClientError) -> Failure {
    let plain = |reason: &str, headline: String| Failure {
        reason: reason.to_owned(),
        exit: 1,
        action_required: false,
        headline,
        rows: Vec::new(),
        next: None,
        data: None,
        retryable: None,
        user_action_required: false,
    };
    let login = match error {
        ClientError::NoDaemon { path, .. } => path.parent().and_then(crate::login::why_not_running),
        _ => None,
    };
    match error {
        ClientError::NoDaemon { path, source } => Failure {
            reason: "no_daemon".to_owned(),
            exit: NO_DAEMON_EXIT,
            action_required: false,
            headline: "No Fabric node is running for this user.".to_owned(),
            rows: [
                ("Socket".to_owned(), path.display().to_string()),
                ("Cause".to_owned(), source.to_string()),
            ]
            .into_iter()
            .chain(login.clone().map(|why| ("Login".to_owned(), why)))
            .collect(),
            next: Some(Next::text("Start one", "fabric init", None)),
            data: Some(json!({ "socket": path.display().to_string(), "login": login })),
            retryable: Some(true),
            user_action_required: false,
        },
        ClientError::Untrusted { path, reason } => {
            let mut failure = plain(
                "untrusted_state",
                format!(
                    "Can't trust the node's answers. {} {reason}.",
                    path.display()
                ),
            );
            if reason.contains("mode") {
                failure.next = Some(Next {
                    label: "Make it private".to_owned(),
                    argv: vec![
                        "chmod".to_owned(),
                        "700".to_owned(),
                        path.display().to_string(),
                    ],
                    when: None,
                });
            }
            failure.data = Some(json!({ "path": path.display().to_string() }));
            failure
        }
        ClientError::Incompatible { .. }
        | ClientError::Unsupported { .. }
        | ClientError::UnsupportedField { .. }
        | ClientError::ClosedBeforeWelcome { .. } => plain("incompatible_node", error.to_string()),
        ClientError::ClosedBeforeAnswer { .. } => {
            let mut failure = plain("unknown_outcome", error.to_string());
            failure.retryable = Some(false);
            failure
        }
        ClientError::Refused(refusal) => {
            let refused = Refused::from_refusal(refusal);
            Failure {
                reason: refused.code.clone(),
                exit: crate::refusal_exit(refused.refusal),
                action_required: false,
                headline: refused.message.clone(),
                rows: Vec::new(),
                next: named_commands(&refused.message)
                    .first()
                    .map(|command| Next::text("To continue, run", command, None)),
                data: refused.data,
                retryable: Some(false),
                user_action_required: false,
            }
        }
        _ => plain("node_error", error.to_string()),
    }
}

/// An error of a command that ran under an operation key the CLI made, so
/// its failure names the key a retry must reuse (`Run::keyed`).
#[derive(Debug)]
pub(crate) struct Keyed {
    pub(crate) key: String,
    pub(crate) error: anyhow::Error,
}

impl std::fmt::Display for Keyed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:#}", self.error)
    }
}

impl std::error::Error for Keyed {}

/// A usage error a command finds after parsing, such as `--json` where the
/// harness owns standard output; exits 2.
#[derive(Debug)]
pub(crate) struct Usage(pub(crate) String);

impl std::fmt::Display for Usage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Usage {}

/// Writes `doc` as the run's one JSON document: indented on a terminal, one line otherwise.
pub(crate) fn print_document(modes: Modes, doc: &Value) -> anyhow::Result<()> {
    let text = if modes.stdout_tty {
        serde_json::to_string_pretty(doc)?
    } else {
        serde_json::to_string(doc)?
    };
    let mut stdout = std::io::stdout().lock();
    writeln!(stdout, "{text}")?;
    stdout.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_of(vars: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<OsString> {
        move |name| {
            vars.iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| OsString::from(value))
        }
    }

    /// What one tree makes of one command line: the error's kind, or the
    /// global options, the command path and the options the command takes.
    fn outcome(mut cmd: Command, argv: &[OsString]) -> String {
        match cmd.try_get_matches_from_mut(argv) {
            Err(e) => format!("error {:?}", e.kind()),
            Ok(matches) => {
                let mut path = Vec::new();
                let mut at = &matches;
                while let Some((name, sub)) = at.subcommand() {
                    path.push(name.to_owned());
                    at = sub;
                }
                let mut takes: Vec<String> = leaf(&cmd, &matches)
                    .get_arguments()
                    .map(|arg| arg.get_id().to_string())
                    .collect();
                takes.sort();
                format!(
                    "ok {path:?} {:?} {takes:?}",
                    Globals::from_matches(&matches)
                )
            }
        }
    }

    #[test]
    fn plain_daemon_startup_matches_clap_and_defers_special_cases() {
        use clap::FromArgMatches;
        for tail in [
            "serve",
            "serve --wire auto",
            "serve --listen [::1]:7777",
            "serve --listen 127.0.0.1:0 --wire tcp-tls",
            "serve --wire quic --listen 0.0.0.0:7777",
        ] {
            let argv: Vec<_> = format!("fabric {tail}")
                .split_whitespace()
                .map(OsString::from)
                .collect();
            let matches = command().try_get_matches_from(&argv).unwrap();
            let expected = Cli::from_arg_matches(&matches).unwrap();
            assert!(simple_serve(&argv).is_some());
            let Parsed::Run(cli, run) = parse(argv) else {
                panic!("refused {tail}")
            };
            assert_eq!(format!("{cli:?}"), format!("{expected:?}"), "{tail}");
            assert!(!run.force);
        }
        for tail in [
            "serve --listen",
            "serve --listen localhost:7777",
            "serve --wire invalid",
            "serve --wire auto --wire auto",
            "serve --listen [::1]:0 --listen [::1]:1",
            "serve --json",
            "--debug serve",
            "serve --help",
            "serve --standby-for value",
            "serve --otlp-endpoint http://localhost:1234",
            "serve --wire=quic",
        ] {
            let argv: Vec<_> = format!("fabric {tail}")
                .split_whitespace()
                .map(OsString::from)
                .collect();
            assert!(simple_serve(&argv).is_none(), "{tail}");
        }
    }

    #[test]
    fn simple_jobs_match_the_full_command_and_force_policy() {
        use clap::FromArgMatches;
        let id = "01H00000000000000000000000";
        let node = crate::NodeId::from_bytes([9; 32]).to_string();
        for tail in [
            "ls",
            "suspend ID",
            "repair ID",
            "status ID",
            "log ID",
            "approve ID",
            "reject ID",
            "approve ID --note good",
            "reject ID --note no",
            "move ID --to NODE",
            "run ID",
            "resume ID",
            "run ID --prompt first",
            "resume ID --prompt next",
            "run ID --headless --prompt first",
            "resume ID --prompt follow-up --headless",
        ] {
            let argv: Vec<_> = format!("fabric job {tail}")
                .replace("ID", id)
                .replace("NODE", &node)
                .split_whitespace()
                .map(OsString::from)
                .collect();
            let mut cmd = command();
            let matches = cmd.try_get_matches_from_mut(&argv).unwrap();
            let expected = Cli::from_arg_matches(&matches).unwrap();
            assert!(simple_job(&argv).is_some(), "{tail}");
            let Parsed::Run(cli, run) = parse(argv) else {
                panic!("refused {tail}")
            };
            assert_eq!(format!("{cli:?}"), format!("{expected:?}"), "{tail}");
            assert_eq!(run.force, takes_force(&cmd, &matches), "{tail}");
        }
    }

    #[test]
    fn simple_jobs_defer_options_and_errors_to_clap() {
        for tail in [
            "job status invalid",
            "job --json ls",
            "--json job ls",
            "job log ID --help",
            "job move ID --to invalid",
            "job resume ID --force",
            "job run ID --headless",
            "job run ID --prompt --yes",
            "job approve ID --note -x",
            "job run ID --prompt a --prompt b",
            "job resume ID --headless --prompt --help",
            "job ls extra",
            "node ls",
        ] {
            let argv: Vec<_> = format!("fabric {tail}")
                .replace("ID", "01H00000000000000000000000")
                .split_whitespace()
                .map(OsString::from)
                .collect();
            assert!(simple_job(&argv).is_none(), "{tail}");
        }
    }

    #[test]
    fn nested_commands_omit_sibling_groups_even_after_global_flags() {
        for group in command().get_subcommands().filter(|s| s.has_subcommands()) {
            let name = group.get_name();
            let argv = ["fabric", "--json", name].map(OsString::from);
            let root = parsing_command(&argv);
            assert_eq!(root.get_subcommands().count(), 1, "{name}");
            assert!(root.find_subcommand(name).is_some());
        }
    }

    /// The tree a run parses with builds the arguments of the commands the
    /// words name and of no other: every command off that path is a name
    /// and a summary, so a `Subcommand` enum that drops
    /// `#[command(defer = true)]` fails here, whichever enum it is.
    #[test]
    fn the_parsing_tree_builds_only_the_named_path() {
        fn unbuilt(cmd: &Command, path: &[&str], at: &mut Vec<String>, out: &mut Vec<String>) {
            for sub in cmd.get_subcommands() {
                at.push(sub.get_name().to_owned());
                let named = path.first() == Some(&sub.get_name());
                if !named && sub.get_arguments().next().is_some() {
                    out.push(at.join(" "));
                }
                let below = if named { &path[1..] } else { &[][..] };
                unbuilt(sub, below, at, out);
                at.pop();
            }
        }
        for line in [&["fabric", "--version"][..], &["fabric", "job", "ls"]] {
            let argv: Vec<OsString> = line.iter().map(OsString::from).collect();
            let mut built = Vec::new();
            unbuilt(
                &parsing_command(&argv),
                &line[1..],
                &mut Vec::new(),
                &mut built,
            );
            assert!(
                built.is_empty(),
                "{line:?} built the arguments of {built:?}"
            );
        }
    }

    /// The tree a run parses with accepts and refuses what the whole tree
    /// does, at every command, with each global option before and after
    /// the command, `--help`, an unknown option and a stray word.
    #[test]
    fn the_parsing_tree_parses_as_the_whole_tree_does() {
        let mut lines = 0;
        for path in paths() {
            let words: Vec<OsString> = path.iter().map(OsString::from).collect();
            let mut extras: Vec<Vec<String>> = [
                &[][..],
                &["--help"],
                &["-h"],
                &["--bogus"],
                &["stray"],
                &["--", "--json"],
                &["--json", "--no-color", "--non-interactive", "--debug"],
            ]
            .iter()
            .map(|words| words.iter().map(|word| (*word).to_owned()).collect())
            .collect();
            for &(_, long, short, _) in GLOBALS {
                extras.push(vec![format!("--{long}")]);
                if let Some(short) = short {
                    extras.push(vec![format!("-{short}")]);
                }
            }
            for extra in extras {
                let extra: Vec<OsString> = extra.iter().map(OsString::from).collect();
                let after: Vec<OsString> = std::iter::once("fabric".into())
                    .chain(words.iter().cloned())
                    .chain(extra.iter().cloned())
                    .collect();
                let before: Vec<OsString> = std::iter::once("fabric".into())
                    .chain(extra.iter().cloned())
                    .chain(words.iter().cloned())
                    .collect();
                for argv in [after, before] {
                    assert_eq!(
                        outcome(parsing_command(&argv), &argv),
                        outcome(command(), &argv),
                        "{argv:?}"
                    );
                    lines += 1;
                }
            }
        }
        assert!(lines > 100, "{lines} command lines");
    }

    /// Color resolves highest first: the option, `NO_COLOR`, `FORCE_COLOR`, the terminal.
    #[test]
    fn color_follows_the_precedence_of_the_guide() {
        assert!(!color(true, &env_of(&[("FORCE_COLOR", "1")]), true));
        assert!(!color(
            false,
            &env_of(&[("NO_COLOR", "1"), ("FORCE_COLOR", "1")]),
            true
        ));
        assert!(color(false, &env_of(&[("NO_COLOR", "")]), true));
        assert!(color(false, &env_of(&[("FORCE_COLOR", "1")]), false));
        assert!(!color(false, &env_of(&[("FORCE_COLOR", "0")]), true));
        assert!(!color(false, &env_of(&[]), false));
    }

    /// Each sentence's backticked `fabric` commands, in order; others are not commands to run.
    #[test]
    fn a_sentence_names_its_recovery_commands() {
        assert_eq!(
            named_commands(
                "job x is not known on this node; run `fabric job resume x --on <node>` or `git status`"
            ),
            vec!["fabric job resume x --on <node>"]
        );
        assert!(named_commands("no command here").is_empty());
    }

    /// A lost answer to a command under a key the CLI made names the key
    /// and offers the same command under it, so the retry cannot make a
    /// second job; any other failure under such a key carries it too.
    #[test]
    fn a_failure_under_a_made_key_names_the_key_and_the_safe_retry() {
        let run = Run {
            modes: Modes::resolve(Globals::default(), &env_of(&[])),
            argv: [
                "fabric",
                "managed",
                "create",
                "--repo",
                "r",
                "--goal",
                "make it louder",
            ]
            .map(OsString::from)
            .to_vec(),
            force: false,
        };
        let lost = anyhow::Error::from(Keyed {
            key: "01JABCDEFGHJKMNPQRSTVWXYZ0".to_owned(),
            error: ClientError::ClosedBeforeAnswer {
                op: fabric_client::api::Op::ManagedCreate,
            }
            .into(),
        });
        let doc = run.failure(&lost).document();
        assert_eq!(doc["reason"], "unknown_outcome");
        assert_eq!(doc["retryable"], false);
        assert_eq!(doc["data"]["operation_key"], "01JABCDEFGHJKMNPQRSTVWXYZ0");
        assert_eq!(
            doc["next"][0]["command"],
            "fabric managed create --repo r --goal 'make it louder' --operation-key 01JABCDEFGHJKMNPQRSTVWXYZ0"
        );

        let refused = anyhow::Error::from(Keyed {
            key: "k1".to_owned(),
            error: Usage("bad".to_owned()).into(),
        });
        let doc = run.failure(&refused).document();
        assert_eq!(doc["reason"], "invalid_arguments");
        assert_eq!(doc["data"]["operation_key"], "k1");
        assert_eq!(doc["next"][0]["command"], "fabric managed create --help");
    }

    /// A launch a silent peer stopped exits 83 and offers the same command
    /// with its own waiver, never `--force`, and says when that is safe.
    #[test]
    fn a_silent_peer_offers_its_own_waiver() {
        use fabric_client::api::Reason;
        let run = Run {
            modes: Modes::resolve(Globals::default(), &env_of(&[])),
            argv: ["fabric", "job", "resume", "j1", "--force"]
                .map(OsString::from)
                .to_vec(),
            force: true,
        };
        let reason = Reason::PeerSilent {
            job: fabric_core::id::JobId::from_bytes([1; 16]),
            peer: fabric_core::id::NodeId::from_bytes([2; 32]),
            waited_s: 6,
        };
        let refusal = fabric_client::api::Refusal::new(reason, "silent");
        let failure = run.failure(&Refused::from_refusal(&refusal).into());
        assert_eq!(failure.exit, 83);
        let doc = failure.document();
        assert_eq!(doc["reason"], "peer_silent");
        assert_eq!(
            doc["next"][0]["command"],
            "fabric job resume j1 --force --ignore-silent-peer"
        );
    }

    #[test]
    fn a_word_is_quoted_only_when_a_shell_needs_it() {
        assert_eq!(shell_word("--force"), "--force");
        assert_eq!(shell_word("<JOB>"), "<JOB>");
        assert_eq!(shell_word("make it louder"), "'make it louder'");
        assert_eq!(shell_word("it's"), "'it'\\''s'");
    }
}
