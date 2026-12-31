//! Apply exactly the reviewed outputs, without staging or committing them,
//! or hand them to `pull` for one draft pull request.
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use fabric_client::Client;
use fabric_client::api::ManagedReviewPreviewRequest;
use fabric_core::id::ChunkId;
use fabric_core::path::RelPath;
use fabric_store::policy::IgnorePolicy;
use serde_json::json;

use super::resolve::{Merge, Merged, Start, Task};
use super::{batch, diff, fleet, pull, resolve, source};
use crate::{Notes, Refused, contract, next};

// What the owner lets the check run on: one previewed result, or whatever the
// jobs and an agent's merge of them turn out to be.
#[derive(Clone, Debug)]
enum Verify {
    Any,
    Exact(String),
}

impl std::str::FromStr for Verify {
    type Err = std::convert::Infallible;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Ok(match value {
            "any" => Self::Any,
            digest => Self::Exact(digest.to_owned()),
        })
    }
}

#[derive(Debug, clap::Args)]
#[command(group(clap::ArgGroup::new("selection").required(true).args(["jobs", "all"])))]
pub(crate) struct Args {
    /// Batch ID from fabric run.
    batch: String,
    /// Verified job to include. Repeat to combine compatible edits.
    #[arg(long = "job", value_name = "JOB")]
    jobs: Vec<String>,
    /// Include every job. Each must have a verified, nonempty edit.
    #[arg(long)]
    all: bool,
    /// Run the owner's Git-local fabric-verify script on the previewed changes.
    /// Without a digest, check whatever the jobs and their merge produced, and
    /// let an agent repair a combination that fails.
    /// Only verify trusted code. The disposable copy is not a sandbox.
    #[arg(long, value_name = "DIGEST", num_args = 0..=1, default_missing_value = "any", conflicts_with_all = ["apply", "pr"])]
    verify: Option<Verify>,
    /// Apply only the exact digest from a previous preview.
    #[arg(long, value_name = "DIGEST", conflicts_with = "pr")]
    apply: Option<String>,
    /// Open one draft pull request with exactly this digest from a previous preview.
    /// It closes the GitHub issues whose jobs are in the patch. Asks before it pushes.
    /// For a batch from fabric run --issues. The checkout stays as it is.
    #[arg(long, value_name = "DIGEST")]
    pr: Option<String>,
    /// Push and open the pull request without asking.
    #[arg(long, requires = "pr")]
    yes: bool,
    /// Start no agent when two jobs changed the same lines. Choose with --job.
    #[arg(long)]
    no_merge: bool,
}

impl Args {
    /// The digest of the one result the user approved.
    fn approved(&self) -> Option<&String> {
        self.apply.as_ref().or(self.pr.as_ref())
    }

    // A digest names one exact result, so it never changes that result.
    fn start(&self) -> Start {
        if self.no_merge
            || self.approved().is_some()
            || matches!(self.verify, Some(Verify::Exact(_)))
        {
            Start::Never
        } else {
            Start::IfMissing
        }
    }

    fn resolve_jobs(&mut self, jobs: &[String]) -> Result<Vec<usize>> {
        if self.all {
            self.jobs.extend_from_slice(jobs);
        }
        let mut selected = BTreeSet::new();
        self.jobs
            .iter()
            .map(|job| {
                let index = jobs
                    .iter()
                    .position(|j| j == job)
                    .context("job is outside the selected batch")?;
                ensure!(selected.insert(index), "duplicate job");
                Ok(index)
            })
            .collect()
    }
}

pub(super) fn git(root: &Path) -> Result<Command> {
    let mut cmd = Command::new("git");
    cmd.current_dir(root)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").context("missing PATH")?)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args([
            "--no-optional-locks",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.hooksPath=/dev/null",
        ]);
    Ok(cmd)
}

fn clean_head(root: &Path) -> Result<String> {
    let top = git(root)?.args(["rev-parse", "--show-toplevel"]).output()?;
    ensure!(
        top.status.success()
            && top.stdout.strip_suffix(b"\n") == Some(root.as_os_str().as_encoded_bytes()),
        "run fabric accept at the root of your Git checkout"
    );
    let head = git(root)?
        .args(["rev-parse", "--verify", "HEAD"])
        .output()?;
    ensure!(head.status.success(), "expected a Git commit");
    let status = git(root)?
        .args([
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--ignore-submodules=none",
        ])
        .output()?;
    ensure!(
        status.status.success() && status.stdout.is_empty(),
        "fabric accept requires a clean Git checkout including untracked files"
    );
    Ok(String::from_utf8(head.stdout)?.trim_end().to_owned())
}

// Git represents only the executable bit. Review materialization strips write
// permissions, so other mode bits must not become edits.
pub(super) fn files(root: &Path) -> Result<BTreeMap<String, diff::Version>> {
    let mut entries = diff::tree(root)?;
    entries.retain(|_, entry| entry.kind != "directory");
    for (name, entry) in &mut entries {
        RelPath::parse(name)?;
        ensure!(
            entry.kind == "file" && !name.chars().any(char::is_control),
            "accept requires regular files with printable paths"
        );
        entry.mode &= 0o100;
    }
    Ok(entries)
}

pub(super) fn version(path: &Path) -> Result<diff::Version> {
    let meta = path.symlink_metadata()?;
    ensure!(meta.is_file(), "accept requires regular files");
    Ok(diff::Version {
        kind: "file".to_owned(),
        mode: meta.permissions().mode() & 0o100,
        blake3: Some(ChunkId::of(&diff::file_bytes(path)?).to_string()),
    })
}

