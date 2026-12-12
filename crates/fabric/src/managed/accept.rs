//! Apply exactly the reviewed outputs, without staging or committing them.
use std::collections::BTreeSet;
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use anyhow::{Context, Result, ensure};
use fabric_client::Client;
use fabric_core::id::ChunkId;
use fabric_core::path::RelPath;
use fabric_store::policy::IgnorePolicy;
use serde_json::json;

use super::{diff, fleet, source};
use crate::{Refused, contract};

#[derive(Debug, clap::Args)]
pub(crate) struct Args {
    /// Batch ID from fabric run.
    batch: String,
    /// Verified job to include. Repeat for disjoint edits.
    #[arg(long = "job", required = true, value_name = "JOB")]
    jobs: Vec<String>,
    /// Apply only the exact digest from a previous preview.
    #[arg(long, value_name = "DIGEST")]
    apply: Option<String>,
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

// Never merge overlapping files implicitly. Each agent started from the same
// base, so applying one after another could silently discard an earlier edit.
fn collect(
    review: &Path,
    project: &Path,
    stage: &Path,
    changed: &mut BTreeSet<String>,
) -> Result<()> {
    let base = review.join("target");
    let child = review.join("child");
    let before = files(&base)?;
    let after = files(&child)?;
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
        ensure!(
            changed.insert(name.clone()),
            "conflicting job edits to {name:?}, select one job"
        );
        if let Some(original) = before.get(name) {
            copy(&base.join(name), &stage.join("old").join(name), original)?;
        } else {
            check_new(project, name, &policy)?;
        }
        if let Some(revised) = after.get(name) {
            copy(&child.join(name), &stage.join("new").join(name), revised)?;
        }
    }
    Ok(())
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

pub(crate) async fn run(client: &Client, args: Args, run: &contract::Run) -> Result<ExitCode> {
    let project = std::env::current_dir()?.canonicalize()?;
    let head = clean_head(&project)?;
    client.node_id(|_| {}).await.map_err(Refused::from_client)?;
    let jobs = fleet::batch_jobs(&args.batch)?;
    let base = fleet::batch_base(&args.batch)?;
    let stage = tempfile::Builder::new()
        .prefix("fabric-accept-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()?;
    for dir in ["old", "new"] {
        fs::create_dir(stage.path().join(dir))?;
    }
    let mut files = BTreeSet::new();
    let mut requests = Vec::new();
    let mut selected = BTreeSet::new();
    for job in &args.jobs {
        let index = jobs
            .iter()
            .position(|j| j == job)
            .context("job is outside the selected batch")?;
        ensure!(selected.insert(index), "duplicate job");
        let request = diff::selection(client, job.parse()?, base, &args.batch, index)
            .await?
            .context("job has no verified output")?;
        diff::with_preview(client, request, |root| {
            collect(root, &project, stage.path(), &mut files)
        })
        .await?;
        requests.push((index, request));
    }
    let path = patch(stage.path())?;
    // Jobs are a set. Neither argument order nor completion order changes
    // the resulting patch because overlapping paths were rejected above.
    requests.sort_unstable_by_key(|(index, _)| *index);
    let bytes = diff::file_bytes(&path)?;
    let hash = ChunkId::of(&bytes).to_string();
    let digest = ChunkId::of(&serde_json::to_vec(&(
        "accept-v1",
        &args.batch,
        &project,
        &head,
        &requests,
        &hash,
    ))?)
    .to_string();
    if let Some(expected) = &args.apply {
        ensure!(
            expected == &digest,
            "stale approval, preview the selected jobs again"
        );
    }
    for (index, request) in requests {
        diff::confirm(
            request.input,
            diff::selection(client, request.input.job, base, &args.batch, index).await?,
        )?;
    }
    ensure!(
        clean_head(&project)? == head,
        "checkout changed during preview"
    );
    apply(&project, &path, true)?;
    let applied = args.apply.is_some();
    if applied {
        apply(&project, &path, false)?;
    }
    if run.modes.json {
        let text = json_patch(&bytes, applied);
        contract::print_document(
            run.modes,
            &json!({
                "batch":args.batch,"jobs":args.jobs,"files":files,"digest":digest,"applied":applied,
                "head":head,"project":project.file_name().and_then(|s| s.to_str()),
                "patch":text,"patch_bytes":bytes.len(),"patch_digest":hash,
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
            writeln!(
                out,
                "Preview only. Repeat this command with --apply {digest}"
            )?;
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
