# Try Fabric on Herdr Network

Send an uncommitted fix to a trusted machine and run its tests there.
The quickstart uses a disposable shopping cart repo. It never sends your
checkout. No Codex account, cloud key or paid worker is needed.

## Two Codex agents with one command

On an Apple Silicon Mac with Xcode Command Line Tools, Python 3.9+ and
Node 22+ with npm, use the Fabric build from this branch. The published
v0.4.0 CLI predates this command.

```sh
fabric demo herdr
```

For the PR preview, download the **native-pair-aarch64-apple-darwin** artifact from
the Release workflow for the reviewed commit. Unzip it in an empty directory. This
is an unsigned development build.

```sh
shasum -a 256 -c fabric-fleet-aarch64-apple-darwin.tar.gz.sha256
tar -xzf fabric-fleet-aarch64-apple-darwin.tar.gz
./fabric-fleet-aarch64-apple-darwin/fabric demo herdr
```

1. Confirm the cost prompt. Press Enter to cancel without downloads.
   Setup downloads pinned tools and builds Herdr Core for both platforms
   in temporary storage. Allow several minutes and at least 8 GB free.
   The build repeats on each run. No existing Herdr network, Rust install,
   Capsule checkout, Codex login or prepared Daytona snapshot is required.
2. Use a Vercel project with AI Gateway credits. If the Vercel CLI is
   already signed in, enter its project name. Otherwise paste a fresh
   project OIDC token at the hidden prompt. Enter a Daytona API key with
   permission to create, inspect and delete EU sandboxes. You can instead
   set `VERCEL_OIDC_TOKEN` and `DAYTONA_API_KEY` before starting.
3. Fabric creates a disposable Git change and two Herdr identities on this
   Mac using Core's test relay. Capsule starts one private Linux sandbox.
   Both Codex processes check the same diff and run read only. Each has
   up to four gateway requests. This uses AI Gateway billing.
4. Look for the Mac diagnosis, Linux assertion, gateway overlap measurement,
   an unchanged original diff and an independent Daytona GET 404. If cleanup
   is interrupted, check the Daytona dashboard for a remaining herdr sandbox.

## Try it with a paired machine

Use Python 3.9+ and Git on both machines. The sender needs curl and a Herdr Core CLI with `hc stream`. Your trusted peer
must allow remote commands. Replace `desk` with its Herdr Network name.

```sh
git clone --depth 1 --branch v0.4.0 https://github.com/EfeDurmaz16/fabric.git
cd fabric
python3 examples/herdr/quickstart.py --os Darwin desk
```

For Linux, use `--os Linux`. List several trusted peers to choose the
least loaded matching peer. Add `--check` to probe without downloading or
uploading. If `hc` is outside PATH, set `FABRIC_SYNC_HC` to its absolute path.

You should see **two expected failures on HEAD**, then **two passing tests**
with the uncommitted fix and a cleanup message. A disconnected peer may
require manual cleanup.

The script downloads Fabric v0.4.0 for Apple Silicon, Intel Mac or Linux
x86_64 GNU (glibc 2.35+). It verifies each archive against its release
SHA256 file and stages the executables in temporary directories. Matching
platforms share one download. No Rust, Cargo or global install is needed.
Set `FABRIC_SYNC_REMOTE` to use a compatible binary already on the peer.
For provenance checks, see the [release guide](../../docs/release.md).

## Reproduce the two Codex reviews