pub(super) fn is_text(path: &Path) -> Result<bool> {
    let bytes = diff::file_bytes(path)?;
    Ok(!bytes.contains(&0) && std::str::from_utf8(&bytes).is_ok())
}

pub(super) fn copy(from: &Path, to: &Path, expected: &diff::Version) -> Result<()> {
    fs::create_dir_all(to.parent().context("missing patch directory")?)?;
    let bytes = diff::file_bytes(from)?;
    ensure!(
        Some(ChunkId::of(&bytes).to_string()) == expected.blake3,
        "review file changed"
    );
    let mut out = fs::File::create_new(to).context("conflicting output paths")?;
    out.write_all(&bytes)?;
    out.set_permissions(fs::Permissions::from_mode(0o600 | expected.mode))?;
    Ok(())
}

// An ignored path can be invisible to Git status. Walk from the checkout root
// so even the existence check cannot follow a link outside the checkout.
pub(super) fn check_new(project: &Path, name: &str, policy: &IgnorePolicy) -> Result<()> {
    ensure!(
        !policy.denies_anywhere(&RelPath::parse(name)?)
            && !name.split('/').any(|p| p.eq_ignore_ascii_case(".fabric")),
        "output excluded by Fabric policy: {name:?}"
    );
    let mut path = project.to_owned();
    for part in name.split('/') {
        path.push(part);
        match path.symlink_metadata() {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
            Ok(meta) => ensure!(meta.is_dir(), "output path already exists: {name:?}"),
        }
    }
    anyhow::bail!("output collides with a directory: {name:?}")
}

// Merge only private copies. The clean checkout, each input and the final
// combined patch are all checked again before a digest can authorize a write.
// Returns false when the edits need someone who understands them.
fn combine(
    stage: &Path,
    name: &str,
    child: &Path,
    original: Option<&diff::Version>,
    revised: Option<&diff::Version>,
) -> Result<bool> {
    let old = stage.join("old").join(name);
    let new = stage.join("new").join(name);
    let current = new.exists().then(|| version(&new)).transpose()?;
    if current.as_ref() == revised {
        return Ok(true);
    }
    // Neither Git nor an agent merges anything else, whatever the two did.
    for (exists, path) in [
        (original.is_some(), old.clone()),
        (current.is_some(), new.clone()),
        (revised.is_some(), child.join(name)),
    ] {
        ensure!(!exists || is_text(&path)?, "expected text");
    }
    let (Some(base), Some(edit), Some(current)) = (original, revised, current) else {
        return Ok(false);
    };
    ensure!(version(&old)? == *base, "incompatible bases");
    if base.mode != edit.mode || base.mode != current.mode {
        return Ok(false);
    }
    let input = tempfile::tempdir_in(stage)?;
    let incoming = input.path().join("incoming");
    copy(&child.join(name), &incoming, edit)?;
    // Only exit code zero means Git found a clean three way merge. Never
    // expose conflict markers or accept a best effort partial result.
    let output = input.path().join("merged");
    let status = git(stage)?
        .args(["merge-file", "--stdout", "--"])
        .arg(&new)
        .arg(&old)
        .arg(incoming)
        .stdout(fs::File::create_new(&output)?)
        .stderr(Stdio::null())
        .status()?;
    // Git reports the number of conflicts, or 255 when it could not merge.
    if matches!(status.code(), Some(1..=127)) {
        return Ok(false);
    }
    ensure!(status.success(), "Git could not merge");
    fs::write(new, diff::file_bytes(&output)?)?;
    Ok(true)
}

// What the selected jobs changed, and where they disagree.
#[derive(Default)]
struct Edits {
    changed: BTreeSet<String>,
    conflicts: BTreeSet<String>,
}

fn collect(
    review: &Path,
    project: &Path,
    stage: &Path,
    number: usize,
    edits: &mut Edits,
    scope: Option<&[String]>,
) -> Result<(source::Staged, BTreeMap<String, bool>)> {
    let base = review.join("target");
    let child = review.join("child");
    let before = files(&base)?;
    let after = files(&child)?;
    if let Some(names) = scope {
        // Scopes list existing files only. Deletion is allowed, but a
        // newly created path can never be part of this approved input.
        ensure!(
            before.keys().eq(names.iter()),
            "review input differs from the approved goal scope"
        );
        ensure!(
            after.keys().all(|name| before.contains_key(name)),
            "output outside the approved goal scope"
        );
    }
    let names = before.keys().map(PathBuf::from).collect::<Vec<_>>();
    ensure!(!names.is_empty(), "empty batch source");
    let local =
        source::stage(project, &names).context("cannot verify checkout against batch source")?;
    ensure!(
        files(local.path())? == before,
        "checkout differs from the batch source"
    );
    let mut policy = IgnorePolicy::default();
    policy.load_fabricignore(local.path())?;
    let versions = stage.join("versions").join(number.to_string());
    let mut changed = BTreeMap::new();
    for name in before.keys().chain(after.keys()).collect::<BTreeSet<_>>() {
        if before.get(name) == after.get(name) {
            continue;
        }
        changed.insert(name.clone(), after.contains_key(name));
        if let Some(revised) = after.get(name) {
            copy(&child.join(name), &versions.join(name), revised)?;
        }
        let there = stage.join("new");
        if after.contains_key(name)
            && let Some(other) = edits
                .changed
                .iter()
                .find(|other| nested(other, name) && there.join(other).is_file())
        {
            anyhow::bail!(
                "conflicting job edits: {other:?} and {name:?} cannot both be there, select one job"
            );
        }
        if !edits.changed.insert(name.clone()) {
            if edits.conflicts.contains(name) {
                ensure!(
                    !after.contains_key(name) || is_text(&child.join(name))?,
                    "conflicting job edits to {name:?}, select one job: expected text"
                );
            } else if !combine(stage, name, &child, before.get(name), after.get(name))
                .with_context(|| format!("conflicting job edits to {name:?}, select one job"))?
            {
                edits.conflicts.insert(name.clone());
            }
            continue;
        }
        if let Some(original) = before.get(name) {
            copy(&base.join(name), &stage.join("old").join(name), original)?;
        } else {
            check_new(project, name, &policy)?;
        }
        if let Some(revised) = after.get(name) {
            copy(&child.join(name), &stage.join("new").join(name), revised)?;
        }
    }
    Ok((local, changed))
}

