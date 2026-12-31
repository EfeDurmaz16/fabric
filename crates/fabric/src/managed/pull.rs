//! `fabric accept BATCH --pr DIGEST`: the approved patch as one draft pull
//! request that closes the issues of the jobs in it.
//!
//! Invariant: the working tree, the index and the current branch are never
//! touched. The commit is built beside them, and nothing exists on GitHub
//! until a person said yes to the exact repository, branch and text. The
//! branch name follows from the batch and its jobs, so a second run finds
//! what the first one left and never makes another branch or pull request.
use std::collections::{BTreeMap, BTreeSet};

use std::fmt::Write as _;
use std::io::Write as _;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use anyhow::{Context, Result, ensure};
use fabric_core::id::ChunkId;
use serde_json::{Value, json};

use super::accept::git;
use super::batch::IssueRef;
use crate::github::{Repository, refused};
use crate::update::last_line;

/// What `accept` approved.
pub(super) struct Approved<'a> {
    pub(super) project: &'a Path,
    pub(super) head: &'a str,
    pub(super) patch: &'a Path,
    pub(super) files: &'a BTreeSet<String>,
    pub(super) batch: &'a str,
    pub(super) jobs: Vec<&'a str>,
    /// The issues whose job is in the patch.
    pub(super) closes: Vec<IssueRef>,
    /// The issues whose job is selected, and left nothing in the patch.
    pub(super) dropped: Vec<IssueRef>,
    /// An agent merged edits that clashed.
    pub(super) merged: bool,
    /// The owner's fabric-verify passed on the patch.
    pub(super) verified: bool,
    /// The same command again, for a failure.
    pub(super) command: String,
    pub(super) interactive: bool,
}

/// What a yes would do.
pub(super) struct Plan<'a> {
    approved: Approved<'a>,
    repository: Repository,
    remote: String,
    branch: String,
    title: String,
    body: String,
    /// The commit an earlier run left on the local branch.
    commit: Option<String>,
    pushed: bool,
}

pub(super) enum Found<'a> {
    /// An earlier run got to the end.
    Open(Value),
    Plan(Box<Plan<'a>>),
}

/// Git as the user runs it, with their sign-in, name and push hooks.
fn user_git(approved: &Approved<'_>) -> Command {
    let mut cmd = Command::new("git");
    cmd.current_dir(approved.project).stdin(Stdio::null());
    for name in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_COMMON_DIR",
        "GIT_NAMESPACE",
    ] {
        cmd.env_remove(name);
    }
    if !approved.interactive {
        cmd.env("GIT_TERMINAL_PROMPT", "0");
    }
    cmd
}

fn line(output: &Output) -> Result<String> {
    Ok(std::str::from_utf8(&output.stdout)?.trim().to_owned())
}

/// The host and `owner/name` a remote's URL names, in lower case.
fn slug(url: &str) -> Option<(String, String)> {
    let (host, path) = if let Some((scheme, rest)) = url.split_once("://") {
        ["https", "ssh"].contains(&scheme).then_some(())?;
        rest.split_once('/')?
    } else {
        url.split_once(':')?
    };
    let host = host.rsplit_once('@').map_or(host, |(_, host)| host);
    let host = if url.starts_with("ssh://") {
        host.split_once(':').map_or(host, |(host, _)| host)
    } else {
        host
    };
    let path = path.trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    Some((host.to_lowercase(), path.to_lowercase()))
}

/// The remote of this checkout whose every URL is the repository.
fn remote(approved: &Approved<'_>, repository: &Repository) -> Result<String> {
    let output = user_git(approved)
        .args([
            "config",
            "-z",
            "--get-regexp",
            r"^remote\..*\.(url|pushurl)$",
        ])
        .output()?;
    let mut remotes = BTreeMap::<&str, Vec<&str>>::new();
    let text = std::str::from_utf8(&output.stdout)?;
    for entry in text.split_terminator('\0') {
        let (key, url) = entry.split_once('\n').context("read the Git remotes")?;
        let name = key
            .strip_prefix("remote.")
            .and_then(|key| key.rsplit_once('.'))
            .context("read the Git remotes")?
            .0;
        remotes.entry(name).or_default().push(url);
    }
    let wanted = (
        repository.host.to_lowercase(),
        repository.name.to_lowercase(),
    );
    let mut fit = remotes
        .into_iter()
        .filter(|(name, urls)| {
            !name.starts_with('-') && urls.iter().all(|url| slug(url).as_ref() == Some(&wanted))
        })
        .map(|(name, _)| name)
        .collect::<Vec<_>>();
    fit.sort_by_key(|name| *name != "origin");
    fit.first().map(|name| (*name).to_owned()).ok_or_else(|| {
        refused(
            "no_matching_remote",
            format!(
                "No Git remote of this checkout is {}. Add one with git remote add, then run this again. Nothing was pushed.",
                repository.url
            ),
        )
    })
}

