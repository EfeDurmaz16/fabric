# Request one capability from a parent job

An operator maps the public fixture capability `fixture-echo` to one trusted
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
node --test examples/capability-step/run.test.mjs
```