// Whether one path needs a directory where the other is a file.
fn nested(a: &str, b: &str) -> bool {
    let under = |parent: &str, name: &str| {
        name.strip_prefix(parent)
            .is_some_and(|rest| rest.starts_with('/'))
    };
    under(a, b) || under(b, a)
}

pub(super) fn patch_directory() -> Result<tempfile::TempDir> {
    let stage = tempfile::Builder::new()
        .prefix("fabric-accept-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()?;
    for dir in ["old", "new"] {
        fs::create_dir(stage.path().join(dir))?;
    }
    Ok(stage)
}

fn patch(stage: &Path) -> Result<PathBuf> {
    let path = stage.join("changes.patch");
    let output = git(stage)?
        .args([
            "diff",
            "--no-index",
            "--binary",
            "--no-renames",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "--src-prefix=a/",
            "--dst-prefix=b/",
            "--",
            "old",
            "new",
        ])
        .stdout(fs::File::create_new(&path)?)
        .output()?;
    ensure!(
        output.status.code() == Some(1) && path.metadata()?.len() > 0,
        "no applicable changes or Git diff failed"
    );
    Ok(path)
}

fn apply(root: &Path, patch: &Path, check: bool) -> Result<()> {
    let mut cmd = git(root)?;
    cmd.args(["apply", "-p2", "--whitespace=nowarn"]);
    if check {
        cmd.arg("--check");
    }
    ensure!(
        cmd.arg(patch).output()?.status.success(),
        "Git refused the patch, check for conflicts and preview again"
    );
    Ok(())
}

// The owner installs a shell script in Git metadata, outside the staged source.
// Neither a checkout file nor a job's proposed edits can nominate a command.
pub(crate) fn read_owned(path: &Path) -> Result<Option<Vec<u8>>> {
    let file = match fs::File::options()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let meta = file.metadata()?;
    ensure!(
        meta.is_file()
            && meta.uid() == rustix::process::geteuid().as_raw()
            && meta.mode() & 0o022 == 0
            && meta.nlink() == 1,
        "Git-local policy requires an owner-controlled regular file without links or group/public writes"
    );
    let mut bytes = Vec::new();
    file.take(65_537).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= 65_536 && !bytes.contains(&0) && !bytes.trim_ascii().is_empty(),
        "expected a nonempty owner file up to 64 KiB"
    );
    Ok(Some(bytes))
}

pub(super) fn git_dir(project: &Path) -> Result<PathBuf> {
    let dir = git(project)?
        .args(["rev-parse", "--absolute-git-dir"])
        .output()?;
    ensure!(dir.status.success(), "cannot locate the Git directory");
    let dir = PathBuf::from(
        String::from_utf8(dir.stdout)?
            .strip_suffix('\n')
            .context("invalid Git path")?,
    )
    .canonicalize()?;
    ensure!(
        dir == project.join(".git") || !dir.starts_with(project),
        "Git-local policy requires Git metadata outside the source tree"
    );
    Ok(dir)
}

fn owner_script(project: &Path) -> Result<Option<Vec<u8>>> {
    read_owned(&git_dir(project)?.join("fabric-verify")).context("read Git-local fabric-verify")
}

// The receipt is local evidence of a successful execution. A preview can
// never be used as an apply token, even when a prior check already passed.
struct Check {
    script: Vec<u8>,
    script_digest: String,
    preview: String,
    passed: String,
    receipt: PathBuf,
    _lock: Option<fs::File>,
}

impl Check {
    fn new(script: Vec<u8>, selection: &str, args: &Args) -> Result<Self> {
        let script_digest = ChunkId::of(&script).to_string();
        let preview = ChunkId::of(&serde_json::to_vec(&(
            "verify-v1",
            selection,
            &script_digest,
        ))?)
        .to_string();
        let passed = ChunkId::of(format!("passed-v1:{preview}").as_bytes()).to_string();
        let receipt = crate::state_dir(&crate::home()?)?
            .root()
            .join(format!("verified-{preview}"));
        // Serialize CLI and dashboard callers across invalidation, execution
        // and publication or application. The receipt itself gets replaced.
        let lock = if args.verify.is_some() || args.approved().is_some() {
            let lock = fs::File::options()
                .create(true)
                .write(true)
                .truncate(false)
                .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
                .mode(0o600)
                .open(receipt.with_extension("lock"))?;
            lock.try_lock()
                .context("this selection is already being verified or applied")?;
            Some(lock)
        } else {
            None
        };
        Ok(Self {
            script,
            script_digest,
            preview,
            passed,
            receipt,
            _lock: lock,
        })
    }