/// The commits `branches` are at on GitHub now.
fn on_github(
    approved: &Approved<'_>,
    remote: &str,
    branches: [&str; 2],
) -> Result<[Option<String>; 2]> {
    let refs = branches.map(|branch| format!("refs/heads/{branch}"));
    let output = user_git(approved)
        .args(["ls-remote", "--", remote])
        .args(&refs)
        .output()?;
    if !output.status.success() {
        return Err(refused(
            "remote_unreachable",
            format!(
                "Git cannot read the remote {remote}. {} Nothing was pushed.",
                last_line(&output.stderr)
            ),
        ));
    }
    let text = std::str::from_utf8(&output.stdout)?;
    Ok(refs.map(|name| {
        text.lines()
            .filter_map(|line| line.split_once('\t'))
            .find(|(_, found)| *found == name)
            .map(|(commit, _)| commit.to_owned())
    }))
}

/// A pull request carries every commit its base does not have. The user's
/// own unpublished commits must not go along.
fn published(approved: &Approved<'_>, remote: &str, base: &str, tip: &str) -> Result<()> {
    let known = git(approved.project)?
        .args(["cat-file", "-e", &format!("{tip}^{{commit}}")])
        .output()?;
    if !known.status.success() {
        // Only the objects. No branch, and not FETCH_HEAD.
        let fetched = user_git(approved)
            .args([
                "fetch",
                "--quiet",
                "--no-tags",
                "--no-write-fetch-head",
                "--no-recurse-submodules",
                "--refmap=",
                "--",
                remote,
                &format!("refs/heads/{base}"),
            ])
            .output()?;
        ensure!(
            fetched.status.success(),
            "Git cannot fetch {base} from {remote}. {}",
            last_line(&fetched.stderr)
        );
    }
    let ancestor = git(approved.project)?
        .args(["merge-base", "--is-ancestor", approved.head, tip])
        .output()?;
    if !ancestor.status.success() {
        return Err(refused(
            "commits_not_on_github",
            format!(
                "This checkout has commits that {base} on GitHub does not have, and the pull request would carry them too. Get them into {base} first, or run the batch from a checkout of {base}. Nothing was pushed."
            ),
        ));
    }
    Ok(())
}

/// The tree of HEAD with the patch, built in an index of its own.
fn tree(approved: &Approved<'_>) -> Result<String> {
    let scratch = tempfile::tempdir()?;
    let run = |args: &[&str], patch: Option<&Path>| -> Result<Output> {
        let output = git(approved.project)?
            .env("GIT_INDEX_FILE", scratch.path().join("index"))
            .args(args)
            .args(patch)
            .output()?;
        ensure!(
            output.status.success(),
            "Git could not build the commit. {}",
            last_line(&output.stderr)
        );
        Ok(output)
    };
    run(&["read-tree", approved.head], None)?;
    run(
        &["apply", "--cached", "-p2", "--whitespace=nowarn"],
        Some(approved.patch),
    )?;
    line(&run(&["write-tree"], None)?)
}

/// The commit on the local branch, when it is this patch on this HEAD.
fn earlier(approved: &Approved<'_>, branch: &str) -> Result<Option<String>> {
    let found = git(approved.project)?
        .args(["rev-parse", "--verify", "--quiet"])
        .arg(format!("refs/heads/{branch}^{{commit}}"))
        .output()?;
    if !found.status.success() {
        return Ok(None);
    }
    let commit = line(&found)?;
    let shape = git(approved.project)?
        .args([
            "rev-parse",
            &format!("{commit}^{{tree}}"),
            &format!("{commit}^@"),
        ])
        .output()?;
    if line(&shape)? != format!("{}\n{}", tree(approved)?, approved.head) {
        return Err(refused(
            "branch_exists",
            format!(
                "The local branch {branch} already holds something else than this patch on this commit. Fabric does not replace it. Rename or delete it, then run this again. Nothing was pushed."
            ),
        ));
    }
    Ok(Some(commit))
}

