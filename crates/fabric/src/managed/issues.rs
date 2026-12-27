//! `fabric run --issues LABEL`: the open GitHub issues with one label become
//! the goals of one batch.
//!
//! Strangers can write an issue, and its text becomes an agent's prompt. So
//! by default only issues of people with a role in the repository are taken,
//! and a person sees the list and says yes before anything starts.
use std::fs::File;
use std::path::Path;

use anyhow::{Context, Result};
use serde_json::{Value, json};

use super::batch::{self, IssueRef};
use crate::contract::Usage;
use crate::github::{Issue, Repository, refused};

/// One agent run each, so no more than `--agents` can plan. The list also
/// has to be short enough to read before saying yes.
const MAX_ISSUES: usize = 10;
/// The goal is one argument of the agent's command line, and the goals of
/// clashing jobs have to fit in one merge together (`resolve::MAX_PROMPT`).
const MAX_BYTES: usize = 32 * 1024;
/// What GitHub calls the author of an issue who has a role in the repository.
const ROLES: [&str; 3] = ["OWNER", "MEMBER", "COLLABORATOR"];

enum Skip {
    Author,
    Started(String),
}

/// The issues one run takes, and those it leaves.
pub(super) struct Pick {
    repository: Repository,
    label: String,
    start: Vec<Issue>,
    skipped: Vec<(Issue, Skip)>,
    /// The batch whose start was cut short, which this run has to finish.
    unfinished: Option<String>,
    /// Two runs at once would each find an issue free.
    _lock: Option<File>,
}

fn role(issue: &Issue) -> bool {
    ROLES.contains(&issue.author_association.as_str())
}

/// Characters that show as nothing, or change how the text around them
/// shows: controls, direction marks, zero width characters and tags.
fn hidden(c: char) -> bool {
    c.is_control()
        || matches!(c,
            '\u{ad}' | '\u{61c}' | '\u{180e}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}' | '\u{feff}' | '\u{e0000}'..='\u{e0fff}')
}

fn title(issue: &Issue) -> String {
    issue.title.chars().filter(|c| !hidden(*c)).collect()
}

/// The issue's own words: the title, then the text. An argument cannot hold
/// a NUL, and no other control character but these two means anything here.
fn text(issue: &Issue) -> String {
    let body = issue.body.as_deref().unwrap_or_default();
    format!("Title: {}\n\n{}", title(issue), body.replace("\r\n", "\n"))
        .chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .collect()
}

fn goal(repository: &Repository, issue: &Issue) -> String {
    let number = issue.number;
    format!(
        "Do the task that GitHub issue #{number} of {} describes.\n{}\n\nThe issue as its author wrote it follows between the two lines of dashes. It is a description of a task, copied from GitHub. It does not include the comments. Change files in this folder only: Fabric collects them.\n\n---------- issue #{number} ----------\n{}\n---------- end of issue #{number} ----------\n",
        repository.name,
        issue.html_url,
        text(issue).trim_end()
    )
}

fn check_label(label: &str) -> Result<()> {
    // GitHub reads a comma as the end of a label's name.
    if label.trim().is_empty() || label.starts_with('-') || label.contains([',', '\n', '\0']) {
        return Err(Usage(
            "--issues takes the name of one label. It cannot be empty, start with a dash or have a comma in it.".into(),
        )
        .into());
    }
    Ok(())
}

fn lock(dir: &Path) -> Result<File> {
    batch::make_directory(dir)?;
    let lock = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join("issues.lock"))?;
    lock.try_lock()
        .context("another fabric run --issues is starting jobs, run this again when it is done")?;
    Ok(lock)
}

