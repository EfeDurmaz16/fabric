# ACP activity and approvals

Fabric starts an ACP process with its usual held launch. The managed driver
publishes the session after release, reports structural activity while the
prompt runs and sends one final turn report. The activity feed is advisory.
Only the existing grant and permission paths can authorize work.

## Wire compatibility

The default remains [ACP v1](https://agentclientprotocol.com/protocol/v1/prompt-turn).
The client advertises plan and [subagent](https://agentclientprotocol.com/protocol/v1/subagents)
updates. File and terminal execution on the client remain disabled. The
driver prefers resume without history, falls back to load where supported,
and drains replay before collecting a new answer. The v1 prompt response
carries the stop reason.

The managed runner offers v2 when launched with `FABRIC_ACP_V2=1`.
Library callers opt in with `AcpHarness::with_v2_preview()`. The target is
the v2 beta 7 preview, a subset of the protocol that can change.

- [Initialization](https://agentclientprotocol.com/protocol/v2/initialization)
  offers version 2 with `capabilities` and `info`. Fabric requires a session
  capability. If the agent selects 1, Fabric initializes again with the v1
  fields before opening a session. A protocol error ends setup.
- [Session setup](https://agentclientprotocol.com/protocol/v2/session-setup)
  uses `session/resume`. A raw client's `load_session` requests history
  from the start. The raw update stream includes `replay_complete`. The
  successful response bounds replay. Normal managed resume omits history.
  Resume requires a current snapshot. Fabric declines to submit a new
  prompt to a busy or unobservable session. It does not steer existing work.
- [Prompt lifecycle](https://agentclientprotocol.com/protocol/v2/prompt-lifecycle)
  requires a successful response with a message ID and a foreground
  transition from running or requires-action to idle. Either the response
  or the final snapshot can arrive first. Initial idle, loss of visibility,
  a child's idle and background changes alone cannot complete a turn.
  Only `end_turn` reports success. Cancellation, refusal, limits and errors
  fail the turn. An absent or unfamiliar reason reports an unknown outcome.
  Fabric never resubmits a prompt automatically.
- The managed answer includes only root agent text. Full messages replace
  earlier chunks for the same message ID. The preview index tracks up to
  256 messages and a 16 MiB text budget. The raw transcript queue retains
  at most 1,024 updates or 16 MiB. Its drop counter is separate from progress.
  Completion observes snapshots before that queue can discard them.

## Activity and privacy

`TurnEvent::Activity` carries a fixed kind and state, optional 128-bit
BLAKE3 digest identifiers, [plan](https://agentclientprotocol.com/protocol/v2/agent-plan)
counts and an optional background count. No tool arguments, output, labels,
paths, reasoning text or plan prose enter these events. Digests permit
correlation and do not anonymize guessable IDs. Raw session updates and
the final answer are separate data and may contain sensitive information.

The driver tracks up to 32 [child sessions](https://agentclientprotocol.com/protocol/v2/subagents).
A child must be announced under a known parent. An announcement cannot
replace a parent or turn the root into a descendant. Direct children omit
the parent digest. The 128-slot feed reserves space for the final report.
Slow readers can miss intermediate progress. No activity is inferred from
silence.

## Permission boundary

The default policy denies. The managed runner enables interactive decisions
with `FABRIC_ACP_APPROVAL=1`. Library callers can install
`AcpHarness::with_approval_handler`. It takes precedence over a fixed policy.
The handler receives a validated session routing key, a hashed tool ID and
an allowlisted category. The category is supplied by the agent and cannot
prove what a command will do. Verify the action through a trusted channel
before allowing it.

Only a live, recognized tool request with an unambiguous
[allow-once option](https://agentclientprotocol.com/protocol/v2/tool-calls)
can receive a grant. The transport allows at most eight pending callbacks
and waits at most 120 seconds. The managed broker can impose tighter limits.
A rejection, timeout, stale turn, cancellation or missing grant option cannot
authorize a tool. Request cancellation dismisses the corresponding callback.
The reader keeps processing protocol messages while a decision is pending.
These permissions govern requests the agent chooses to send. They provide
no operating-system isolation.

## Offline checks

Run `cargo test -p fabric-harness --lib acp::` and
`cargo test -p fabric-harness --test acp_roundtrip`. The preview fixtures
exercise real stdio with local scripts. They establish wire behavior for
those scenarios only. They do not certify a third-party v2 implementation.