fn numbers(issues: &[IssueRef]) -> String {
    let numbers = issues
        .iter()
        .map(|issue| format!("#{}", issue.number))
        .collect::<Vec<_>>();
    match numbers.split_last() {
        Some((last, rest)) if !rest.is_empty() => format!("{} and {last}", rest.join(", ")),
        _ => numbers.concat(),
    }
}

/// Only numbers come from the issues. A title could hold a `Closes #N` of
/// its own, or a mention.
fn write_up(approved: &Approved<'_>) -> (String, String) {
    let some = &approved.closes;
    let title = format!(
        "fix: address {} {}",
        if some.len() == 1 { "issue" } else { "issues" },
        numbers(some)
    );
    let mut body = String::new();
    for issue in some {
        let _ = writeln!(body, "Closes #{}", issue.number);
    }
    body.push_str("\nOne agent worked on each issue on its own copy. Fabric combined the results into this one change and checked it for clashes.");
    if approved.merged {
        body.push_str(" Some edits clashed, and an agent merged them.");
    }
    body.push_str(if approved.verified {
        " The fabric-verify script of the checkout it came from passed on the combined change."
    } else {
        " No check of the project ran on the combined change."
    });
    body.push('\n');
    if !approved.dropped.is_empty() {
        body.push_str("\nNothing of the work on ");
        body.push_str(&numbers(&approved.dropped));
        body.push_str(" is in it, so that stays open.\n");
    }
    (title, body)
}