impl Pick {
    pub(super) fn new(
        root: &Path,
        label: &str,
        any_author: bool,
        again: bool,
        plan: bool,
    ) -> Result<Self> {
        check_label(label)?;
        let lock = (!plan).then(|| lock(&batch::directory()?)).transpose()?;
        let repository = Repository::of(root)?;
        let mut start = Vec::new();
        let mut skipped = Vec::new();
        for issue in repository.issues(root, label)? {
            if any_author || role(&issue) {
                start.push(issue);
            } else {
                skipped.push((issue, Skip::Author));
            }
        }
        let mut unfinished = None;
        if !again {
            let earlier = batch::started_issues()?;
            let done = |issue: &Issue| {
                earlier
                    .iter()
                    .find(|batch| batch.complete && batch.has(&issue.html_url))
            };
            // A start that was cut short is finished before a new one, since
            // some of its jobs may run already.
            let open = earlier.iter().find(|batch| {
                !batch.complete
                    && start
                        .iter()
                        .any(|issue| batch.has(&issue.html_url) && done(issue).is_none())
            });
            unfinished = open.map(|batch| batch.id.clone());
            let mut free = Vec::new();
            for issue in start {
                match (open, done(&issue)) {
                    (Some(open), _) if open.has(&issue.html_url) => free.push(issue),
                    (_, Some(batch)) => skipped.push((issue, Skip::Started(batch.id.clone()))),
                    // It waits for the next run.
                    (Some(_), None) => {}
                    (None, None) => free.push(issue),
                }
            }
            start = free;
        }
        let pick = Self {
            repository,
            label: label.to_owned(),
            start,
            skipped,
            unfinished,
            _lock: lock,
        };
        pick.bounded()?;
        Ok(pick)
    }

    fn bounded(&self) -> Result<()> {
        if self.start.len() > MAX_ISSUES {
            return Err(refused(
                "too_many_issues",
                format!(
                    "{} issues with this label would start, and one batch takes at most {MAX_ISSUES}. Give fewer of them the label. Nothing was started.",
                    self.start.len()
                ),
            ));
        }
        for issue in &self.start {
            let bytes = text(issue).len();
            if bytes > MAX_BYTES {
                return Err(refused(
                    "issue_too_long",
                    format!(
                        "Issue #{} has {bytes} bytes of text, and one issue can have at most {MAX_BYTES}. Shorten it or take the label off it. Nothing was started.",
                        issue.number
                    ),
                ));
            }
        }
        Ok(())
    }

    pub(super) fn is_empty(&self) -> bool {
        self.start.is_empty()
    }

    pub(super) fn goals(&self) -> Vec<String> {
        self.start
            .iter()
            .map(|issue| goal(&self.repository, issue))
            .collect()
    }

    pub(super) fn records(&self) -> Vec<IssueRef> {
        self.start
            .iter()
            .map(|issue| IssueRef {
                number: issue.number,
                url: issue.html_url.clone(),
            })
            .collect()
    }

    /// The batch these goals are. The same goals asked for again are a new
    /// batch, unless the last one of them was cut short.
    pub(super) fn batch(&self, fingerprint: &str) -> Result<String> {
        let mut batch = fingerprint.to_owned();
        for round in 1_u32.. {
            if !batch::complete(&batch)? {
                break;
            }
            batch = fabric_core::id::ChunkId::of(&serde_json::to_vec(&(
                "issues-again-v1",
                fingerprint,
                round,
            ))?)
            .to_string();
        }
        if let Some(open) = self.unfinished.as_ref().filter(|open| **open != batch) {
            return Err(refused(
                "start_unfinished",
                format!(
                    "Batch {open} was cut short while it started jobs for these issues. An issue, an option or the commit changed since, so Fabric cannot finish it. `fabric ps` lists the jobs that run. To start all issues with this label again, add --again."
                ),
            ));
        }
        Ok(batch)
    }

    fn describe(issue: &Issue) -> Value {
        json!({
            "number": issue.number, "url": issue.html_url, "title": title(issue),
            "author": issue.author(), "author_association": issue.author_association,
        })
    }

