# Test a local edit on a Herdr machine

Your agent fixed a bug on your laptop. Will it pass on Linux before you commit?

Fabric sends a snapshot of the working tree over `hc stream`. Herdr runs the
tests on the chosen peer. No Git push, shared checkout or Fabric daemon is
required. This example uses a disposable project and leaves both checkouts alone.

## Run the proof

1. Pair two trusted machines on Herdr Network. Check that
   `hc stream --on linux -- uname -sm` works, replacing `linux` with your peer.
   A saved SSH machine alone is insufficient. We used
   [Herdr Core 87897769](https://github.com/herdrdev/herdr-core/tree/87897769d249586853732804463d7932d8b5fcde)
   with its pinned Ghostty submodule. Check `hc stream --help` before trying a binary.
2. Build this branch of Fabric on both machines and put the respective
   `fabric-sync` executables on PATH. Both hosts need Git, Python 3.9 or newer
   and standard Unix utilities. The receiving machine needs no checkout of the demo.

```sh
git clone --branch codex/herdr-stream --single-branch https://github.com/EfeDurmaz16/fabric.git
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

[Recorded output](run.txt) from an Apple silicon Mac to an isolated OrbStack
Debian 12 guest running x86_64 binaries on the same physical Mac. No shared
folders. Two separate Herdr Core processes used the upstream
[test relay](https://github.com/herdrdev/herdr-core/blob/87897769d249586853732804463d7932d8b5fcde/crates/herdr-core/tests/network/self_hosted.rs)
with a private loopback tunnel and a temporary receiver without outbound peer
permissions. The tunnel carried relay traffic. Fabric only used the real
`hc stream` command to move the snapshot. This verifies the protocol and Git
state across systems. It does not measure WAN performance or test Herdr Cloud.
The push time excludes restoration, verification and tests.