    async fn execute(
        &self,
        checkout: &Path,
        patch: &Path,
        changed: &BTreeSet<String>,
    ) -> Result<Option<std::process::ExitStatus>> {
        // A failed retry must not leave a previous pass usable.
        match fs::remove_file(&self.receipt) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        apply(checkout, patch, false)?;
        // Git can skip paths if a temporary directory lives inside another
        // worktree. Confirm every intended addition, update and deletion.
        let stage = patch.parent().context("missing patch directory")?;
        let expected = files(&stage.join("new"))?;
        let actual = files(checkout)?;
        ensure!(
            changed.iter().all(|p| actual.get(p) == expected.get(p)),
            "disposable copy differs from the reviewed patch"
        );
        let home = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()?;
        let script = home.path().join("fabric-verify");
        fs::write(&script, &self.script)?;
        // Reduce accidental leakage. This still runs as the local user with
        // host filesystem and network access. Never forward command output.
        let mut child = tokio::process::Command::new("/bin/sh")
            .arg("-e")
            .arg(script)
            .current_dir(checkout)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", home.path())
            .env("TMPDIR", home.path())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .kill_on_drop(true)
            .spawn()?;
        let group = child.id().and_then(std::num::NonZeroU32::new);
        let result = tokio::time::timeout(Duration::from_mins(2), child.wait()).await;
        // A script can leave background processes even on a successful exit.
        if let Some(group) = group {
            crate::kill_pid_group(group);
        }
        if result.is_err() {
            child.wait().await?;
        }
        let status = result.context("combined verification timed out")??;
        Ok((!status.success()).then_some(status))
    }

    fn record(&self) -> Result<()> {
        let mut file = tempfile::NamedTempFile::new_in(
            self.receipt.parent().context("missing receipt directory")?,
        )?;
        file.write_all(self.passed.as_bytes())?;
        file.persist(&self.receipt)?;
        Ok(())
    }

    fn digest(&self, args: &Args) -> Result<&str> {
        if args.approved().is_some() {
            ensure!(
                read_owned(&self.receipt)?.as_deref() == Some(self.passed.as_bytes()),
                "missing successful verification, verify this selection first"
            );
        }
        if args.approved().is_some() || args.verify.is_some() {
            Ok(&self.passed)
        } else {
            Ok(&self.preview)
        }
    }
}

// A new policy cannot retroactively authorize jobs that saw the whole tree.
// Keep this gate local to accept so those jobs can still be inspected.
fn require_unscoped(project: &Path) -> Result<()> {
    let path = git_dir(project)?.join("fabric-scope.json");
    ensure!(
        read_owned(&path)?.is_none(),
        "scope changed since admission, resubmit this unscoped batch"
    );
    Ok(())
}

fn review_sources(project: &Path, batch: &str, count: usize) -> Result<diff::Sources> {
    let sources = diff::Sources::load(batch, count)?;
    if !sources.scoped() {
        require_unscoped(project)?;
    }
    Ok(sources)
}

fn scoped_checkout(
    project: &Path,
    batch: &str,
    sources: &diff::Sources,
) -> Result<Option<source::Staged>> {
    // The verifier runs locally on the entire approved project. A scoped
    // job's partial input would omit siblings and unrelated test fixtures.
    if !sources.scoped() {
        return Ok(None);
    }
    let full = source::stage(project, &[])?;
    batch::check_scoped_base(batch, &full)?;
    Ok(Some(full))
}

// The outputs a person selected, fixed for the whole call.
struct Selected<'a> {
    client: &'a Client,
    project: &'a Path,
    batch: &'a str,
    head: &'a str,
    jobs: Vec<String>,
    sources: diff::Sources,
    requests: Vec<(usize, ManagedReviewPreviewRequest)>,
}

// One complete result a person can approve: the jobs' edits merged by Git, or
// by an agent when `merged` is set.
struct Proposal {
    _stage: Option<tempfile::TempDir>,
    files: BTreeSet<String>,
    patch: PathBuf,
    bytes: Vec<u8>,
    hash: String,
    selection: String,
    merged: Option<Merged>,
}

