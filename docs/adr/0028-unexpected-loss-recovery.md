# ADR 0028: Capability-gated unexpected-loss recovery

Status: proposed, 2026-11-02; implemented 2026-11-03 on the M4 base and 2026-11-09 on `main` with the M5 launch path, where the five scenarios run for real.

Where the code stands is docs/managed-jobs.md, "As built on the merged tree (M6)", and the proof is docs/evidence/m6. Every selection below was selected by the implementation agent on 2026-11-02 under Efe's delegation of 2026-11-02 ("kararları sen verebilirsin"), and the 2026-11-09 amendments under the same delegation. None was approved by Efe; he can veto any of them at the PR.

Adopts the M6 row of the roadmap ("Capability-gated unexpected-loss recovery") and the parts of the external drafts P02 ("Independent authority and fencing", 2026-10-25) and P03 ("Managed task lifecycle and checkpoint cut", 2026-10-25) that M5 left open: what makes a checkpoint independent of the runner that made it, which writes the authority fences, and what happens when a runner stops answering. It builds on ADR 0020 (one authority, one generation per grant, a report at an older generation refused), ADR 0022 (the replacement barrier) and the M5 decisions of ADR 0023 to 0027 (task kinds and outcome policies, the checkpoint cut, placement of registered nodes, the facade protocol). The types, the rules and the proof harness are in [docs/managed-jobs.md](../managed-jobs.md), section "Unexpected-loss recovery (M6)".

## Context

After M5 a managed job can be placed on a registered node without naming it and handed over on purpose: the runner drains its tasks, captures a checkpoint, the authority grants the next attempt once the bytes are verified and the old writers are stopped. What M5 does not cover is the runner that stops answering without anyone asking it to: a laptop lid, a dead network, a killed process. Four things are missing for that case:

- A checkpoint the runner captured says nothing about where its bytes are. `Observation::Checkpointed` records a snapshot id; the bytes may exist only in the lost runner's store. P03 names the distinction (local capture is not independent storage acknowledgement) and nothing in the journal records it.
- The generation fences the journal alone. `apply_observation` refuses a report at an older generation, and `provider_begin` refuses an effect from an attempt that is not the current grant, but a bundle published into the authority's store, a record appended to a job ledger and the outcome of a facade command carry no generation and are checked by nothing.
- A runner that stops answering has no state. `Observation::Lost` is a verified stop (replay rule 4: the process group is gone), and the authority's probe can only verify its own host. A silent peer is neither `lost` nor `running`, and the M2 wait rule keeps every new grant behind an attempt that `may_run`, so the job waits forever with no recorded reason.
- There is no policy for what the authority may do on its own. P02 forbids automatic failover without verified termination or enforceable fencing of every covered mutation; it does not say which jobs may opt in once the fencing exists, or what the default is.

## Decision

### A checkpoint is acknowledged only when the authority holds and verified its bytes

A checkpoint has two states that the journal keeps apart. It is captured when the runner published it into its own store and reported `Observation::Captured` (a checkpoint taken while the attempt runs; `Checkpointed` stays the M2 report of an attempt that ended at one). It is acknowledged when the authority node has fetched every manifest and chunk of its bundle chain through the existing store transfer (`fetch_snapshot`, which keeps a chunk only when its bytes hash to the id it asked for and publishes a manifest only after every object it names is on disk, ADR 0014), checked that the published id equals the reported id, checked the cut's digest against the receipts, facts and evidence refs the cut names (ADR 0024), and committed a `CheckpointAcknowledged` event with what it verified. Only an acknowledged checkpoint is a restart point. A captured checkpoint that is never acknowledged is listed as such and restarts nothing.

