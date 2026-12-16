# Watch a Fabric batch in Rex

Enable reports in a trusted local Rex shell with Fabric on your normal
`PATH`. Use a running batch ID printed by `fabric run --goal` or
`fabric run --approve` on this machine.

```sh
export FABRIC_REX=1
fabric ps "$BATCH" --watch
```

A direct submission with `--follow` also reports once Fabric has recorded
the local batch and checked each job against the authority. To start a new
job, first review the [snapshot and model cost](start/first-fleet.md).

```sh
fabric run --goal "Shorten the README opening" --follow
```

Reports are off by default. They require an interactive terminal on all
three standard streams. JSON, redirection, CI, `TERM=dumb`,
`--non-interactive`, manifest runs, plain listings and `ps --watch`
without a local batch send no terminal sequences. Reports go to stderr.

## What the pane knows

[OSC 7501](https://www.superlogical.com/rex/docs/build/program-status)
updates one record named `fabric` at the pane root. The first explicit
user wait in batch order wins. Approval, input and sign-in map to
`blocked` with kind `permission`, `question` and `auth` respectively.
A generic action request has no kind. Other live work, including an
upstream dependency wait, shows `working` unless all live foreground
agents report `idle`. With all attempts terminal, failure takes precedence
over cancellation (`idle`), then success (`done`). Success says the
attempts ran successfully. Review and output acceptance remain separate.

For per-job data, read `fabric ps --json` or `fabric ps "$BATCH" --json`.
The optional `outcomes[].activity` describes the latest primary attempt.
An absent observation gives no evidence of activity or completion.

[OSC 7577](https://www.superlogical.com/rex/docs/build/program-resume)
offers exactly four arguments, `fabric`, `ps`, the canonical batch ID
and `--watch`. Restoring the pane opens a new read-only observer. It
cannot submit, retry, approve, accept output or restore an agent process.
The report contains no goals, tool arguments, session text, paths or
environment. The batch ID is visible to the terminal.

Only the default Fabric state directory is eligible for automatic
reconnection. A nonempty `FABRIC_HOME` or a missing or malformed
`OSC7577_TOKEN` leaves status available alone. Rex supplies the token.
Never set, print or forward it. Fabric hashes the report body, a colon
and the token with SHA-256. Rex decides whether to restore.

## Trust only the observer

If the terminal reports `no_rule`, automatic resume needs a
[Rex resume rule](https://www.superlogical.com/rex/docs/customize/resume-rules).
Add the following to a trusted Rex config only if you want this behavior.
Review the binary resolved on your PATH. Check the file with
`rex config check`. Fabric does not edit this file.

```lua
rex.set("resume.trust.fabric", {
  command = { "fabric", "ps", rex.match.id, "--watch" },
})
```

Rex matches an ID token. Fabric checks the actual local batch before
watching. Do not use a wildcard for the executable or subcommand.

## Check a restart

1. Watch a running batch. Save the batch and job IDs. Switch tabs to see
   the status indicator in the unfocused tab.
2. While work is still active, restart Rex with session restore enabled.
   Keep the Fabric daemon running separately and leave the tab open.
3. Verify the restored watcher shows the same jobs. Check the IDs with
   `fabric ps "$BATCH" --json` in another tab. For reports after restart,
   the new shell must also have `FABRIC_REX=1`.
4. Press Ctrl-C to stop watching. The jobs continue and the watcher clears
   its resume record. Normal batch completion also clears the record.
   Terminal loss, SIGHUP and SIGTERM leave the resume hint intact.

## Local verification

On macOS with Codex CLI 0.172.0, two local Codex jobs
ran in parallel from a small Git snapshot. One appended a fruit, the other
a color. Each diff showed the intended edit and the source stayed clean.
A third job was observed in two panes. The desktop server reported
0.1.0-preview.25. The default Rex configuration
selected the record but reported `no_rule`.

With the rule above in a separate Rex server (CLI 1.0.2-preview.2) on a private Unix socket,
a fourth job built a CSV. Restarting just that server started a new
watcher on the original batch while the agent was running. The same job
ID reached success, Rex reported `done` and its resume list was empty.
The Fabric daemon and worker stayed up. This covers terminal reconnection,
not machine recovery or ACP v2 interoperability.
