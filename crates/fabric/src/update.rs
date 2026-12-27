//! `fabric update`: replace both programs with the newest release.
//!
//! Invariant: nothing outside a staging directory changes until the archive
//! has the SHA-256 GitHub computed when it was uploaded, its build
//! provenance verified when the GitHub CLI is here to do it, and the new
//! `fabric` ran and named the version it was released as. Any failure
//! before that leaves the installed programs as they were; a failure
//! between the two renames puts the first one back.
use std::cmp::Ordering;
use std::ffi::OsStr;
use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, ExitCode, Stdio};

use anyhow::{Context, Result, bail};
use fabric_client::api::RefusalKind;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::install::{self, Installed, Origin, PROGRAMS};
use crate::{Notes, Refused, contract};

pub(crate) const REPOSITORY: &str = "https://github.com/EfeDurmaz16/fabric";
const REPO: &str = "EfeDurmaz16/fabric";
/// The name of a staging directory beside the programs begins with this.
const STAGING: &str = ".fabric-update.";

#[derive(Debug, clap::Args)]
pub(crate) struct Args {
    /// Say whether a newer release exists, and change nothing.
    #[arg(long)]
    check: bool,
}

/// A released version: three numbers, and whether it is a pre-release.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Version([u64; 3], bool);

impl Version {
    /// Only digits and dots pass, so a version is safe in a URL and a path.
    fn parse(text: &str) -> Option<Self> {
        let (numbers, pre) = text
            .split_once('-')
            .map_or((text, false), |(n, _)| (n, true));
        let mut parts = numbers.split('.').map(|part| {
            (!part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
                .then(|| part.parse().ok())
                .flatten()
        });
        let version = [parts.next()??, parts.next()??, parts.next()??];
        parts.next().is_none().then_some(Self(version, pre))
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        // A pre-release comes before its release. Two of them do not compare.
        match self.0.cmp(&other.0) {
            Ordering::Equal if self.1 && other.1 => None,
            Ordering::Equal => Some(other.1.cmp(&self.1)),
            order => Some(order),
        }
    }
}

#[derive(Debug, Deserialize)]
struct Release {
    tag_name: String,
    assets: Vec<Asset>,
}

#[derive(Debug, Deserialize)]
struct Asset {
    name: String,
    digest: Option<String>,
}

#[derive(Debug, Deserialize)]
struct Attestations {
    attestations: Vec<Attestation>,
}

#[derive(Debug, Deserialize)]
struct Attestation {
    bundle: Option<Value>,
}

fn failed(reason: &str, message: String) -> anyhow::Error {
    Refused::local(RefusalKind::Failed, reason, message).into()
}

/// A failed check of the release itself.
fn untrusted(what: &str) -> anyhow::Error {
    failed(
        "release_not_verified",
        format!("{what} Nothing was changed."),
    )
}

/// Reads `url` with the curl the installer needs too. HTTPS only, on
/// redirects as well, and without the user's curl settings.
fn curl<S: AsRef<OsStr>>(url: &str, more: &[S]) -> Result<Vec<u8>> {
    let output = Command::new("curl")
        .args(["-q", "-fsSL", "--proto", "=https", "--tlsv1.2"])
        .args(["--connect-timeout", "20", "--max-time", "600"])
        .args(more)
        .args(["--url", url])
        .stdin(Stdio::null())
        .output()
        .context("Cannot run curl, which fabric update downloads with")?;
    if !output.status.success() {
        return Err(failed(
            "download_failed",
            format!(
                "Cannot download {url}. {} Nothing was changed.",
                last_line(&output.stderr)
            ),
        ));
    }
    Ok(output.stdout)
}

fn last_line(output: &[u8]) -> String {
    let text = String::from_utf8_lossy(output);
    let line = text.lines().rfind(|line| !line.trim().is_empty());
    line.map(|line| format!("{}.", line.trim().trim_end_matches('.')))
        .unwrap_or_default()
}

/// The newest release that is not a pre-release, and its version.
fn newest() -> Result<(Release, String, Version)> {
    let answer = curl::<&str>(
        &format!("https://api.github.com/repos/{REPO}/releases/latest"),
        &[],
    )?;
    let release: Release = serde_json::from_slice(&answer)
        .context("GitHub's answer about the newest release does not read")?;
    let text = release
        .tag_name
        .strip_prefix('v')
        .unwrap_or_default()
        .to_owned();
    let version = Version::parse(&text)
        .filter(|version| !version.1)
        .ok_or_else(|| untrusted("The newest release has no version Fabric can read."))?;
    Ok((release, text, version))
}

fn target() -> Result<&'static str> {
    Ok(match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => "aarch64-apple-darwin",
        ("macos", "x86_64") => "x86_64-apple-darwin",
        ("linux", "aarch64") => "aarch64-unknown-linux-gnu",
        ("linux", "x86_64") => "x86_64-unknown-linux-gnu",
        (os, arch) => bail!("Fabric has no release for {os} on {arch}"),
    })
}

