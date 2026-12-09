# Snapshot

A snapshot is an immutable capture of a job's workspace and its harness session at one moment, made by `fabric job suspend`. It is content-addressed: its id is the blake3 hash of its manifest, and every file in it is stored as chunks named by their hash ([ADR 0004](../adr/0004-content-addressed-snapshots.md), [ADR 0014](../adr/0014-store-as-built.md)).

What a snapshot holds:

- the git state, as a bundle with two private commits for the index and the working tree;
- the ignored files, each with its class and, for a cache, the carry key it was made under;
- the harness's state tree with its own manifest, redacted;
- the paths it left out and why: secrets denied, special files, nested repositories.

The node keeps snapshots in its store: a file of 8 MiB or less is one chunk, a larger file is split by FastCDC, every chunk is compressed with zstd, and a SQLite catalog counts the references to each. A move sends only the chunks the other node lacks, so a job that goes back and forth sends little the second time. `gc` removes only chunks no snapshot reaches, after a grace period.

A restore writes a snapshot into an empty directory and renames it into place, or in place into a workspace whose marker says it holds only published bytes. It never writes over work that is not in a snapshot. See [what moves and what does not](../start/what-moves.md).

## Measure a peer transfer

Run the opt-in benchmark on loopback with no cloud account or model.

```sh
cargo test --locked --release -p fabricd --lib paired_snapshot_transfer -- --ignored --nocapture
```

Two paired nodes acquire one TCP/TLS session. Each of 20 trials fetches
a 5 MiB plain directory into a fresh store, then changes 1 MiB and fetches
the second snapshot into that store. Both restores write all 5 MiB to a
new directory with full verification and process crash durability. The
test checks that the second transfer skips the unchanged 4 MiB file.

The first line times session acquisition separately. Each row gives the
compressed object bytes served, including the manifest but excluding RPC
and TLS overhead, and nearest rank p50 and p95 in microseconds. Fetch
includes publishing on the receiver. Total measures fetch through restore
for each trial. Its p95 need not equal the sum of the two stage p95s.

Cold and warm describe the destination store only. These measurements
exclude source capture, VM startup, job ownership changes, agent launch
and model time. A loopback result cannot predict a remote job's resume time.