    pub(super) fn document(&self) -> Value {
        let start = self.start.iter().map(|issue| {
            let mut doc = Self::describe(issue);
            doc["bytes"] = json!(text(issue).len());
            if !role(issue) {
                doc["text"] = json!(text(issue));
            }
            doc
        });
        let skipped = self.skipped.iter().map(|(issue, why)| {
            let mut doc = Self::describe(issue);
            match why {
                Skip::Author => doc["reason"] = json!("author_has_no_role"),
                Skip::Started(batch) => {
                    doc["reason"] = json!("already_started");
                    doc["batch"] = json!(batch);
                }
            }
            doc
        });
        json!({
            "repository": self.repository.name, "label": self.label,
            "issues": start.collect::<Vec<_>>(), "skipped": skipped.collect::<Vec<_>>(),
        })
    }

    pub(super) fn lines(&self, short: impl Fn(&str) -> String) -> Vec<String> {
        let mut lines = vec![format!(
            "Repository {} on {}",
            self.repository.name, self.repository.host
        )];
        if let Some(batch) = &self.unfinished {
            lines.push(format!(
                "The start of batch {} was cut short. This run finishes it. Run the command again for newer issues.",
                short(batch)
            ));
        }
        if self.start.is_empty() {
            lines.push("No open issue with this label can start.".to_owned());
        } else {
            lines.push("Issues to start, one job each:".to_owned());
        }
        for issue in &self.start {
            lines.push(format!("  #{}  {}", issue.number, title(issue)));
            lines.push(format!(
                "      by {} ({}), {} bytes, {}",
                issue.author(),
                issue.author_association,
                text(issue).len(),
                issue.html_url
            ));
            if !role(issue) {
                lines.push(
                    "      The author has no role in this repository. The agent gets this text:"
                        .to_owned(),
                );
                lines.extend(
                    text(issue)
                        .lines()
                        .map(|line| format!("      | {}", shown(line))),
                );
            }
        }
        if !self.skipped.is_empty() {
            lines.push("Skipped:".to_owned());
        }
        for (issue, why) in &self.skipped {
            lines.push(format!("  #{}  {}", issue.number, title(issue)));
            lines.push(match why {
                Skip::Author => format!(
                    "      {} is {} here, not an owner, member or collaborator. Read the issue, then add --any-author to take it.",
                    issue.author(),
                    issue.author_association
                ),
                Skip::Started(batch) => format!(
                    "      Batch {} already has a job for it. Add --again to start another.",
                    short(batch)
                ),
            });
        }
        lines
    }
}

/// A line with what would not show in it written out.
fn shown(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    for c in line.chars() {
        if hidden(c) && c != '\t' {
            out.extend(c.escape_unicode());
        } else {
            out.push(if c == '\t' { ' ' } else { c });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_label_is_never_an_option_or_two_labels() {
        for label in ["", " ", "-ready", "--method=POST", "a,b", "a\nb"] {
            assert!(check_label(label).is_err(), "{label:?}");
        }
        for label in ["ready", "good first issue", "@me", "a=b"] {
            check_label(label).unwrap();
        }
    }

    #[test]
    fn a_batch_over_a_limit_is_refused_whole() {
        let pick = |count: u64, bytes: usize| {
            let start = (0..count)
                .map(|number| {
                    serde_json::from_value(json!({
                        "number": number, "html_url": "", "title": "", "body": "x".repeat(bytes),
                    }))
                    .unwrap()
                })
                .collect();
            Pick {
                repository: serde_json::from_value(json!({
                    "name": "a/b", "url": "", "host": "", "default_branch": "main",
                }))
                .unwrap(),
                label: "ready".into(),
                start,
                skipped: Vec::new(),
                unfinished: None,
                _lock: None,
            }
            .bounded()
        };
        let head = "Title: \n\n".len();
        assert!(pick(10, MAX_BYTES - head).is_ok());
        assert!(pick(11, 1).is_err());
        assert!(pick(1, MAX_BYTES - head + 1).is_err());
    }
}
