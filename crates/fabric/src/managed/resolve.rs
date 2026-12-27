//! Edits that Git cannot merge go to an agent, not to a person. The agent
//! works in a private copy that holds the original and what each task wrote,
//! and its result is reviewed and approved like any other.
//!
//! Invariant: nothing here writes to the checkout. A merge is found again by
//! its inputs, so the approval of a preview never starts a second agent.
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use fabric_client::Client;
use fabric_client::api::ManagedReviewPreviewRequest;
use fabric_core::harness::HarnessKind;
use fabric_core::id::{ChunkId, JobId};
use fabric_core::path::RelPath;
use fabric_harness::ModelName;
use fabric_store::policy::IgnorePolicy;
use serde::Serialize;

use super::{accept, batch, diff, follow, source};
use crate::contract;

/// Where the agent finds the versions to merge. Removed from its result.
const INPUTS: &str = "fabric-merge";
/// A failed merge gets one more agent, then a person.
const ROUNDS: usize = 2;
/// The whole request, the goals and the file list, is one command line
/// argument of the agent. Linux takes at most 128 KiB in one.
const MAX_PROMPT: usize = 100 * 1024;
const POLL: Duration = Duration::from_millis(500);

/// One task whose edits take part: its goal and the files it changed.
pub(super) struct Task {
    pub(super) job: String,
    pub(super) goal: String,
    pub(super) harness: HarnessKind,
    /// Each changed path; `false` when the task deleted it.
    pub(super) changed: BTreeMap<String, bool>,
}

/// What a merge needs, collected by `accept`.
pub(super) struct Merge<'a> {
    pub(super) project: &'a Path,
    /// The verified copy of the checkout every task started from.
    pub(super) base: &'a Path,
    /// `new` holds the edits Git merged, `versions/N` what task N wrote.
    pub(super) stage: &'a Path,
    pub(super) tasks: Vec<Task>,
    /// Every path any task changed.
    pub(super) changed: &'a BTreeSet<String>,
    /// The paths Git could not merge. Empty when the edits merged as text and
    /// the owner's check failed on the result.
    pub(super) conflicts: &'a BTreeSet<String>,
    /// The owner's check that a repair is for.
    pub(super) script: Option<String>,
    /// The model the tasks ran with, when the batch named one.
    pub(super) model: Option<ModelName>,
    /// The exact outputs being merged.
    pub(super) selection: String,
}

/// The agent's finished merge.
#[derive(Clone, Serialize)]
pub(super) struct Merged {
    pub(super) batch: String,
    pub(super) job: String,
    pub(super) files: BTreeSet<String>,
    /// Files whose merge is what one task wrote, by its job.
    pub(super) one_sided: BTreeMap<String, String>,
    /// Files that are the original again, with the jobs that had changed them.
    pub(super) undone: BTreeMap<String, Vec<String>>,
    #[serde(skip)]
    pub(super) request: ManagedReviewPreviewRequest,
}

/// How far a call may go on its own.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Start {
    /// Only find a merge that exists.
    Never,
    /// Start an agent when there is none.
    IfMissing,
    /// The last merge failed the owner's check: start the next one.
    Again,
}

