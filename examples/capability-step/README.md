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
