# Request one capability from a parent job

An operator maps the public fixture capability `fixture-echo` to a trusted
Fabric node with the bundled ACP fake agent installed. A caller can send one
of two public strings to a separate managed job on that node. The child gets
an empty workspace and a new harness session. Only a successful attempt
receipt comes back through this example. The parent receives no commands.

Copy `run.mjs` into an application with the built
`@fabric-jobs/client` package installed. Start and pair fixture workers as
in [first placement](../first-placement/README.md). Supply an existing parent
job ID, the authority socket and node ID, and the worker ID from the
operator's inventory. The worker must already have access to its fixture
executable. The bearer needs inspect and submit. Use a disposable authority:
the facade requires submit grants to span jobs. The operator can restrict
the grant to the selected worker.

```sh
jq -n --arg parent "$parent" '{parent:$parent,capability:"fixture-echo",input:"blue jay",output:"status-only"}' > request.json
node run.mjs "$FABRIC_HOME/fabric.sock" "$authority" "$worker" request.json < grant.token
```

The child goal contains the exact fixture and its SHA-256 digest. The operation
key binds that goal, the parent ID, the worker and the output policy. Repeating
the same request on the same authority observes the same child. The client
checks the journaled goal, harness, placement and successful primary attempt
before returning IDs, input digest and status. A parked request with no eligible
worker produces an error. A polling timeout can be retried.

This example provides application-level correlation between two managed jobs.
The fixture demonstrates a real remote ACP turn. It does not attest to iOS
test execution, hardware identity, or output confinement inside the worker.
The caller receives only the allowlisted receipt fields. The authority and
worker can retain logs and intent. Requests for other data, capabilities or
restrictions are refused before submission.

Run the request and receipt tests with Node 22 or later:

```sh
node --test examples/capability-step/*.test.mjs
```

## Choose from an operator-approved pool

On Node 22.13 or later, copy both `run.mjs` and `pool.mjs` into the
application. Supply an operator-owned inventory and a persistent SQLite
path in a private directory shared by every invocation for that authority.
Keep these paths outside caller control. Grant the app submit access only
to the approved nodes. Callers send the same request JSON as before.

```sh
node run.mjs "$FABRIC_HOME/fabric.sock" "$authority" --pool inventory.json bindings.sqlite request.json < grant.token
```

The operator writes the snapshot after verifying each node's identity and
fixture executable. `observedAtMs` is the time of those observations, not
the time the file is copied. Node IDs below are placeholders.

```json
{"authority":"<authority node ID>","capability":"fixture-echo","observedAtMs":0,"workers":["<node A ID>","<node B ID>"]}
```

The wrapper accepts observations less than 60 seconds old and refuses future
timestamps. It uses a stable hash of the authority and request to distribute
different requests among the canonically sorted node IDs. A SQLite write
transaction binds the chosen node and the full set before submit. Concurrent
callers, process restarts and lost replies reuse the same pin and operation
key. A fresh snapshot may reorder the same set. Changing the set blocks that
request, including on retry. Keep the binding database across inventory
changes. Switching between explicit and pooled modes for the same logical
step can choose another pin and create another job.

The inventory is an operator assertion, not a reservation or a live load
measurement. Fabric checks current eligibility when placing the pinned job.
The wrapper never retries another node when the chosen one is unavailable.
A grant may list several nodes, but unpinned submit on such a grant is
refused with `scope/resource`. Native pool scheduling would require a
set-valued policy enforced during placement and recovery.

See the [request-to-resource mapping](../../crates/fabric-client/src/facade.rs),
[resource scope check](../../crates/fabric-core/src/managed/facade.rs) and
[placement planner](../../crates/fabricd/src/placement.rs).

## Deliver a receipt to an owner-approved destination

Use `deliver.mjs` and `run.mjs` when a caller may request a named destination.
The operator configures one route before serving requests. The trusted route,
outbox, bearer and authority connection belong to the application. The caller
controls only the request body. Do not expose the SDK connection or accept a
route file or destination path from the caller.

An example route with placeholder IDs:

```json
{
  "authority": "<authority node ID>",
  "parent": "<existing parent job ID>",
  "worker": "<approved fixture runner node ID>",
  "capability": "fixture-echo",
  "input": "blue jay",
  "destination": "team-receipts",
  "outbox": "/absolute/path/to/private/receipts"
}
```

Create the outbox on a local filesystem supporting hard links, in a private
application directory writable only by the service account. Keep that path
stable for the destination. The request has the usual fields plus a logical
destination:

```json
{
  "parent": "<existing parent job ID>",
  "capability": "fixture-echo",
  "input": "blue jay",
  "output": "status-only",
  "destination": "team-receipts"
}
```

```sh
node deliver.mjs "$FABRIC_HOME/fabric.sock" "$authority" owner-route.json request.json < grant.token
```

The service checks the route before making any Fabric request. The child uses
an empty workspace and an operation key that also covers the destination. To
deliver a receipt, the authority must record a successful attempt and an
accepted running observation for the current generation on the approved
worker. The caller gets a delivery acknowledgement. The destination gets only
the input digest, job and attempt IDs, generation, running observation
sequence, authority, worker, capability and status. No child output text,
parent goal or workspace is included. Repeating the same request observes the
same child and one complete outbox record. A different file at that identity
stops delivery and stays in place.

This boundary covers this application adapter. Fabric's authority and worker
may retain their own logs, and an independently authorized caller with direct
access to a facade, host or raw artifact API still has that access. Keep
provider and model credentials outside this fixture; it does not apply an
egress firewall to the runner.

To exercise the route against two disposable paired Fabric daemons and the
bundled ACP fixture, build the SDK and then run:

```sh
(cd sdk/typescript && bun install --frozen-lockfile && bun run build)
cargo build --locked -p fabric --features fixtures --bin fabric --bin fabric-fake-agent
bash examples/capability-step/live.sh
```
