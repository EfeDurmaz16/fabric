---
name: fabric
description: Runs several coding tasks at the same time on the user's own machines with the fabric command, each in its own copy of the repository, then compares the results and applies one checked patch. Use when the user asks to split work over several agents or machines, to run tasks in parallel, or names Fabric.
---

# Fabric

Fabric starts coding agents (Claude Code, Codex) as jobs on the user's machines. Every job works in its own copy of Git HEAD, so it does not see uncommitted edits, and the user's checkout stays as it is until a patch is applied.

Use it for tasks that do not depend on each other and that each fit in one goal. Do a single small task yourself: every job is a full agent run on the user's model account.

## Steps

Work at the root of the Git repository.

1. Check that a node runs and an agent is signed in. Without a node, `fabric init` starts one.

   ```sh
   fabric init --check
   ```

2. See what would be sent. Nothing starts.

   ```sh
   fabric run --goal "<TASK>" --goal "<TASK>" --plan
   ```

3. Start the jobs. Keep the `batch` it answers with. A job knows only its goal, so name the files and what done means.

   ```sh
   fabric run --goal "<TASK>" --goal "<TASK>" --json
   ```

4. Wait for them, then compare.

   ```sh
   fabric ps <BATCH> --watch --json
   fabric diff <BATCH>
   ```

5. Preview the combined patch. This needs a clean checkout.

   ```sh
   fabric accept <BATCH> --all
   ```

   It prints the command that applies exactly this patch. Show the patch to the user, and run that command only after they agree.

## Rules

- With `--json` a command prints one JSON document. A failure is one JSON line on standard error, and its `next` field holds the command to run.
- Adding a machine (`fabric invite`, `fabric join`) is the user's decision.
- If `FABRIC_IN_JOB` is set, you are inside a job. Do the task in this folder and start no jobs.