This separate experiment needs a Mac peer on this host, an isolated test
relay and the [Daytona prerequisites](#experimental-codex-review-through-fabric-run).
Check your setup first. Missing settings are listed together. This checks
local files and Mac peer access but does not validate credentials or buy capacity.

```sh
python3 examples/herdr/pair.py desk
```

**Paid run.** Only after the check passes, the following command authorizes
one ephemeral Daytona sandbox and two Codex reviews. It downloads both CLIs and the Linux receiver,
creates a temporary Git project and config, and invokes one `fabric run`.
The Mac looks for a bug and Linux writes a regression assertion. Check for
both answers, an unchanged source diff and a final Daytona 404.

```sh
python3 examples/herdr/pair.py desk --run
```

## Manual setup

1. Pair two trusted machines on Herdr Network. Check that
   `hc stream --on linux -- uname -sm` works, replacing `linux` with your peer.
   A saved SSH machine alone is insufficient. We used
   [Herdr Core 87897769](https://github.com/herdrdev/herdr-core/tree/87897769d249586853732804463d7932d8b5fcde)
   with its pinned Ghostty submodule. Check `hc stream --help` before trying a binary.
2. Build this branch of Fabric on both machines and put the respective
   `fabric-sync` executables on PATH. Both hosts need Git, Python 3.9 or newer
   and standard Unix utilities. The receiving machine needs no checkout of the demo.

```sh
git clone https://github.com/EfeDurmaz16/fabric.git
cd fabric
cargo build --locked -p fabric-sync
export PATH="$PWD/target/debug:$PATH"
```

3. On the laptop, specify the executable on the peer if its PATH differs.
   Run the following from the Fabric repository.

```sh
# Optional: export FABRIC_SYNC_REMOTE=/home/me/fabric/target/debug/fabric-sync
python3 examples/herdr/verify.py linux
```

The script creates a small Git repo with a pricing bug. It stages an extra
test, leaves the fix unstaged and adds an untracked receipt. It sends the
snapshot to a private temporary store, restores it to a fresh directory on
the peer, compares the snapshot ID, HEAD, both diffs and the receipt, and
checks that an untracked dummy `.env` stayed behind. It runs the same tests
against both versions of the implementation **on the peer**. Both assertions
must fail on HEAD and both must pass on the restored fix. It removes the
temporary directory in a finally block and verifies removal. A disconnected
peer may require manual cleanup.

## Use the transport directly

For an inspected, trusted workspace, choose a private remote directory and
a fresh destination. Replace the example paths and test command as needed.

```sh
fabric-sync push herdr://linux/home/me/private/store --name app
hc stream --on linux -- fabric-sync pull /home/me/private/store --name app --tree /home/me/private/run1
hc stream --on linux --cwd /home/me/private/run1 -- cargo test
```

`fabric-sync` starts `hc stream --on linux -- fabric-sync serve /home/me/private/store`.
The receiver validates the objects and manifest before publishing the snapshot.
The peer name selects the machine explicitly. The transport neither chooses
a provider nor provisions a VM. Access follows Herdr's network policy.
`FABRIC_SYNC_HC` can point to a specific local Core executable.

**Inspect your files first.** A real sync includes Git history, stashes,
untracked files and caches. Secret filters do not remove tracked secrets
or guarantee detection. Only use machines you trust. See
[what travels](../../docs/guides/sync-alone.md#what-travels).

## Evidence

[Mac to Daytona Linux](daytona.txt) ran the example above on two machines.
The same two tests failed on the committed implementation and passed with
the uncommitted fix. The push took 1.336 s in this single run, excluding
provisioning, restore and tests. The Linux peer used Git 2.39.5 and Python
3.12.16. The script removed the scratch directory. The sandbox API returned
200 before the test and 404 after deletion.

[Mac to local Debian](run.txt) used an isolated OrbStack guest on the same
physical Mac. Both runs produced the same patch digest.

Both setups used two Herdr Core processes and the upstream
[test relay](https://github.com/herdrdev/herdr-core/blob/87897769d249586853732804463d7932d8b5fcde/crates/herdr-core/tests/network/self_hosted.rs).
The receiver could not initiate commands on the Mac. For Daytona, an
authenticated PTY carried the private relay traffic with public access and
outbound networking disabled. Fabric used `hc stream` for the snapshot.
The example assumes an already paired network and does not provision
machines or test hosted Herdr Cloud.

The cloud test driver initially timed out waiting for the local relay.
It retried on the same sandbox. After verification, the temporary tunnel
logged a refused reconnect as the relay shut down. The example exited
with status 0 before the sandbox was deleted.

## Choose a peer for the verification job

Run from the repository root with a list of trusted, paired machines.
The example checks membership, queries each peer over Herdr, filters by
operating system and chooses the lowest one minute load per logical CPU.

```sh
python3 examples/herdr/route.py Linux desk buildbox
(cd examples/herdr && python3 -m unittest test_route)
```

This example runs the disposable test above, not an agent session.
The CLI never buys capacity. An embedding driver can pass a scoped
`provision` callback to `route.run`. Only a confirmed Linux mismatch
calls it once. Missing members and failed probes abort. The callback
returns the newly paired peer name and environment. The driver owns
credentials, enrollment, lifetime and cleanup. The router checks the new
peer before sending the snapshot. Load is a hint, not a reservation.

A local integration run used a private test relay and a separate Capsule
driver. A Darwin request used the existing Mac peer with zero creates.
A Linux request triggered one network isolated Docker container on that
same Mac. The new peer joined, passed both tests with the restored edit
and was destroyed. This does not establish cloud provisioning or daemon
scheduling.

[Live cloud run](auto-daytona.txt). A separate local driver supplied the
callback using Capsule's Daytona adapter and an isolated Herdr test relay.
The Darwin job used the Mac without provisioning. The Linux job found no
matching OS. Capsule created one private sandbox, which joined Herdr and
passed the second probe. Both peers produced the same patch digest.
The cloud phase took 16.835 s from creation request through confirmed
deletion, including setup and tests. The push alone took 1.294 s.
This single run used Python tests without model calls. The local driver
and cloud credentials are not part of the example CLI.

## Experimental Codex review through fabric run

Use a disposable Git project with a tracked change, a trusted Mac peer
on this host and an isolated Herdr test relay. This example reviews the
tracked diff in a read-only Codex turn on the peer. It returns text and
leaves the checkout unchanged. The snapshot includes more than the diff.
Inspect the entire repository before running. Never use private data.

Build both binaries with `cargo build --locked -p fabric -p fabric-sync`.
Set FABRIC_ROOT to this checkout and supply a short-lived test project
VERCEL_OIDC_TOKEN locally. Model calls can cost money.

```sh
export PATH="$FABRIC_ROOT/target/debug:$PATH"
export FABRIC_HERDR_DRIVER="$FABRIC_ROOT/examples/herdr/driver.py"
export HERDR_CODEX="$(command -v codex)"
export FABRIC_SYNC_REMOTE="$FABRIC_ROOT/target/debug/fabric-sync"
printf '%s\n' '{"os":"Darwin","peers":["desk"]}' > /tmp/desk.json
fabric run --herdr /tmp/desk.json --goal "Identify the bug and give a failing input"
```

Use a trusted local config outside the project. The example requires
Python 3.9+, Git, Herdr Core, and matching Codex versions. The Mac peer
must share the coordinator's loopback interface for the model gateway.
The CLI runs a trusted absolute driver path. It bypasses the normal daemon
queue and runs in the foreground without retry or session migration.

For an opt-in Linux fallback change the OS to Linux and keep the same
trusted peers. The following settings are required in this test setup.

* Use a dedicated admin network with a loopback relay. Set HERDR_RELAY_PORT
  to its local port. Reserve the name box-b for the new peer.
* Set HERDR_CAPSULE_ROOT to the absolute Capsule checkout with core and
  daytona built. Use revision 8e823ef0c0563224eb2f03cc8b373582d8e3971f.
* Set HERDR_HC_LINUX, HERDR_SYNC_LINUX and HERDR_CODEX_LINUX to absolute
  paths to trusted x86_64 Linux binaries. With `pair.py`, omit HERDR_SYNC_LINUX
  to download the release receiver. Set DAYTONA_API_KEY locally.
* Set FABRIC_ALLOW_DAYTONA=one for this invocation only. A confirmed OS
  mismatch permits one paid EU sandbox with a ten minute TTL. Failures
  and blocked peers do not authorize new capacity. Never retry an
  ambiguous create until checking Daytona. Confirm the final 404.

The private sandbox forwards the test relay and a process-local gateway
through authenticated Daytona PTYs. A temporary bearer sent over stdin
permits up to four Responses requests to a single model per job. The
upstream project token stays on the coordinator. Public Herdr hosting,
arbitrary remote networks, and production isolation are outside this demo.

### Two parallel reviews

With the Linux fallback configured above, run this from a trusted Git
checkout with a tracked change of at most 16 KB. The OS list follows
goal order. Each goal must request a different OS. Fabric selects the
peer for each goal from the trusted list using OS and load. Only Linux
can spill over to Daytona.

```sh
printf '%s\n' '{"os":["Darwin","Linux"],"peers":["desk"]}' > /tmp/pair.json
FABRIC_ALLOW_DAYTONA=one fabric run --herdr /tmp/pair.json \
  --goal "Identify the regression in total in one short sentence." \
  --goal "Give a single Python assert regression test for total that fails after this change. Only output the assert."
```

Each peer restores a separate copy and checks the tracked diff against
the coordinator's SHA256 digest before invoking Codex. Both restores
must finish before either review starts. Each review has its own model
gateway capability. A positive shared interval shows concurrent requests
at the coordinator. It does not measure inference time or speedup.

In one live run with Codex CLI 0.172.0 on both peers, the Mac identified
the duplicate price bug in a change from sum(prices) to sum(set(prices)).
The Daytona peer returned `assert total([1, 1, 2]) == 4`. The original
returns 4 and the change returns 3. Gateway requests overlapped for
3.299 s. The command took 30.063 s including provisioning and cleanup.
A separate GET returned 404 after deletion. The source diff was unchanged.

### Reuse a Daytona image

Build once with the same trusted Linux binaries configured above. This
uploads only those three files from a temporary directory. Use a trusted
Daytona account with snapshot permissions. The snapshot persists across
sandbox deletions and may incur storage charges.

```sh
image="$FABRIC_ROOT/examples/herdr/daytona/image.cjs"
snapshot=$(node "$image" build) || exit 1
export HERDR_DAYTONA_SNAPSHOT="$snapshot"
# Repeat the paired command above. Keep the local binaries for verification.
# When finished with this snapshot:
node "$image" delete "$snapshot"
unset HERDR_DAYTONA_SNAPSHOT
```

If the build times out, check the name printed on stderr before retrying
and remove any leftover snapshot. Rebuild when binaries change. The worker
checks all three executable hashes before joining. A mismatch fails the
run. Unset the snapshot variable to use the original upload path.

We repeated the paired review on the same change from `sum(prices)` to
`sum(set(prices))` in a disposable Python repo. One run per path, same
Codex version, model, prompts, EU region, 1 CPU, 1 GB RAM and 3 GB disk.

| Elapsed seconds | Upload | Prepared |
| --- | ---: | ---: |
| Provider start to verified sandbox | 2.270 | 2.095 |
| Verified sandbox to last binary check | 12.222 | 2.297 |
| Provider start to Herdr join | 16.718 | 6.637 |
| Full CLI including cleanup | 30.063 | 21.045 |
| Gateway request overlap | 3.299 | 0.000 |

Both reviews returned the same finding and assertion. Dispatch was
concurrent in both runs. In the prepared run the Linux request finished
0.728 s before the Mac request reached the gateway. These observations
include network and model variability. Building the snapshot took 126.108 s
outside the CLI timer. Both the sandbox and snapshot were removed.
