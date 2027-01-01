<!-- This page is written by scripts/docs/cli-reference.sh from `fabric --help`. Do not edit it; run the script. -->

# CLI reference

Every command of `fabric` on `main`, as its own `--help` prints it. CI regenerates this page and fails when it differs, so it says what the binary does today.

Exit codes (ADR 0016, Exit codes): 0 for success, the harness's own code when it exits, 128 plus the signal when a signal stopped it, 80 when no node answers on the control socket, 81 not the owner, 82 frozen, 83 a peer unreachable, 84 refused without `--force` or `--yes`, 85 the job's state stops the command, 2 a usage error, and 1 any other failure. See [ADR 0016](../adr/0016-node-and-cli-as-built.md) for each one, and [the CLI contract](../cli-contract.md) for the rules every command keeps: streams, `--json`, errors, help and prompts.

## `fabric`

```text
Usage: fabric [OPTIONS] <COMMAND>
Move a development job between your machines and harnesses

Set up a node:
  init             Prepare a private local fleet and check the harness
  stop             Stop this machine's node. It asks first when jobs run here
  backup           Keep a copy of this machine's jobs on another one, which can go on with them if this one is gone
  takeover         Manage the jobs this machine keeps a copy of, in place of the machine that did. It asks first
  invite           Let another machine join this one: print a code that works once, for 10 minutes
  join             Join the machine that made a code with fabric invite, starting this machine's node if needed
  add              Make a server you can ssh into one of your machines: install and start Fabric there, pair, connect through SSH
  connect          Check or pair a trusted worker by its verified identity
  serve            Run the node daemon in the foreground
  node             Read this node's identity and pair it with other nodes
  doctor           Print this node's facts, or compare them with a paired node's before a move
  gc               Report what crashed or ended work left on this node; remove it with --yes
  demo             See how two local workers place one job without a model or sign-in
  update           Replace this Fabric with the newest release
  uninstall        Remove this Fabric from the machine. It keeps your jobs and this machine's identity

Work on jobs:
  job              Make, run, suspend, move and resume jobs
  checkpoint-fork  Restore two independent workspace copies from one local checkpoint (offline)
  workspace        Save, fork, restore and accept local workspace versions
  psf              Read Portable Session Format containers
  codex-handoff    Continue a local Codex thread in a Vercel Sandbox (experimental)
  codex-runner     Submit and process detached Codex handoffs on a trusted SSH runner

Managed jobs:
  run              Run a manifest, repeat --goal or preview an objective with --agents
  ps               List managed attempts or follow a batch
  diff             Compare verified outputs from a direct batch
  accept           Preview or apply verified edits to a clean checkout
  dashboard        Start the local fleet dashboard
  managed          Make, cancel and read managed jobs, and the M5 operations on them (experimental)
  facade           Mint and revoke facade tokens; reach a job's authority from any of your nodes (experimental)
  gateway          Serve the scoped job facade over HTTPS for one authority
  inspect          Read a managed job's whole state, or one attempt's, from its authority
  audit            Export the authority's journal for an audit, as JSON lines

Use Fabric from a coding agent:
  skills           Tell coding agents about Fabric: write or remove a skill they read

Global Options:
  -d, --debug            Print diagnostic detail on stderr
  -h, --help             Print help
      --json             Print the result as one JSON document on stdout, and a failure as one JSON line on stderr
      --llms             List the commands for a coding agent; after a command, print its arguments as a JSON Schema
      --no-color         Disable color
      --non-interactive  Never prompt; fail with the input or approval needed instead
  -v, --version          Print the version


Examples:
  Run a node on this machine
    fabric serve

  Make a job from a repository
    fabric job new --repo <PATH> --goal <TEXT>

  Move a job to a paired node
    fabric job move <JOB> --to <NODE>

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md
```

### `fabric init`

```text
Usage: fabric init [OPTIONS]
Prepare a private local fleet and check the harness

Options:
      --at-login [<on|off>]  Also start the node each time you log in, or stop doing that with `off`
      --check                Check an existing daemon without starting one
      --harness <HARNESS>    Set up this agent and use it for new jobs. Without it, init finds the installed ones [possible values: codex, claude]
      --image-output <DIR>   Write a new Docker build context. No image is built or published
      --image-spec <FILE>    Validate a pinned Linux worker image spec without starting a node
      --resume               Start a stopped node even when it has unfinished jobs, which can use your model account

Global Options: See `fabric --help`

Examples:
  Check the local worker
    fabric init --check

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-init
```

### `fabric stop`

```text
Usage: fabric stop [OPTIONS]
Stop this machine's node. It asks first when jobs run here

Options:
      --force  Stop even if jobs run here. Their agents are ended

Global Options: See `fabric --help`

Examples:
  Stop this machine's node
    fabric stop

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-stop
```

### `fabric backup`

```text
Usage: fabric backup [OPTIONS] [NODE]
Keep a copy of this machine's jobs on another one, which can go on with them if this one is gone

Arguments:
  [NODE]  The paired machine that keeps the copy. Leave it out to see how the backup stands

Options:
      --off  Keep no copy on another machine any more

Global Options: See `fabric --help`

Examples:
  Keep a copy of the jobs on another machine
    fabric backup <NODE>

  See how old the copy is
    fabric backup

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-backup
```

### `fabric takeover`

```text
Usage: fabric takeover [OPTIONS]
Manage the jobs this machine keeps a copy of, in place of the machine that did. It asks first

Options:
      --yes  Take over without asking

Global Options: See `fabric --help`

Examples:
  Go on here with the jobs of a machine that is gone
    fabric takeover

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-takeover
```

### `fabric invite`

```text
Usage: fabric invite [OPTIONS]
Let another machine join this one: print a code that works once, for 10 minutes

Options:
      --addr <HOST:PORT>  Where the other machine reaches this one. Without it, the code holds this machine's own network addresses
      --close             Stop listening for other machines, also after a restart, and close the open invite. Connections that are open stay
      --ttl-ms <MS>       Close the invite sooner than after 10 minutes, in milliseconds [default: 600000]
      --tunnel            The address leads here through a tunnel, such as ssh -L. No port is opened to the network, and this node keeps its port after a restart

Global Options: See `fabric --help`

Examples:
  Let another machine join this one
    fabric invite

  Name the address the other machine uses
    fabric invite --addr <HOST:PORT>

  Stop listening for other machines
    fabric invite --close

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-invite
```

### `fabric join`

```text
Usage: fabric join [CODE]
Join the machine that made a code with fabric invite, starting this machine's node if needed

Arguments:
  [CODE]  The code fabric invite printed on the other machine. Without it, the code is read from the terminal or stdin

Global Options: See `fabric --help`

Examples:
  Join with the code fabric invite printed
    fabric join <CODE>

  Type the code instead, out of the shell history
    fabric join

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-join
```

### `fabric add`

```text
Usage: fabric add [OPTIONS] <USER@HOST>
Make a server you can ssh into one of your machines: install and start Fabric there, pair, connect through SSH

Arguments:
  <USER@HOST>  The machine as you name it to ssh: HOST, USER@HOST, or a Host of your ~/.ssh/config

Options:
      --plan  Look at the machine and print what would be done. Nothing changes
      --yes   Do it without asking

Global Options: See `fabric --help`

Examples:
  See what it would do there
    fabric add <USER@HOST> --plan

  Add the server
    fabric add <USER@HOST>

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-add
```

### `fabric connect`

```text
Usage: fabric connect [OPTIONS] <NODE> [HOST:PORT]
Check or pair a trusted worker by its verified identity

Arguments:
  <NODE>       The peer ID verified out of band with fabric node id
  [HOST:PORT]  Peer address for initial verification (requires TCP). Only with --pair

Options:
      --job <JOB>  Check continuity for a local movable job with this peer
      --pair       Trust this ID after a pinned handshake. First add our ID on the peer

Global Options: See `fabric --help`

Examples:
  Check a paired worker
    fabric connect <NODE>

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-connect
```

### `fabric serve`

```text
Usage: fabric serve [OPTIONS]
Run the node daemon in the foreground

Options:
      --listen <ADDR>        Where both transports listen [default: 0.0.0.0:7777]
      --otlp-endpoint <URL>  Export one OpenTelemetry span per operation as OTLP/HTTP JSON to this collector, `http://host:port` (spans go to /v1/traces). Without it, `OTEL_EXPORTER_OTLP_ENDPOINT` is read; without both, nothing is exported
      --standby-for <NODE>   Wait for this active local authority to release its state lock, then serve its journal
      --wire <WIRE>          Which wires this node dials: QUIC then TCP+TLS, or only one of them [default: auto] [possible values: auto, quic, tcp-tls]

