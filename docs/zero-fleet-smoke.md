# From an archive to two running jobs

Set `archive` to the path of a **trusted** Fabric archive for your host. Use Python 3.9+, Git and a POSIX shell. The script installs and executes the binary. Verify provenance separately using the [release procedure](release.md).

```sh
python3 scripts/zero-fleet-smoke.py --loopback "$archive"
```

The script works without a Fabric source checkout. Copy it and the archive to a clean machine. Omit `--loopback` to skip the local HTTP transfer. With that option, a server bound to 127.0.0.1 serves only the archive and the script checks the downloaded bytes against the original.

## What passes

1. Start with an empty Fabric home and a Git project with one committed file, one dirty edit and one untracked file. A scripted Codex executable on PATH replaces model calls.
2. Extract the binary, run `fabric init` and check the node. Preview two goals without creating jobs. Submit `fabric run --goal first --goal second` and let the CLI exit.
3. Reconnect with `fabric ps` until both attempts are running. Each process must read the committed version, see no untracked file and write a different edit before either can finish.
4. Release both processes, wait with `fabric ps <batch> --watch` and check both edits with `fabric diff <batch>`. Both must change the same file and leave the dirty checkout untouched. Resubmitting the same goals must return the same two IDs.

## Local measurements

Each row is one clean install. Transfer is separate. All other times are cumulative milliseconds from the start of archive extraction. The two attempts wait at a barrier until observed, so completion includes the polling delay.

| Host | Transfer | Installed | Node ready | Planned | Submitted | Both running | Both complete | Diff checked |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Linux ARM64 1 | 8 | 166 | 226 | 244 | 305 | 369 | 626 | 664 |
| Linux ARM64 2 | 9 | 166 | 227 | 247 | 329 | 394 | 654 | 691 |
| Linux ARM64 3 | 8 | 162 | 279 | 296 | 634 | 800 | 1582 | 1699 |
| macOS ARM64 1 | 11 | 88 | 428 | 493 | 628 | 760 | 1020 | 1079 |
| macOS ARM64 2 | 172 | 515 | 1236 | 1314 | 1560 | 1691 | 1951 | 1990 |
| macOS ARM64 3 | 15 | 227 | 628 | 696 | 820 | 949 | 1209 | 1265 |

macOS used an isolated temporary home for each invocation on the same Mac with a local dist build of the sprint branch. The archive was 9,913,292 bytes, SHA256 `ef63232ad330eeb8e128b0af95bf83f7cd74635312a49825d2026a8b71a55843`. First observed file edits occurred at 699, 1691 and 888 ms respectively. Adding loopback transfer to both running times gives 771, 1863 and 964 ms. These timings do not include downloading a signed release from GitHub.

Linux used a locally packaged ARM64 binary built with Rust 1.97.1 from `8e69f739` using `cargo build --locked --profile dist -p fabric --bin fabric`. Each run used a fresh Debian Bookworm container as UID 10001 with external networking disabled. Only the script and archive directory were mounted, both read only. The archive was 10,510,154 bytes, SHA256 `44bdd098479956b1316e3c9e12fd00c5210c9c83f30caf61c0e2dc5f175ea474`. This ARM64 run does not verify the published x86_64 Linux target.

These measurements cover the real CLI, daemon, job scheduler and output verification. They exclude build time, container startup, Git setup, public network delivery, credential setup, cloud provisioning and real model latency.