impl Selected<'_> {
    fn propose(&self, stage: &Path, files: BTreeSet<String>) -> Result<Proposal> {
        self.build(stage, None, files, None)
    }

    fn propose_merge(
        &self,
        base: &Path,
        (merged, result): (Merged, tempfile::TempDir),
    ) -> Result<Proposal> {
        let (stage, files) = resolve::restage(self.project, base, result.path())?;
        let root = stage.path().to_owned();
        self.build(&root, Some(stage), files, Some(merged))
    }

    fn build(
        &self,
        root: &Path,
        stage: Option<tempfile::TempDir>,
        files: BTreeSet<String>,
        merged: Option<Merged>,
    ) -> Result<Proposal> {
        let patch = patch(root)?;
        let bytes = diff::file_bytes(&patch)?;
        let hash = ChunkId::of(&bytes).to_string();
        let parts = (
            "accept-v1",
            self.batch,
            self.project,
            self.head,
            &self.requests,
            &hash,
        );
        let selection = match &merged {
            None => serde_json::to_vec(&parts)?,
            Some(merged) => serde_json::to_vec(&(parts, &merged.batch, &merged.request))?,
        };
        Ok(Proposal {
            _stage: stage,
            files,
            patch,
            bytes,
            hash,
            selection: ChunkId::of(&selection).to_string(),
            merged,
        })
    }

    // Nothing may have moved between the review and the write.
    async fn confirm(&self, proposal: &Proposal, script: Option<&Vec<u8>>) -> Result<()> {
        let fresh = async |batch: &str, index, request: ManagedReviewPreviewRequest| {
            let job = request.input.job;
            let fresh = diff::selection(self.client, job, request.target, batch, index).await?;
            diff::confirm(request.input, fresh)
        };
        for &(index, request) in &self.requests {
            fresh(self.batch, index, request).await?;
        }
        if let Some(merged) = &proposal.merged {
            fresh(&merged.batch, 0, merged.request).await?;
        }
        ensure!(
            fleet::batch_jobs(self.batch)? == self.jobs
                && review_sources(self.project, self.batch, self.jobs.len())? == self.sources,
            "batch jobs or goal scopes changed during review"
        );
        ensure!(
            clean_head(self.project)? == self.head
                && owner_script(self.project)?.as_ref() == script,
            "checkout or verification command changed during review"
        );
        apply(self.project, &proposal.patch, true)
    }

    // Runs the owner's check when they asked for it. A combination that fails
    // goes to an agent, unless the owner approved that exact combination.
    async fn check(
        &self,
        args: &Args,
        base: &Path,
        merge: Option<&Merge<'_>>,
        mut proposal: Proposal,
        script: Option<Vec<u8>>,
        run: &contract::Run,
    ) -> Result<(Proposal, Option<Check>)> {
        loop {
            let check = script
                .clone()
                .map(|script| Check::new(script, &proposal.selection, args))
                .transpose()?;
            self.confirm(&proposal, script.as_ref()).await?;
            let Some(expected) = &args.verify else {
                return Ok((proposal, check));
            };
            let check =
                check.context("install an owner-approved Git-local fabric-verify script first")?;
            ensure!(
                !matches!(expected, Verify::Exact(digest) if *digest != check.preview),
                "stale verification, preview again"
            );
            let source = verification_base(self.project, self.batch, &self.sources, base)?;
            let failure = check
                .execute(source.path(), &proposal.patch, &proposal.files)
                .await?;
            let Some(status) = failure else {
                self.confirm(&proposal, script.as_ref()).await?;
                check.record()?;
                return Ok((proposal, Some(check)));
            };
            let failed = || format!("combined verification failed ({status})");
            let merge = merge
                .filter(|_| args.start() == Start::IfMissing)
                .with_context(failed)?;
            let found = merge
                .settle(self.client, Start::Again, run)
                .await?
                .with_context(failed)?;
            proposal = self.propose_merge(base, found)?;
        }
    }
}

// The owner's tree as the jobs saw it. A check changes its copy, so every
// check gets a new one.
fn verification_base(
    project: &Path,
    batch: &str,
    sources: &diff::Sources,
    base: &Path,
) -> Result<source::Staged> {
    if let Some(full) = scoped_checkout(project, batch, sources)? {
        return Ok(full);
    }
    let names = files(base)?
        .into_keys()
        .map(PathBuf::from)
        .collect::<Vec<_>>();
    source::stage(base, &names)
}

// Everything the selected jobs left, laid out in `stage`.
struct Gathered {
    base: source::Staged,
    requests: Vec<(usize, ManagedReviewPreviewRequest)>,
    tasks: Vec<Task>,
    edits: Edits,
}

async fn gather(
    client: &Client,
    project: &Path,
    args: &mut Args,
    jobs: &[String],
    sources: &diff::Sources,
    stage: &Path,
) -> Result<Gathered> {
    let mut edits = Edits::default();
    let mut requests = Vec::new();
    let mut tasks = Vec::new();
    let mut base = None;
    // Rebuild the same patch for a set of jobs in any argument order.
    let mut indices = args.resolve_jobs(jobs)?;
    indices.sort_unstable();
    let needs_base = args.verify.is_some() || indices.len() > 1;
    for index in indices {
        let job = &jobs[index];
        let (from, scope) = sources.goal(index)?;
        let request = diff::selection(client, job.parse()?, from, &args.batch, index)
            .await?
            .with_context(|| format!("job {job} has no verified output"))?;
        // A scope is compared with the whole source. The owner's script and
        // an agent that merges run on a copy of the first job's source.
        let whole = scope.is_some() || base.is_none() && needs_base;
        let (local, changed) = super::changes::review(client, project, request, whole, |root| {
            collect(root, project, stage, tasks.len() + 1, &mut edits, scope)
        })
        .await?;
        ensure!(!args.all || !changed.is_empty(), "job {job} has no edits");
        base.get_or_insert(local);
        requests.push((index, request));
        let record = client
            .managed_inspect(job.parse()?, |_| {})
            .await
            .map_err(Refused::from_client)?
            .job;
        tasks.push(Task {
            job: job.clone(),
            goal: record.goal,
            harness: record.harness,
            changed,
        });
    }
    Ok(Gathered {
        base: base.context("missing batch source")?,
        requests,
        tasks,
        edits,
    })
}