Global Options: See `fabric --help`

Examples:
  Run the node, listening on one port
    fabric serve --listen 0.0.0.0:7777

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-serve
```

### `fabric node`

```text
Usage: fabric node <COMMAND>
Read this node's identity and pair it with other nodes

Commands:
  id      Print this node's id and address
  add     Pair a node; give its address when this node can dial it
  rm      Unpair a node and end its connection. It can run nothing here from then on
  ls      List the paired nodes, the one that joined last first
  rename  Name a machine, this one included. Machines that know it keep the name they have
  ping    Ping a paired node over its session, dialing it when none is open

Global Options: See `fabric --help`

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-node
```

#### `fabric node id`

```text
Usage: fabric node id
Print this node's id and address



Global Options: See `fabric --help`

Examples:
  Read this node's id in a script
    fabric node id

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-node-id
```

#### `fabric node add`

```text
Usage: fabric node add <NODE> [ADDR]
Pair a node; give its address when this node can dial it

Arguments:
  <NODE>  The node's id, as `fabric node id` prints it there
  [ADDR]  Where it listens, `host:port`; leave it out for a node behind a NAT that dials in

Global Options: See `fabric --help`

Examples:
  Pair a node this one can dial
    fabric node add <NODE> <HOST:PORT>

  Pair a node behind a NAT that dials in
    fabric node add <NODE>

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-node-add
```

#### `fabric node rm`

```text
Usage: fabric node rm <NODE>
Unpair a node and end its connection. It can run nothing here from then on

Arguments:
  <NODE>  The node: its name, its id, or the start of its id

Global Options: See `fabric --help`

Examples:
  Stop trusting a machine
    fabric node rm <NODE>

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-node-rm
```

#### `fabric node ls`

```text
Usage: fabric node ls
List the paired nodes, the one that joined last first



Global Options: See `fabric --help`

Examples:
  List the paired nodes as JSON
    fabric node ls --json

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-node-ls
```

#### `fabric node rename`

```text
Usage: fabric node rename <NODE> <NAME>
Name a machine, this one included. Machines that know it keep the name they have

Arguments:
  <NODE>  The node: its name, its id, or the start of its id
  <NAME>  Its name here: up to 40 letters, digits, dots, dashes and underscores

Global Options: See `fabric --help`

Examples:
  Name a machine
    fabric node rename <NODE> <NAME>

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-node-rename
```

#### `fabric node ping`

```text
Usage: fabric node ping <NODE>
Ping a paired node over its session, dialing it when none is open

Arguments:
  <NODE>  The node: its name, its id, or the start of its id

Global Options: See `fabric --help`

Examples:
  Ping a paired node
    fabric node ping <NODE>

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-node-ping
```

### `fabric doctor`

```text
Usage: fabric doctor [OPTIONS]
Print this node's facts, or compare them with a paired node's before a move

Options:
      --job <JOB>     The job a move would carry; only with --peer
      --model <NAME>  Check a Codex model against the local cache without making a model call
      --peer <NODE>   The node to compare with

Global Options: See `fabric --help`

Examples:
  Print this node's facts
    fabric doctor

  Check the local Codex catalog
    fabric doctor --model <MODEL>

  Check a move before making it
    fabric doctor --peer <NODE> --job <JOB>

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-doctor
```

### `fabric gc`

```text
Usage: fabric gc [OPTIONS]
Report what crashed or ended work left on this node; remove it with --yes

Options:
      --approve <OPERATION=APPROVAL>  Remove the provider resource this create made, with an approval given for it in this run alone; repeat for each
      --profile <PROFILE>             The capability profile the worker serves
      --worker <PATH>                 The provider worker approved removals go through, such as Capsule's bridge worker
      --worker-config <PATH>          The worker's configuration file
      --yes                           Remove what the report lists; without it gc only reports

Global Options: See `fabric --help`

Examples:
  Report what crashed work left
    fabric gc

  Remove what the report lists
    fabric gc --yes

  Remove a provider resource with an approval for it
    fabric gc --yes --approve <OPERATION_APPROVAL> --worker <PATH> --profile <PROFILE>

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-gc
```

### `fabric demo`

```text
Usage: fabric demo [COMMAND]
See how two local workers place one job without a model or sign-in

Commands:
  herdr  Run two Codex agents on Apple Silicon and Daytona via Herdr (charges may apply)

Global Options: See `fabric --help`

Examples:
  Try local placement
    fabric demo

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-demo
```

#### `fabric demo herdr`

```text
Usage: fabric demo herdr
Run two Codex agents on Apple Silicon and Daytona via Herdr (charges may apply)



Global Options: See `fabric --help`

Examples:
  Try Mac and Linux workers
    fabric demo herdr

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-demo-herdr
```

### `fabric update`

```text
Usage: fabric update [OPTIONS]
Replace this Fabric with the newest release

Options:
      --check  Say whether a newer release exists, and change nothing

Global Options: See `fabric --help`

Examples:
  Update to the newest release
    fabric update

  Only look for a newer release
    fabric update --check

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-update
```

### `fabric uninstall`

```text
Usage: fabric uninstall [OPTIONS]
Remove this Fabric from the machine. It keeps your jobs and this machine's identity

Options:
      --delete-state  Also delete the Fabric home: this machine's identity key, its paired machines and the job history
      --keep-path     Leave the line the installer added to your shell's startup file
      --yes           Remove without asking

Global Options: See `fabric --help`

Examples:
  Remove Fabric and keep its data
    fabric uninstall

  Remove the data too
    fabric uninstall --delete-state

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-uninstall
```

### `fabric job`

```text
Usage: fabric job <COMMAND>
Make, run, suspend, move and resume jobs

Commands:
  new      Make a job from a repository, rooted at ~/fabric/jobs/<id>/work
  run      Run the job's harness here, attached to this terminal
  suspend  Stop the harness, snapshot the workspace and record the suspend
  resume   Pull the job here if another node owns it, restore it, and run it
  move     Move the job to a paired node by the cooperative move protocol
  steal    Take the job without its owner's consent; prints what it would do without --force
  status   Print the job's state on this node
  ls       List every job this node knows
  log      Print the job's ledger
  approve  Record an approval in the ledger
  reject   Record a rejection in the ledger
  repair   Settle a job frozen after a fork by the fork rule: take the peer's chain when it wins, keeping this node's ledger and its snapshots
  export   Snapshot an orphan workspace of the job without making it the job's head, and keep the snapshot; with --psf, write the job's latest snapshot as a Portable Session Format container instead
  import   Check a Portable Session Format container against the job it names on this node, and say what this node can continue

Global Options: See `fabric --help`

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-job
```

#### `fabric job new`

```text
Usage: fabric job new [OPTIONS] --repo <PATH> --goal <TEXT>
Make a job from a repository, rooted at ~/fabric/jobs/<id>/work

Options:
      --goal <TEXT>        The goal in your words
      --harness <HARNESS>  The harness: claude, codex, opencode, pi, gemini, cursor or acp:<program> [default: claude]
      --repo <PATH>        The repository to clone into the job's root

Global Options: See `fabric --help`

Examples:
  Make a job and keep its id
    fabric job new --repo <PATH> --goal <TEXT>

  Make a job for Codex
    fabric job new --repo <PATH> --goal <TEXT> --harness codex

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-job-new
```

#### `fabric job run`

```text
Usage: fabric job run [OPTIONS] <JOB>
Run the job's harness here, attached to this terminal

Arguments:
  <JOB>  The job

Options:
      --headless            Run one turn without a terminal, print the answer and the session, and exit
      --ignore-silent-peer  Run although a connected node did not say whether it has the job; it may then run on both
      --prompt <TEXT>       The first message to send; the goal for a new session
      --yes                 Run setup steps this node has not approved for the job, as the workspace now is, without asking

Global Options: See `fabric --help`

Examples:
  Run the job in this terminal
    fabric job run <JOB>

  Run one turn in a script
    fabric job run <JOB> --prompt <TEXT> --headless

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-job-run
```

#### `fabric job suspend`

```text
Usage: fabric job suspend <JOB>
Stop the harness, snapshot the workspace and record the suspend

Arguments:
  <JOB>  The job

Global Options: See `fabric --help`