/// Downloads the archive to `staging` and checks where it comes from.
/// Returns what was checked.
fn fetch(release: &Release, target: &str, staging: &Path) -> Result<Vec<&'static str>> {
    let name = format!("fabric-{target}.tar.gz");
    let asset = release
        .assets
        .iter()
        .find(|asset| asset.name == name)
        .ok_or_else(|| untrusted(&format!("Release {} has no {name}.", release.tag_name)))?;
    let digest = asset
        .digest
        .as_deref()
        .and_then(|digest| digest.strip_prefix("sha256:"))
        .filter(|hex| hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or_else(|| untrusted(&format!("GitHub names no SHA-256 for {name}.")))?;
    let archive = staging.join("release.tar.gz");
    curl(
        &format!("{REPOSITORY}/releases/download/{}/{name}", release.tag_name),
        &[OsStr::new("-o"), archive.as_os_str()],
    )?;
    if install::sha256(&archive)? != digest.to_ascii_lowercase() {
        return Err(untrusted(&format!(
            "The SHA-256 of {name} is not the one GitHub names."
        )));
    }
    let mut checked = vec!["sha256"];
    if provenance(&archive, digest, &release.tag_name, staging)? {
        checked.push("provenance");
    }
    Ok(checked)
}

/// Has the GitHub CLI check that this repository's release workflow built
/// the archive from this tag. False when there is no GitHub CLI; every other
/// outcome than a pass is an error. The attestation is fetched here, since
/// the CLI wants a login to fetch one and none to check one.
fn provenance(archive: &Path, digest: &str, tag: &str, staging: &Path) -> Result<bool> {
    match Command::new("gh")
        .arg("--version")
        .stdin(Stdio::null())
        .output()
    {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e).context("run the GitHub CLI"),
        Ok(_) => {}
    }
    let answer = curl::<&str>(
        &format!("https://api.github.com/repos/{REPO}/attestations/sha256:{digest}"),
        &[],
    )?;
    let found: Attestations = serde_json::from_slice(&answer)
        .context("GitHub's answer about the build attestation does not read")?;
    let lines: Vec<String> = found
        .attestations
        .into_iter()
        .filter_map(|found| found.bundle)
        .map(|bundle| bundle.to_string())
        .collect();
    if lines.is_empty() {
        return Err(untrusted("The release has no build attestation."));
    }
    let bundle = staging.join("attestation.jsonl");
    fs::write(&bundle, lines.join("\n") + "\n")?;
    let output = Command::new("gh")
        .args(["attestation", "verify"])
        .arg(archive)
        .arg("--bundle")
        .arg(&bundle)
        .args(["--hostname", "github.com", "--repo", REPO])
        .args([
            "--signer-workflow",
            &format!("{REPO}/.github/workflows/release.yml"),
        ])
        .args(["--source-ref", &format!("refs/tags/{tag}")])
        .arg("--deny-self-hosted-runners")
        .env("GH_PROMPT_DISABLED", "1")
        .env("GH_NO_UPDATE_NOTIFIER", "1")
        .stdin(Stdio::null())
        .output()
        .context("run the GitHub CLI")?;
    if !output.status.success() {
        return Err(untrusted(&format!(
            "The GitHub CLI could not verify that this repository's release workflow built the archive. {}",
            last_line(&output.stderr)
        )));
    }
    Ok(true)
}

