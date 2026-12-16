# ADR 0032: Compress SSH push metadata against the shared head

Status: proposed, 2026-12-16

## Context

A repeat push can send one small object and still describe thousands of unchanged files twice. The [transfer measurements](../delta-transfer.md#ssh-push-metadata) count the manifest and the inventory queries separately from SSH overhead.

## Decision

Negotiate `delta: true` in the existing SSH version 1 hello for pushes only. Both sides must opt in. Keep SSH responsible for authenticating the remote. The hashes below identify content, never peers.

Build dictionaries from the named target's verified head under the existing store lock. The client checks the job and ancestry first and skips dictionaries on forced pushes. Each side reads at most one prior manifest up to 4 MiB and retains up to 32 inventory batches of 1,024 distinct 32 byte IDs in first occurrence order. No new files, shared cache or lookup by arbitrary remote digest. Drop the hint on disconnect. The server replaces it on head lookup and clears it after a head update.

- `missing_z` carries a zero based batch number and a packet encoding the ordered concatenation of raw IDs. The receiver always checks the actual store again.
- `publish_z` carries a packet encoding the whole canonical manifest. The ordinary publish, snapshot ID check and compare and swap still apply.
- Packets hold a mode byte (0 standalone, 1 dictionary), a little endian u32 decoded size, a BLAKE3 target digest, the base digest for mode 1, then one bounded zstd frame. The decoder rejects oversized windows, extra frames and bad target hashes.
- Only an explicit dictionary miss before processing the operation permits one retry. Drop the client dictionaries for the rest of the connection. Use standalone compression or the original request when smaller. Connection loss and invalid data never trigger a blind retry.

## Alternatives considered

A persistent cache of previous requests needs peer scoping, eviction and crash recovery. The existing head already supplies a shared version. Skipping inventory checks would miss a lost object. See `crates/fabric-sync/tests/incremental.rs` and the object repair check in the [results](../delta-transfer.md#ssh-push-metadata).

## Consequences

Each endpoint retains up to 5 MiB of dictionary content per session, plus temporary decoding, indexing and codec allocations. Reading the previous head costs CPU and I/O. File data still travels in the existing object format. Pulls, directory targets and daemon checkpoint transfers retain their original protocols.

## Open questions

Does the additional work repay its cost at the bandwidth and latency of actual remote workers? Measure that before applying this protocol to the daemon.
