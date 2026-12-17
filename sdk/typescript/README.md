# Fabric job client

[Run trusted checks in batches](../../examples/harness-agent/ABLATION.md) with a resident ACP handler, shared leases and optional duration estimates.

[Place HarnessAgent v2 sessions](../../examples/harness-agent/PLACEMENT.md) with the optional `@fabric-jobs/client/harness` export. This in-process resolver does not require a daemon. The [daemon resolver](../../examples/harness-agent/DAEMON.md) delegates placement to a running Fabric authority.

[Run your first job over HTTPS](https://github.com/EfeDurmaz16/fabric/blob/3c7c776d/examples/first-https-job/README.md) builds this package, installs it in a fresh Node project and reads a completed turn from the gateway.

Once the first release is on npm, run `npm install @fabric-jobs/client` in
your Node.js 22+ project. For a source checkout, see the tarball steps below.

Agents can use six managed-job methods over HTTPS with a scoped facade token.
The gateway selects the authority. Use its printed endpoint and a token minted
for the agent's jobs and operations.

```js
import { FabricJobs, JobId } from "@fabric-jobs/client";

const { FABRIC_ENDPOINT: endpoint, FABRIC_TOKEN: token } = process.env;
if (!endpoint || !token) throw new Error("Set FABRIC_ENDPOINT and FABRIC_TOKEN");
const jobs = new FabricJobs({ endpoint, token });
const { job } = await jobs.inspect(JobId.parse(process.argv[2]));
console.log(JSON.stringify({ job: job.job, state: job.state }));
```

For a private certificate authority, pass its PEM as `ca`. The default uses
Node's trusted roots. `timeoutMs` sets the total request deadline (35 seconds
by default). `GatewayError.reason` distinguishes HTTP status, transport, timeout,
and content-type errors. Read `status` for an HTTP failure. The client sends
one request and checks the certificate and hostname before sending the bearer.

A trusted Node.js 22+ backend can also connect to a local Fabric node's private
socket. The application holding the socket has the local OS user's privileges.

To try a checkout, run `bun install --frozen-lockfile` and `npm pack` in this
directory. Install the resulting `fabric-jobs-client-0.1.0.tgz` from your own
Node project using `npm install /absolute/path/to/fabric-jobs-client-0.1.0.tgz`.

```js
import { FabricJobs, JobId, NodeId } from "@fabric-jobs/client";

export async function observe({ socketPath, authority, token, jobId, cursor }) {
  const jobs = new FabricJobs({ socketPath, authority: NodeId.parse(authority), token });
  const job = JobId.parse(jobId);
  const inspection = await jobs.inspect(job);
  const page = await jobs.watch(job, { after: cursor, waitMs: 1000 });
  return { inspection, events: page.events, cursor: page.next, lagged: page.lagged, closed: page.closed };
}
```

Start with a null cursor. Apply a page and persist its `next` cursor together.
A reconnect reads from the saved cursor. Read again from the returned cursor
when `lagged` is true. A watch can return an empty page. Stop when `closed` is set.

| Method | Result |
| --- | --- |
| `jobs.submit(spec, { key })` | A job ID, operation ID, revision and replay flag |
| `jobs.inspect(job)` | The authority's state for the managed job |
| `jobs.watch(job, { after, waitMs })` | A bounded page of events and its next cursor |
| `jobs.checkpoint(job, { key, expectedRevision })` | Acceptance of the checkpoint request |
| `jobs.move(job, { key, pin, fidelity, expectedRevision })` | Acceptance of a facade continue request |
| `jobs.cancel(job, { key, reason, expectedRevision })` | Acceptance of cancellation for the job or an optional task |

Create an operation key with `newOperationKey()` and save it with the command
before the first send. Retry an uncertain call using that key and the original
inputs. Checkpoints and moves can keep running after acceptance. Inspect the
outcome, or follow the watch. A `FacadeRefusal` carries the stable
`refusal.code` and `refusal.reason`, plus `refusal.current_revision` for a
revision mismatch. Counters travel as decimal strings.

