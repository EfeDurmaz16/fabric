# Recover a Pi workspace after runner loss

This opt-in test uses Fabric on branch `codex/pi-durable` and a built
`@capsule-sdk/pi-durable` workspace from the matching Capsule branch. Run it
from the Fabric root on macOS or Linux with Node 22.19+, pnpm, Rust and a
local Docker engine. The package checkout supplies Pi Durable, Chord and
Pi AI 1.10.0. No model credentials or cloud account are needed.

```sh
capsule=../capsule
pnpm --dir "$capsule" install --frozen-lockfile
pnpm --dir "$capsule" --filter '@capsule-sdk/pi-durable...' run build
cargo build --locked -p fabric
image=node@sha256:be979e5523c76fa4d5ca4ebd3099078f220aa47ec39c48ad5b5df9314debd6eb
docker pull "$image"
node examples/pi-durable/run.mjs "$capsule/packages/pi-durable" "$image"
```

Set `FABRIC_BIN` if your build uses a different target directory. The driver
prints a JSON record after checking the journal, workspace and cleanup.

1. An authority places a managed job on the first eligible runner over
   TCP/TLS. A single-purpose ACP worker opens a Pi Harness with SQLite,
   appends one random line inside Docker and commits its digest to Pi.
2. The worker closes its Docker stream before Fabric takes the checkpoint.
   A live `docker exec` child would block capture. The job directory holds
   only a proof with the digest and IDs. The authority acknowledges the
   checkpoint before the driver pairs a second runner.
3. The first worker opens the workspace again. The driver checks another
   lease is refused, then kills the runner and triggers SIGKILL in its ACP
   process. Fabric marks the attempt unavailable, supersedes it and places
   generation two from the acknowledged cut automatically.
4. The second worker reads the restored proof, reopens Pi and the sandbox,
   and compares the conversation, entry, container and one-line file. A
   missing proof cannot trigger another append. Cleanup removes the owned
   sandbox and checks that Docker no longer lists it.

All three daemons have independent homes and identities on one host. Both
runners trust the same local SQLite directory and Docker engine. Fabric
moves the proof, while Capsule and Pi retain their own data outside the job.
This covers process loss with a surviving host. It does not establish
machine-loss recovery, partition fencing across hosts, arbitrary ACP prompt
execution or exactly-once effects. The driver leaves local state in its
private temporary directory if sandbox cleanup fails.

For a second host-side example, run the [checkpoint bridge](bridge/README.md).
It passes an application receipt between independent runners and gates the
restore callback on an acknowledged checkpoint and a superseding grant.
The smoke test uses a synthetic receipt with no cloud credentials.