impl Merge<'_> {
    /// Whether `merged` has nothing of what `job` wrote.
    pub(super) fn dropped(&self, merged: &Merged, job: &str) -> bool {
        self.tasks
            .iter()
            .filter(|task| task.job == job)
            .all(|task| {
                task.changed.keys().all(|name| {
                    merged.undone.contains_key(name)
                        || merged.one_sided.get(name).is_some_and(|kept| kept != job)
                })
            })
    }

    fn id(&self, round: usize) -> Result<String> {
        // A repair answers one script. When the owner changes it, the edits
        // that merged as text are judged again.
        let bytes = if self.conflicts.is_empty() {
            serde_json::to_vec(&("merge-v1", &self.selection, "check", &self.script, round))?
        } else {
            serde_json::to_vec(&("merge-v1", &self.selection, "conflict", round))?
        };
        Ok(ChunkId::of(&bytes).to_string())
    }

    /// The files the agent is asked about.
    fn asked(&self) -> &BTreeSet<String> {
        if self.conflicts.is_empty() {
            self.changed
        } else {
            self.conflicts
        }
    }

    /// Finds or makes the merge. `None` when there is none and `start` does
    /// not allow one.
    pub(super) async fn settle(
        &self,
        client: &Client,
        start: Start,
        run: &contract::Run,
    ) -> Result<Option<(Merged, tempfile::TempDir)>> {
        let mut newest = None;
        for round in 0..ROUNDS {
            if batch::exists(&self.id(round)?)? {
                newest = Some(round);
            }
        }
        let mut round = match (newest, start) {
            (None, Start::Never) => return Ok(None),
            (None, _) => 0,
            (Some(round), Start::Again) => round + 1,
            (Some(round), _) => round,
        };
        let mut earlier = None;
        if start == Start::Again && round > 0 {
            earlier = self.outcome(client, round - 1, start, run).await?.ok();
        }
        let mut reason = "its result did not pass fabric-verify".to_owned();
        while round < ROUNDS {
            if !batch::complete(&self.id(round)?)? {
                if start == Start::Never {
                    if self.conflicts.is_empty() {
                        return Ok(None);
                    }
                    bail!("the merge by an agent failed: {reason}. Preview again to retry it");
                }
                self.submit(
                    client,
                    round,
                    earlier.as_ref().map(|(_, dir)| dir.path()),
                    run,
                )
                .await?;
            }
            match self.outcome(client, round, start, run).await? {
                Ok(found) => return Ok(Some(found)),
                // The edits still merge as text, and that is what a person sees
                // when no agent could repair them.
                Err(_) if start == Start::Never && self.conflicts.is_empty() => return Ok(None),
                Err(why) => {
                    run.notes()
                        .print(&[format!("The merge did not work: {why}.")])?;
                    reason = why;
                    earlier = None;
                }
            }
            round += 1;
        }
        bail!(
            "agents could not merge these jobs: {reason}. Compare them with fabric diff, then choose with --job"
        )
    }

    async fn submit(
        &self,
        client: &Client,
        round: usize,
        earlier: Option<&Path>,
        run: &contract::Run,
    ) -> Result<()> {
        let dir = private("fabric-merge-")?;
        self.lay_out(dir.path(), earlier)?;
        let names = accept::files(dir.path())?
            .into_keys()
            .map(PathBuf::from)
            .collect::<Vec<_>>();
        let staged = source::stage(dir.path(), &names)?;
        ensure!(
            staged.files.len() == names.len(),
            "a file to merge is excluded by Fabric policy"
        );
        let harness = &self.tasks.first().context("no task to merge")?.harness;
        let prompt = self.prompt(round, earlier.is_some());
        ensure!(
            prompt.len() <= MAX_PROMPT,
            "these jobs have too much text in their goals for one merge, choose with --job"
        );
        run.notes().print(&[if self.conflicts.is_empty() {
            "The combined edits fail fabric-verify. An agent is fixing them.".to_owned()
        } else {
            format!(
                "{} changed by more than one job. An agent is merging them. Your files stay as they are.",
                match self.conflicts.len() {
                    1 => "1 file was".to_owned(),
                    n => format!("{n} files were"),
                }
            )
        }])?;
        batch::submit_merge(
            client,
            staged,
            prompt,
            (harness.clone(), self.model.clone()),
            self.id(round)?,
            run,
        )
        .await
    }

    /// The tree the agent starts from: everything Git merged, the original
    /// where it could not, and the versions beside it.
    fn lay_out(&self, root: &Path, earlier: Option<&Path>) -> Result<()> {
        let base = accept::files(self.base)?;
        ensure!(
            !base
                .keys()
                .chain(self.changed)
                .any(|name| name.split('/').next() == Some(INPUTS)),
            "the project has its own {INPUTS} directory, select one job"
        );
        if let Some(earlier) = earlier {
            for (name, version) in accept::files(earlier)? {
                accept::copy(&earlier.join(&name), &root.join(&name), &version)?;
            }
        } else {
            let new = self.stage.join("new");
            let merged = accept::files(&new)?;
            for name in base.keys().chain(self.changed).collect::<BTreeSet<_>>() {
                let (from, version) =
                    if self.changed.contains(name) && !self.conflicts.contains(name) {
                        (&new, merged.get(name))
                    } else {
                        (&self.base.to_owned(), base.get(name))
                    };
                if let Some(version) = version {
                    accept::copy(&from.join(name), &root.join(name), version)?;
                }
            }
        }
        for name in self.asked() {
            if let Some(version) = base.get(name) {
                let to = root.join(INPUTS).join("original").join(name);
                if accept::is_text(&self.base.join(name))? {
                    accept::copy(&self.base.join(name), &to, version)?;
                }
            }
            for n in 1..=self.tasks.len() {
                let from = self.stage.join("versions").join(n.to_string());
                if from.join(name).exists() && accept::is_text(&from.join(name))? {
                    let version = accept::version(&from.join(name))?;
                    let to = root.join(INPUTS).join(format!("task-{n}")).join(name);
                    accept::copy(&from.join(name), &to, &version)?;
                }
            }
        }
        Ok(())
    }

    fn prompt(&self, round: usize, continues: bool) -> String {
        let mut text = String::from(
            "Several tasks changed this project at the same time, each from the same original. \
             Merge their edits so that every task's goal holds in one result.\n\n",
        );
        for (i, task) in self.tasks.iter().enumerate() {
            let _ = writeln!(text, "Task {}: {}", i + 1, task.goal);
        }
        text.push_str(if self.conflicts.is_empty() {
            "\nTheir edits are already in the project files and merged as text, but the project's \
             check fails on the result. Find what the edits break in each other and fix it. \
             Files they changed:\n"
        } else {
            "\nEdits that merged as text are already in the project files. These files still need you:\n"
        });
        for name in self.asked() {
            let _ = write!(text, "- {name}:");
            let mut first = true;
            for (i, task) in self.tasks.iter().enumerate() {
                let Some(kept) = task.changed.get(name) else {
                    continue;
                };
                let what = if *kept { "changed" } else { "deleted" };
                let _ = write!(
                    text,
                    "{} {what} by task {}",
                    if first { "" } else { "," },
                    i + 1
                );
                first = false;
            }
            text.push('\n');
        }
        let _ = write!(
            text,
            "\nFor each file, {INPUTS}/original/PATH is the original, when there was one, and \
             {INPUTS}/task-N/PATH is what task N wrote. Write the merged file to PATH itself. \
             Keep what every task set out to do. Do not just pick one side. Change another file \
             only when the merge needs it. Do not edit {INPUTS}, it is removed afterwards. \
             If you can run the project's tests, run them.\n"
        );
        if round > 0 {
            text.push_str(if continues {
                "\nThe project files hold an earlier merge that fails the project's check. Start from it and find the mistake.\n"
            } else {
                "\nAn earlier merge failed or left a file unmerged. Write every file listed above.\n"
            });
        }
        text
    }

    /// Waits for one merge. The inner error is a merge that did not work, in
    /// words for a person; the outer one is Fabric failing to find out.
    async fn outcome(
        &self,
        client: &Client,
        round: usize,
        start: Start,
        run: &contract::Run,
    ) -> Result<Result<(Merged, tempfile::TempDir), String>> {
        let id = self.id(round)?;
        let jobs = batch::batch_jobs(&id)?;
        let [job] = jobs.as_slice() else {
            bail!("invalid merge batch");
        };
        let every = (start != Start::Never).then_some(POLL);
        let Some(state) = follow::wait(client, job, run, every).await? else {
            bail!("an agent is still merging these jobs, follow it with fabric ps {id:.12}");
        };
        if state != "succeeded" {
            return Ok(Err(format!("its job {state}")));
        }
        let base = batch::batch_base(&id)?;
        let Some(request) = diff::selection(client, job.parse::<JobId>()?, base, &id, 0).await?
        else {
            return Ok(Err("its job left no verified output".to_owned()));
        };
        let dir = private("fabric-merged-")?;
        let usable = diff::with_preview(client, request, |root| {
            let child = root.join("child");
            // What the agent left is its answer, so an unusable tree is a
            // failed merge and gets the same second try.
            let files = match accept::files(&child) {
                Ok(files) => files,
                Err(why) => return Ok(Err(format!("{why:#}"))),
            };
            for (name, version) in files {
                if name.split('/').next() != Some(INPUTS) {
                    accept::copy(&child.join(&name), &dir.path().join(&name), &version)?;
                }
            }
            Ok(Ok(()))
        })
        .await?;
        if let Err(why) = usable {
            return Ok(Err(why));
        }
        match restage(self.project, self.base, dir.path()) {
            Ok((_, changed)) if changed.is_empty() => {
                return Ok(Err("it undid every edit".to_owned()));
            }
            Ok(_) => {}
            Err(why) => return Ok(Err(format!("{why:#}"))),
        }
        if let Some(name) = self.unmerged(dir.path())? {
            return Ok(Err(format!("it left {name:?} unmerged")));
        }
        Ok(Ok((
            Merged {
                batch: id,
                job: job.clone(),
                files: self.asked().clone(),
                one_sided: self.one_sided(dir.path())?,
                undone: self.undone(dir.path())?,
                request,
            },
            dir,
        )))
    }

    /// A conflicting file that is still the original was never merged: every
    /// task that conflicts on it wanted something else.
    fn unmerged(&self, result: &Path) -> Result<Option<String>> {
        for name in self.conflicts {
            if version_at(result, name)? == version_at(self.base, name)? {
                return Ok(Some(name.clone()));
            }
        }
        Ok(None)
    }

    fn one_sided(&self, result: &Path) -> Result<BTreeMap<String, String>> {
        let mut found = BTreeMap::new();
        for name in self.changed {
            let merged = version_at(result, name)?;
            // What Git merged from every task can equal one of them.
            if !self.conflicts.contains(name)
                && merged == version_at(&self.stage.join("new"), name)?
            {
                continue;
            }
            let authors = self.authors(name);
            for &(n, task) in &authors {
                let versions = self.stage.join("versions").join(n.to_string());
                if authors.len() > 1 && version_at(&versions, name)? == merged {
                    found.insert(name.clone(), task.job.clone());
                    break;
                }
            }
        }
        Ok(found)
    }

    fn undone(&self, result: &Path) -> Result<BTreeMap<String, Vec<String>>> {
        let mut found = BTreeMap::new();
        for name in self.changed {
            if version_at(result, name)? == version_at(self.base, name)? {
                let authors = self.authors(name);
                let jobs = authors.iter().map(|(_, task)| task.job.clone());
                found.insert(name.clone(), jobs.collect());
            }
        }
        Ok(found)
    }

    /// The tasks that changed `name`, with their numbers.
    fn authors(&self, name: &str) -> Vec<(usize, &Task)> {
        (1..)
            .zip(&self.tasks)
            .filter(|(_, task)| task.changed.contains_key(name))
            .collect()
    }
}

