# Check an external ACP harness with Fabric

Use this check when your executable already speaks ACP over stdio and you want
to run it as a Fabric job. Fabric can launch a program from `PATH` under the
existing `acp:<program>` job kind. The check uses a temporary home, a scratch Git
repository, and a Fabric node listening on loopback.

## Run the bundled baseline

Run from the root of the Fabric checkout with Rust, Git, and Python 3.9 or later.

```sh
cargo build --locked -p fabric --features fixtures --bin fabric --bin fabric-fake-agent
PATH="$PWD/target/debug:$PATH" python3 examples/acp-harness/check.py \
  --fabric target/debug/fabric
```

This uses the same `fabric-fake-agent` binary as Fabric's integration tests.
It runs two headless turns, with a `job suspend` and `job resume` between them.
It checks both responses, the same ACP session ID, and the fixture's own state
record for a successful load and both prompts.

## Run against your executable

1. Put an executable on an absolute directory in `PATH`. If your ACP command
   needs a subcommand or fixed flags, put them in a wrapper executable.
   Answer `--version` and keep the ACP stream to newline-delimited JSON-RPC on
   stdout. Send diagnostic output to stderr.
2. Implement ACP v1 initialization, `session/new`, and headless
   `session/prompt`. For continuation, advertise `loadSession: true` and
   implement `session/load` or advertise the resume capability and implement
   `session/resume`. Fabric tries resume first when advertised. Complete
   state writes before reporting the turn finished. See
   [ACP session setup](https://agentclientprotocol.com/protocol/v1/session-setup)
   and [prompt turns](https://agentclientprotocol.com/protocol/v1/prompt-turn).
3. Keep the files for each session under a dedicated directory in the home,
   with a path component matching the session ID or the ID plus an extension.
   Pass the home-relative directory as `--state-dir`. The check writes that
   value to `[acp."<program>"]` in `$FABRIC_HOME/harness.toml`. The agent
   should keep credentials separate from session data. Fabric refuses symlinks,
   credential paths, and opaque state containing recognized secret shapes.
   See [the adapter contract](../../docs/harness-adapters.md#the-contract).

```sh
PATH="/absolute/path/to/agent/bin:$PATH" python3 examples/acp-harness/check.py \
  --fabric target/debug/fabric --agent my-acp --state-dir .my-acp/sessions \
  --first-prompt 'Remember this phrase: amber fox. Reply stored.' \
  --first-answer 'stored' \
  --next-prompt 'What phrase did I ask you to remember? Reply with only that phrase.' \
  --next-answer 'amber fox'
```

Use non-sensitive inputs and supply any test authentication through the
agent's supported setup for a temporary home. Choose a second response marker
that requires the first turn's state. A pass means both turns produced the
expected markers in the same job and reported the same session ID. An agent
that needs tools, permissions, or interactive authentication may need a simpler
test task.

This exercise covers completed-turn continuation on a single local node.
Reconnecting an external job client, restoring after host loss, cancellation,
and a second real workload remain separate checks for an independent
integration. Fabric's existing [ACP round-trip tests](../../crates/fabric-harness/tests/acp_roundtrip.rs)
exercise ACP protocol behavior under synthetic conditions.

## Verify OpenCode's ACP session lifecycle on macOS

With the [OpenCode 1.18.34 release](https://github.com/anomalyco/opencode/releases/tag/v1.18.34)
already installed, run the opt-in test from the Fabric checkout on a host
that permits `/usr/bin/sandbox-exec`:

```sh
FABRIC_TEST_OPENCODE=/absolute/path/to/opencode \
  cargo test --locked -p fabric-harness --test acp_roundtrip \
  installed_opencode_reopens_an_acp_session_after_disconnect -- --ignored
```

Fabric's ACP adapter negotiates v1 with `opencode acp --pure`, creates a
session, closes the connection, waits for OpenCode to exit successfully, and
reopens the same persisted session in a fresh agent process. The test uses a
temporary home and XDG directories, an explicit child environment, and a
loopback-only macOS sandbox. It sends no prompts and needs no provider
credentials. See [OpenCode's ACP transport and session reference](https://opencode.ai/docs/cli/acp/)
and [ACP v1 stdio transport](https://agentclientprotocol.com/protocol/v1/transports).

The same-host reopen uses OpenCode's existing SQLite database. Generic
`acp:<program>` snapshot capture requires paths named for the individual
session, so this check cannot establish continuity after shipping OpenCode's
state to another workspace or host. An in-flight prompt cancellation and
history replay can be checked with Python 3 and the same installed binary:

```sh
FABRIC_TEST_OPENCODE=/absolute/path/to/opencode \
  cargo test --locked -p fabric-harness --test acp_roundtrip \
  installed_opencode_cancels_a_live_turn_and_replays_completed_history -- --ignored
```

This test selects a [local OpenAI-compatible endpoint](https://github.com/anomalyco/opencode/blob/v1.18.34/packages/web/src/content/docs/providers.mdx)
through the provider module bundled with OpenCode. A standard-library HTTP
fixture serves a completed response, then holds the second response open
after sending its first chunk. Fabric waits for that chunk, cancels the active
prompt, and verifies its `cancelled` stop reason before releasing the fixture.
After reconnecting, Fabric requests history and checks for the first prompt
and response. The fixture uses no provider credentials or model inference.