Examples:
  Suspend the job here
    fabric job suspend <JOB>

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-job-suspend
```

#### `fabric job resume`

```text
Usage: fabric job resume [OPTIONS] <JOB>
Pull the job here if another node owns it, restore it, and run it

Arguments:
  <JOB>  The job

Options:
      --force               Waive the preflight refusals that can be waived when pulling
      --harness <HARNESS>   Continue under another harness: claude, codex, opencode, pi, gemini, cursor or acp:<program>
      --headless            Run one turn without a terminal, print the answer and the session, and exit
      --ignore-silent-peer  Run although a connected node did not say whether it has the job; it may then run on both
      --on <NODE>           The node that holds the job, when this node has never seen it
      --prompt <TEXT>       The first message to send
      --yes                 Run setup steps this node has not approved for the job, as the workspace now is, without asking

Global Options: See `fabric --help`

Examples:
  Resume a job here
    fabric job resume <JOB>

  Pull a job from the node that holds it
    fabric job resume <JOB> --on <NODE>

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-job-resume
```

#### `fabric job move`

```text
Usage: fabric job move [OPTIONS] --to <NODE> <JOB>
Move the job to a paired node by the cooperative move protocol

Arguments:
  <JOB>  The job

Options:
      --force      Waive the preflight refusals that can be waived
      --to <NODE>  The node to move it to

Global Options: See `fabric --help`

Examples:
  Move the job to a paired node
    fabric job move <JOB> --to <NODE>

  Move it past the refusals a human waived
    fabric job move <JOB> --to <NODE> --force

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-job-move
```

#### `fabric job steal`

```text
Usage: fabric job steal [OPTIONS] <JOB>
Take the job without its owner's consent; prints what it would do without --force

Arguments:
  <JOB>  The job

Options:
      --force          Do it
      --reason <TEXT>  Why, for the ledger [default: ""]

Global Options: See `fabric --help`

Examples:
  See what a steal would do
    fabric job steal <JOB>

  Take the job when its owner is gone for good
    fabric job steal <JOB> --force --reason <TEXT>

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-job-steal
```

#### `fabric job status`

```text
Usage: fabric job status <JOB>
Print the job's state on this node

Arguments:
  <JOB>  The job

Global Options: See `fabric --help`

Examples:
  Read the job's state
    fabric job status <JOB>

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-job-status
```

#### `fabric job ls`

```text
Usage: fabric job ls
List every job this node knows



Global Options: See `fabric --help`

Examples:
  List the jobs as JSON
    fabric job ls --json

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-job-ls
```

#### `fabric job log`

```text
Usage: fabric job log <JOB>
Print the job's ledger

Arguments:
  <JOB>  The job

Global Options: See `fabric --help`

Examples:
  Read the job's ledger
    fabric job log <JOB>

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-job-log
```

#### `fabric job approve`

```text
Usage: fabric job approve [OPTIONS] <JOB>
Record an approval in the ledger

Arguments:
  <JOB>  The job

Options:
      --note <TEXT>  Your words [default: ""]

Global Options: See `fabric --help`

Examples:
  Approve the work with a note
    fabric job approve <JOB> --note <TEXT>

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-job-approve
```

#### `fabric job reject`

```text
Usage: fabric job reject [OPTIONS] <JOB>
Record a rejection in the ledger

Arguments:
  <JOB>  The job

Options:
      --note <TEXT>  Your words [default: ""]

Global Options: See `fabric --help`

Examples:
  Reject the work with a note
    fabric job reject <JOB> --note <TEXT>

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-job-reject
```

#### `fabric job repair`

```text
Usage: fabric job repair <JOB>
Settle a job frozen after a fork by the fork rule: take the peer's chain when it wins, keeping this node's ledger and its snapshots

Arguments:
  <JOB>  The job

Global Options: See `fabric --help`

Examples:
  Settle a forked job
    fabric job repair <JOB>

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-job-repair
```

#### `fabric job export`

```text
Usage: fabric job export [OPTIONS] <JOB>
Snapshot an orphan workspace of the job without making it the job's head, and keep the snapshot; with --psf, write the job's latest snapshot as a Portable Session Format container instead

Arguments:
  <JOB>  The job

Options:
      --path <PATH>  A workspace a restore set aside under orphan/ beside the job's root; the workspace at the root when left out
      --psf <DIR>    The container directory to write, which must not exist

Global Options: See `fabric --help`

Examples:
  Keep the workspace at the root as a snapshot
    fabric job export <JOB>

  Keep an orphan workspace
    fabric job export <JOB> --path <PATH>

  Write the job as a portable session and keep its digest
    fabric job export <JOB> --psf <DIR>

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-job-export
```

#### `fabric job import`

```text
Usage: fabric job import --psf <DIR>
Check a Portable Session Format container against the job it names on this node, and say what this node can continue

Options:
      --psf <DIR>  The container directory

Global Options: See `fabric --help`

Examples:
  Check a portable session against this node
    fabric job import --psf <DIR>

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-job-import
```

### `fabric checkpoint-fork`

```text
Usage: fabric checkpoint-fork [OPTIONS] --parent <PARENT> <SNAPSHOT>
Restore two independent workspace copies from one local checkpoint (offline)

Arguments:
  <SNAPSHOT>  The exact snapshot digest to restore twice

Options:
      --parent <PARENT>  Existing directory in which to create a private fork directory
      --store <STORE>    Existing store, offline. Defaults to this node's store

Global Options: See `fabric --help`

Examples:
  Restore two workspace copies in a new directory
    fabric checkpoint-fork <SNAPSHOT> --parent <PATH>

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-checkpoint-fork
```

### `fabric workspace`

```text
Usage: fabric workspace <COMMAND>
Save, fork, restore and accept local workspace versions

Commands:
  create   Save a directory as the first version of a local workspace
  save     Save a directory only if the workspace still has this head
  history  List immutable versions, oldest first
  restore  Verify and restore a version into a new directory
  fork     Create an independent workspace sharing the selected snapshot
  accept   Advance the target to the exact reviewed result of a direct fork

Global Options: See `fabric --help`

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-workspace
```

#### `fabric workspace create`

```text
Usage: fabric workspace create --path <PATH> <NAME>
Save a directory as the first version of a local workspace

Arguments:
  <NAME>  Local workspace name

Options:
      --path <PATH>  Directory to capture

Global Options: See `fabric --help`

Examples:
  Save a new workspace
    fabric workspace create project --path <PATH>

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-workspace-create
```

#### `fabric workspace save`

```text
Usage: fabric workspace save --base <BASE> --path <PATH> <NAME>
Save a directory only if the workspace still has this head

Arguments:
  <NAME>  Local workspace name

Options:
      --base <BASE>  Current workspace version digest
      --path <PATH>  Directory to capture

Global Options: See `fabric --help`

Examples:
  Save changes against the exact head
    fabric workspace save project --base <VERSION> --path <PATH>

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-workspace-save
```

#### `fabric workspace history`

```text
Usage: fabric workspace history <NAME>
List immutable versions, oldest first

Arguments:
  <NAME>  Local workspace name

Global Options: See `fabric --help`

Examples:
  List saved versions
    fabric workspace history project

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-workspace-history
```

#### `fabric workspace restore`

```text
Usage: fabric workspace restore --revision <VERSION> --path <PATH> <NAME>
Verify and restore a version into a new directory

Arguments:
  <NAME>  Local workspace name

Options:
      --path <PATH>         New directory in an existing parent
      --revision <VERSION>  Workspace version digest from history

Global Options: See `fabric --help`

Examples:
  Restore a version to a fresh path
    fabric workspace restore project --revision <VERSION> --path <PATH>

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-workspace-restore
```

#### `fabric workspace fork`

```text
Usage: fabric workspace fork --revision <VERSION> --branch <BRANCH> <NAME>
Create an independent workspace sharing the selected snapshot

Arguments:
  <NAME>  Local workspace name

Options:
      --branch <BRANCH>     Name of the new workspace
      --revision <VERSION>  Workspace version digest from history

Global Options: See `fabric --help`

Examples:
  Start an independent branch
    fabric workspace fork project --revision <VERSION> --branch trial

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-workspace-fork
```

#### `fabric workspace accept`

```text
Usage: fabric workspace accept --base <BASE> --branch <BRANCH> --candidate <CANDIDATE> <NAME>
Advance the target to the exact reviewed result of a direct fork

Arguments:
  <NAME>  Local workspace name

Options:
      --base <BASE>            Expected target version digest
      --branch <BRANCH>        Name of the fork
      --candidate <CANDIDATE>  Reviewed version digest of the fork

