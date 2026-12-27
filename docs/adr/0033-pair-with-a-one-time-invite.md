# ADR 0033: Pair two nodes with a one-time invite

Status: proposed, 2026-12-27

## Context

Pairing asks the user to copy a node id in each direction and an address in one ([ADR 0013](0013-network-protocol-as-built.md), `docs/net.md`). A node that `fabric init` starts listens on 127.0.0.1, so no other machine reaches it until the user stops it and starts it another way. Adding a second machine should take one command on each.

Pairing gives the other machine the right to run work here, so the exchange has to prove who is on both ends before either side writes its peer book.

## Decision

### The code

`fabric invite` prints `fabric join <CODE>`. A code is `fabjoin1` and base32 of a postcard body: the inviting node's id (32 bytes), a secret (16 bytes from the operating system's random source), up to 8 addresses, and the first 4 bytes of the BLAKE3 hash of all that. The hash only finds typing mistakes before anything is dialed. The digit is the version of the body.

The inviting node keeps the BLAKE3 hash of the secret in memory, with the time it opened and the count of wrong secrets. It writes neither the secret nor the hash to disk or to its log, so a restart closes the invite. One invite is open at a time; a new one closes the one before. It ends after 10 minutes at most, by the monotonic clock or by the wall clock, whichever says so first, because the monotonic one can stop while a machine sleeps. Five wrong secrets end it too.

### The exchange

It runs on the TCP wire, under TLS 1.3 with an ALPN of its own, `fabric-join/1`:

1. The joining node dials the addresses of the code in order, 5 seconds each. It accepts only a server whose certificate and handshake signature are those of the node id in the code, the same check an ordinary dial makes.
2. The inviting node reads the client's first handshake message before it picks a TLS configuration. Only if the message offers `fabric-join/1` and an invite is open does it pick the one that lets an unknown node finish the handshake. That one still demands the client's certificate and signature, and speaks nothing but `fabric-join/1`. In every other case the ordinary configuration answers, which refuses a stranger as before.
3. The joining node sends one message of at most 4 KiB: the secret, the addresses it can be dialed at, none if it listens on loopback only, and its name.
4. The inviting node compares hashes in constant time and closes the invite in the same step, under one lock. Then it writes the peer that the handshake proved, not one the message names, to its book.
5. It answers `Paired` with its own name, or `Refused`, and closes the connection. `Refused` gives no reason. The joining node pairs the inviting one only after `Paired`.

The connection never becomes a session, so a stranger cannot send a request of the node protocol. The exchange runs inside the existing bounds on handshakes: 32 at once, 4 per source, 10 seconds each.

An invite spent and then not written to the book, because of a crash or a full disk, pairs nobody. If the answer is lost, the inviting node may have paired a peer that does not know it; the joining node says so and asks for a new code, and joining again repairs it.

`PROTOCOL_VERSION` and the ALPN `fabric/1` do not change, because no message of a session does. A node without this ADR refuses `fabric-join/1` in the handshake, and pairs by hand as before.

### Names

People see names, not ids. A node is called what its computer is called, up to the first dot. The two names travel in the join exchange, which is new here, so no session message changes and `Facts`, which a preflight compares, stays as it is. A peer paired by hand has no name until the user gives one.

A name is a label. It is never an identity and never decides trust. It comes from another machine, so the receiver keeps at most 40 letters, digits, dots, dashes and underscores of it, and nothing that looks like a node id. Names are kept in `<state>/names`, beside the peer book, so an older Fabric still reads the book; a names file that is lost or damaged costs names only.

`fabric node rename NODE NAME` sets a name on this machine. It wins over the one the other machine sends, also when that machine joins again. A machine sends its own chosen name in later joins; those that know it already keep what they have.

The CLI turns a name into an id before it does anything. It takes a name, or the start of an id, wherever it takes a node id. If two machines fit, it refuses and prints both ids. JSON output keeps full ids and adds the name. `fabric node ls` prints the machine that joined last first, with the time, which is how the inviting side sees who joined.

### Opening to the network

`fabric init` still listens on 127.0.0.1. The first `fabric invite` opens a second listener on 0.0.0.0, on the port of `--addr` if given, else 7777, else a free port, while the first one stays open. No process restarts, so jobs and open connections go on. From then on the node dials from the new listener and reports its address.

