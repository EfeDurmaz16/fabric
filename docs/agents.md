# Use Fabric from a coding agent

A coding agent such as Claude Code or Codex can run `fabric` like any other command. This page says what Fabric does to help it, and what it refuses.

## Tell your agents about Fabric

```sh
fabric skills add --plan
fabric skills add
```

`skills add` writes one short skill, a text that says when to use Fabric and with which commands. `--plan` prints it, and where it would go, without writing anything. The skill goes where each agent reads the skills of a user:

| File | Read by |
|---|---|
| `~/.claude/skills/fabric/SKILL.md`, or under `CLAUDE_CONFIG_DIR` where that is set | [Claude Code](https://code.claude.com/docs/en/skills) |
| `~/.agents/skills/fabric/SKILL.md` | [Codex](https://developers.openai.com/codex/skills) and [Cursor](https://cursor.com/docs/context/skills) |

Cursor reads the first directory too, for compatibility, so it may list the skill twice. Both files hold the same text. An agent that already runs may need a restart to see it.

Run it again after you install another Fabric release: it replaces the text of the old one, and does nothing when the text is the same. `fabric skills rm` removes the files.

Fabric never replaces or removes a file it did not write. It knows its own by a digest in the last line, so a skill you edited counts as yours. `add` then changes nothing, names the file and fails with the reason `skill_not_ours`. `rm` leaves it where it is and says so.

## Read the commands as data

```sh
fabric --llms
fabric run --llms
```

`fabric --llms` prints one line for each command: its name and what it does. Add `--json` for one document, `{ "commands": [{ "command", "summary" }] }`. After a group, as in `fabric node --llms`, it lists that group.

After a command it prints that command's arguments as a [JSON Schema](https://json-schema.org/draft/2020-12/schema), and runs nothing. `x-cli` says how to write each argument, `x-conflicts-with` which ones it cannot be used with, `x-usage` holds the usage line and `x-examples` what the help shows. The [options every command takes](reference/cli.md) are left out, as in the help of a command. A few rules between arguments show only in the usage line, and in the error of a run that breaks them.

Both come from the definitions the command line is parsed with, so they always describe the release you run.

## Follow the next command

A command that worked names the one that comes next, where there is one, as an error names the one that gets past it. A person reads it on standard error. With `--json` it is the first entry of `next`: `command` to show, `argv` to run, and `when`, if something must be true first. For a batch the steps are:

| After | Next |
|---|---|
| `fabric init` | `fabric run --goal <TEXT> --plan` |
| `fabric run --goal <TEXT> --plan` | the same command without `--plan` |
| `fabric run "<OBJECTIVE>" --agents <N>` | `fabric run --approve <DIGEST>` |
| `fabric run` | `fabric ps <BATCH> --watch` |
| `fabric ps <BATCH> --watch`, `fabric run --follow` | `fabric diff <BATCH>` |
| `fabric diff <BATCH>` | `fabric accept <BATCH> --all`, or the jobs that changed something |
| `fabric run --issues <LABEL>` | `fabric ps <BATCH> --watch` |
| `fabric accept <BATCH> --all` | the same with `--apply <DIGEST>`. For a batch of [issues](guides/issues.md), a second entry with `--pr <DIGEST>` |

`fabric job new` names `job run`, and `job suspend` names `job resume`. Where `when` says that the user agrees, an agent should ask first. A command that ends the work, such as an applied patch, names nothing, and inside a job no command does.

## Inside a job

An agent that Fabric started is inside a job. If it ran `fabric run` there, a job would start jobs, and each of those could start more. So the node sets `FABRIC_IN_JOB=1` for every process it starts for a job: the agent, a task's program and a setup step. Where it finds that variable, the `fabric` command runs only what reads or leaves a note:

- `ps`, `diff`, `inspect`, `audit export`, `doctor`, `init --check`, `gc` without `--yes`, `skills add --plan`, and `help`
- `node id`, `node ls` and `node ping`
- `job status`, `job ls`, `job log` and `job import`
- `managed status`, `managed ls`, `managed inspect`, `managed placement-plan` and `managed note`
- `facade inspect`, `facade watch`, `codex-runner status` and the `psf` commands
- `checkpoint-fork` and every `workspace` command but `accept`, which make copies of their own

Everything else is refused before it does anything, with the reason `inside_job` and exit code 1. That covers starting or continuing a job, `invite`, `join`, `connect` and `node add`, starting or stopping a node, and `accept`. A command added to Fabric later is refused too, until it is listed as one that only reads.

```text
Error: Can't use fabric run inside a Fabric job. Finish the work in this folder: Fabric collects it, and the person who started the job takes it from there. To see the jobs, run `fabric ps`.

  To continue, run:
    fabric ps
```

A worker on another machine or in a cloud sandbox runs its own node, and that node sets the variable for the agents it starts. It needs a Fabric release that has this rule.

### What this does not protect against

This stops accidents. It is not a security boundary. An agent that wants to get around it can: it may clear the variable, or talk to the node's socket without the `fabric` command. The variable also gets lost where a process does not pass its environment on, for example in a container or an SSH session the agent opens itself, or when an agent is configured to give its shell only a few variables. To confine an agent you do not trust, use the agent's own sandbox, or run it on a machine that holds nothing you need to protect.

A test suite that runs `fabric` against a node of its own should clear `FABRIC_IN_JOB` for those commands, as Fabric's own tests do.
