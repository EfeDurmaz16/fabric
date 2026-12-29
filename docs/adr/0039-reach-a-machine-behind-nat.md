# ADR 0039: Reach a machine behind a NAT through iroh, as a last way

Status: proposed, 2026-12-30

## Context

Two machines behind home routers cannot dial each other. Today they need Tailscale, a forwarded port, or a third machine. `fabric add` ([PR #214](https://github.com/EfeDurmaz16/fabric/pull/214)) covers a laptop and a server that it can reach over SSH. A laptop and a desktop behind two routers stay apart.

[ADR 0005](0005-transport-and-node-identity.md) names iroh as the first thing to try for this, and rejects a relay as a hub that must stay awake. [ADR 0013](0013-network-protocol-as-built.md) says iroh would replace `Endpoint` rather than be one more wire. A trial checked both points. The numbers are in [the trial report](../iroh-trial.md).

- It works: direct through ordinary NATs, over the relay through strict ones and where UDP is blocked.
- `Endpoint` can hold iroh next to the two wires, so ADR 0013's "replaces" is not forced.
- A node keeps its key, its id and its peer book.
- It costs 239 more packages in the lock file, a 26% larger binary, about 10 MB of memory, and at least 9 times the traffic of an idle link.

## Decision

Add iroh to `Endpoint` as the last way to connect. Keep QUIC and TCP with TLS as they are.

```text
Endpoint::dial_any(peer)
  known addresses: QUIC, then TCP with TLS     as today
  none answered, or none is known:
    iroh, by node id through the user's relay  only when a relay is set
```

1. **Off until the user names a relay.** With none set, no iroh socket opens and every dial takes today's path.
2. **The user's own relay only.** Never n0's public relays or lookup service, not even as a default.
3. **No lookup service.** Both nodes name the same relay, which makes the node id enough.
4. **Pairing stays the only trust.** A relayed stranger is dropped before the handshake. A direct one is dropped right after it, before any request is read. The relay admits only listed node ids.
5. **The relay is a helper, not a hub.** It holds no job and no key. If it stops, direct links, the LAN and Tailscale go on.

### Before it ships

| Condition | Why |
| --- | --- |
| It works for a week between two laptops on different home networks, with sleep and Wi-Fi changes | iroh has open reports about exactly this, and the trial could not test it |
| Somebody can run the relay with one command | Without a relay the feature does nothing |
| The two first packets of one dial count as one handshake, and a wrong node gives `TlsError::PeerMismatch` | Quick redials hit Fabric's own limit, and one session test fails |
| Efe accepts CDLA-Permissive-2.0 and the other entries `deny.toml` needs | `cargo deny` fails otherwise |

If the first condition fails, leave iroh out and keep recommending Tailscale.

### What it would amend

On acceptance: ADR 0005 (alternatives 1 and 6, "No vendor dependency"), ADR 0010 ("Not a mesh network"), ADR 0013 (where iroh plugs in), and `docs/net.md`. None of them changes while this ADR is proposed.

## Alternatives considered

| Option | For | Against |
| --- | --- | --- |
| **Leave it as it is** | no cost | two NATs need Tailscale, and so an account |
| **iroh replaces `Endpoint`** | one network stack, less code of our own | LAN and Tailscale users take on the cost and the risk; a stranger is no longer refused inside TLS; every node must be updated at once |
| **iroh as a last way** (chosen) | today's users see no change | two stacks to keep up to date |
| **A small relay of our own** that joins two TCP streams | today's TLS runs through it end to end; no new crates | always relayed, never direct; we write and run a public server. Not tried |
| **Tailscale inside Fabric** | proven | rejected in ADR 0005: an account, and no Rust library that is ready |

A small relay of our own is the option to weigh if the dependency cost is too high: in the lab, a relayed link was as fast as a direct one. That holds only when the relay is near.

Who runs the relay:

| | Learns ids, IPs, who talks to whom and when | Needs |
| --- | --- | --- |
| No relay (today) | nobody | an address that can be dialed |
| The user's own (this ADR) | the user | one public machine with an open port |
| A hosted Fabric (later, own ADR) | the operator, for all users | accounts, limits against abuse, a paid server |

## Consequences

- Two laptops behind two routers can work together without an account.
- The user must keep one public machine on. `fabric add` machines open no port today, so they are not relays without a change.
- iroh had seven minor releases from August to December 2026 and fixes only the newest one. Fabric must follow it. GitHub lists advisories that the RustSec database does not, so `cargo deny` alone is not enough.
- iroh uses `noq`, its own fork of quinn. A binary with both holds two QUIC stacks.
- A relayed link lives for about 27 s after its relay dies. A link that loses UDP says nothing for about 15 s.
- This change touches the same dial code as [PR #220](https://github.com/EfeDurmaz16/fabric/pull/220), which should land first.

## Open questions

1. Who runs the relay for a user with no public machine? Until there is an answer, only users with a server gain.
2. Is iroh compiled into the released binary, or a separate build? A compiled but unused iroh still costs 6.8 MB on disk and about 4 MB of memory.
3. Is a relay of our own, over today's TLS, worth a trial of its own?