The CLI writes that address to `serve.json` before it prints the code. The next `fabric init` listens there, so the address the other machine saved still works. A node that already listens on an address others reach keeps it. A node that its user put on a fixed loopback port is refused, unless `--addr` names a way in, such as a tunnel.

The code holds this machine's IPv4 addresses: private ones first, then 100.64.0.0/10, which overlays such as Tailscale use, then others. It leaves out loopback, link-local, and container or virtual machine bridges. `--addr` replaces the list. No outside service is asked.

### Closing it again

`fabric invite --close` ends the open invite, stops every listener that is not on loopback, and saves `127.0.0.1:0` for the next start. A node that had no loopback listener gets one first, so a failure changes nothing. No process restarts and no connection is cut: work may run over it, in either direction. The two sides are not equal from then on:

- A machine this node has an address for works as before, because this node connects to it. Nobody else can open that connection now, so this node keeps it up by itself, as it does with a node it joined.
- A machine that only dials in, such as one that joined with a code, goes on until its connection ends. Then it is out of reach until `fabric invite` opens the port again. It keeps trying, so it needs no new code.

`fabric node rm` is the command that ends a connection at once.

Opening again in the same process uses the port it had. While QUIC connections made there live, they hold the UDP socket, so the new listener shares it.

### The client API

Four ops are added, `node_invite`, `node_join`, `node_remove` and `node_close`, with the refusal reasons `invite_refused` and `no_invite_address`. The answers of `node_id`, `node_add`, `node_join` and `node_list` gain an optional `name`, and `node_list` an optional `joined_ms`, `version` and `incompatible`. They are additive under [ADR 0018](0018-client-api.md). `node_invite` can open a port, and its caller has to keep the address for the next start.

### Undoing it

`fabric node rm NODE` takes a node out of the peer book and then ends its connections. It is for a machine that is gone, and for a code that somebody else used first: the joining machine is then told that its code was refused, and to look at `fabric node ls` on the other one.

## Alternatives considered

1. **A short code of a few words.** It has little entropy, so it needs a password-authenticated key exchange, which is new cryptography here. The code is pasted, so length costs little. Rejected.
2. **A new message in the session protocol.** An unknown node would have to get a session first, and a bug in any later check would hand it the whole protocol. It would also raise `PROTOCOL_VERSION`. Rejected; a separate ALPN keeps an unknown node out of `Session`.
3. **Ask the user on the inviting machine to confirm the peer.** It is stronger against a leaked code, and it needs someone at both machines. Left open below.
4. **Restart the node on a new address.** It interrupts running jobs. Rejected.
5. **Learn the address by connecting a UDP socket.** It needs no dependency, but gives the one address of the default route, which under a full VPN is not the local network's. `getifaddrs` through `nix` lists all of them. `nix` is already in the tree; its `net` feature adds one small crate, `memoffset`.

The tests are `crates/fabric-net/src/invite.rs`, `crates/fabric-net/tests/join.rs` and `crates/fabric/tests/e2e/invite.rs`.

## Consequences

- After the first invite the node's port stays open on every network it is on, also after a restart and until `fabric invite --close`, and on the internet if the machine has a public address and no firewall. Only paired peers get past the handshake.
- Whoever sees a code first can use it, for up to 10 minutes. It is in the shell history of the joining machine, and in its process list while the command runs; `fabric join` without an argument reads it from the terminal or standard input instead.
- Someone on the network can close an open invite with five wrong secrets, or hold handshake slots for a time. Neither pairs anyone.
- A joining node that listens on loopback can be reached only over the connection it opens. It writes the inviting node to `<state>/joined` and opens the connection again by itself when it ends, after a restart of either side or a sleep, at most 30 seconds apart. While both are up, the inviting machine can use it.
- `fabric invite` works with `fabric serve --wire quic` too, but the exchange itself needs TCP to be open.

## Open questions

- Should the inviting machine ask before it pairs? It shows who joined only when the user looks at `fabric node ls`.
- Should a new name reach the machines that already know this one? It would need a new message between nodes.
- After an invite, a node whose port another program took does not start. `fabric init` names the port and does not move to another one by itself, because the paired machines saved that address.
