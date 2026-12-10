# Snapshot

A snapshot is an immutable capture of a job's workspace and its harness session at one moment, made by `fabric job suspend`. It is content-addressed: its id is the blake3 hash of its manifest, and every file in it is stored as chunks named by their hash ([ADR 0004](../adr/0004-content-addressed-snapshots.md), [ADR 0014](../adr/0014-store-as-built.md)).

What a snapshot holds:

- the git state, as a bundle with two private commits for the index and the working tree;
- the ignored files, each with its class and, for a cache, the carry key it was made under;
- the harness's state tree with its own manifest, redacted;
- the paths it left out and why: secrets denied, special files, nested repositories.

The node keeps snapshots in its store: a file of 8 MiB or less is one chunk, a larger file is split by FastCDC, every chunk is compressed with zstd, and a SQLite catalog counts the references to each. A move sends only the chunks the other node lacks, so a job that goes back and forth sends little the second time. `gc` removes only chunks no snapshot reaches, after a grace period.

A restore writes a snapshot into an empty directory and renames it into place, or in place into a workspace whose marker says it holds only published bytes. It never writes over work that is not in a snapshot. See [what moves and what does not](../start/what-moves.md).

## Seed a shared managed base

Suppose an authority has already launched a job on runner A. Runner B can
fetch that same initial workspace from A over the existing authenticated
node connection. The authority still sends the grant and selects the snapshot.

Use this only for a single trust domain. Pairing already lets a peer request
objects by hash. The seed learns which approved snapshot and missing chunks
B needs. Do not pair unrelated tenants. Approve only shared input trees you
have inspected, including their Git history and any bundle bases.

1. Import the workspace at the authority. Run the first job there with A
   as its pinned runner so A has the base.
2. Pair B with A and the authority. Give B a dialable address for A.
3. Use a dedicated `$FABRIC_HOME` with mode `0700`. Before starting B,
   create `$FABRIC_HOME/seed.toml` owned by B's user with
   mode `0600`. Replace all three placeholders with canonical IDs.

```toml
authority = "<authority node ID>"
seed = "<runner A node ID>"
snapshots = ["<approved base snapshot ID>"]
```

Only first generation launches from that authenticated authority for an
exact listed source snapshot can try the seed. No config means no seed.
No peer receives a prompt, grant, or credential as part of this fetch.
B skips complete local snapshots. A miss, verification error or two second
seed timeout falls back to the original source. Both paths check the
manifest and chunk hashes before publishing. A partial download can leave
verified chunks for the fallback to reuse. Continuations and recovery keep
their original source.

Count `managed seed fetch` log entries on B by `outcome` (hit, fallback,
timeout). The `elapsed_ms` field covers the seed attempt only. A hit
means B completed the missing snapshot via A. It does not measure bytes
saved. Reproduce a hit, miss and unlisted input on one machine with
`cargo test -p fabric --test e2e seed_serves_one_approved_base`.
