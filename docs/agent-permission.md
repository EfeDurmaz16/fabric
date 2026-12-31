# Decide one managed ACP request

Set `FABRIC_ACP_APPROVAL=1` in the environment of both the authority
and runner daemons before starting them. Leave it unset to keep the
default denial policy. This applies to managed ACP attempts. The owner
CLI uses the authority’s normal local control socket and state directory.

## Review before answering

A batch watcher prints the category and an inspection command when a new
request arrives. On the authority, read the current primary attempt.

```sh
fabric managed inspect "$JOB" --json
```

In `.job.job.attempts`, find the running primary attempt with
`activity.state` equal to `waiting_for_permission`. Take `ATTEMPT` and
`GENERATION` from that attempt and `REQUEST` from
`activity.permission.request`. Each request gets a fresh random ID.

**The tool category alone cannot tell you what will run.** The
permission contains a category and ID only. Verify the exact action and
target through a trusted view of the agent before allowing it. If you
cannot verify the action, deny it.

```sh
fabric managed permission "$JOB" --attempt "$ATTEMPT" \
  --generation "$GENERATION" --request "$REQUEST" --deny
```

For a reviewed action, use `--allow-once` in place of `--deny`.
The adapter can select only a one-time allow option. It never selects
a permanent allow option.

## Delivery and trust

The CLI inspects again and checks the job, running primary attempt,
generation and outstanding request. The first decision wins. The CLI
prints the request ID on success. With `--json`, it returns the choice
in `permission.decision` and sets `outcome` to `recorded`. This confirms
only that the owner recorded a choice. Check the next inspection for
progress.

The runner sends a heartbeat when the request opens, and one every
200 ms until it is answered. When the authority gives no live verdict,
the runner waits for its next regular heartbeat. The authority can
return the decision on a live grant heartbeat for up to 60 seconds
after recording it. A retry can deliver the same answer
to the same pending request. The runner consumes one answer and stops
waiting after 115 seconds from the request. A cancelled, timed-out or
replaced request cannot transfer its approval to another request.
If a write fails or the answer is lost, inspect again. An existing
decision file cannot be overwritten by a second command.

Keep the authority on an account trusted by the owner, separate from
untrusted workers. Decisions stay under `$FABRIC_HOME/agent-decisions`
(default `~/.fabric/agent-decisions`), outside job workspaces. Each
owner-only file contains a digest binding the grant and request ID,
the category, the decision and the issue time. Expired files remain
on disk and cannot authorize a request. Processes with the authority’s
OS identity can write its state. A local worker running under that
identity shares the owner's trust boundary.
