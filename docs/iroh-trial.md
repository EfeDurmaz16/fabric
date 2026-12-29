# Trial: iroh between two machines behind NATs

Trial of 2026-12-30, with iroh 1.7.0. The decision it asks for is [ADR 0039](adr/0039-reach-a-machine-behind-nat.md).

**It works.** Two `fabric serve` nodes, each behind its own NAT, knew only each other's id and one relay address. They connected and moved a 20 MB job. They kept their keys and did not pair again. Today the same two nodes cannot connect.

**Recommendation: add it as one more way to connect, off by default. Do not replace the network layer.** Do not ship it before the four conditions in the ADR are met.

The code is on the branch [`trial/iroh-transport`](https://github.com/EfeDurmaz16/fabric/tree/trial/iroh-transport), behind the cargo feature `iroh`. It is not meant to be merged.

## How it was tried

```text
A 10.0.1.2 -- NAT 203.0.113.11 --+-- relay 203.0.113.1
B 10.0.2.2 -- NAT 203.0.113.12 --+
```

One Linux container on one Mac holds both nodes, both NATs and the relay, in network namespaces. A round trip from A to B takes 40 ms. No packet left the machine, and no n0 server was used.

- An **easy** NAT keeps the port and lets in only the address and port that the node sent to first.
- A **hard** NAT picks a new port for each destination (symmetric).
- The relay is `iroh-relay` with a certificate it signed itself. The nodes trust that one certificate, so no domain name is needed.

Run one case from the trial branch with `crates/iroh-trial/lab/lab.sh`.

## Can two machines reach each other?

| Network | Today | With iroh and a relay |
| --- | --- | --- |
| Both behind easy NATs | no connection | relay first, direct after 0.1 s |
| Easy and hard NAT | not run | stays on the relay |
| Both behind hard NATs | not run | stays on the relay |
| UDP blocked at A | not run | works over the relay on TCP 443 |
| No relay reachable, no known address | no connection | no connection, fails after 10 s |

"Not run" cases have no known way to work today: neither node can open a connection to the other.

## What happens when the network changes?

| Event | Result |
| --- | --- |
| Relay killed, link is direct | nothing: 45 s watched, no gap |
| Relay killed, link is relayed | the link ends after 27 s |
| Relay down for 5 s, link is relayed | the link lives, 9 s without an answer |
| UDP opens, link is relayed | moves to direct after 17 s, with no gap |
| UDP gets blocked, link is direct | 15 s without an answer, then goes on over the relay |

## Speed

Same lab, 40 ms round trip. For today's wires, B's NAT forwarded a port, since they cannot connect otherwise.

| | QUIC today | TCP with TLS today | iroh |
| --- | ---: | ---: | ---: |
| Connect to first answer, median of 20 | 123 ms | 122 ms | 86 ms by id; 124 ms with a known address (8 dials) |
| Slowest of those | 168 ms | 163 ms | 93 ms; 130 ms |
| Round trip, median | 40.8 ms | 40.7 ms | 40.7 ms direct, 41.0 ms relayed |
| Throughput, one run of 32 or 64 MiB | 19 MiB/s | 14 MiB/s | 20 to 23 MiB/s direct, 19 to 20 relayed |
| `job move` of 20 MB, two daemons | not run | not run | 1.9 s direct, 1.9 s relayed |

- The relay sits halfway between A and B here, so it adds no distance. A far relay adds its own round trip.
- One throughput run per case does not rank the wires.
- A node needs 0.4 s after its start to reach its relay, or 3.1 s where UDP is blocked.

## Cost

| | Today | With iroh | Change |
| --- | ---: | ---: | ---: |
| Packages in `Cargo.lock` | 193 | 432 | +239 |
| Packages compiled for macOS arm64 | 138 | 301 | +163 |
| Packages compiled for Linux arm64 | 139 | 296 | +157 |
| Crates present in two versions | 4 | 22 | +18 |
| `fabric` for macOS arm64, release profile | 25.9 MB | 32.7 MB | +26% |
| The same, stripped | 21.3 MB | 26.5 MB | +25% |
| Clean release build, 4 jobs, wall time | 191 s | 252 s | +32% |
| The same, processor time | 297 s | 446 s | +50% |
| `fabric serve` at rest, macOS | 7.9 MB | 17.3 MB | +9.4 MB |
| `fabric serve` with one link, Linux, same binary | 19 to 20 MB (no link) | 29 to 31 MB | about +10 MB |
| Traffic of one idle link, per day | 2.7 MB QUIC, 3.2 MB TCP | 29 to 30 MB direct, 45 to 47 MB relayed | 9 to 17 times |

- A macOS binary that has iroh compiled in but not configured used 12.2 MB.
- Traffic is measured for 30 s at one node and scaled to a day. iroh sends a keep-alive every 5 s, and 1.7.0 does not allow a longer interval ([iroh#4651](https://github.com/n0-computer/iroh/issues/4651)).
- Memory and build figures are single runs. Other work ran on the Mac.
- `cargo deny --all-features check` passes today and fails with iroh: five licenses and one advisory. Of these, only `webpki-roots` (CDLA-Permissive-2.0) is compiled on macOS or Linux. The other four crates and the unmaintained `chrono` (RUSTSEC-2026-0543) are there for other platforms.

## The session tests

`crates/fabric-net/tests/loopback.rs` has 19 tests. 13 of them can run over iroh; the other 6 stay on the wire they name.

| Run | Result |
| --- | --- |
| Today's wires, iroh compiled in | 19 of 19 |
| iroh, direct only | 12 of 13 |
| iroh, relay only | 12 of 13 |
| iroh, both | 12 of 13 |

The same test fails each time: `a_dial_to_the_wrong_node_id_fails_inside_the_handshake`. The wrong node is still refused. But iroh reports a text or a timeout instead of `TlsError::PeerMismatch`, so Fabric cannot say why.

## Identity and pairing

- iroh takes the node's existing Ed25519 key, so `fab1...` stays the same and the peer book needs no change. Each node only learns the relay's address and certificate.
- Today a stranger fails inside the TLS handshake. In iroh any key can finish the handshake, so Fabric must check the peer book itself. For a relayed dial the trial checks it before the handshake. A stranger got no answer and no packet passed between the two nodes; the same capture counted 218 packets for the paired node.
- A stranger that knows a node's IP address still finishes a handshake before it is refused. iroh's documentation warns that it may learn the node's other addresses by then.

## What does the relay learn?

| | No relay (today) | A relay you run | A relay a hosted Fabric runs |
| --- | --- | --- | --- |
| Who must run something | nobody | you: one public machine that stays on | Fabric |
| Sees node ids and IP addresses | nobody | only you | the operator, for all users |
| Sees who talks to whom, when, how much | nobody | only you | the operator, except for traffic on direct links |
| Can read a job | nobody | nobody | nobody |
| Who may use it | | your node ids only | needs accounts or tokens |
| Two NATs without Tailscale | no | yes | yes |

- Traffic stays encrypted between the two nodes. The relay forwards bytes it cannot read ([iroh: security and privacy](https://docs.iroh.computer/concepts/security-privacy.md)).
- **No address lookup service is needed.** Both nodes know the same relay, so a dial needs only the node id. n0's lookup service would publish each node's home relay to anyone who knows its id.
- The trial used no n0 server. In a capture of 20 s, A sent packets only to the relay, to B's public address and to B's LAN address, and asked no DNS server.
- A relay with a list of ids let A and B in and refused a third id.

## What stays unsolved

- **No relay and no address:** no connection. Machines on one LAN, or on Tailscale, still use today's wires and do not need the relay.
- **No internet:** only the LAN works, as today.
- **Somebody must run a relay.** A person with two laptops and no public machine gains nothing until such a relay exists.

## Problems found on the way

| Problem | Effect | Fix before use |
| --- | --- | --- |
| A dial by id and address sends two first packets. The one that loses stays half open at the peer. | All four runs of 20 quick dials ended at Fabric's own limit of 4 open handshakes per source. Runs of 3 and 8 dials passed. | Count both as one dial |
| A NAT box that answers unexpected packets itself | The link stayed on the relay for 8 minutes. The lab first behaved like this. | None in Fabric; it still works, relayed |
| iroh was dropped without a close | An error in the log at exit | Close it at shutdown |
| `catchup.rs` skips peers that have no address | Such a peer is not asked for news until a link is open | Ask by id |
| The client API has no name for iroh | `node ping` says `quic` | Add a name |

Open reports in iroh that matter for a laptop. None was reproduced here:

- After sleep, a socket that fails to reopen stays closed until a restart ([net-tools#200](https://github.com/n0-computer/net-tools/issues/200), macOS).
- After sleep, a connection timer never returns ([noq#841](https://github.com/n0-computer/noq/issues/841), Windows).
- Memory grew to 19 GB on a bad uplink ([noq#750](https://github.com/n0-computer/noq/issues/750), macOS, iroh 1.0.2).
- Direct links fall back to the relay every 50 to 75 s behind one mobile carrier ([iroh#4424](https://github.com/n0-computer/iroh/issues/4424)).

GitHub lists 10 advisories for iroh and one for noq since October 2026, all fixed by 1.6.0. The RustSec database had none of them on the day of the trial, so `cargo deny` would not have reported them.

## Not tested

- Real home, office or mobile networks. The NATs are Linux `iptables` rules on one machine.
- Sleep and wake, or a change of Wi-Fi.
- IPv6.
- A link that stays up for hours, or many peers.
- The `fabricd` and `fabric` test suites with the feature on.
