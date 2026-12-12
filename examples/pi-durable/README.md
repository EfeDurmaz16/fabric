# Recover a Pi workspace after runner loss

Run a real Pi workspace in Docker, kill its first runner and verify the
replacement reads the same file and Pi entry. No model login or cloud
account is required. To try Fabric without Docker or Capsule, use the
[local bridge smoke test](bridge/README.md#run-the-local-example) instead.

Start in the Fabric root on macOS or Linux with Git, Node 22.19 or newer,
pnpm 10.32.1, Rust and a running local Docker engine. The commands below
create a separate Capsule checkout and use its locked Pi dependencies.
Use a fresh checkout directory to avoid switching your existing Capsule branch.

```sh
capsule=$(mktemp -d)
git clone --no-checkout https://github.com/EfeDurmaz16/capsule.git "$capsule"
git -C "$capsule" switch --detach 49fd1838abafb0e2c477f112dffb10485509f6bf
pnpm --dir "$capsule" install --frozen-lockfile
pnpm --dir "$capsule" --filter '@capsule-sdk/pi-durable...' run build
cargo build --locked -p fabric
docker pull node@sha256:be979e5523c76fa4d5ca4ebd3099078f220aa47ec39c48ad5b5df9314debd6eb
node examples/pi-durable/run.mjs --check "$capsule/packages/pi-durable"
node examples/pi-durable/run.mjs "$capsule/packages/pi-durable"
```

Set `FABRIC_BIN` if your build uses a different target directory. The
`--check` command checks dependencies, the executable, the local engine
and the pinned image without starting a job or container. Use only a
trusted checkout since this imports its built JavaScript. An optional
second argument overrides the default image with a digest pinned image.

The final command prints JSON. Look for `samePiEntry`, `sameContainer`,
`concurrentLeaseRefused` and `cleaned` all set to `true`. The temporary
Capsule checkout remains available for another run.

## What the driver verifies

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
