# Add a cloud machine

If you can `ssh` into a server, one command makes it a machine of your Fabric. It works when your laptop is behind a home router and when the server's firewall lets in only SSH. The server can run Linux or macOS and can be at any provider.

```sh
fabric add me@203.0.113.9
```

Use the name you give to `ssh`. A `Host` from your `~/.ssh/config` works too. Put a port, a key file or a jump host there:

```text
Host box
  HostName 203.0.113.9
  User me
  Port 2222
```

## Before you start

`ssh box` has to work with a key. Fabric connects again later without you, so a password is not enough. To put your key on the server:

```sh
ssh-copy-id box
```

If your key has a passphrase, unlock it first with `ssh-add`.

## What it does

Fabric looks at the server, prints a plan and asks. To see only the plan:

```sh
fabric add box --plan
```

After your yes it:

1. installs the version of Fabric you have here, if the server has none;
2. starts a node there, which listens on the server itself only;
3. keeps an SSH connection to it and pairs the two machines through it;
4. tells you which agent is signed in there.

It opens no port to the network. It does not read your SSH keys, and it copies no agent login.

Pairing goes both ways. The server can also run work on your laptop, so add only a server you trust.

## Sign in to an agent there

`fabric add` prints the command when an agent is there and not signed in, for example:

```sh
ssh -t box claude
ssh -t box codex login --device-auth
```

Codex has to allow device codes in your ChatGPT security settings. Then run `fabric add box` again to check.

## Use it

```sh
fabric node ls
fabric run --goal "Shorten the README opening" --follow
```

`fabric node ls` says that the machine is reached through SSH. When that connection is down, it says why.

## When something goes wrong

Run the same `fabric add` again. It keeps what is done and does the rest.

| What you see | What to do |
| --- | --- |
| `Permission denied` | Check that `ssh box` works without a password. If it does, run `fabric stop` and `fabric init` in the same terminal, so that the node uses its SSH agent. |
| `Host key verification failed` | Connect once with `ssh box` and check the key. If `ssh` says the key changed, find out why first. |
| `Cannot execute command-line and remote command`, or a forward that fails | Your `~/.ssh/config` sets `RemoteCommand` or `LocalForward` for this host. Give the server a second `Host` entry without them, and use that name. |
| The server was restarted | Run `fabric add box`. It starts Fabric there again. |
| The node was gone when the SSH session ended | The server ends your programs at logout. On the server, run `sudo loginctl enable-linger`, `fabric init --at-login` and `systemctl --user start fabric-node`. |
| No release for this server | The installer says so. Build Fabric for that machine and put it at `~/.local/bin/fabric` there. |
| An agent is installed but not found | A node started over SSH does not see what only your interactive shell sets up. Start it from a shell on the server with `fabric stop` and `fabric init`. |

After a lost connection the laptop tries again by itself, at most 30 seconds apart. After a refused login it waits 5 minutes. `fabric node ping NODE` tries at once.

## Remove it

```sh
fabric node rm NODE
```

This ends the pairing and the SSH connection. Fabric stays on the server. To remove it, run `fabric stop` and `fabric uninstall` there.

[ADR 0035](../adr/0035-add-a-machine-over-ssh.md) has the reasons.
