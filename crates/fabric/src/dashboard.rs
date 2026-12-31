//! Start the dashboard installed beside this copy of Fabric.

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, ExitCode};

use anyhow::{Context, Result, ensure};

use crate::contract::{Run, Usage};

pub(crate) fn run(state: &Path, run: &Run) -> Result<ExitCode> {
    if run.modes.json {
        return Err(
            Usage("Run fabric dashboard without --json to see the login URL.".into()).into(),
        );
    }
    let binary = std::env::current_exe()?.canonicalize()?;
    let project = std::env::current_dir()?;
    // Keep the login link in the user's terminal and deliver signals directly.
    Err(command(&binary, &project, state)?.exec()).context("start fabric-dashboard")
}

fn command(binary: &Path, project: &Path, state: &Path) -> Result<Command> {
    let dir = binary.parent().context("locate Fabric installation")?;
    let dashboard = dir.join("fabric-dashboard");
    let file = fs::symlink_metadata(&dashboard).with_context(|| {
        format!(
            "Cannot find fabric-dashboard in {}. It comes with Fabric. See https://github.com/EfeDurmaz16/fabric/blob/main/docs/start/install.md to install Fabric again",
            dir.display()
        )
    })?;
    // A writable install directory would let another user substitute the server.
    let trusted = |meta: &fs::Metadata| {
        (meta.uid() == 0 || meta.uid() == rustix::process::geteuid().as_raw())
            && meta.mode() & 0o022 == 0
    };
    ensure!(
        file.is_file()
            && file.mode() & 0o111 != 0
            && trusted(&file)
            && trusted(&fs::metadata(dir)?),
        "Use a regular executable for fabric-dashboard. It and its directory must belong to you or root and must not allow group or public writes. To remove those writes: chmod go-w '{}' '{}'",
        dir.display(),
        dashboard.display()
    );
    let mut server = Command::new(dashboard);
    server
        .current_dir(project)
        .env("FABRIC_BIN", binary)
        .env("FABRIC_PROJECT", project)
        .env("FABRIC_HOME", std::path::absolute(state)?);
    Ok(server)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn starts_the_installed_server_with_absolute_paths() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let dir = temp.path().canonicalize()?;
        let binary = dir.join("fabric");
        let project = dir.join("project with spaces");
        fs::create_dir(&project)?;
        let server = dir.join("fabric-dashboard");
        fs::write(
            &server,
            r#"#!/bin/sh
test "$#" = 0 && test "$PWD" = "$FABRIC_PROJECT" || exit 1
printf '%s\n' "$FABRIC_BIN" "$FABRIC_PROJECT" "$FABRIC_HOME"
"#,
        )?;
        fs::set_permissions(&server, fs::Permissions::from_mode(0o700))?;
        let state = Path::new("missing-state");
        let out = command(&binary, &project, state)?
            .env("PATH", &project)
            .output()?;
        assert!(out.status.success());
        let expected = format!(
            "{}\n{}\n{}\n",
            binary.display(),
            project.display(),
            std::path::absolute(state)?.display()
        );
        assert_eq!(out.stdout, expected.as_bytes());
        assert!(out.stderr.is_empty());
        assert_eq!(fs::read_dir(project)?.count(), 0);
        Ok(())
    }

    #[test]
    fn refuses_missing_linked_or_writable_servers() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let dir = temp.path();
        let server = dir.join("fabric-dashboard");
        let launch = || command(&dir.join("fabric"), dir, dir);
        let missing = launch().unwrap_err().to_string();
        assert!(missing.contains("docs/start/install.md"), "{missing}");
        symlink(std::env::current_exe()?, &server)?;
        assert!(launch().is_err());
        fs::remove_file(&server)?;
        fs::write(&server, "")?;
        fs::set_permissions(&server, fs::Permissions::from_mode(0o777))?;
        assert!(launch().is_err());
        fs::set_permissions(&server, fs::Permissions::from_mode(0o700))?;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o770))?;
        assert!(launch().is_err());
        Ok(())
    }
}
