# From GitHub issues to one pull request

Fabric can take the open issues with one label, give each to an agent, and open one draft pull request with the combined result.

## Before you start

- Install the [GitHub CLI](https://cli.github.com) and sign in with `gh auth login`. Fabric uses that sign-in and never sees the token.
- Run the commands in a clean checkout of the repository, on a commit that is on its default branch on GitHub.
- Set up the fleet as in [First fleet](../start/first-fleet.md).

**An issue becomes an agent's prompt.** Anyone can open an issue on a public repository, and the agent runs commands as you. Read an issue before you say yes to it. Fabric tells the agent that the text comes from GitHub, and that does not make the text safe.

## Start the jobs

```sh
fabric run --issues ready --plan
fabric run --issues ready
```

The first command shows the repository, the issues and the plan, and starts nothing. The second shows the issues and asks. A script adds `--yes`.

Fabric takes an issue when GitHub says that its author is an owner, a member or a collaborator. GitHub calls every member of the organization a member, also one without write access. Other issues are listed as skipped. To take those too, add `--any-author`. Fabric then prints their full text, with hidden characters written out, before it asks.

One batch takes at most 10 issues, with 32 KiB of text each. Over a limit nothing starts. Comments are not read, so put what matters in the issue.

`--include`, `--harness`, `--model` and `--no-restart` work as they do with `--goal`.

### Run the same label again

An issue that already has a job in a batch on this machine is skipped, even if the job failed or its patch was applied. The list names the batch. To start all issues with the label again, add `--again`.

If the first start was cut short, the same command finishes it. If an issue or the commit changed since, Fabric refuses and says so. `fabric ps` shows what runs.

## Open the pull request

```sh
fabric ps <BATCH> --watch
fabric accept <BATCH> --all
fabric accept <BATCH> --all --pr <DIGEST>
```

The second command shows the patch and its digest. The third takes exactly that patch. It passes the same checks as `--apply`, shows the repository, the branch, the title, the text and the files, and asks. A script adds `--yes`.

After the yes, Fabric makes one commit on a new branch, pushes that branch and opens a draft. It does not merge, does not force, and does not push to the default branch. Your files and your current branch stay as they are. The new branch stays in your checkout too.

The text has a `Closes #N` line for each issue whose job is in the patch. GitHub closes those issues when the pull request is merged. To leave an issue out, name the jobs you want with `--job` instead of `--all`.

If two jobs changed the same lines, [an agent merges them](../fleet-console.md#when-jobs-conflict) before the preview. If nothing of a job is in the result, its issue stays open and the text says so.

The commit is not signed, and commit hooks do not run on it. Push hooks do.

## When it stops halfway

Run the same command again. The branch name follows from the batch and the jobs, so Fabric finds what is there. If the branch is on GitHub and the pull request is not, it only opens the pull request. If both are there, it prints the address and changes nothing. That is also true for a pull request that was closed or merged.

| Reason in `--json` | What to do |
|---|---|
| `gh_missing`, `gh_signed_out` | Install `gh`, or run `gh auth login`. |
| `too_many_issues`, `issue_too_long` | Use the label on fewer issues, or shorten the issue. |
| `start_unfinished` | Look at `fabric ps`, then add `--again` if you want new jobs. |
| `no_matching_remote` | Add a Git remote for the repository that `gh` names. |
| `commits_not_on_github` | Your checkout has commits that the default branch on GitHub does not have. Get them in first. |
| `branch_exists` | The branch holds something else. Look at it, then rename or delete it. |
| `push_failed`, `pull_request_failed` | Read the message, then run the same command again. |