/// Lays `result` against `base` as `old` and `new` for the patch.
pub(super) fn restage(
    project: &Path,
    base: &Path,
    result: &Path,
) -> Result<(tempfile::TempDir, BTreeSet<String>)> {
    let stage = accept::patch_directory()?;
    let (before, after) = (accept::files(base)?, accept::files(result)?);
    let mut policy = IgnorePolicy::default();
    policy.load_fabricignore(base)?;
    let mut changed = BTreeSet::new();
    for name in before.keys().chain(after.keys()).collect::<BTreeSet<_>>() {
        if before.get(name) == after.get(name) {
            continue;
        }
        if let Some(version) = before.get(name) {
            accept::copy(
                &base.join(name),
                &stage.path().join("old").join(name),
                version,
            )?;
        } else {
            accept::check_new(project, name, &policy)?;
        }
        if let Some(version) = after.get(name) {
            accept::copy(
                &result.join(name),
                &stage.path().join("new").join(name),
                version,
            )?;
        }
        changed.insert(name.clone());
    }
    Ok((stage, changed))
}

fn version_at(root: &Path, name: &str) -> Result<Option<diff::Version>> {
    RelPath::parse(name)?;
    let path = root.join(name);
    match path.symlink_metadata() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
        Ok(_) => Ok(Some(accept::version(&path)?)),
    }
}

fn private(prefix: &str) -> Result<tempfile::TempDir> {
    use std::os::unix::fs::PermissionsExt as _;
    Ok(tempfile::Builder::new()
        .prefix(prefix)
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()?)
}
