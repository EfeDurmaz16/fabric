# ADR 0036: GitHub issues to one draft pull request

Status: proposed, 2026-12-27

## Context

A batch takes its goals from the command line and ends as a patch in the checkout. Teams keep the goals in GitHub issues and want the result as a pull request. Both ends are on GitHub, and both can go wrong in ways a local batch cannot.

What can go wrong, worst first:

1. **A stranger writes the prompt.** On a public repository anyone can open an issue, and its text goes to an agent that runs commands as the user.
2. **Work leaves the machine that nobody agreed to.** A pull request carries every commit its base does not have, so a user's private commits would go along with the patch.
3. **An issue is closed that nobody worked on**, or whose work was dropped when edits clashed.
4. **A crash between the push and the pull request.** The next run could make a second branch and a second pull request.
5. **The same label is used twice** and starts a second paid agent for the same issue. A start that was cut short has the same effect.
6. **A value from GitHub becomes an option or shell text**: a label, a branch, a repository name.
7. **A token ends up in a log or a file.**

## Decision

1. Fabric asks GitHub through the user's `gh` and pushes with the user's `git`. It never reads, prints or stores a token. Each value is one argument of its own. The text of the pull request goes over standard input. A label, repository or branch that starts with a dash is refused.
2. `fabric run --issues LABEL` takes an issue only when GitHub names its author an owner, member or collaborator. `gh issue list` does not return that, so Fabric reads `author_association` from the REST API with `gh api`. The rest are listed with the reason, and `--any-author` takes them after their full text was shown.
3. Fabric shows the repository and the issues and asks before it starts anything. `--yes` is for scripts. The text shown is the text used: it is read once.
4. The goal marks the issue as a description copied from GitHub, with its number and URL. That tells the agent where the text comes from. It does not make the text safe.
5. One batch takes at most 10 issues, as `--agents` does, and 32 KiB of text for each. Over a limit nothing starts. Nothing is cut.
6. The batch file on this machine records each issue's number and URL beside its job. An issue in any such file is skipped, whatever became of the job, unless `--again` is given. A start that was cut short is finished under its own batch ID, or refused when the issues, options or commit changed since. No protocol changes.
7. `fabric accept BATCH ... --pr DIGEST` stands beside `--apply DIGEST` and passes the same checks in the same code: verified results, a clean checkout, the digest of the preview, and the `fabric-verify` receipt where the checkout has that script.
8. The base commit must be on the default branch on GitHub. Otherwise the command refuses, so no other commit goes along.
9. The commit is built in an index of its own. The working tree, the index and the current branch stay as they are. The branch name follows from the batch and its jobs, so a second run finds the branch and the pull request of the first. A branch that holds anything else is never replaced, and nothing is forced.
10. `Closes #N` is written only for an issue whose job is in the patch. An issue whose job changed nothing, or whose edits an agent dropped when it merged a clash, is named as staying open. The title and text hold issue numbers and no text from an issue, since that could hold a `Closes` or a mention of its own.

## Alternatives

- **The GitHub API with a token of Fabric's own.** Fabric would have to keep a secret that `gh` already keeps.
- **Ask for each author's permission level.** It is more exact than the association. It is one more request for each author, and GitHub's page does not say who may ask. This can be added without a change to the command.
- **Skip an issue only while its job is open or not accepted.** Fabric would need a record of what was accepted, and an accepted patch that was thrown away would start the issue again without a word. `--again` says it plainly.
- **Record the issue with the job on the node.** It would need a protocol change. The batch file is already the only place that knows the order of the goals.
- **Commit in the checkout and switch branches.** A crash would leave the user on another branch.

## Consequences

- `MEMBER` means a member of the organization that owns the repository, and `COLLABORATOR` someone invited to it. Neither proves write access.
- The record of started issues is on one machine. Another machine does not know about it.
- Without the batch files, for example after `fabric uninstall` removed the state directory, the issues are free again.
- The commit is not signed, and commit hooks do not run on it. Push hooks do.
- Issue comments, images and linked pages are not read.
- The tests use a fake `gh`, fake agents and a bare repository on disk. No test talks to GitHub.
