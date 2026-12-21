# Resume a Hermes conversation on a new provider

Run from examples/hermes after the [stock and SDK setup](README.md).
Use a separate synthetic board only. This exercise moves a complete
single-session SQLite backup and one code file. It does not copy the user's
Hermes home, Kanban database, environment, model tokens, or a running process.

1. A local Hermes dispatcher assigns one card to a supervisor. Fabric's
   runRecoverable holds two attempt IDs under that job.
2. A real AIAgent in E2B receives a random receipt, fixes add and persists
   the user and assistant messages. The guest validates the model response
   and applies it under a fixed file policy. Shell tools are disabled.
3. The host verifies a Capsule manifest and saves the compressed checkpoint
   through Fabric. The release hook must observe a provider 404 before the
   resolver can allocate Daytona. This is planned replacement after save.
4. The target starts with no receipt file. It opens the same session ID,
   reads its two messages, and asks Sol to recall the receipt and implement
   twice. The controller checks that the second user prompt omits the receipt.
   The guest validates the recalled value, checks four saved messages and
   runs both functions. The same Kanban run must still own the card.

Both guests have outbound networking disabled. Their loopback bridge accepts
one text completion. The host transfers it over sandbox file APIs, checks
the claim and uses only the local ChatGPT Codex subscription with GPT 6.2 Sol.
The model runs remotely at the provider. Hermes runs inside the sandboxes.
The host sees the synthetic messages and checkpoint in memory. No durable
host crash recovery, arbitrary tool replay or in-flight stream resume is tested.

```sh
export CAPSULE_CORE=/absolute/path/to/capsule/packages/core/dist/index.js
bash build-linux.sh ../../../hermes-stock
# Set HERMES_BUNDLE to the archive printed above.
export HERMES_BUNDLE=/absolute/path/to/hermes.tar.gz
"$PY" session.py
# One live pair only after confirming credits and setting the provider variables.
PI_FREE_CONFIRMED=yes HERMES_PAIR=live "$PY" session.py
```

Both commands use live model calls. The first uses two disposable local
directories. The second requests one E2B and one Daytona machine, capped at
ten minutes each. A failure must be investigated before a new invocation.
The first [live pilot](session-pilot.jsonl) stopped during Daytona extraction.
macOS metadata warnings were mixed with stdout. The revised build excludes
extended attributes and checks the extracted interpreter before execution.

## Successful live rerun

[Raw events](session-live.jsonl) show one Kanban card, one run and one
Hermes session. E2B saved two messages and a 26,673 byte checkpoint.
After E2B returned 404, Daytona restored the workspace and SQLite backup
in 7.114 s. The second Sol turn recalled the random receipt without it
appearing in the follow-up prompt. Four messages were persisted 20.497 s
after confirmed deletion. The target passed add and twice checks, returned
404 after cleanup, and the board marked the card done.

The Fabric supervisor took 70.080 s including runtime setup, both model
calls and cleanup. This is one successful rerun after the extraction
failure, not a latency distribution. The model calls used the ChatGPT
Codex session via the local relay. No live process memory was transferred.
