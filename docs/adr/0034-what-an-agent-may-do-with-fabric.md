# ADR 0034: What an agent may do with the fabric command

Status: proposed, 2026-12-27

## Context

Coding agents run commands, and `fabric` is one of them. An agent on the user's machine should be able to find it and use it well. An agent inside a Fabric job can find it too, and `fabric run` there would start jobs from a job, each a paid agent run that could start more.

## Decision

1. A node sets `FABRIC_IN_JOB=1` for every process it starts for a job: each harness adapter, a task's program and a setup step. It is set after the environment is cleared and the job's own variables are added, so neither removes it. The local planner of `fabric run --agents` carries it too.
2. Where the variable is set, the CLI refuses every command that is not on a list of those that read or leave a note. The list is a `match` in `guard.rs` that ends in "refused", so a command nobody thought about is refused, and a test holds the list written out a second time.
3. It is a guard against accidents and says so. The agent runs as the user, so it can clear the variable or open the node's socket. A real boundary would need the node to know which job a socket client belongs to, or a sandbox around the agent. Neither is part of this.
4. `fabric skills add` writes a skill for the user, once where Claude Code reads and once where Codex and Cursor do. It writes only when asked. The last line of the file holds a digest of the rest, and a file whose digest does not match is the user's.
5. `--llms` is made from the clap definitions at run time. No generated file is kept, so there is none to go stale.

## Alternatives

- **Refuse in the node instead of the CLI.** The node does not know who is on its socket. Passing the variable along would only move the same trust.
- **A list of refused commands.** A new command would be allowed until someone remembered the list.
- **Let a job start jobs up to a depth.** It needs a budget per tree of jobs to be safe. Nobody has asked for it.
- **A third copy in `~/.cursor/skills`.** Cursor reads `~/.agents/skills`, so the copy would only list the skill once more.

## Consequences

- The variable is lost where an agent opens a container or an SSH session, or gives its shell a reduced environment. The guard does not apply there.
- A worker with an older Fabric release does not set it.
- A project whose tests run `fabric` clears the variable for them, as Fabric's own do.