Amended 2026-11-09, after review: the M5 planned handoff still continues from a cut whose runner stopped there and said so (its target fetches the cut from that runner), but a continue placed once the task's newest attempt was superseded follows this rule like a recover: its start is the newest acknowledged checkpoint of the task, a continue with only a captured cut is refused `NotAcknowledged`, and it is placed as a failover that never chooses the superseded attempt's node (`continue_start`). The verifier fetches only captures the domain may still acknowledge (the job's generation, an attempt not superseded), and stops fetching one whose fetches failed three times for a reason other than an unreachable runner.

The acknowledgement is written to the journal, not to the store: the store's row says the bytes are complete on this node, the journal's event says the authority accepted them as the job's checkpoint under the generation that made them. The two are different claims and the second one is what recovery reads.

### Every covered write carries the grant and is checked against the live grant

A grant token is the triple `(job, attempt, generation)`. The covered write set is exactly four paths, named in the specification and asserted by a test that lists them: a ledger append for a managed job, a bundle publish accepted as the job's checkpoint, a journal operation (every observation, acknowledgement and operation mark an executor reports) and the outcome of a facade command. Each path's entry function takes a grant token and runs one rule, `fence`, before it writes anything: the token's attempt must be the job's live attempt at the token's generation, in status `granted` or `running`, and, when the write comes over the node link, from the node the attempt was granted to. Any other verdict refuses the write, records it (`StaleObservationRefused` for a report, `CoveredWriteRefused` for the other three paths) and changes nothing else.

Amended 2026-11-09, on the merged tree: what has a writer behind the fence is the journal operation (every report a runner sends, the cut among them) and the node link's managed ledger append, fenced before its body is read; no node holds a managed ledger yet, so a live append is refused after the fence. A bundle becomes the job's checkpoint only through the fenced cut report, and no runner writes a facade outcome: the facade's outcomes are the authority's own commands. The claim is narrowed to that until a managed ledger and a runner-written facade outcome exist.

The harness's own files inside the workspace are not covered. A superseded runner that is alive can keep editing its working tree, its git refs and its harness state directory until its executor stops it, and nothing in Fabric prevents that: those bytes reach the job only through a bundle publish, which is covered. The ADR says this plainly so no one reads "fenced" as "the old machine cannot write".

### Loss is an availability observation, never a stop

An executor sends a heartbeat for every live attempt it runs, every 2 s, over the node link. A heartbeat is not a journal write: the authority keeps the last one in memory and writes an event only when the state changes. An attempt whose heartbeat has been missing for 10 s on the authority's monotonic clock (a wall-clock step or a host sleep names nothing overdue) gets `Observation::ResourceUnavailable`, which moves it to `unknown`, the M2 status for "the authority cannot tell". A heartbeat that returns before anything else happened moves it back with `ResourceReachable`, to `running` if its grant succeeded and to `granted` if it was never seen launched, so a grant still waiting for its dispatch is dispatched; so does a covered write from the node the attempt was granted to, which the authority takes as presence before it runs the fence, so a report that arrives before the healing heartbeat is kept. The authority rebuilds its presence from the journal at a restart, so an attempt found `unknown` there comes back the same way. A runner that restarted presents the grants it had taken in a heartbeat marked not running (amended 2026-11-09): it stopped what was left of them, so the presentation is answered with the verdicts and is never presence. Neither observation says the old attempt stopped, and `unknown` still `may_run`, so the M2 wait rule holds unchanged: nothing is granted behind it by `StartAttempt`.

What the heartbeat absence enables is one new command, `Recover`, which supersedes the old grant (`GrantSuperseded`, status `superseded`, which does not `may_run`) and asks for the next attempt from an acknowledged checkpoint. Amended 2026-11-09: the next attempt is placed by the M5 placement as a failover that never chooses the lost node, and granted at the next generation when it is placed, as a continue's is; a failover with no eligible node parks with its exclusions recorded. The old attempt may be alive while this happens. That is safe because of the previous section: every covered write it makes from then on names a generation that is not the job's live grant and is refused, and its executor stops the attempt's process group when it reads a `superseded` verdict. A `Recover` is refused by the M4 replacement barrier like a `StartAttempt`, so a provider effect of the old attempt that may still act blocks it.

`Recover`, and `Supersede` alone, take only an attempt that is `unknown`: a reachable attempt is handed over by the M5 planned handoff and never recovered (`AttemptReachable`). The heartbeat's answer carries the fence verdict of every token it named, so a reachable runner learns within one interval that an attempt of its was superseded and stops it.

The two mechanisms are separate on purpose. Fencing is what keeps the job correct; the heartbeat only decides when the authority is allowed to act.

### Recovery policy per job, default block

`JobPolicy` gains `recovery: RecoveryPolicy`, with two values. `block`, the default, means the authority records the unavailability and waits: the job shows the unavailable attempt, its last heartbeat, its acknowledged checkpoints and its blockers, and an operator issues `Recover` (or `Supersede` without a restart) when they decide to. `restart_from_acknowledged` lets the authority issue `Recover` itself once the attempt has been `unknown` for the threshold (the silence that made it `unknown`, then as long again), and only when every condition holds: the unavailable attempt's own task is of a kind whose outcome policy is cancel-and-restart (build, test) or harness (ADR 0023), judged by that task and never by the job's primary; for harness there is an acknowledged checkpoint of the task; the replacement barrier is clear; M5 placement finds an eligible node, with the unavailable node excluded for this placement. When a condition fails the job falls back to `block` with the failed condition recorded as the reason (`RecoveryBlocked`), never to a weaker restart. Amended 2026-11-09: the recorded reasons are the outcome policy, no acknowledged checkpoint, the replacement barrier, an open cancel of the job or the task (`EffectInFlight`, judged again on the next tick) and, for a refusal the decision did not foresee, the refusal itself; a failover the placement finds no eligible node for is not a recorded block but a parked placement with every exclusion in its decision (`NoEligibleNode` is gone). An `opaque` task is never restarted automatically, and a job whose primary task is opaque cannot be created with `restart_from_acknowledged` (refused at admission, `RecoveryUnsupported`).

Nothing resumes under an old generation. A restart is a new attempt, a new generation, placed by the M5 rules, from the newest acknowledged checkpoint; the fidelity it achieves is recorded as ADR 0024 says.

### The schema change is a version 2 amendment with the previous shape kept as a fixture

The journal gains two event kinds (`checkpoint_acknowledged`, `covered_write_refused`, plus the recovery kinds listed in the specification), which need no DDL, and three projection changes that do: the attempt status `superseded`, the evidence kind `checkpoint_ack`, and two projection columns on `attempts`. Version 2 has never shipped (ADR 0020, ADR 0022), so these amend it in place under the rule Efe set on 2026-10-29. The shape before M6 is kept as `tests/fixtures/v2-pre-m6.sqlite`; `open` refuses it as `DraftSchema`, naming the amendment, and writes nothing, as M4 did for M3's draft. `JobPolicy` gains its field under the codec rule of ADR 0020: a frame of format 1 decodes with `recovery: Block`. Amended 2026-11-08, when M6 merged M5: M5 had added schema version 3 on top of version 2, so the M6 changes became their own migration, version 4, after it, and version 2 is the M4 one again (`v2-pre-m6.sqlite` is gone, `v4.sqlite` is new). `JobPolicy` is M5's struct with `recovery` as its last field, so codec format 2 is amended in place before any release; a version 3 journal holding a format 2 frame is the unreleased M5 build's and is refused as `DraftSchema { version: 3 }` before anything is written. Selected by the implementation agent on 2026-11-08 under Efe's delegation of 2026-11-02.

### Proof is local and real, and says what it is

The acceptance of M6 is a real partition and an old-runner wake. The proof runs two `fabricd` processes on one host with separate state roots, paired through a small userspace relay the test owns, which forwards UDP datagrams and TCP bytes between two loopback ports and can drop everything (pause) and forward again (resume). The runner is the node behind the relay; the authority is the other, and is also the only eligible node for the replacement. Three scenarios: the relay paused with the runner alive; the runner stopped with `SIGSTOP` and woken with `SIGCONT` after the authority has regranted; the runner killed with `SIGKILL` and started again after the regrant. In each the evidence is the event list (unavailable, superseded, granted at the next generation, then the old runner's refused writes), the authority's checkpoint head unchanged by anything the old runner sent after the supersede, and the old runner's process group gone within the stop bound. The evidence note states that this is a two-process partition on one host, not two hosts, and that no firewall or system setting was touched.

### Amendment 2026-12-27: a direct batch restarts from its source

Selected by the implementation agent for the first-use sprint Efe started. He can veto it at the pull request.

A harness job that is lost before its first acknowledged checkpoint had nothing to restart from, so the common case, a laptop that closes during a short edit, always waited for a person. `RecoveryPolicy` gains a third value, `restart_from_source`. It follows every condition above and adds one restart point: the immutable snapshot the job was created from. The newest acknowledged checkpoint still comes first.

- Only a job with a snapshot source can be created with it (`RecoveryUnsupported` otherwise).
- At most 3 restarts from the source. Then the job is blocked and a person decides.
- The grant is taken only when a probe finds another machine that can run the job now. Until then the attempt stays `unknown`, the authority asks again on its ticks, and a machine that returns goes on with its job. If the replacement disappears between that probe and the placement, the recover stays pending and asks again every 10 s, instead of parking. A cancel ends it.
- The lost machine's later reports carry an old generation and are refused, as before. Its process may have run a command with an effect outside the workspace, and the restart can run that command again. The workspace is private, so for a job that only edits files the repeat is harmless.
- `fabric run --goal` asks for it, because those jobs edit a private copy. `--no-restart` turns it off. A batch with a Capsule route keeps `block`, since a restart there could spend money. Manifests and the client API keep the default, `block`.
- The runner is sent `block` in place of the new value, so a runner of an older release still reads the launch. A client or journal reader of an older release does not know `restart_from_source`.

The default stays `block` for every other job, so alternative 4 below stands.

### Amendment 2026-12-27: a usage limit is a reason to leave

Selected by the implementation agent for the first-use sprint. Efe can veto it at the pull request.

A job under `restart_from_source` whose agent met a usage limit (ADR 0026) leaves the machine as if it were lost, because no turn can run there until the limit resets.

- The runner reports the harness receipt as `blocked`, with the agent, the node and the reset time in its reason, and then the failed exit. Before the authority records that exit, it asks the other machines. If one can take the job, the attempt is recorded unavailable and recovered in one step of the authority's thread. The failed exit then carries an old generation and is refused.
- A machine where an attempt of this job already met a limit is never asked again. The journal's receipts say which those are, so a restart of the authority changes nothing. The bound of 3 restarts still holds.
- The agent and the model stay the same.
- If no other machine can take the job, the failure is recorded as before, and the client shows the reason. Every other policy, and a job with a Capsule route, does the same.
- If the other machine disappears between the probe and the placement, the recover waits and asks again every 10 s, as above.

## Alternatives considered

1. Treat a missed heartbeat as a stop and mark the attempt `lost`. Rejected: P02 and ADR 0020 forbid it, and the SIGSTOP scenario shows exactly the runner that comes back and writes.
2. Fence with a lease the runner must renew (a time-bound grant). Rejected for M6: it depends on the two clocks, and a paused process holds a lease it cannot know expired. The generation on every covered write needs no clock.
3. Acknowledge a checkpoint when the runner's store publish succeeded. Rejected: that is local capture, the thing P03 says is not independent storage.
4. Make `restart_from_acknowledged` the default. Rejected: deny by default; the restart moves work on the authority's own initiative, and the operator opts in per job.
5. Cover the harness's workspace writes with a tombstone, as standalone moves do. Rejected for M6: a native tombstone stops the harness's own picker, not a running process; the executor's stop on a `superseded` verdict is the bound, and the workspace bytes stay uncovered and documented as such.
6. Record heartbeats in the journal. Rejected: one fsync every 2 s per attempt for no replay value; only the transitions are history.
7. Migrate the pre-M6 version 2 shape in place instead of refusing it. Rejected because version 2 has no release to migrate from: under the rule of 2026-10-29 an unreleased draft is refused and recreated, never carried. The rebuild itself is not the obstacle; the version 1 to 2 migration already rebuilds the same three tables (SQLite cannot alter a CHECK constraint any other way), and the same statements would migrate the draft losslessly.

## Consequences

- An operator can tell, from the journal alone, which checkpoints the authority holds and which only the runner held.
- A covered write from a runner that lost its grant is refused and recorded, whether the runner knows it lost it or not; the record is made once per attempt, path and verdict while the journal is open, and never for a token that names no attempt of the job, so a peer cannot grow a job's history at wire speed. The write a fence allows runs inside the authority's turn, so nothing commits between the check and the write. The workspace's own files are not covered, and the specification says so.
- A silent runner leaves its job `unknown` with a recorded reason, and under `block` nothing moves until someone decides. Under `restart_from_acknowledged` the authority moves the work itself, only within the conditions above, and records why it did or did not.
- One more command (`Recover`, and `Supersede` as its half), one more policy field, two heartbeat messages on the node link and one more report (`Captured`), two facade commands on the unshipped M5 facade protocol (not built on the M5 base: docs/managed-jobs.md, "On the M5 base (M6)"), a version 2 amendment with its fixture, and a test relay. No new dependency.
- The executor stops an attempt's process group when a covered write or a heartbeat of it is answered `superseded` or `stale`. A runner that is partitioned is never told; its attempt stays `superseded` in the journal and its process keeps running until the partition ends (its next heartbeat or covered write) or the node's own recovery on restart reads the verdict.

## Open questions

- The heartbeat interval and the unavailability threshold are constants in M6 (2 s and 10 s). Whether they become per-job policy waits for a job that needs it.
- Automatic checkpoint cadence while an attempt runs. M6 acknowledges the checkpoints M5 takes (the facade `checkpoint` command and the harness drain); a timer that takes them is a later gate.
- How a superseded runner that is partitioned for a long time is told, other than by its next covered write or its restart.