The lower-level `FabricClient` exposes node-owner administration and raw
`facadeCall` for existing callers. See the [facade wire contract](https://github.com/EfeDurmaz16/fabric/blob/main/docs/facade-protocol.md).

## Admit several jobs on the local owner socket

Use `FabricClient.managedSubmitGroup` for 1 to 100 jobs whose snapshots are
already on the node. Keep the request within 1 MiB and save each operation
key before sending. If the connection drops, retry with the same keys and
payloads. The daemon commits the admissions together and returns job IDs
in request order. Execution happens separately after admission.

```js
import { FabricClient, OperationKey, SnapshotId } from "@fabric-jobs/client";

const client = new FabricClient({ socketPath });
const { jobs } = await client.managedSubmitGroup(
  ["Add tests", "Document usage"].map((goal, i) => ({
    operation_key: OperationKey.parse(savedKeys[i]),
    goal,
    harness: { kind: "codex" },
    acceptance: [],
    snapshot: SnapshotId.parse(snapshot),
  })),
);
```

If an older daemon omits `managed_submit_group` from its welcome, the SDK
raises `UnsupportedError` before sending any jobs. It never splits the group
into individual submissions.

## Follow a job across reconnects

```js
import { followProgress } from "@fabric-jobs/client";

for await (const update of followProgress(jobs, job, { cursor: savedCursor })) {
  await saveTogether(update.kind, update.elapsedMs, update.cursor);
}
```

Start with a null cursor. After a disconnect, reconnect with the last cursor
stored alongside the displayed milestone. The iterator reads one watch page
at a time and filters out stale attempts. It stops after `succeeded`, `failed` or
`cancelled` and surfaces transport errors and revoked watches. Pass an
AbortSignal as `signal` to stop between reads or events. An outstanding long
poll may still finish.

`succeeded` and `failed` report the exit of the primary's live attempt. The
authority keeps the job open after that exit, so a `move` can still start a
new attempt. To follow it, call `followProgress` again with the last cursor:
it reports `assigned` for the new attempt and stops at its exit. With no new
attempt that call waits, one read each second, until the signal aborts it.

`elapsedMs` uses authority timestamps since job creation and is null if the
clock moves behind that timestamp. `first_test_result` means the first recorded
exit of a managed test under the primary attempt, including a failing test.
Receipts can arrive at a checkpoint or shutdown. This does not time a model's
first tool call or infer edits from terminal text.

## Six-method smoke test

Start a disposable Fabric authority and mint a short-lived token for the six
facade operations. Leave the test secret named `FABRIC_SDK_MISSING_TEST_SECRET`
absent on that authority. From the clean consumer project run:

```sh
node node_modules/@fabric-jobs/client/examples/jobs-smoke.mjs "$socket_path" "$authority" < "$bearer_file"
```

The script submits and inspects a parked job, exercises watch, checkpoint and
move, then cancels it. It checks that the checkpoint is refused because the
parked job has no live attempt. The move assertion checks acceptance by the
authority. Store the token file with owner-only permissions.

## Run a fleet from an owner process

The optional `@fabric-jobs/client/fleet` entry point requires a matching
Fabric CLI and local daemon. It invokes the installed CLI without a shell.
Use it from a trusted Node or Bun process at the root of a clean Git
checkout. It has the owner's privileges. Give remote agents the scoped
`FabricJobs` client instead.

```ts
import { fleet } from "@fabric-jobs/client/fleet";

const owner = fleet({ cwd: process.cwd() });
const plan = await owner.plan("Update the parser and its public example", {
  agents: 2, model: "your-installed-model",
});
console.log(plan.goals, plan.scope, plan.files, plan.digest);
```

Planning calls local Codex and may incur model charges. Review the goal
order, files and model before submitting. A plan alone starts no workers.
For optional Capsule capacity, configure the authority first. Set a private
`fabric-scope.json` inside the Git directory (`git rev-parse --absolute-git-dir`)
with exact tracked paths per goal, for example
`{"goals":[["src/parser.ts"],["examples/parser.ts"]]}`. Use mode 0600.
After checking that goal 2 may leave your pool and safely restart, call
`owner.route(plan.digest, { primary, eligibleGoals: [2], replaySafe: true })`
with a configured worker ID or omit `primary` to use the only overflow
worker in the pool. Goal numbers start at 1. Inspect the returned
scope and approve the **new** digest for up to one paid start. Approving
the original digest keeps ordinary placement.

[The example](examples/fleet.mjs) takes one explicit action per invocation.
Build the SDK first. Point `EXAMPLE` at the absolute path of that file and
run these steps individually from your project.

```sh
node "$EXAMPLE" plan "Update the parser and its public example"
node "$EXAMPLE" run "$PLAN_DIGEST"
node "$EXAMPLE" inspect "$BATCH"
node "$EXAMPLE" preview "$BATCH" "$JOB_1" "$JOB_2"
node "$EXAMPLE" verify "$BATCH" "$PREVIEW_DIGEST" "$JOB_1" "$JOB_2"
node "$EXAMPLE" apply "$BATCH" "$VERIFIED_DIGEST" "$JOB_1" "$JOB_2"
```

Inspect until both jobs succeed. Review the patch and the owner script
`fabric-verify` in the Git directory before verification. It runs as your
user with host access, even though the checkout is temporary. Without this
script, omit verification and pass the preview digest to apply. Applying
edits the checkout without committing. A missing reply does not prove
nothing happened. Repeat the same run approval to reconnect and inspect
the checkout before retrying an edit. `FleetError.code` carries the exit
code or system error when available.