pub(crate) async fn run(client: &Client, mut args: Args, run: &contract::Run) -> Result<ExitCode> {
    args.batch = batch::resolve_id(&args.batch)?;
    let project = std::env::current_dir()?.canonicalize()?;
    let head = clean_head(&project)?;
    client.node_id(|_| {}).await.map_err(Refused::from_client)?;
    let jobs = fleet::batch_jobs(&args.batch)?;
    let sources = review_sources(&project, &args.batch, jobs.len())?;
    let stage = patch_directory()?;
    let Gathered {
        base,
        requests,
        tasks,
        edits,
    } = gather(client, &project, &mut args, &jobs, &sources, stage.path()).await?;
    let selected = Selected {
        client,
        project: &project,
        batch: &args.batch,
        head: &head,
        jobs,
        sources,
        requests,
    };
    let script = owner_script(&project)?;
    // --all refuses such a job. One that --job names has nothing to close.
    let idle = tasks
        .iter()
        .filter(|task| task.changed.is_empty())
        .map(|task| task.job.clone())
        .collect::<BTreeSet<_>>();
    // A merge is one more job over the whole source. Jobs that were each
    // allowed to see only some files have not agreed to that.
    let merge = (!selected.sources.scoped() && tasks.len() > 1)
        .then(|| {
            anyhow::Ok(Merge {
                project: &project,
                base: base.path(),
                stage: stage.path(),
                tasks,
                changed: &edits.changed,
                conflicts: &edits.conflicts,
                script: script
                    .as_ref()
                    .map(|script| ChunkId::of(script).to_string()),
                model: batch::batch_model(&args.batch)?,
                selection: ChunkId::of(&serde_json::to_vec(&selected.requests)?).to_string(),
            })
        })
        .transpose()?;
    let found = match &merge {
        None => None,
        Some(merge) if edits.conflicts.is_empty() => {
            merge.settle(client, Start::Never, run).await?
        }
        Some(merge) => merge.settle(client, args.start(), run).await?,
    };
    let proposal = if let Some(found) = found {
        selected.propose_merge(base.path(), found)?
    } else {
        if let Some(name) = edits.conflicts.first() {
            let merge = if merge.is_some() {
                ", or leave --no-merge out to let an agent merge them"
            } else {
                ""
            };
            anyhow::bail!("conflicting job edits to {name:?}, select one job{merge}");
        }
        selected.propose(stage.path(), edits.changed.clone())?
    };
    let (proposal, check) = selected
        .check(&args, base.path(), merge.as_ref(), proposal, script, run)
        .await?;
    let digest = match &check {
        Some(check) => check.digest(&args)?.to_owned(),
        None => proposal.selection.clone(),
    };
    if let Some(expected) = args.approved() {
        ensure!(
            *expected == digest,
            "stale approval, preview the selected jobs again"
        );
    }
    if args.pr.is_some() {
        return open_pull(
            &selected,
            &args,
            &proposal,
            &idle,
            merge.as_ref(),
            check.as_ref(),
            run,
        )
        .await;
    }
    if args.apply.is_some() {
        apply(&project, &proposal.patch, false)?;
    }
    let shown = (project.as_path(), head.as_str());
    report(&args, run, shown, proposal, &digest, check.as_ref())
}

/// Everything `--apply` checks has passed. What is left is GitHub's part.
async fn open_pull(
    selected: &Selected<'_>,
    args: &Args,
    proposal: &Proposal,
    idle: &BTreeSet<String>,
    merge: Option<&Merge<'_>>,
    check: Option<&Check>,
    run: &contract::Run,
) -> Result<ExitCode> {
    let issues = batch::batch_issues(selected.batch)?;
    let mut jobs = Vec::new();
    let mut closes = Vec::new();
    let mut dropped = Vec::new();
    for &(index, _) in &selected.requests {
        let job = selected.jobs[index].as_str();
        jobs.push(job);
        let Some(issue) = issues.get(index).cloned() else {
            continue;
        };
        let gone = idle.contains(job)
            || merge
                .zip(proposal.merged.as_ref())
                .is_some_and(|(merge, merged)| merge.dropped(merged, job));
        if gone {
            dropped.push(issue);
        } else {
            closes.push(issue);
        }
    }
    let found = pull::prepare(pull::Approved {
        project: selected.project,
        head: selected.head,
        patch: &proposal.patch,
        files: &proposal.files,
        batch: selected.batch,
        jobs,
        closes,
        dropped,
        merged: proposal.merged.is_some(),
        verified: check.is_some(),
        command: format!(
            "{} --pr {}",
            args.command(),
            args.pr.as_deref().unwrap_or_default()
        ),
        interactive: run.modes.interactive,
    })?;
    let mut doc = match found {
        pull::Found::Open(doc) => {
            run.notes().print(&[format!(
                "These jobs already have a pull request ({}). Nothing was pushed.",
                doc["state"].as_str().unwrap_or_default()
            )])?;
            doc
        }
        pull::Found::Plan(plan) => {
            run.notes().print(&plan.lines())?;
            if !args.yes
                && !contract::consent(
                    run,
                    "Push this branch and open the draft pull request? [y/N]",
                    "Nothing was pushed. fabric accept --pr needs a yes to this branch and this text.",
                    || plan.document(),
                )?
            {
                Notes::Stderr.print(&["Nothing was pushed."])?;
                return Ok(ExitCode::from(1));
            }
            // The question can stay open for long.
            selected
                .confirm(proposal, check.map(|check| &check.script))
                .await?;
            plan.publish()?
        }
    };
    if run.modes.json {
        doc["batch"] = json!(selected.batch);
        doc["jobs"] = json!(args.jobs);
        contract::print_document(run.modes, &doc)?;
    } else {
        Notes::Stdout.print(&[doc["pull_request"].as_str().unwrap_or_default()])?;
    }
    Ok(ExitCode::SUCCESS)
}