Global Options: See `fabric --help`

Examples:
  Accept an exact branch version
    fabric workspace accept project --base <VERSION> --branch trial --candidate <CANDIDATE>

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-workspace-accept
```

### `fabric psf`

```text
Usage: fabric psf <COMMAND>
Read Portable Session Format containers

Commands:
  inspect  Check a container or a manifest and print its digest, the fidelity it offers and the attachments it lacks

Global Options: See `fabric --help`

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-psf
```

#### `fabric psf inspect`

```text
Usage: fabric psf inspect <CONTAINER>
Check a container or a manifest and print its digest, the fidelity it offers and the attachments it lacks

Arguments:
  <CONTAINER>  A container directory, or a `manifest.json`

Global Options: See `fabric --help`

Examples:
  Read a portable session's digest and fidelity
    fabric psf inspect <CONTAINER>

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-psf-inspect
```

### `fabric codex-handoff`

```text
Usage: fabric codex-handoff [OPTIONS] --thread <THREAD> --prompt <PROMPT>
Continue a local Codex thread in a Vercel Sandbox (experimental)

Options:
      --cwd <CWD>
          Absolute workspace path inside the sandbox
      --executor <EXECUTOR>
          WSS URL of a prepared Vercel Sandbox exec-server
      --model <MODEL>
          Override the thread's model with one available to the local account
      --output <OUTPUT>
          New local directory for the returned checkout archive and answer
      --prompt <PROMPT>
          Prompt for the next turn. Pass the executor bearer on stdin
      --thread <THREAD>
          ID of an idle Codex thread saved on this machine
      --vercel-project <VERCEL_PROJECT>
          Directory linked to the Vercel project for local SDK authentication
      --worker <WORKER>
          Capsule worker executable or built .js entry point [default: capsule-bridge-worker]
      --workspace <WORKSPACE>
          Idle local Git checkout to checkpoint and send to a new sandbox

Global Options: See `fabric --help`

Examples:
  Run a saved thread in a new Vercel Sandbox and save the result
    fabric codex-handoff --thread <THREAD> --workspace <PATH> --output <OUTPUT> --prompt <TEXT>

  Continue a saved thread on a prepared executor, with its token on stdin
    fabric codex-handoff --thread <THREAD> --executor <EXECUTOR> --cwd <CWD> --prompt <TEXT>

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-codex-handoff
```

### `fabric codex-runner`

```text
Usage: fabric codex-runner <COMMAND>
Submit and process detached Codex handoffs on a trusted SSH runner

Commands:
  submit  Checkpoint and submit a local thread to a runner over SSH
  accept  Receive a handoff from Fabric on stdin and durably acknowledge it
  serve   Process the runner's persisted jobs independently of clients
  status  Read a job's saved state on the runner

Global Options: See `fabric --help`

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-codex-runner
```

#### `fabric codex-runner submit`

```text
Usage: fabric codex-runner submit [OPTIONS] --host <HOST> --thread <THREAD> --workspace <WORKSPACE> --prompt <PROMPT>
Checkpoint and submit a local thread to a runner over SSH

Options:
      --host <HOST>            SSH host or alias for the trusted Linux runner
      --model <MODEL>          Optional model available to the runner account
      --prompt <PROMPT>        Prompt for the next Codex turn
      --thread <THREAD>        Saved Codex thread ID on the submitting machine
      --workspace <WORKSPACE>  Git checkout root to checkpoint

Global Options: See `fabric --help`

Examples:
  Submit a saved thread to a running SSH host
    fabric codex-runner submit --host <HOST> --thread <THREAD> --workspace <PATH> --prompt <TEXT>

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-codex-runner-submit
```

#### `fabric codex-runner accept`

```text
Usage: fabric codex-runner accept [OPTIONS]
Receive a handoff from Fabric on stdin and durably acknowledge it

Options:
      --root <ROOT>  Private persistent queue directory

Global Options: See `fabric --help`

Examples:
  Receive a submission on the runner
    fabric codex-runner accept

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-codex-runner-accept
```

#### `fabric codex-runner serve`

```text
Usage: fabric codex-runner serve [OPTIONS]
Process the runner's persisted jobs independently of clients

Options:
      --once
          Process jobs already queued and then exit
      --root <ROOT>
          Private persistent queue directory
      --vercel-project <VERCEL_PROJECT>
          Vercel project directory on the runner
      --worker <WORKER>
          Capsule worker executable or compiled JavaScript entry point [default: capsule-bridge-worker]

Global Options: See `fabric --help`

Examples:
  Process jobs on the runner
    fabric codex-runner serve --worker <PATH>

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-codex-runner-serve
```

#### `fabric codex-runner status`

```text
Usage: fabric codex-runner status [OPTIONS] <JOB>
Read a job's saved state on the runner

Arguments:
  <JOB>  Job ID returned after a durable submission

Options:
      --root <ROOT>  Private persistent queue directory

Global Options: See `fabric --help`

Examples:
  Read the runner's durable job state
    fabric codex-runner status <RUNNER_JOB>

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-codex-runner-status
```

### `fabric run`

```text
Usage: fabric run [OPTIONS] [MANIFEST]
Run a manifest, repeat --goal or preview an objective with --agents

Arguments:
  [MANIFEST]  Version 1 TOML manifest, or an objective with --agents

Options:
      --again                          Also take issues that an earlier batch already has a job for
      --agents <N>                     Preview N goals for Git HEAD using local Codex (may incur model costs)
      --any-author                     Also take issues whose author has no role in the repository. Their text becomes an agent's prompt
      --approve <DIGEST>               Submit an unchanged preview from this project without replanning
      --capsule-auto [<NODE>]          Allow one paid start. Omit NODE to use the sole configured overflow primary
      --capsule-last <NODE>            Assign the last of at least two planned goals to a paid Capsule primary
      --capsule-model <NAME>           Codex model on the Capsule worker for the final goal
      --eligible-goal <N>              Goal number eligible for Capsule, starting at 1. Repeat to select more
      --expect-batch <ID>              Submit only if the staged inputs match this direct goal preview
      --follow                         Wait for all jobs and report progress. Interrupting leaves them running
      --from-plan <DIGEST>             Select goals in a saved preview without calling the planner again
      --goal <TEXT>                    An independent task. Repeat for parallel jobs on the same snapshot
      --harness <HARNESS>              Agent for the goals. Name two, as in claude,codex, to give them the goals in turn. Defaults to the agent fabric init chose, or codex
      --herdr <CONFIG>                 Run one or two goals through a trusted `FABRIC_HERDR_DRIVER` script (experimental)
      --include <FILE>                 Select only these regular files from disk instead of Git HEAD
      --issues <LABEL>                 Take the open GitHub issues with this label as the goals, one job each. Asks before it starts them
      --model <NAME>                   Codex model for planning and all jobs except a fixed --capsule-last goal
      --no-restart                     Leave a job alone when its machine is lost or out of quota. By default it starts again on another one
      --operation-key <OPERATION_KEY>  Set an explicit replay key. Change it for a fresh batch
      --plan                           Check routes and declared costs offline without starting jobs
      --policy <POLICY>                Choose auto-cost, auto-balance or auto-performance for approved overflow
      --replay-safe                    Confirm selected goals can restart from an acknowledged checkpoint
      --repo <REPO>                    Project root. Defaults to the current directory
      --yes                            Start the jobs for the issues without asking

Global Options: See `fabric --help`

Examples:
  Ask Codex to plan two jobs for review
    fabric run <TEXT> --agents 2

  Plan two tasks from Git HEAD
    fabric run --goal <TEXT_A> --goal <TEXT_B> --plan

  Choose a Codex model
    fabric run --goal <TEXT> --model <MODEL>

  Show the GitHub issues with a label as jobs
    fabric run --issues <LABEL> --plan

  Check routes offline
    fabric run <MANIFEST> --plan

  Submit every goal from a fleet manifest
    fabric run <MANIFEST>

  Submit and follow the fleet
    fabric run <MANIFEST> --follow

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-run
```

### `fabric ps`

```text
Usage: fabric ps [OPTIONS] [BATCH]
List managed attempts or follow a batch

Arguments:
  [BATCH]  Local batch ID. Omit to list this authority's managed jobs

Options:
      --watch  Follow the selected jobs until their primary attempts exit

Global Options: See `fabric --help`

Examples:
  List managed attempts
    fabric ps

  Watch a batch
    fabric ps <BATCH> --watch

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-ps
```

### `fabric diff`

```text
Usage: fabric diff <BATCH>
Compare verified outputs from a direct batch

