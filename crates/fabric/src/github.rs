//! The few questions Fabric asks GitHub, through the user's own `gh`.
//!
//! Invariant: Fabric never sees a token. `gh` holds the sign-in, and each
//! value goes to it as one argument of its own or on its standard input,
//! never through a shell.
use std::io::{ErrorKind, Write};
use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::{Context, Result, ensure};
use fabric_client::api::RefusalKind;
use serde::Deserialize;

use crate::{Refused, update};

/// One page of the REST API is at most this long.
const PAGE: usize = 100;
/// The exit code of `gh` when it needs a sign-in (`gh help exit-codes`).
const SIGNED_OUT: i32 = 4;

pub(crate) fn refused(reason: &str, message: String) -> anyhow::Error {
    Refused::local(RefusalKind::Failed, reason, message).into()
}

fn gh(root: &Path, args: &[&str], input: &str) -> Result<Vec<u8>> {
    let child = Command::new("gh")
        .args(args)
        .current_dir(root)
        .env("GH_PROMPT_DISABLED", "1")
        .env("GH_NO_UPDATE_NOTIFIER", "1")
        // Either would mix a log of the requests into what is read here.
        .env_remove("GH_DEBUG")
        .env_remove("DEBUG")
        .env_remove("GH_FORCE_TTY")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn();
    let mut child = match child {
        Err(e) if e.kind() == ErrorKind::NotFound => {
            return Err(refused(
                "gh_missing",
                "This needs the GitHub CLI, gh, and it is not on the PATH. Install it from https://cli.github.com, then sign in with `gh auth login`.".into(),
            ));
        }
        other => other.context("run the GitHub CLI")?,
    };
    // A gh that failed early may not read it. Its exit code says so.
    let _ = child
        .stdin
        .take()
        .context("open the input of gh")?
        .write_all(input.as_bytes());
    let output = child.wait_with_output()?;
    if output.status.code() == Some(SIGNED_OUT) {
        return Err(refused(
            "gh_signed_out",
            "The GitHub CLI is not signed in. Sign in with `gh auth login`, then run this again."
                .into(),
        ));
    }
    if !output.status.success() {
        return Err(refused(
            "gh_failed",
            format!(
                "The GitHub CLI failed at gh {}. {}",
                args.iter().take(2).copied().collect::<Vec<_>>().join(" "),
                update::last_line(&output.stderr)
            ),
        ));
    }
    Ok(output.stdout)
}

/// The repository `gh` resolves for a checkout.
#[derive(Debug)]
#[cfg_attr(test, derive(Deserialize))]
pub(crate) struct Repository {
    /// `owner/name`.
    pub(crate) name: String,
    pub(crate) url: String,
    pub(crate) host: String,
    pub(crate) default_branch: String,
}