/// Takes both programs out of the verified archive, and only them, and runs
/// the new `fabric`.
fn unpack(target: &str, version: &str, staging: &Path) -> Result<()> {
    for name in PROGRAMS {
        let path = staging.join(name);
        let file = fs::File::create_new(&path)?;
        let status = Command::new("tar")
            .arg("-xOzf")
            .arg(staging.join("release.tar.gz"))
            .arg(format!("fabric-{target}/{name}"))
            .stdin(Stdio::null())
            .stdout(file.try_clone()?)
            .stderr(Stdio::null())
            .status()
            .context("run tar")?;
        if !status.success() || file.metadata()?.len() == 0 {
            return Err(untrusted(&format!("The archive has no {name}.")));
        }
        file.set_permissions(fs::Permissions::from_mode(0o755))?;
        file.sync_all()?;
    }
    let output = Command::new(staging.join("fabric"))
        .arg("--version")
        .stdin(Stdio::null())
        .output();
    match output {
        Ok(output)
            if output.status.success() && output.stdout.trim_ascii() == version.as_bytes() =>
        {
            Ok(())
        }
        Ok(output) if output.status.success() => Err(untrusted(&format!(
            "The new fabric does not say it is version {version}."
        ))),
        Ok(output) => Err(failed(
            "release_does_not_run",
            format!(
                "The new fabric does not run on this machine. {} Nothing was changed.",
                last_line(&output.stderr)
            ),
        )),
        Err(e) => Err(failed(
            "release_does_not_run",
            format!("The new fabric does not run on this machine: {e}. Nothing was changed."),
        )),
    }
}

/// Puts the programs in `staging` in place of the installed ones.
fn swap(installed: &Installed, staging: &Path) -> Result<()> {
    let [first, last] = PROGRAMS;
    let (place, old) = (installed.bin.join(first), staging.join("old"));
    // The old file under a second name, to put back.
    let had = match fs::hard_link(&place, &old) {
        Ok(()) => true,
        Err(e) if e.kind() == ErrorKind::NotFound => false,
        Err(e) => return Err(e).with_context(|| format!("keep {}", place.display())),
    };
    installed.record(staging, true)?;
    fs::rename(staging.join(first), &place)
        .with_context(|| format!("replace {}", place.display()))?;
    if let Err(e) = fs::rename(staging.join(last), installed.bin.join(last)) {
        let back = if had {
            fs::rename(&old, &place)
        } else {
            fs::remove_file(&place)
        };
        back.with_context(|| format!("put the earlier {} back", place.display()))?;
        return Err(e).with_context(|| format!("replace {}", installed.bin.join(last).display()));
    }
    Ok(())
}

/// Removes what an update that was killed left beside the programs. Only
/// for a caller that holds the lock.
pub(crate) fn clear_leftovers(bin: &Path) -> Result<()> {
    for entry in fs::read_dir(bin)? {
        let entry = entry?;
        if entry
            .file_name()
            .as_encoded_bytes()
            .starts_with(STAGING.as_bytes())
            && entry.file_type()?.is_dir()
        {
            fs::remove_dir_all(entry.path())?;
        }
    }
    Ok(())
}

/// Downloads, checks and installs `release`. Returns what was checked.
fn install(
    installed: &Installed,
    release: &Release,
    version: &str,
    notes: Notes,
) -> Result<Vec<&'static str>> {
    let _lock = installed.lock()?;
    let dashboard = installed.bin.join("fabric-dashboard");
    if fs::symlink_metadata(&dashboard).is_ok() && !installed.owns("fabric-dashboard")? {
        return Err(failed(
            "not_updatable",
            format!(
                "The Fabric installer did not put {} there, or the file changed since. Nothing was changed. Move it away, then run fabric update again.",
                dashboard.display()
            ),
        ));
    }
    clear_leftovers(&installed.bin)?;
    let target = target()?;
    let staging = tempfile::Builder::new()
        .prefix(STAGING)
        .tempdir_in(&installed.bin)
        .with_context(|| format!("Cannot write to {}", installed.bin.display()))?;
    notes.print(&[format!("Downloading Fabric {version}")])?;
    let checked = fetch(release, target, staging.path())?;
    unpack(target, version, staging.path())?;
    swap(installed, staging.path())?;
    // The record names the old files too. It stays right if this fails.
    let _ = installed.record(&installed.bin, false);
    Ok(checked)
}