Arguments:
  <BATCH>  Local batch ID from fabric run

Global Options: See `fabric --help`

Examples:
  Compare verified results
    fabric diff <BATCH>

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-diff
```

### `fabric accept`

```text
Usage: fabric accept [OPTIONS] <--job <JOB>|--all> <BATCH>
Preview or apply verified edits to a clean checkout

Arguments:
  <BATCH>  Batch ID from fabric run

Options:
      --all                Include every job. Each must have a verified, nonempty edit
      --apply <DIGEST>     Apply only the exact digest from a previous preview
      --job <JOB>          Verified job to include. Repeat to combine compatible edits
      --no-merge           Start no agent when two jobs changed the same lines. Choose with --job
      --pr <DIGEST>        Open one draft pull request with exactly this digest from a previous preview. It closes the GitHub issues whose jobs are in the patch. Asks before it pushes. For a batch from fabric run --issues. The checkout stays as it is
      --verify [<DIGEST>]  Run the owner's Git-local fabric-verify script on the previewed changes. Without a digest, check whatever the jobs and their merge produced, and let an agent repair a combination that fails. Only verify trusted code. The disposable copy is not a sandbox
      --yes                Push and open the pull request without asking

Global Options: See `fabric --help`

Examples:
  Preview an edit
    fabric accept <BATCH> --job <JOB>

  Open one draft pull request for a batch of issues
    fabric accept <BATCH> --all --pr <DIGEST>

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-accept
```

### `fabric dashboard`

```text
Usage: fabric dashboard
Start the local fleet dashboard



Global Options: See `fabric --help`

Examples:
  Open a local project dashboard
    fabric dashboard

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-dashboard
```

### `fabric managed`

```text
Usage: fabric managed <COMMAND>
Make, cancel and read managed jobs, and the M5 operations on them (experimental)

Commands:
  create          Make a managed job from a repository, a git revision, a snapshot, an imported directory or nothing
  branch          Start two jobs on distinct runners from one published snapshot
  consumer-plan   Reserve a consumer plan for two distinct child jobs
  consumer-admit  Admit one downstream job from two exact acknowledged child results
  review-preview  Preview one exact acknowledged child result in private local scratch
  review-approve  Approve the exact clean Git candidate from a local review
  cancel          Cancel a managed job, or one task of it; a live attempt is stopped first
  note            Record a decision with its reason, a question, or an answer on a job's history
  register        Register a build or test task with the program it runs under a task of a job
  checkpoint      Take a checkpoint cut of the job's live attempt; the attempt goes on
  continue        Continue the job on a newly placed attempt: a quiescence, a cut, a placement
  preempt         Yield one runner slot to a queued job and continue from the cut after it exits
  supersede       Take the grant from the job's unknown attempt and grant nothing; its writes are refused from then on
  recover         Recover the job's unknown attempt from an acknowledged checkpoint on another node, whatever its policy
  inspect         Everything the journal holds about a job: placements, continuations, notes, provider operations
  permission      Record one decision for a waiting agent on the local authority
  drain           Stop new managed grants to a runner and list the attempts still blocking maintenance
  placement-plan  Preview initial placement among registered nodes without scheduling or provisioning
  import          Capture a directory on this node into a snapshot a job can start from, untouched
  status          One managed job: its revision, state, tasks and attempts
  ls              Every managed job this node's authority holds [alias: list]

Global Options: See `fabric --help`

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-managed
```

#### `fabric managed create`

```text
Usage: fabric managed create [OPTIONS] --goal <TEXT> <--repo <PATH>|--git <URI>|--commit <COMMIT>|--snapshot <SNAPSHOT>|--empty|--import <PATH>>
Make a managed job from a repository, a git revision, a snapshot, an imported directory or nothing

Options:
      --acceptance <ACCEPTANCE>
          What the work must satisfy, in your words; repeatable
      --allow-fidelity <ALLOW_FIDELITY>
          A continuation fidelity to allow, by its name on the fidelity ladder; repeatable
      --commit <COMMIT>
          The exact commit, 40 or 64 lowercase hex characters
      --disk-bytes <DISK_BYTES>
          The free disk a node needs to run the job, in bytes
      --drain-budget <DRAIN_BUDGET>
          How long a quiescence may take, in milliseconds (1000 to 600000)
      --empty
          Start from nothing
      --export <EXPORT>
          A workspace path that may leave the node although it looks like a secret; repeatable
      --git <URI>
          A git URI (https, ssh, git+ssh or file) to clone; needs --commit
      --goal <TEXT>
          The goal in your words
      --harness <HARNESS>
          The harness: claude, codex, opencode, pi, gemini, cursor or acp:<program> [default: claude]
      --import <PATH>
          A directory on this node the node imports into a snapshot first, untouched
      --operation-key <KEY>
          The command's key; the same key and arguments again give the same job
      --pin <PIN>
          The one node the job may run on
      --platform <OS/ARCH>
          Require a runner platform such as linux/x86_64 or macos/aarch64
      --recovery <POLICY>
          What the authority does when the job's node goes silent; block by default
      --repo <PATH>
          A repository on this node to clone into the job's workspace
      --secret <SECRETS>
          A secret the tasks need by name ([A-Z0-9_]); repeatable
      --snapshot <SNAPSHOT>
          A published snapshot to start from

Global Options: See `fabric --help`

Examples:
  Make a managed job under a key a retry can reuse
    fabric managed create --repo <PATH> --goal <TEXT> --operation-key <KEY>

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-managed-create
```

#### `fabric managed branch`

```text
Usage: fabric managed branch [OPTIONS] --base <BASE> --operation-key <OPERATION_KEY> --goal-a <GOAL_A> --goal-b <GOAL_B> --pin-a <PIN_A> --pin-b <PIN_B>
Start two jobs on distinct runners from one published snapshot

Options:
      --base <BASE>                    Published snapshot shared by both jobs
      --disk-bytes <DISK_BYTES>        Required free disk on each runner, in bytes
      --goal-a <GOAL_A>                What branch A should do
      --goal-b <GOAL_B>                What branch B should do
      --harness <HARNESS>              Harness to run on both nodes [default: claude]
      --operation-key <OPERATION_KEY>  Scope the pair's operation keys. Repeat with the same arguments after interruption
      --pin-a <PIN_A>                  Runner for branch A
      --pin-b <PIN_B>                  Distinct runner for branch B
      --platform <OS/ARCH>             Require the same OS and architecture on both runners
      --recovery-b <POLICY>            What the authority does when branch B's node goes silent; block by default

Global Options: See `fabric --help`

Examples:
  Start alternative jobs from one snapshot on two runners
    fabric managed branch --base <SNAPSHOT> --operation-key <KEY> --pin-a <NODE_A> --goal-a <TEXT_A> --pin-b <NODE_B> --goal-b <TEXT_B>

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-managed-branch
```

#### `fabric managed consumer-plan`

```text
Usage: fabric managed consumer-plan [OPTIONS] --operation-key <KEY> --child-a <JOB> --child-b <JOB> --base <SNAPSHOT> --goal <TEXT>
Reserve a consumer plan for two distinct child jobs

Options:
      --acceptance <ACCEPTANCE>
          What the work must satisfy, in your words; repeatable
      --allow-fidelity <ALLOW_FIDELITY>
          A continuation fidelity to allow, by its name on the fidelity ladder; repeatable
      --base <SNAPSHOT>
          Starting snapshot shared by both child checkpoint lineages
      --child-a <JOB>
          A child job
      --child-b <JOB>
          A distinct child job
      --disk-bytes <DISK_BYTES>
          The free disk a node needs to run the job, in bytes
      --drain-budget <DRAIN_BUDGET>
          How long a quiescence may take, in milliseconds (1000 to 600000)
      --export <EXPORT>
          A workspace path that may leave the node although it looks like a secret; repeatable
      --goal <TEXT>
          What the downstream job must do
      --harness <HARNESS>
          The downstream job's harness [default: claude]
      --operation-key <KEY>
          A stable key shared by the plan and every admission retry
      --pin <PIN>
          The one node the job may run on
      --platform <OS/ARCH>
          Require a runner platform such as linux/x86_64 or macos/aarch64
      --recovery <POLICY>
          What the authority does when the job's node goes silent; block by default
      --secret <SECRETS>
          A secret the tasks need by name ([A-Z0-9_]); repeatable

Global Options: See `fabric --help`