impl Args {
    /// The preview of the same jobs, to which `--apply` or `--verify` goes.
    fn command(&self) -> String {
        let selection = if self.all {
            "--all".to_owned()
        } else {
            format!("--job {}", self.jobs.join(" --job "))
        };
        format!("fabric accept {} {selection}", self.batch)
    }
}

fn report(
    args: &Args,
    run: &contract::Run,
    (project, head): (&Path, &str),
    proposal: Proposal,
    digest: &str,
    check: Option<&Check>,
) -> Result<ExitCode> {
    let Proposal {
        files,
        bytes,
        hash,
        merged,
        ..
    } = proposal;
    let applied = args.apply.is_some();
    let passed = applied || args.verify.is_some();
    let verification = check.map(|c| {
        json!({
            "status": if passed { "passed" } else { "pending" }, "script_digest": c.script_digest,
        })
    });
    let command = args.command();
    // Only what --apply would take can go to GitHub.
    let pull =
        !applied && (check.is_none() || passed) && !batch::batch_issues(&args.batch)?.is_empty();
    if run.modes.json {
        let text = json_patch(&bytes, applied);
        let option = if check.is_some() && !passed {
            "--verify"
        } else {
            "--apply"
        };
        let next = (!applied).then(|| next::use_patch(&command, option, digest));
        let mut doc = json!({
            "batch":args.batch,"jobs":args.jobs,"files":files,"digest":digest,"applied":applied,
            "head":head,"project":project.file_name().and_then(|s| s.to_str()),
            "patch":text,"patch_bytes":bytes.len(),"patch_digest":hash,
            "verification":verification,"merge":merged,
        });
        if let Some(next) = &next {
            next::add(&mut doc, next);
        }
        if pull {
            next::add(&mut doc, &next::open_pull_request(&command, digest));
        }
        contract::print_document(run.modes, &doc)?;
    } else {
        let mut out = std::io::stdout().lock();
        writeln!(
            out,
            "Checkout {} at {head}",
            project.to_string_lossy().escape_debug()
        )?;
        for file in files {
            writeln!(out, "  {file:?}")?;
        }
        if let Some(merged) = &merged {
            write_merge(&mut out, merged, applied)?;
        }
        if applied {
            writeln!(out, "Applied to the working tree. Review with git status.")?;
        } else {
            write_patch(&mut out, &bytes)?;
            match check {
                Some(c) if !passed => {
                    writeln!(
                        out,
                        "Git-local fabric-verify {} runs on this host in a disposable copy without sandboxing.",
                        c.script_digest
                    )?;
                    writeln!(
                        out,
                        "For trusted code only, run {command} --verify {digest}"
                    )?;
                }
                Some(_) => writeln!(
                    out,
                    "Verification passed. To apply, run {command} --apply {digest}"
                )?,
                None => writeln!(
                    out,
                    "Preview only. To apply, run {command} --apply {digest}"
                )?,
            }
            if pull {
                writeln!(
                    out,
                    "To open one draft pull request with it, run {command} --pr {digest}"
                )?;
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn write_merge(out: &mut impl Write, merged: &Merged, applied: bool) -> Result<()> {
    writeln!(
        out,
        "An agent merged these jobs in job {}.{}",
        merged.job,
        if applied {
            ""
        } else {
            " Read the result before you apply it."
        }
    )?;
    for (file, task) in &merged.one_sided {
        writeln!(
            out,
            "  {file:?} is only what {} wrote. Check that nothing is missing.",
            format_args!("job {task}")
        )?;
    }
    for (file, tasks) in &merged.undone {
        writeln!(
            out,
            "  {file:?} is back to the original. The edits of job {} are gone.",
            tasks.join(" and job ")
        )?;
    }
    Ok(())
}

// Never pass an abbreviated patch off as complete to clients.
fn json_patch(bytes: &[u8], applied: bool) -> Option<&str> {
    if applied || bytes.len() > 128 * 1024 {
        return None;
    }
    std::str::from_utf8(bytes).ok()
}

// The comparison view can abbreviate a change. The approval view prints all
// lines of the actual patch, escaping terminal control characters.
fn write_patch(out: &mut impl Write, bytes: &[u8]) -> Result<()> {
    for line in bytes.split_inclusive(|b| *b == b'\n') {
        let line = line.strip_suffix(b"\n").unwrap_or(line);
        if let Ok(text) = std::str::from_utf8(line) {
            writeln!(out, "{}", text.escape_debug())?;
        } else {
            writeln!(out, "{}", line.escape_ascii())?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn approval_shows_the_entire_patch_and_escapes_control_bytes() -> Result<()> {
        let mut patch = vec![b'x'; 140 * 1024];
        patch.extend_from_slice(b"\n+final edit\x1b[2J\n");
        let mut out = Vec::new();
        assert_eq!(json_patch(&patch, false), None);
        write_patch(&mut out, &patch)?;
        let text = String::from_utf8(out)?;
        assert!(text.contains("+final edit") && !text.contains('\x1b'));
        Ok(())
    }

    #[test]
    fn goal_scope_rejects_unapproved_results_before_writing_a_patch() -> Result<()> {
        let review = tempfile::tempdir()?;
        let project = tempfile::tempdir()?;
        let stage = tempfile::tempdir()?;
        for dir in ["target", "child"] {
            fs::create_dir(review.path().join(dir))?;
        }
        for dir in [project.path().to_owned(), review.path().join("target")] {
            fs::write(dir.join("in"), "start")?;
        }
        let revision = review.path().join("child");
        fs::write(revision.join("in"), "edit")?;
        fs::write(revision.join("other"), "unapproved")?;
        let mut edits = Edits::default();
        let mut attempt = |name: &str| {
            collect(
                review.path(),
                project.path(),
                stage.path(),
                1,
                &mut edits,
                Some(&[name.to_owned()]),
            )
        };
        assert!(attempt("other").is_err());
        assert!(attempt("in").is_err());
        assert!(!stage.path().join("old").exists());
        fs::remove_file(revision.join("other"))?;
        attempt("in")?;
        assert_eq!(fs::read(stage.path().join("new/in"))?, b"edit");
        assert_eq!(edits.changed.into_iter().collect::<Vec<_>>(), ["in"]);
        Ok(())
    }

    #[test]
    fn edits_merge_as_text_or_are_left_for_an_agent() -> Result<()> {
        let project = tempfile::tempdir()?;
        let review = tempfile::tempdir()?;
        let original = "one\nkeep\nthree\n";
        let target = review.path().join("target");
        let child = review.path().join("child");
        fs::create_dir(&target)?;
        fs::create_dir(&child)?;
        fs::write(project.path().join("doc"), original)?;
        fs::write(target.join("doc"), original)?;
        // Each case starts from two edits that Git merges on its own.
        let run = |third: Option<&[u8]>| -> Result<(String, Edits)> {
            let stage = patch_directory()?;
            let mut edits = Edits::default();
            let texts = [
                Some(b"first\nkeep\nthree\n".as_slice()),
                Some(b"one\nkeep\nlast\n"),
                third,
            ];
            for (i, text) in texts.into_iter().enumerate() {
                let _ = fs::remove_file(child.join("doc"));
                if let Some(text) = text {
                    fs::write(child.join("doc"), text)?;
                }
                let scope = ["doc".to_owned()];
                let (_, changed) = collect(
                    review.path(),
                    project.path(),
                    stage.path(),
                    i + 1,
                    &mut edits,
                    Some(&scope),
                )?;
                assert_eq!(
                    changed.get("doc").copied(),
                    (text != Some(original.as_bytes())).then_some(text.is_some())
                );
            }
            Ok((fs::read_to_string(stage.path().join("new/doc"))?, edits))
        };
        let merged = "first\nkeep\nlast\n";
        for quiet in [original, merged] {
            let (text, edits) = run(Some(quiet.as_bytes()))?;
            assert_eq!((text.as_str(), edits.conflicts.len()), (merged, 0));
        }
        for clash in [Some(b"other\nkeep\nthree\n".as_slice()), None] {
            let (text, edits) = run(clash)?;
            assert_eq!(text, merged, "a conflict changed the merged text");
            assert!(edits.conflicts.contains("doc"));
        }
        assert!(
            run(Some(b"one\nkeep\n\0")).is_err(),
            "no agent can merge a binary file"
        );
        assert_eq!(fs::read_to_string(project.path().join("doc"))?, original);
        Ok(())
    }

    #[test]
    fn unscoped_review_refuses_a_later_policy_even_when_malformed() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        ensure!(
            git(&root)?.args(["init", "-q"]).status()?.success(),
            "Git fixture failed"
        );
        require_unscoped(&root)?;
        let policy = root.join(".git/fabric-scope.json");
        for content in [r#"{"goals":[["README.md"]]}"#, "{", ""] {
            fs::write(&policy, content)?;
            assert!(require_unscoped(&root).is_err());
        }
        fs::remove_file(&policy)?;
        std::os::unix::fs::symlink("missing", &policy)?;
        assert!(require_unscoped(&root).is_err());
        Ok(())
    }

    #[test]
    fn verifier_refuses_linked_writable_and_invalid_scripts() -> Result<()> {
        let project = tempfile::tempdir()?;
        let file = project.path().join("script");
        let link = project.path().join("link");
        assert_eq!(read_owned(&file)?, None);
        for invalid in [b"".as_slice(), b"  \n", b"true\0false", &vec![b'x'; 65_537]] {
            fs::write(&file, invalid)?;
            assert!(read_owned(&file).is_err());
        }
        fs::write(&file, "true")?;
        fs::set_permissions(&file, fs::Permissions::from_mode(0o666))?;
        assert!(read_owned(&file).is_err());
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600))?;
        assert_eq!(read_owned(&file)?, Some(b"true".to_vec()));
        std::os::unix::fs::symlink(&file, &link)?;
        assert!(read_owned(&link).is_err());
        fs::hard_link(&file, project.path().join("hardlink"))?;
        assert!(read_owned(&file).is_err());
        Ok(())
    }

    #[test]
    fn additions_must_not_follow_links_or_replace_ignored_data() -> Result<()> {
        let project = tempfile::tempdir()?;
        let root = project.path();
        fs::create_dir(root.join("data"))?;
        fs::write(root.join("data/cache"), b"local")?;
        std::os::unix::fs::symlink("data", root.join("alias"))?;
        let policy = IgnorePolicy::default();
        check_new(root, "data/new", &policy)?;
        for name in [
            "data/cache",
            "alias/new",
            "data",
            ".git/info",
            ".fabric/config",
            ".env",
        ] {
            ensure!(check_new(root, name, &policy).is_err(), "allowed {name}");
        }
        Ok(())
    }
}
