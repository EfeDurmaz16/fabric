//! Apply exactly the reviewed outputs, without staging or committing them.
use std::collections::BTreeSet;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use fabric_client::Client;
use fabric_core::id::ChunkId;
use fabric_core::path::RelPath;
use fabric_store::policy::IgnorePolicy;
use serde_json::json;

use super::{diff, fleet, source};
use crate::{Refused, contract};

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
    /// Only verify trusted code. The disposable copy is not a sandbox.
    #[arg(long, value_name = "DIGEST", conflicts_with = "apply")]
    verify: Option<String>,
    /// Apply only the exact digest from a previous preview.
    #[arg(long, value_name = "DIGEST")]
    apply: Option<String>,
}

impl Args {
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

fn git(root: &Path) -> Result<Command> {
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
fn files(root: &Path) -> Result<std::collections::BTreeMap<String, diff::Version>> {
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

fn copy(from: &Path, to: &Path, expected: &diff::Version) -> Result<()> {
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
fn check_new(project: &Path, name: &str, policy: &IgnorePolicy) -> Result<()> {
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
fn combine(
    stage: &Path,
    name: &str,
    child: &Path,
    original: Option<&diff::Version>,
    revised: Option<&diff::Version>,
) -> Result<()> {
    let base = original.context("concurrent additions")?;
    let edit = revised.context("concurrent deletion")?;
    let old = stage.join("old").join(name);
    let new = stage.join("new").join(name);
    ensure!(
        base.mode == edit.mode
            && old.metadata()?.permissions().mode() & 0o100 == base.mode
            && new.metadata()?.permissions().mode() & 0o100 == base.mode
            && Some(ChunkId::of(&diff::file_bytes(&old)?).to_string()) == base.blake3,
        "incompatible modes or bases"
    );
    let input = tempfile::tempdir_in(stage)?;
    let incoming = input.path().join("incoming");
    copy(&child.join(name), &incoming, edit)?;
    for path in [&old, &new, &incoming] {
        let bytes = diff::file_bytes(path)?;
        ensure!(
            !bytes.contains(&0) && std::str::from_utf8(&bytes).is_ok(),
            "expected text"
        );
    }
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
    ensure!(status.success(), "overlapping changes");
    let merged = diff::file_bytes(&output)?;
    ensure!(merged != diff::file_bytes(&new)?, "duplicate change");
    fs::write(new, merged)?;
    Ok(())
}

fn collect(
    review: &Path,
    project: &Path,
    stage: &Path,
    changed: &mut BTreeSet<String>,
    scope: Option<&[String]>,
) -> Result<(source::Staged, bool)> {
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
    for name in before.keys().chain(after.keys()).collect::<BTreeSet<_>>() {
        if before.get(name) == after.get(name) {
            continue;
        }
        if !changed.insert(name.clone()) {
            combine(stage, name, &child, before.get(name), after.get(name))
                .with_context(|| format!("conflicting job edits to {name:?}, select one job"))?;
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
    Ok((local, before != after))
}

fn patch_directory() -> Result<tempfile::TempDir> {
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
pub(super) fn read_owned(path: &Path) -> Result<Option<Vec<u8>>> {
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
        let lock = if args.verify.is_some() || args.apply.is_some() {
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
    ) -> Result<()> {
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
        ensure!(status.success(), "combined verification failed ({status})");
        Ok(())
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
        if args.apply.is_some() {
            ensure!(
                read_owned(&self.receipt)?.as_deref() == Some(self.passed.as_bytes()),
                "missing successful verification, verify this selection first"
            );
        }
        if args.apply.is_some() || args.verify.is_some() {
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
    super::batch::check_scoped_base(batch, &full)?;
    Ok(Some(full))
}

struct Review {
    project: PathBuf,
    head: String,
    files: BTreeSet<String>,
    bytes: Vec<u8>,
    hash: String,
}

pub(crate) async fn run(client: &Client, mut args: Args, run: &contract::Run) -> Result<ExitCode> {
    args.batch = super::batch::resolve_id(&args.batch)?;
    let project = std::env::current_dir()?.canonicalize()?;
    let head = clean_head(&project)?;
    client.node_id(|_| {}).await.map_err(Refused::from_client)?;
    let jobs = fleet::batch_jobs(&args.batch)?;
    let sources = review_sources(&project, &args.batch, jobs.len())?;
    let stage = patch_directory()?;
    let mut files = BTreeSet::new();
    let mut requests = Vec::new();
    let mut checkout = scoped_checkout(&project, &args.batch, &sources)?;
    // Rebuild the same patch for a set of jobs in any argument order.
    let mut indices = args.resolve_jobs(&jobs)?;
    indices.sort_unstable();
    for index in indices {
        let job = &jobs[index];
        let (base, scope) = sources.goal(index)?;
        let request = diff::selection(client, job.parse()?, base, &args.batch, index)
            .await?
            .with_context(|| format!("job {job} has no verified output"))?;
        // A scope is compared with the whole source, and the owner's script
        // runs on a copy of it.
        let whole = scope.is_some() || args.verify.is_some() && checkout.is_none();
        let (local, edited) = super::changes::review(client, &project, request, whole, |root| {
            collect(root, &project, stage.path(), &mut files, scope)
        })
        .await?;
        ensure!(!args.all || edited, "job {job} has no edits");
        if args.verify.is_some() && checkout.is_none() {
            checkout = Some(local);
        }
        requests.push((index, request));
    }
    let path = patch(stage.path())?;
    let bytes = diff::file_bytes(&path)?;
    let hash = ChunkId::of(&bytes).to_string();
    let selection = ChunkId::of(&serde_json::to_vec(&(
        "accept-v1",
        &args.batch,
        &project,
        &head,
        &requests,
        &hash,
    ))?)
    .to_string();
    let check = owner_script(&project)?
        .map(|script| Check::new(script, &selection, &args))
        .transpose()?;
    let confirm = async || -> Result<()> {
        for &(index, request) in &requests {
            let job = request.input.job;
            let fresh = diff::selection(client, job, request.target, &args.batch, index).await?;
            diff::confirm(request.input, fresh)?;
        }
        ensure!(
            fleet::batch_jobs(&args.batch)? == jobs
                && review_sources(&project, &args.batch, jobs.len())? == sources,
            "batch jobs or goal scopes changed during review"
        );
        ensure!(
            clean_head(&project)? == head
                && owner_script(&project)?.as_ref() == check.as_ref().map(|c| &c.script),
            "checkout or verification command changed during review"
        );
        apply(&project, &path, true)
    };
    confirm().await?;
    if let Some(expected) = &args.verify {
        let check = check
            .as_ref()
            .context("install an owner-approved Git-local fabric-verify script first")?;
        ensure!(
            expected == &check.preview,
            "stale verification, preview again"
        );
        let source = checkout.context("missing batch source")?;
        check.execute(source.path(), &path, &files).await?;
        confirm().await?;
        check.record()?;
    }
    let digest = match &check {
        Some(check) => check.digest(&args)?,
        None => &selection,
    };
    if let Some(expected) = &args.apply {
        ensure!(
            expected == digest,
            "stale approval, preview the selected jobs again"
        );
        apply(&project, &path, false)?;
    }
    let review = Review {
        project,
        head,
        files,
        bytes,
        hash,
    };
    report(&args, run, review, digest, check.as_ref())
}

fn report(
    args: &Args,
    run: &contract::Run,
    review: Review,
    digest: &str,
    check: Option<&Check>,
) -> Result<ExitCode> {
    let Review {
        project,
        head,
        files,
        bytes,
        hash,
    } = review;
    let applied = args.apply.is_some();
    let passed = applied || args.verify.is_some();
    let verification = check.map(|c| {
        json!({
            "status": if passed { "passed" } else { "pending" }, "script_digest": c.script_digest,
        })
    });
    if run.modes.json {
        let text = json_patch(&bytes, applied);
        contract::print_document(
            run.modes,
            &json!({
                "batch":args.batch,"jobs":args.jobs,"files":files,"digest":digest,"applied":applied,
                "head":head,"project":project.file_name().and_then(|s| s.to_str()),
                "patch":text,"patch_bytes":bytes.len(),"patch_digest":hash,
                "verification":verification,
            }),
        )?;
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
        if applied {
            writeln!(out, "Applied to the working tree. Review with git status.")?;
        } else {
            write_patch(&mut out, &bytes)?;
            let selection = if args.all {
                "--all".to_owned()
            } else {
                format!("--job {}", args.jobs.join(" --job "))
            };
            let command = format!("fabric accept {} {selection}", args.batch);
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
        }
    }
    Ok(ExitCode::SUCCESS)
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
        let mut changed = BTreeSet::new();
        let mut attempt = |name: &str| {
            collect(
                review.path(),
                project.path(),
                stage.path(),
                &mut changed,
                Some(&[name.to_owned()]),
            )
        };
        assert!(attempt("other").is_err());
        assert!(attempt("in").is_err());
        assert!(!stage.path().join("old").exists());
        fs::remove_file(revision.join("other"))?;
        attempt("in")?;
        assert_eq!(fs::read(stage.path().join("new/in"))?, b"edit");
        assert_eq!(changed.into_iter().collect::<Vec<_>>(), ["in"]);
        Ok(())
    }

    #[test]
    fn shared_text_path_combines_independent_edits_only_in_preview() -> Result<()> {
        let project = tempfile::tempdir()?;
        let review = tempfile::tempdir()?;
        let stage = patch_directory()?;
        let mut files = BTreeSet::new();
        let original = "one\nkeep\nthree\n";
        let target = review.path().join("target");
        let child = review.path().join("child");
        fs::create_dir(&target)?;
        fs::create_dir(&child)?;
        fs::write(project.path().join("doc"), original)?;
        fs::write(target.join("doc"), original)?;
        let mut add = |text: &str| -> Result<bool> {
            fs::write(child.join("doc"), text)?;
            Ok(collect(
                review.path(),
                project.path(),
                stage.path(),
                &mut files,
                Some(&["doc".to_owned()]),
            )?
            .1)
        };
        assert!(add("first\nkeep\nthree\n")?);
        assert!(!add(original)?);
        assert!(add("one\nkeep\nlast\n")?);
        for bad in ["other\nkeep\nthree\n", "one\nkeep\nlast\n", "one\nkeep\n\0"] {
            assert!(add(bad).is_err());
        }
        assert_eq!(
            fs::read_to_string(stage.path().join("new/doc"))?,
            "first\nkeep\nlast\n"
        );
        assert_eq!(fs::read_to_string(project.path().join("doc"))?, original);
        assert_eq!(files.len(), 1);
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