Examples:
  Reserve one downstream job for two checkpoint producers
    fabric managed consumer-plan --operation-key <KEY> --child-a <JOB_A> --child-b <JOB_B> --base <SNAPSHOT> --goal <TEXT>

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-managed-consumer-plan
```

#### `fabric managed consumer-admit`

```text
Usage: fabric managed consumer-admit [OPTIONS] --operation-key <KEY> --child-a <JOB> --child-b <JOB> --base <SNAPSHOT> --goal <TEXT> --input-a <INPUT> --input-b <INPUT>
Admit one downstream job from two exact acknowledged child results

Options:
      --acceptance <ACCEPTANCE>
          What the work must satisfy, in your words; repeatable
      --allow-fidelity <ALLOW_FIDELITY>
          A continuation fidelity to allow, by its name on the fidelity ladder; repeatable
      --base <SNAPSHOT>
          Starting snapshot shared by both child checkpoint lineages
      --child-a <JOB>
          A child job
      --child-b <JOB>
          A distinct child job
      --disk-bytes <DISK_BYTES>
          The free disk a node needs to run the job, in bytes
      --drain-budget <DRAIN_BUDGET>
          How long a quiescence may take, in milliseconds (1000 to 600000)
      --export <EXPORT>
          A workspace path that may leave the node although it looks like a secret; repeatable
      --goal <TEXT>
          What the downstream job must do
      --harness <HARNESS>
          The downstream job's harness [default: claude]
      --input-a <INPUT>
          An exact JOB:ATTEMPT:GENERATION:RESULT input
      --input-b <INPUT>
          The other exact JOB:ATTEMPT:GENERATION:RESULT input
      --operation-key <KEY>
          A stable key shared by the plan and every admission retry
      --pin <PIN>
          The one node the job may run on
      --platform <OS/ARCH>
          Require a runner platform such as linux/x86_64 or macos/aarch64
      --recovery <POLICY>
          What the authority does when the job's node goes silent; block by default
      --secret <SECRETS>
          A secret the tasks need by name ([A-Z0-9_]); repeatable

Global Options: See `fabric --help`

Examples:
  Run the reserved job with both acknowledged checkpoints
    fabric managed consumer-admit --operation-key <KEY> --child-a <JOB_A> --child-b <JOB_B> --base <SNAPSHOT> --goal <TEXT> --input-a <INPUT_A> --input-b <INPUT_B>

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-managed-consumer-admit
```

#### `fabric managed review-preview`

```text
Usage: fabric managed review-preview --base <SNAPSHOT> --target <SNAPSHOT> --input <CHECKPOINT_INPUT>
Preview one exact acknowledged child result in private local scratch

Options:
      --base <SNAPSHOT>           The exact starting snapshot of the child
      --input <CHECKPOINT_INPUT>  The exact JOB:ATTEMPT:GENERATION:RESULT to review
      --target <SNAPSHOT>         An existing target snapshot on the authority

Global Options: See `fabric --help`

Examples:
  Review one acknowledged result against an exact target snapshot
    fabric managed review-preview --base <SNAPSHOT> --target <SNAPSHOT> --input <CHECKPOINT_INPUT>

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-managed-review-preview
```

#### `fabric managed review-approve`

```text
Usage: fabric managed review-approve --operation-key <KEY> --candidate <CANDIDATE> --base <SNAPSHOT> --target <SNAPSHOT> --input <CHECKPOINT_INPUT>
Approve the exact clean Git candidate from a local review

Options:
      --base <SNAPSHOT>           The original starting snapshot of the child
      --candidate <CANDIDATE>     The candidate ID returned by review-preview
      --input <CHECKPOINT_INPUT>  The original exact JOB:ATTEMPT:GENERATION:RESULT
      --operation-key <KEY>       A stable key for this approval and retries
      --target <SNAPSHOT>         The exact immutable target snapshot of the preview

Global Options: See `fabric --help`

Examples:
  Approve the exact clean Git candidate returned by a preview
    fabric managed review-approve --operation-key <KEY> --base <SNAPSHOT> --target <SNAPSHOT> --input <CHECKPOINT_INPUT> --candidate <CANDIDATE>

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-managed-review-approve
```

#### `fabric managed cancel`

```text
Usage: fabric managed cancel [OPTIONS] <JOB>
Cancel a managed job, or one task of it; a live attempt is stopped first

Arguments:
  <JOB>  The job

Options:
      --expected-revision <REVISION>  Refuse unless the job is at this revision
      --operation-key <KEY>           The command's key; the same key and arguments again give the same answer
      --reason <TEXT>                 Why, for the journal [default: ""]
      --task <TASK>                   The task to cancel; the whole job without it

Global Options: See `fabric --help`

Examples:
  Cancel a managed job at a known revision
    fabric managed cancel <JOB> --expected-revision <REVISION>

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-managed-cancel
```

#### `fabric managed note`

```text
Usage: fabric managed note [OPTIONS] <--question <QUESTION>|--decision <DECISION>|--answer <REVISION>> <JOB>
Record a decision with its reason, a question, or an answer on a job's history

Arguments:
  <JOB>  The job

Options:
      --answer <REVISION>             The revision of the question this answers; needs --text
      --decision <DECISION>           What was decided; needs --reason
      --expected-revision <REVISION>  Refuse unless the job is at this revision
      --operation-key <KEY>           The command's key; the same key and arguments again give the same answer
      --question <QUESTION>           A question left open
      --reason <REASON>               Why it was decided
      --text <TEXT>                   The answer's text

Global Options: See `fabric --help`

Examples:
  Record a decision and why
    fabric managed note <JOB> --decision <TEXT> --reason <TEXT>

  Leave a question open
    fabric managed note <JOB> --question <TEXT>

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-managed-note
```

#### `fabric managed register`

```text
Usage: fabric managed register [OPTIONS] --parent <PARENT> --label <LABEL> --class <CLASS> <JOB> -- <ARGV>...
Register a build or test task with the program it runs under a task of a job

Arguments:
  <JOB>      The job
  <ARGV>...  The command and its arguments, after `--`

Options:
      --class <CLASS>                 build or test
      --cwd <CWD>                     Where it runs, relative to the attempt's root; the root without it
      --env <ENV>                     A variable of the node's environment it may see, by name; repeatable
      --expected-revision <REVISION>  Refuse unless the job is at this revision
      --label <LABEL>                 Your label for it
      --operation-key <KEY>           The command's key; the same key and arguments again give the same answer
      --parent <PARENT>               The task it is registered under

Global Options: See `fabric --help`

Examples:
  Register a test task under a task of the job
    fabric managed register <JOB> --parent <TASK> --label <TEXT> --class test -- cargo test

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-managed-register
```

#### `fabric managed checkpoint`

```text
Usage: fabric managed checkpoint [OPTIONS] <JOB>
Take a checkpoint cut of the job's live attempt; the attempt goes on

Arguments:
  <JOB>  The job

Options:
      --expected-revision <REVISION>  Refuse unless the job is at this revision
      --operation-key <KEY>           The command's key; the same key and arguments again give the same answer

Global Options: See `fabric --help`

Examples:
  Cut the live attempt and let it go on
    fabric managed checkpoint <JOB>

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-managed-checkpoint
```

#### `fabric managed continue`

```text
Usage: fabric managed continue [OPTIONS] <JOB>
Continue the job on a newly placed attempt: a quiescence, a cut, a placement

Arguments:
  <JOB>  The job

Options:
      --allow-fidelity <ALLOW_FIDELITY>
          A fidelity this continuation may achieve; repeatable; the job's allowance without it
      --expected-revision <REVISION>
          Refuse unless the job is at this revision
      --operation-key <KEY>
          The command's key; the same key and arguments again give the same answer
      --pin <PIN>
          The one node the new attempt may run on
      --target-harness <HARNESS>
          Switch between Claude Code and Codex using a portable work package

Global Options: See `fabric --help`

Examples:
  Continue the job on a named node
    fabric managed continue <JOB> --pin <NODE>

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-managed-continue
```

#### `fabric managed preempt`

```text
Usage: fabric managed preempt --attempt <ATTEMPT> --urgent <URGENT> --replay-safe <JOB>
Yield one runner slot to a queued job and continue from the cut after it exits

Arguments:
  <JOB>  The running job

Options:
      --attempt <ATTEMPT>  The exact attempt to interrupt
      --replay-safe        Confirm the job has no unsafe external effects when resumed
      --urgent <URGENT>    The urgent job pinned to this runner

