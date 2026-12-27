# ADR 0035: Add a machine over SSH

Status: proposed, 2026-12-27

## Context

An invite ([ADR 0033](0033-pair-with-a-one-time-invite.md)) needs the two machines to reach each other. A laptop behind a home router and a cloud server whose firewall lets in only SSH do not. The user can already `ssh` into that server. `fabric add USER@HOST` uses that connection and nothing else.

## What can go wrong

The design follows from these.

1. **The connection dies**: the laptop sleeps, the network changes, the server restarts. The laptop's node owns the `ssh` process and starts it again.
2. **Nobody is there to type.** A reconnection happens with no person at the terminal, so a login that needs a password or a passphrase fails. The first connection may ask. Every later one has to work without asking, and `fabric add` says so before it changes anything.
3. **The server refuses the login.** Trying every few seconds can get the laptop's address blocked. After a refused login or host key the node waits 5 minutes, or until a person asks for that machine.
4. **A run is cut short** after it installed or started something. Each step looks at what is there first, so the same command goes on from there.
5. **The destination is hostile text**, such as `-oProxyCommand=...`. `ssh` would run it as an option.
6. **The invite's code leaks.** Whoever has it can pair while it lives.
7. **The node there ends with the SSH session.** systemd does that when `KillUserProcesses` is on. The node is looked for again over a new connection.
8. **Another program answers at the local port.** It cannot prove the node key, so it is refused as any wrong node is.
9. **The laptop's node is killed** and leaves its `ssh` running. The next start, `fabric stop --force` or `fabric uninstall` ends it. It is found by its pid and its start time, so a later program with that pid is left alone.
10. **The server is taken over.** Pairing goes both ways: a paired machine can run work on the laptop. That is true of every pairing. The plan says it before the user agrees.

## Decision

### SSH is the only path

The laptop's node runs the system's `ssh`:

```text
ssh -T -a -x -oControlPath=none -oConnectTimeout=15 -oServerAliveInterval=15
    -oServerAliveCountMax=3 -oBatchMode=yes -N -oExitOnForwardFailure=yes
    -L 127.0.0.1:P:127.0.0.1:Q -- DESTINATION
```

The user's own configuration, keys, agent and known hosts apply. Fabric passes no option about host keys, and reads no key and no password. `-a` and `-x` keep the agent and the display from the server. `ControlPath=none` gives the tunnel a connection of its own, so it does not end with another `ssh`. The server is given up after 45 seconds without an answer.

Both nodes listen on loopback. No port is opened to the network on either side. The tunnel is transport only: the peer proves its node key inside it, as on any connection. SSH forwards TCP, so a peer behind a tunnel is dialed over TCP with TLS and not QUIC.

A destination is `HOST` or `USER@HOST`, of ASCII letters, digits, `.`, `_`, `-`, and `:` for an IPv6 address. Neither part starts with `-`. It stands after `--`. The CLI and the node both check it, and so does the reader of the saved list. A port, a jump host or anything else goes in the user's `ssh_config`.

### The node owns the tunnel

`<state>/tunnels` lists the peer, the destination, the two ports and the running `ssh`. It holds no secret. The node starts each tunnel when it starts, and ends it when it stops, when the peer is removed, and when a newer tunnel to that machine replaces it. A tunnel that nobody paired over ends after 11 minutes.

It waits 2 seconds before the second attempt, then twice as long each time, up to 30 seconds. A connection that lasted a minute starts the count again. `fabric node ping` makes an attempt at once. If another program took the port on the laptop, the node takes a new one and changes the peer's address with it.

`fabric node ls` names the SSH destination, and says why when the connection is down.

### An invite through a tunnel

`fabric invite --addr 127.0.0.1:P` was not safe here. On a node that `fabric init` started, it opens port P on every interface of the server. Its port was also picked by the system, so it changed at the next start and the tunnel led nowhere.

`fabric invite --addr HOST:PORT --tunnel` opens nothing. It keeps the port the node has, also for the next start. In the client API this is `node_invite` with `tunnel: true`. A node that does not list `node_invite.tunnel` never gets the request, because it would drop the field and open the port.

### The steps of `fabric add`

1. Look: system, home, Fabric and its version, a running node, the agents. This only reads.
2. Print the plan and ask. `--plan` stops here. `--yes` does not ask. Without a terminal and without `--yes` it is refused with exit code 84.
3. Install Fabric if it is missing.
4. Run `fabric init` there, and find the node again over a new connection.
5. Open the tunnel, make the invite there, join from here, ping.
6. Say which agent is signed in there, and the command that signs in the others.

Scripts go to `sh -s` on standard input. The only value put into one is the local address, which Fabric made. The code comes back over the pipe from `ssh` and goes to the local node over its socket. It is in no argument, log or message. It lives for 2 minutes.

A failure names the step, what was changed and the command to run next. `data.step` and `data.changed` hold the same for programs.

### Installing there

The laptop downloads `install.sh` from the `main` branch over HTTPS and checks that it installs the laptop's own version. The installer holds the digests of its release and checks them there. The script cannot be part of the program: its digests are known only after the program is built. The install guide names a fixed commit instead, which a program cannot know either. So this step trusts the `main` branch of the repository.

A Fabric that was built from source has no release that is sure to match it. Then `fabric add` installs nothing and says where to put the same build.

### Logins stay where they are

Fabric copies no agent login. It prints `ssh -t HOST claude` and `ssh -t HOST codex login --device-auth`, with the full path of the program when a plain `ssh HOST` does not find it.

### The client API

`node_tunnel` is new, with the refusal reason `ssh_failed`, which is of the kind `unreachable`. `node_list` gains an optional `tunnel` for a peer, and the answer of `node_remove` an optional `tunnel`. They are additive under [ADR 0018](0018-client-api.md).

`fabric add` is refused [inside a Fabric job](0034-what-an-agent-may-do-with-fabric.md), as every command that changes the fleet is.

## Alternatives considered

1. **Open a port on the server.** It needs a change to the cloud's firewall for each provider, and leaves a port on the internet. Rejected.
2. **A reverse tunnel from the server.** The server would need a way into the laptop. Rejected.
3. **An SSH library.** It would read the user's keys and would not know all of `ssh_config`. Rejected.
4. **A service of the system for each tunnel.** It survives a crash of the node, but it is one more thing to install and to remove on each platform, and the node needs to know the state of the tunnel anyway. Rejected.

## Consequences

- A tunnel goes through the server's SSH login, so losing that login cuts the machine off from Fabric. Jobs that run there go on.
- `ssh` runs with the environment of the terminal that started the node. If the SSH agent of that terminal is gone, `fabric stop` and `fabric init` from a new terminal give the node the current one.
- With a `RemoteCommand` in the user's configuration for that host, `ssh` runs no other command, so `fabric add` fails. A `Host` entry of its own avoids it.
- A `LocalForward` in the user's configuration for that host applies to the tunnel too, because `ClearAllForwardings` would also clear the tunnel's own. If its port is taken, the tunnel ends. A `Host` entry of its own avoids that as well.
- Fabric does not start by itself when the server restarts. `fabric add` starts it again. `fabric init --at-login` is the other way, with lingering on Linux.
- An agent that only an interactive shell finds, such as one under nvm, is not found by a node that was started over SSH.
- On a Mac, a node started over SSH may not read a Claude Code login from the Keychain ([ADR 0008](0008-placement-and-triggers.md)).

The tests are `crates/fabric/tests/e2e/add.rs`, with a stand-in for `ssh` that runs the commands under another home on the same machine. Nothing here was tried against a real SSH server or a cloud provider yet.
