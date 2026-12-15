# Incremental snapshot transfer

For a new `fabric-sync` home that often pushes edits to multi-MiB files, select the smaller chunk profile on the first push.

```sh
FABRIC_SYNC_HOME="$HOME/.local/share/fabric-sync-delta" \
FABRIC_SYNC_CHUNK_PROFILE=delta \
fabric-sync push /path/to/target --tree /path/to/workspace --json
```

Keep using that home for subsequent pushes. Its catalog records the profile. Existing homes keep their original parameters even if the environment changes. A new home has independent tree history, so use a new target name or pull its head first. The directory or SSH target can use its usual settings. Both ends already understand manifests containing multiple object IDs per file.

| Source setting | Whole file through | FastCDC min / average / max | Local zstd level |
| --- | ---: | --- | ---: |
| Unset or `default` | 8 MiB | 1 / 4 / 8 MiB | 3 |
| `delta` | 1 MiB | 128 / 512 / 1024 KiB | 3 |

The profile affects newly captured content. It can reuse unchanged regions when the source edits one large file. It still reads and hashes the source. Smaller chunks mean more catalog entries, file operations and manifest bytes. A rewrite, a Git bundle repack or mismatched sender profiles can limit reuse. The daemon keeps its existing chunking policy.

## Receiver guarantees

- The standalone receiver hashes candidate data hits during the missing-object query. A damaged hit stops that copy before it publishes the new snapshot or advances its head. Repair the affected store before retrying. This check costs CPU on an unchanged push. It does not audit historical snapshots or override the existing shortcut for a snapshot already in the catalog.
- Both standalone and daemon transfers use the same bounded object import. The store decompresses and verifies the BLAKE3 ID before linking an incoming single zstd frame. It normalizes valid encodings without a size, empty objects and padded frames through local compression. Bad hashes and oversized objects fail. Publication still uses the existing flush and catalog transaction.
- The daemon retains the network verifier and the decompressed-byte budget. The store independently validates the frame again. Managed transfer logs include `compressed_bytes` alongside the original logical `bytes`. These count verified received data, including retries, before persistence. They exclude protocol overhead. The daemon's cache lookup still checks presence. No wire format or schema changed.

## Reproduce

```sh
export CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0 CARGO_BUILD_JOBS=4
cargo build --locked -p fabric-sync
python3 scripts/bench-delta-transfer.py target/debug/fabric-sync --runs 10
cargo test --locked -p fabric-store --test objects
cargo test --locked -p fabric-sync
cargo test --locked -p fabricd --lib transfer:: -- --include-ignored --nocapture
```

Pass `--baseline /path/to/pre-change/fabric-sync` to include a binary built before the changes with the same profile. The script creates separate temporary homes and directory targets for each trial, rotates case order and checks a fresh pull against the edited bytes. It compares the CLI's object count and payload to the newly cataloged data files and the manifest length on disk. CPU covers user and system time of the push process and its children. Wall time includes process startup. The verification pull runs outside that interval.

## Local measurements

A local Apple Silicon Mac ran the debug binaries without debug symbols. Each source held one 6 MiB file from Python's seeded generator, either raw or masked to six bits per byte. Repeat means no edits. Edit flips one bit halfway through the file. Corrupt flips a byte of a cached object without changing its length. No network or disk caches were flushed. These samples measure local CLI behavior under concurrent development load.

Each row has ten trials. Timings show p50 / p95 in milliseconds by nearest rank. With ten samples p95 is the maximum. Payload includes data and the serialized manifest, excluding framing. A refusal has no success counters. All 40 corrupt attempts left the head and set of cataloged data objects unchanged.

| Source | Build / profile | Push | Payload bytes | CPU ms | Wall ms |
| --- | --- | --- | ---: | ---: | ---: |
| raw | before | cold | 6,291,839 | 259.6 / 299.8 | 433.2 / 579.1 |
| raw | before | edit | 6,291,871 | 229.2 / 264.2 | 330.1 / 452.6 |
| raw | before | repeat | 261 | 83.1 / 109.3 | 159.9 / 214.2 |
| raw | default | cold | 6,291,839 | 176.3 / 203.1 | 294.8 / 503.5 |
| raw | default | corrupt | refused | 140.4 / 192.9 | 190.2 / 243.5 |
| raw | default | edit | 6,291,871 | 154.8 / 200.5 | 237.6 / 463.1 |
| raw | default | repeat | 261 | 142.3 / 179.1 | 214.2 / 313.8 |
| raw | delta | cold | 6,292,222 | 200.5 / 287.2 | 370.6 / 512.2 |
| raw | delta | corrupt | refused | 145.4 / 174.4 | 192.7 / 233.3 |
| raw | delta | edit | 838,992 | 163.8 / 215.6 | 239.9 / 351.4 |
| raw | delta | repeat | 549 | 157.3 / 216.6 | 227.1 / 322.9 |
| six-bit | before | cold | 4,719,776 | 326.1 / 369.2 | 437.2 / 603.6 |
| six-bit | before | edit | 4,719,808 | 311.9 / 357.6 | 388.0 / 523.8 |
| six-bit | before | repeat | 261 | 80.5 / 92.9 | 146.2 / 198.7 |
| six-bit | default | cold | 4,719,776 | 228.0 / 256.9 | 365.9 / 405.0 |
| six-bit | default | corrupt | refused | 99.1 / 113.5 | 140.7 / 162.4 |
| six-bit | default | edit | 4,719,808 | 203.0 / 223.2 | 278.9 / 309.9 |
| six-bit | default | repeat | 261 | 162.0 / 181.9 | 234.9 / 314.6 |
| six-bit | delta | cold | 4,720,489 | 243.3 / 294.3 | 426.4 / 697.7 |
| six-bit | delta | corrupt | refused | 114.4 / 132.8 | 158.8 / 239.7 |
| six-bit | delta | edit | 544,611 | 174.7 / 197.4 | 250.4 / 352.0 |
| six-bit | delta | repeat | 549 | 170.3 / 186.6 | 246.2 / 332.0 |

The delta profile reduced payload on the one-bit edit by 86.7% for raw data and 88.5% for six-bit data against the previous binary. Its unchanged pushes carried only the 549-byte manifest. The default profile kept its original byte counts. Its cold median CPU fell by 32% and 30%, while unchanged median CPU rose from 83 to 142 ms and from 81 to 162 ms with hit verification. The measurements support opting in for large, localized edits. They do not establish a speedup for every workspace.

The daemon's independent paired TCP/TLS test ran 20 trials using its default profile. It transferred a 4 MiB base and a 1 MiB file, then replaced the entire 1 MiB file. The source served 5,243,248 compressed bytes cold and 1,048,873 warm. Fetch p50 / p95 was 167.5 / 224.5 ms cold and 46.4 / 63.1 ms warm. Both restores checked the edited file and the warm restore checked the base. This is local loopback evidence of existing cross-file reuse with the new import path. It does not measure the optional profile or establish a daemon performance improvement.

A mixed-version smoke test also passed in both directions. The pre-change client pushed to the changed server, then the changed client pushed to the pre-change server, each with a separate store. Each pair exchanged roles for the pull. Both restores matched the edited 6 MiB input and snapshot ID. A local SSH stand-in ran the actual server over pipes. This checks compatibility of the sync messages and stored objects. It does not exercise remote authentication or network conditions. Only a changed receiver rechecks cache hits.