Global Options: See `fabric --help`

Examples:
  Yield to a queued job after checking replay safety
    fabric managed preempt <JOB> --attempt <ATTEMPT> --urgent <JOB> --replay-safe

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-managed-preempt
```

#### `fabric managed supersede`

```text
Usage: fabric managed supersede [OPTIONS] <JOB>
Take the grant from the job's unknown attempt and grant nothing; its writes are refused from then on

Arguments:
  <JOB>  The job

Options:
      --attempt <ATTEMPT>             The unknown attempt; the job's live attempt without it
      --expected-revision <REVISION>  Refuse unless the job is at this revision
      --operation-key <KEY>           The command's key; the same key and arguments again give the same answer
      --reason <TEXT>                 Why, for the history [default: "superseded by the operator"]

Global Options: See `fabric --help`

Examples:
  Take the grant from the job's unknown attempt
    fabric managed supersede <JOB> --reason <TEXT>

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-managed-supersede
```

#### `fabric managed recover`

```text
Usage: fabric managed recover [OPTIONS] <JOB>
Recover the job's unknown attempt from an acknowledged checkpoint on another node, whatever its policy

Arguments:
  <JOB>  The job

Options:
      --attempt <ATTEMPT>             The unknown attempt; the job's live attempt without it
      --expected-revision <REVISION>  Refuse unless the job is at this revision
      --from <SNAPSHOT>               The acknowledged checkpoint to start from; the job's newest without it
      --operation-key <KEY>           The command's key; the same key and arguments again give the same answer
      --reason <TEXT>                 Why, for the history [default: "recovered by the operator"]

Global Options: See `fabric --help`

Examples:
  Recover the unknown attempt from the newest acknowledged checkpoint
    fabric managed recover <JOB>

  Recover a named attempt from a named checkpoint
    fabric managed recover <JOB> --attempt <ATTEMPT> --from <SNAPSHOT>

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-managed-recover
```

#### `fabric managed inspect`

```text
Usage: fabric managed inspect <JOB>
Everything the journal holds about a job: placements, continuations, notes, provider operations

Arguments:
  <JOB>  The job

Global Options: See `fabric --help`

Examples:
  Read the job's placements and continuations
    fabric managed inspect <JOB>

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-managed-inspect
```

#### `fabric managed permission`

```text
Usage: fabric managed permission --attempt <ATTEMPT> --generation <GENERATION> --request <REQUEST> <--deny|--allow-once> <JOB>
Record one decision for a waiting agent on the local authority

Arguments:
  <JOB>  The managed job

Options:
      --allow-once               Allow this request once, after reviewing the proposed action
      --attempt <ATTEMPT>        The running primary attempt from managed inspect
      --deny                     Reject this request
      --generation <GENERATION>  The generation of that grant
      --request <REQUEST>        The exact pending request ID (32 lowercase hex characters)

Global Options: See `fabric --help`

Examples:
  Deny one pending request on this authority
    fabric managed permission <JOB> --attempt <ATTEMPT> --generation <GENERATION> --request <REQUEST> --deny

  Allow that exact request once
    fabric managed permission <JOB> --attempt <ATTEMPT> --generation <GENERATION> --request <REQUEST> --allow-once

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-managed-permission
```

#### `fabric managed drain`

```text
Usage: fabric managed drain [OPTIONS] <NODE>
Stop new managed grants to a runner and list the attempts still blocking maintenance

Arguments:
  <NODE>  Runner identity at this authority

Options:
      --attempt <ATTEMPT>  The exact running attempt from the drain report
      --resume             Admit new work again
      --status             Read the barrier and blockers without changing them
      --to <TO>            Ask for a checkpoint and handoff to this node while cordoned

Global Options: See `fabric --help`

Examples:
  Stop new grants and list blocking attempts
    fabric managed drain <NODE> --json

  Move one running attempt after checking the target
    fabric managed drain <NODE> --attempt <ATTEMPT> --to <NODE>

  Read the remaining blockers
    fabric managed drain <NODE> --status

  Allow new grants again
    fabric managed drain <NODE> --resume

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-managed-drain
```

#### `fabric managed placement-plan`

```text
Usage: fabric managed placement-plan <JOB>
Preview initial placement among registered nodes without scheduling or provisioning

Arguments:
  <JOB>  The managed job

Global Options: See `fabric --help`

Examples:
  Explain initial runner eligibility as JSON
    fabric managed placement-plan <JOB> --json

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-managed-placement-plan
```

#### `fabric managed import`

```text
Usage: fabric managed import [OPTIONS] <DIR>
Capture a directory on this node into a snapshot a job can start from, untouched

Arguments:
  <DIR>  The directory

Options:
      --export <EXPORT>  A path that may leave although it looks like a secret; repeatable

Global Options: See `fabric --help`

Examples:
  Capture a directory into a snapshot
    fabric managed import <PATH>

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-managed-import
```

#### `fabric managed status`

```text
Usage: fabric managed status <JOB>
One managed job: its revision, state, tasks and attempts

Arguments:
  <JOB>  The job

Global Options: See `fabric --help`

Examples:
  Read a managed job
    fabric managed status <JOB>

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-managed-status
```

#### `fabric managed ls`

```text
Usage: fabric managed ls
Every managed job this node's authority holds



Global Options: See `fabric --help`

Examples:
  List the managed jobs
    fabric managed ls

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-managed-ls
```

### `fabric facade`

```text
Usage: fabric facade <COMMAND>
Mint and revoke facade tokens; reach a job's authority from any of your nodes (experimental)

Commands:
  mint        Mint a token on this node's authority; the bearer is printed once
  revoke      Revoke a token by its id
  submit      Submit a job to an authority
  inspect     Inspect a job at its authority
  watch       A page of a job's events after a cursor
  cancel      Cancel a job or one task at its authority
  checkpoint  Checkpoint a job at its authority
  continue    Continue a job at its authority

Global Options: See `fabric --help`

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-facade
```

#### `fabric facade mint`

```text
Usage: fabric facade mint [OPTIONS] --actor <ACTOR> <--ttl-ms <TTL_MS>|--expires-ms <EXPIRES_MS>>
Mint a token on this node's authority; the bearer is printed once

Options:
      --actor <ACTOR>            Who acts under the token: 1 to 64 characters of [A-Za-z0-9._-]
      --allow <ALLOW>            Allowed operations (inspect, watch, submit, cancel, checkpoint, continue). Repeat or comma-separate; explicit grants replace the inspect,watch default [default: inspect,watch]
      --expires-ms <EXPIRES_MS>  When the token stops working, in Unix milliseconds
      --job <JOBS>               A job the token may act on; repeatable; every owned job without it
      --node <NODES>             A node the token may pin or place on; repeatable; any node without it
      --ttl-ms <TTL_MS>          How long the token works from now, in milliseconds

Global Options: See `fabric --help`

Examples:
  Mint a token that works for an hour
    fabric facade mint --actor <ACTOR> --ttl-ms 3600000

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-facade-mint
```

#### `fabric facade revoke`

```text
Usage: fabric facade revoke <TOKEN_ID>
Revoke a token by its id

Arguments:
  <TOKEN_ID>  The token

Global Options: See `fabric --help`

Examples:
  Revoke a token
    fabric facade revoke <TOKEN_ID>

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-facade-revoke
```

#### `fabric facade submit`

```text
Usage: fabric facade submit [OPTIONS] --authority <AUTHORITY> --token <TOKEN> --goal <TEXT> <--empty|--snapshot <SNAPSHOT>|--git <URI>|--commit <COMMIT>>
Submit a job to an authority

Options:
      --acceptance <ACCEPTANCE>
          What the work must satisfy, in your words; repeatable
      --allow-fidelity <ALLOW_FIDELITY>
          A continuation fidelity to allow, by its name on the fidelity ladder; repeatable
      --authority <AUTHORITY>
          The authority node; this node's own id is allowed
      --commit <COMMIT>
          The exact commit, 40 or 64 lowercase hex characters
      --disk-bytes <DISK_BYTES>
          The free disk a node needs to run the job, in bytes
      --drain-budget <DRAIN_BUDGET>
          How long a quiescence may take, in milliseconds (1000 to 600000)
      --empty
          Start from nothing
      --export <EXPORT>
          A workspace path that may leave the node although it looks like a secret; repeatable
      --git <URI>
          A git URI (https, ssh, git+ssh or file) to clone; needs --commit
      --goal <TEXT>
          The goal in your words
      --harness <HARNESS>
          The harness: claude, codex or acp:<program> [default: claude]
      --operation-key <KEY>
          The command's key; the same key and arguments again give the same answer
      --pin <PIN>
          The one node the job may run on
      --platform <OS/ARCH>
          Require a runner platform such as linux/x86_64 or macos/aarch64
      --recovery <POLICY>
          What the authority does when the job's node goes silent; block by default
      --secret <SECRETS>
          A secret the tasks need by name ([A-Z0-9_]); repeatable
      --snapshot <SNAPSHOT>
          A published snapshot to start from
      --token <TOKEN>
          The bearer, 64 lowercase hex characters, as `fabric facade mint` printed it