impl Repository {
    pub(crate) fn of(root: &Path) -> Result<Self> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct View {
            name_with_owner: String,
            url: String,
            default_branch_ref: Option<Branch>,
        }
        #[derive(Deserialize)]
        struct Branch {
            name: String,
        }
        let answer = gh(
            root,
            &[
                "repo",
                "view",
                "--json",
                "nameWithOwner,url,defaultBranchRef",
            ],
            "",
        )?;
        let view: View = serde_json::from_slice(&answer)
            .context("the answer of gh about the repository does not read")?;
        let default_branch = view
            .default_branch_ref
            .map(|branch| branch.name)
            .filter(|name| !name.is_empty())
            .context("the repository on GitHub has no default branch yet")?;
        Self::checked(view.name_with_owner, view.url, default_branch)
    }

    // These become arguments of gh and git later.
    fn checked(name: String, url: String, default_branch: String) -> Result<Self> {
        let plain = |text: &str, more: &str| {
            !text.is_empty()
                && !text.starts_with('-')
                && text
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || more.contains(c))
        };
        let host = url
            .strip_prefix("https://")
            .and_then(|rest| rest.strip_suffix(&format!("/{name}")))
            .unwrap_or_default()
            .to_owned();
        ensure!(
            plain(&host, ".-:")
                && name.split('/').count() == 2
                && name.split('/').all(|part| plain(part, "._-"))
                && !default_branch.starts_with('-')
                && !default_branch.chars().any(char::is_control),
            "gh named a repository or a branch Fabric does not accept"
        );
        Ok(Self {
            name,
            url,
            host,
            default_branch,
        })
    }

    /// The form `gh --repo` takes on any host.
    fn full(&self) -> String {
        format!("{}/{}", self.host, self.name)
    }

    /// The open issues with `label`, oldest first. `gh issue list` does not
    /// say what the author is to the repository; the REST API does.
    pub(crate) fn issues(&self, root: &Path, label: &str) -> Result<Vec<Issue>> {
        let answer = gh(
            root,
            &[
                "api",
                &format!("repos/{}/issues", self.name),
                "--hostname",
                &self.host,
                "--method",
                "GET",
                // A raw field is sent as it is written, whatever it starts with.
                "--raw-field",
                &format!("labels={label}"),
                "--raw-field",
                "state=open",
                "--raw-field",
                "sort=created",
                "--raw-field",
                "direction=asc",
                "--raw-field",
                &format!("per_page={PAGE}"),
            ],
            "",
        )?;
        let mut found: Vec<Issue> = serde_json::from_slice(&answer)
            .context("the answer of gh about the issues does not read")?;
        if found.len() >= PAGE {
            return Err(refused(
                "too_many_issues",
                format!(
                    "{PAGE} or more open issues and pull requests in {} have this label. Use a label with fewer. Nothing was started.",
                    self.name
                ),
            ));
        }
        // The API returns pull requests as issues too.
        found.retain(|issue| issue.pull_request.is_none());
        for issue in &found {
            ensure!(
                issue.html_url == format!("{}/issues/{}", self.url, issue.number),
                "GitHub returned an issue of another repository"
            );
        }
        Ok(found)
    }

    /// The pull request from `branch` of this repository, in any state. One
    /// from a fork can have a branch of the same name.
    pub(crate) fn pull_request(&self, root: &Path, branch: &str) -> Result<Option<PullRequest>> {
        let answer = gh(
            root,
            &[
                "pr",
                "list",
                "--repo",
                &self.full(),
                "--head",
                branch,
                "--state",
                "all",
                "--limit",
                "100",
                "--json",
                "url,state,isCrossRepository",
            ],
            "",
        )?;
        let found: Vec<PullRequest> = serde_json::from_slice(&answer)
            .context("the answer of gh about pull requests does not read")?;
        Ok(found.into_iter().find(|pull| !pull.is_cross_repository))
    }

    /// Opens a draft and returns its URL.
    pub(crate) fn open_draft(
        &self,
        root: &Path,
        branch: &str,
        title: &str,
        body: &str,
    ) -> Result<String> {
        let answer = gh(
            root,
            &[
                "pr",
                "create",
                "--repo",
                &self.full(),
                "--draft",
                "--base",
                &self.default_branch,
                "--head",
                branch,
                "--title",
                title,
                "--body-file",
                "-",
            ],
            body,
        )?;
        String::from_utf8_lossy(&answer)
            .lines()
            .map(str::trim)
            .find(|line| line.starts_with(&format!("{}/pull/", self.url)))
            .map(str::to_owned)
            .context("gh named no pull request")
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct Issue {
    pub(crate) number: u64,
    pub(crate) html_url: String,
    pub(crate) title: String,
    #[serde(default)]
    pub(crate) body: Option<String>,
    #[serde(default)]
    user: Option<User>,
    /// What the author is to the repository. Missing counts as nothing.
    #[serde(default)]
    pub(crate) author_association: String,
    #[serde(default)]
    pull_request: Option<serde::de::IgnoredAny>,
}

#[derive(Debug, Deserialize)]
struct User {
    login: String,
}

impl Issue {
    /// GitHub shows a deleted account as `ghost`.
    pub(crate) fn author(&self) -> &str {
        self.user.as_ref().map_or("ghost", |user| &user.login)
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PullRequest {
    pub(crate) url: String,
    /// `OPEN`, `CLOSED` or `MERGED`.
    pub(crate) state: String,
    is_cross_repository: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_from_github_never_becomes_an_option() {
        let check = |name: &str, url: &str, branch: &str| {
            Repository::checked(name.into(), url.into(), branch.into())
        };
        let repo = check("a/b", "https://ghe.example.com/a/b", "main").unwrap();
        assert_eq!(repo.full(), "ghe.example.com/a/b");
        for (name, url, branch) in [
            ("-a/b", "https://github.com/-a/b", "main"),
            ("a/-b", "https://github.com/a/-b", "main"),
            ("a/b/c", "https://github.com/a/b/c", "main"),
            ("a/b", "https://github.com/a/other", "main"),
            ("a/b", "https://-x/a/b", "main"),
            ("a/b", "http://github.com/a/b", "main"),
            ("a/b", "https://github.com/a/b", "--force"),
        ] {
            assert!(check(name, url, branch).is_err(), "{name} {url} {branch}");
        }
    }
}