pub(crate) async fn run(args: &Args, run: &contract::Run) -> Result<ExitCode> {
    let home = crate::home()?;
    let state = crate::state_dir(&home)?;
    let origin = install::origin(&home)?;
    if let (Origin::Other(other), false) = (&origin, args.check) {
        return Err(other.update_refusal());
    }
    let current = env!("CARGO_PKG_VERSION");
    let (release, text, version) = newest()?;
    let newer = Version::parse(current).is_some_and(|current| version > current);
    let mut info = json!({ "current": current, "newest": text, "update_available": newer });
    let mut lines = Vec::new();
    if args.check {
        let (by, command) = match &origin {
            Origin::Installer(_) => ("installer", "fabric update"),
            Origin::Other(other) => (other.by, other.update_command()),
        };
        info["installed_by"] = by.into();
        if newer {
            info["command"] = command.into();
            lines.push(format!("Fabric {text} is available. This is {current}."));
            lines.push(format!("To update: {command}"));
        }
    } else if newer && let Origin::Installer(installed) = &origin {
        let checked = install(installed, &release, &text, run.notes())?;
        let node = install::node_runs(&crate::client(&state))
            .await
            .unwrap_or(true);
        info["updated"] = true.into();
        info["checked"] = json!(checked);
        info["node_restart_needed"] = node.into();
        lines.push(format!("Updated Fabric from {current} to {text}."));
        lines.push(if checked.contains(&"provenance") {
            "Checked its SHA-256, and that this repository's release workflow built it.".to_owned()
        } else {
            "Checked its SHA-256. With the GitHub CLI (gh) installed, fabric update also checks who built it.".to_owned()
        });
        if node {
            lines.push(format!(
                "This machine's node still runs the version it started with, and its jobs go on. When they are done, {}, then run fabric init.",
                install::how_to_stop(&state)
            ));
        }
    } else {
        info["updated"] = false.into();
    }
    if lines.is_empty() {
        lines.push(format!(
            "Fabric {current} is up to date. The newest release is {text}."
        ));
    }
    if run.modes.json {
        contract::print_document(run.modes, &info)?;
    } else {
        Notes::Stdout.print(&lines)?;
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_higher_version_is_newer() {
        let version = |text| Version::parse(text).unwrap();
        assert!(version("0.10.0") > version("0.9.9"));
        assert!(version("0.6.0") > version("0.6.0-rc.1"));
        assert!(version("0.6.0-rc.2") < version("0.6.0"));
        for text in ["", "1.2", "1.2.3.4", "1.2.x", "1.2.3/../..", "+1.2.3"] {
            assert!(Version::parse(text).is_none(), "{text}");
        }
    }

    #[test]
    fn a_swap_that_fails_halfway_puts_the_first_program_back() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let staging = dir.path().join("staging");
        fs::create_dir(&staging)?;
        for name in PROGRAMS {
            fs::write(dir.path().join(name), "old")?;
            fs::write(staging.join(name), "new")?;
        }
        let installed = Installed::read(dir.path().to_owned(), dir.path().join("installed"))?;
        // A directory in its place makes the last rename fail.
        fs::remove_file(dir.path().join("fabric"))?;
        fs::create_dir(dir.path().join("fabric"))?;
        assert!(swap(&installed, &staging).is_err());
        assert_eq!(
            fs::read_to_string(dir.path().join("fabric-dashboard"))?,
            "old"
        );
        Ok(())
    }
}