Global Options: See `fabric --help`

Examples:
  Submit a job from nothing to an authority
    fabric facade submit --authority <NODE> --token <BEARER> --empty --goal <TEXT>

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-facade-submit
```

#### `fabric facade inspect`

```text
Usage: fabric facade inspect --authority <AUTHORITY> --token <TOKEN> <JOB>
Inspect a job at its authority

Arguments:
  <JOB>  The job

Options:
      --authority <AUTHORITY>  The authority node; this node's own id is allowed
      --token <TOKEN>          The bearer, 64 lowercase hex characters, as `fabric facade mint` printed it

Global Options: See `fabric --help`

Examples:
  Inspect a job at its authority
    fabric facade inspect --authority <NODE> --token <BEARER> <JOB>

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-facade-inspect
```

#### `fabric facade watch`

```text
Usage: fabric facade watch [OPTIONS] --authority <AUTHORITY> --token <TOKEN> <JOB>
A page of a job's events after a cursor

Arguments:
  <JOB>  The job

Options:
      --after <AFTER>          The last event sequence you have; the first event without it
      --authority <AUTHORITY>  The authority node; this node's own id is allowed
      --token <TOKEN>          The bearer, 64 lowercase hex characters, as `fabric facade mint` printed it
      --wait-ms <WAIT_MS>      How long the authority waits for a first event, in milliseconds (0 to 25000)

Global Options: See `fabric --help`

Examples:
  Wait up to 20 seconds for the job's next events
    fabric facade watch --authority <NODE> --token <BEARER> <JOB> --wait-ms 20000

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-facade-watch
```

#### `fabric facade cancel`

```text
Usage: fabric facade cancel [OPTIONS] --authority <AUTHORITY> --token <TOKEN> <JOB>
Cancel a job or one task at its authority

Arguments:
  <JOB>  The job

Options:
      --authority <AUTHORITY>         The authority node; this node's own id is allowed
      --expected-revision <REVISION>  Refuse unless the job is at this revision
      --operation-key <KEY>           The command's key; the same key and arguments again give the same answer
      --reason <TEXT>                 Why [default: ""]
      --task <TASK>                   The task; the whole job without it
      --token <TOKEN>                 The bearer, 64 lowercase hex characters, as `fabric facade mint` printed it

Global Options: See `fabric --help`

Examples:
  Cancel a job at its authority
    fabric facade cancel --authority <NODE> --token <BEARER> <JOB>

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-facade-cancel
```

#### `fabric facade checkpoint`

```text
Usage: fabric facade checkpoint [OPTIONS] --authority <AUTHORITY> --token <TOKEN> <JOB>
Checkpoint a job at its authority

Arguments:
  <JOB>  The job

Options:
      --authority <AUTHORITY>         The authority node; this node's own id is allowed
      --expected-revision <REVISION>  Refuse unless the job is at this revision
      --operation-key <KEY>           The command's key; the same key and arguments again give the same answer
      --token <TOKEN>                 The bearer, 64 lowercase hex characters, as `fabric facade mint` printed it

Global Options: See `fabric --help`

Examples:
  Checkpoint a job at its authority
    fabric facade checkpoint --authority <NODE> --token <BEARER> <JOB>

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-facade-checkpoint
```

#### `fabric facade continue`

```text
Usage: fabric facade continue [OPTIONS] --authority <AUTHORITY> --token <TOKEN> <JOB>
Continue a job at its authority

Arguments:
  <JOB>  The job

Options:
      --allow-fidelity <ALLOW_FIDELITY>
          A fidelity this continuation may achieve; repeatable
      --authority <AUTHORITY>
          The authority node; this node's own id is allowed
      --expected-revision <REVISION>
          Refuse unless the job is at this revision
      --operation-key <KEY>
          The command's key; the same key and arguments again give the same answer
      --pin <PIN>
          The one node the new attempt may run on
      --token <TOKEN>
          The bearer, 64 lowercase hex characters, as `fabric facade mint` printed it

Global Options: See `fabric --help`

Examples:
  Continue a job on a named node
    fabric facade continue --authority <NODE> --token <BEARER> <JOB> --pin <NODE>

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-facade-continue
```

### `fabric gateway`

```text
Usage: fabric gateway [OPTIONS] --authority <AUTHORITY> --cert <CERT> --key <KEY>
Serve the scoped job facade over HTTPS for one authority

Options:
      --authority <AUTHORITY>  The only authority that receives facade calls through this listener
      --cert <CERT>            PEM certificate chain, with the server certificate first
      --key <KEY>              PEM private key matching the certificate
      --listen <LISTEN>        TLS listener address. Set a non-loopback address to accept remote clients [default: 127.0.0.1:8443]

Global Options: See `fabric --help`

Examples:
  Serve the delegated facade on loopback
    fabric gateway --authority <NODE> --cert <PATH> --key <PATH>

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-gateway
```

### `fabric inspect`

```text
Usage: fabric inspect [OPTIONS] <JOB>
Read a managed job's whole state, or one attempt's, from its authority

Arguments:
  <JOB>  The managed job

Options:
      --attempt <ATTEMPT>  Narrow the attempts, generations, evidence, provider operations and last report to this attempt of the job
      --timings            Show authority timing intervals only, omitting goals, keys and evidence contents

Global Options: See `fabric --help`

Examples:
  Read a managed job's whole state as JSON
    fabric inspect <JOB> --json

  Read one attempt of the job
    fabric inspect <JOB> --attempt <ATTEMPT> --json

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-inspect
```

### `fabric audit`

```text
Usage: fabric audit <COMMAND>
Export the authority's journal for an audit, as JSON lines

Commands:
  export  Export the journal's operations, events, evidence and provider operations as JSON lines, oldest first; `--json` wraps them as `{"records":[...]}`

Global Options: See `fabric --help`

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-audit
```

#### `fabric audit export`

```text
Usage: fabric audit export [OPTIONS]
Export the journal's operations, events, evidence and provider operations as JSON lines, oldest first; `--json` wraps them as `{"records":[...]}`

Options:
      --since <TIME>  The window's start, inclusive: an RFC 3339 time, or a date, which is that day's midnight UTC
      --until <TIME>  The window's end, exclusive: an RFC 3339 time, or a date, which is that day's midnight UTC, so the day itself is left out

Global Options: See `fabric --help`

Examples:
  Export one week of the journal as JSON lines
    fabric audit export --since 2026-11-01 --until 2026-11-08

  Export everything as one JSON document
    fabric audit export --json

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-audit-export
```

### `fabric skills`

```text
Usage: fabric skills <COMMAND>
Tell coding agents about Fabric: write or remove a skill they read

Commands:
  add  Write the Fabric skill where Claude Code, Codex and Cursor read skills
  rm   Remove the Fabric skill. A file you wrote or edited stays [alias: remove]

Global Options: See `fabric --help`

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-skills
```

#### `fabric skills add`

```text
Usage: fabric skills add [OPTIONS]
Write the Fabric skill where Claude Code, Codex and Cursor read skills

Options:
      --plan  Print the skill and where it would go. Nothing is written

Global Options: See `fabric --help`

Examples:
  Read the skill before adding it
    fabric skills add --plan

  Add it for this user
    fabric skills add

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-skills-add
```

#### `fabric skills rm`

```text
Usage: fabric skills rm
Remove the Fabric skill. A file you wrote or edited stays



Global Options: See `fabric --help`

Examples:
  Remove what Fabric wrote
    fabric skills rm

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-skills-rm
```

### `fabric help`

```text
Usage: fabric help [COMMAND]...
Print the help of a command

Arguments:
  [COMMAND]...  The command, such as `job move`

Global Options: See `fabric --help`

Examples:
  Print the help of a command
    fabric help job move

Learn more: https://github.com/EfeDurmaz16/fabric/blob/main/docs/reference/cli.md#fabric-help
```