/// Reads everything a yes depends on, and writes nothing that shows.
pub(super) fn prepare(approved: Approved<'_>) -> Result<Found<'_>> {
    if approved.closes.is_empty() {
        return Err(refused(
            "no_issues",
            "No job of a GitHub issue is in this patch, so there is no pull request to open. --pr is for a batch that fabric run --issues started.".into(),
        ));
    }
    let repository = Repository::of(approved.project)?;
    for issue in approved.closes.iter().chain(&approved.dropped) {
        ensure!(
            issue.url == format!("{}/issues/{}", repository.url, issue.number),
            "the issues of this batch are not in {}, the repository gh names for this checkout",
            repository.name
        );
    }
    let mut jobs = approved.jobs.clone();
    jobs.sort_unstable();
    let id = ChunkId::of(&serde_json::to_vec(&("pull-v1", approved.batch, jobs))?).to_string();
    let branch = format!("fabric/issues-{id:.12}");
    ensure!(
        branch != repository.default_branch,
        "refusing to push to the default branch"
    );
    if let Some(pull) = repository.pull_request(approved.project, &branch)? {
        return Ok(Found::Open(json!({
            "outcome": "unchanged", "repository": repository.name, "branch": branch,
            "pull_request": pull.url, "state": pull.state.to_lowercase(),
        })));
    }
    let remote = remote(&approved, &repository)?;
    let [base, there] = on_github(&approved, &remote, [&repository.default_branch, &branch])?;
    let base = base.context("the default branch is not on the remote")?;
    published(&approved, &remote, &repository.default_branch, &base)?;
    let commit = earlier(&approved, &branch)?;
    if there.is_some() && there != commit {
        return Err(refused(
            "branch_exists",
            format!(
                "The branch {branch} is already on GitHub, and it is not the commit this checkout has for this patch. Fabric never forces a push. Open the pull request from that branch on GitHub, or delete the branch there and run this again."
            ),
        ));
    }
    let (title, body) = write_up(&approved);
    Ok(Found::Plan(Box::new(Plan {
        approved,
        repository,
        remote,
        branch,
        title,
        body,
        commit,
        pushed: there.is_some(),
    })))
}

impl Plan<'_> {
    pub(super) fn document(&self) -> Value {
        json!({
            "repository": self.repository.name, "remote": self.remote, "branch": self.branch,
            "base": self.repository.default_branch, "draft": true,
            "title": self.title, "body": self.body,
            "closes": self.approved.closes.iter().map(|i| i.number).collect::<Vec<_>>(),
        })
    }

    pub(super) fn lines(&self) -> Vec<String> {
        let mut lines = vec![
            format!(
                "Repository {} on {}, through the Git remote {}",
                self.repository.name, self.repository.host, self.remote
            ),
            if self.pushed {
                format!("Branch     {}, on GitHub already", self.branch)
            } else {
                format!("Branch     {}, new", self.branch)
            },
            format!(
                "Into       {}, as a draft. Nothing is merged.",
                self.repository.default_branch
            ),
            format!("Title      {}, also the commit message", self.title),
            "Text".to_owned(),
        ];
        lines.extend(self.body.lines().map(|line| format!("  | {line}")));
        lines.push("Files".to_owned());
        lines.extend(self.approved.files.iter().map(|file| format!("  {file:?}")));
        lines
    }

    fn commit(&self) -> Result<String> {
        if let Some(commit) = &self.commit {
            return Ok(commit.clone());
        }
        let tree = tree(&self.approved)?;
        let mut child = user_git(&self.approved)
            .args(["commit-tree", &tree, "-p", self.approved.head, "-F", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let _ = child
            .stdin
            .take()
            .context("open the input of git")?
            .write_all(format!("{}\n", self.title).as_bytes());
        let made = child.wait_with_output()?;
        ensure!(
            made.status.success(),
            "Git could not make the commit. {} Nothing was pushed.",
            last_line(&made.stderr)
        );
        let commit = line(&made)?;
        // The empty old value: only where no such branch exists yet.
        let named = git(self.approved.project)?
            .args([
                "update-ref",
                &format!("refs/heads/{}", self.branch),
                &commit,
                "",
            ])
            .output()?;
        ensure!(
            named.status.success(),
            "Git could not make the branch {}. Nothing was pushed.",
            self.branch
        );
        Ok(commit)
    }

    /// Commits, pushes and opens the draft, after the yes.
    pub(super) fn publish(&self) -> Result<Value> {
        let commit = self.commit()?;
        let again = &self.approved.command;
        if !self.pushed {
            // No force: GitHub refuses when the branch appeared meanwhile.
            let pushed = user_git(&self.approved)
                .args([
                    "push",
                    "--quiet",
                    "--no-follow-tags",
                    "--no-recurse-submodules",
                    "--",
                    &self.remote,
                    &format!("{commit}:refs/heads/{}", self.branch),
                ])
                .output()?;
            if !pushed.status.success() {
                return Err(refused(
                    "push_failed",
                    format!(
                        "Git could not push. {} The commit is on the local branch {}, and no pull request was opened. To try again, run `{again}`.",
                        last_line(&pushed.stderr),
                        self.branch
                    ),
                ));
            }
        }
        let url = self
            .repository
            .open_draft(
                self.approved.project,
                &self.branch,
                &self.title,
                &self.body,
            )
            .map_err(|error| {
                refused(
                    "pull_request_failed",
                    format!(
                        "The branch {} is on GitHub in {}, and the pull request may be missing: {error:#} To go on, run `{again}`. It finds the branch and pushes nothing twice.",
                        self.branch, self.repository.name
                    ),
                )
            })?;
        let mut doc = self.document();
        doc["outcome"] = json!("created");
        doc["commit"] = json!(commit);
        doc["pull_request"] = json!(url);
        doc["state"] = json!("open");
        Ok(doc)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_remote_is_the_repository_only_by_host_and_name() {
        let wanted = Some(("github.com".to_owned(), "acme/widgets".to_owned()));
        for url in [
            "https://github.com/acme/widgets",
            "https://github.com/Acme/widgets.git",
            "https://someone@github.com/acme/widgets/",
            "git@github.com:acme/widgets.git",
            "ssh://git@github.com:22/acme/widgets.git",
        ] {
            assert_eq!(slug(url), wanted, "{url}");
        }
        for url in [
            "https://github.com.example.org/acme/widgets",
            "https://github.com:8443/acme/widgets",
            "https://github.com/acme/widgets-fork",
            "https://github.com@example.org/acme/widgets",
            "file:///acme/widgets",
            "/srv/acme/widgets",
        ] {
            assert_ne!(slug(url), wanted, "{url}");
        }
    }
}
