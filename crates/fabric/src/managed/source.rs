//! Private, short lived source for a direct managed fleet submission.
use std::fs::Permissions;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use fabric_core::path::RelPath;
use tempfile::TempDir;

use super::sent::Sent;

pub(crate) struct Staged {
    scratch: TempDir,
    pub(crate) files: Vec<String>,
    /// Set for a `HEAD` whose snapshot can be remembered. With a snapshot in
    /// it, no file was copied to `path`.
    pub(super) sent: Option<Sent>,
}

impl Staged {
    pub(super) fn new(
        scratch: TempDir,
        mut files: Vec<String>,
        sent: Option<Sent>,
    ) -> Result<Self> {
        ensure!(!files.is_empty(), "no files selected for this fleet");
        files.sort_unstable();
        Ok(Self {
            scratch,
            files,
            sent,
        })
    }

    pub(super) fn split(mut self) -> (Option<Sent>, Self) {
        (self.sent.take(), self)
    }

    pub(crate) fn path(&self) -> &Path {
        self.scratch.path()
    }
}

pub(super) fn scratch() -> Result<TempDir> {
    Ok(tempfile::Builder::new()
        .prefix("fabric-source-")
        .permissions(Permissions::from_mode(0o700))
        .tempdir()?)
}

pub(crate) fn stage(repo: &Path, include: &[PathBuf]) -> Result<Staged> {
    let selected = include
        .iter()
        .map(|path| {
            Ok(RelPath::parse(
                path.to_str().context("expected a UTF-8 file path")?,
            )?)
        })
        .collect::<Result<Vec<_>>>()?;
    let scratch = scratch()?;
    let files = fabric_store::restore::stage_project(repo, scratch.path(), &selected)?;
    Staged::new(scratch, files, None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::process::Command;

    fn commit(root: &Path) -> Result<()> {
        for args in [
            &["init", "-q"][..],
            &["add", "-f", "."][..],
            &["commit", "-qm", "test"][..],
        ] {
            let status = Command::new("git")
                .env_clear()
                .env("PATH", std::env::var_os("PATH").context("missing PATH")?)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
                .args(args)
                .current_dir(root)
                .status()?;
            ensure!(status.success(), "Git fixture failed");
        }
        Ok(())
    }

    #[test]
    fn head_export_is_private_and_keeps_working_state_out() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path();
        fs::create_dir(path.join("src"))?;
        fs::write(path.join("src/app"), b"committed\0bytes")?;
        fs::set_permissions(path.join("src/app"), Permissions::from_mode(0o755))?;
        fs::write(path.join(".fabricignore"), "internal\n")?;
        for name in ["internal", "private", ".env", "src/key.pem"] {
            fs::write(path.join(name), "private")?;
        }
        commit(path)?;
        fs::write(path.join(".fabricignore"), "private\n")?;
        fs::write(path.join("src/app"), "dirty")?;
        fs::write(path.join("new"), "untracked")?;
        let staged = stage(path, &[])?;
        assert_eq!(staged.files, [".fabricignore", "src/app"]);
        let scratch = staged.path().to_owned();
        assert_eq!(scratch.metadata()?.permissions().mode() & 0o077, 0);
        assert!(!scratch.join(".git").exists());
        assert_eq!(fs::read(scratch.join("src/app"))?, b"committed\0bytes");
        assert_ne!(
            scratch.join("src/app").metadata()?.permissions().mode() & 0o100,
            0
        );
        drop(staged);
        assert!(!scratch.exists());
        let explicit = stage(path, &["src/app".into(), "new".into()])?;
        assert_eq!(explicit.files, ["new", "src/app"]);
        assert_eq!(fs::read(explicit.path().join("src/app"))?, b"dirty");
        Ok(())
    }

    #[test]
    fn non_git_requires_named_regular_files_under_the_root() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path();
        fs::create_dir(path.join("src"))?;
        fs::write(path.join("src/one"), "one")?;
        fs::write(path.join("secret"), "not selected")?;
        fs::write(path.join(".env"), "not selected")?;
        fs::write(path.join(".fabricignore"), "secret\n")?;
        symlink("src", path.join("via"))?;
        symlink("src/one", path.join("link"))?;
        assert!(stage(path, &[]).is_err());
        let staged = stage(path, &["src/one".into()])?;
        assert_eq!(staged.files, ["src/one"]);
        for refused in [
            "secret",
            ".env",
            "via/one",
            "link",
            "src",
            "../one",
            ".git/config",
            "/tmp",
        ] {
            assert!(stage(path, &[refused.into()]).is_err(), "{refused}");
        }
        fs::hard_link(path.join("secret"), path.join("alias"))?;
        assert!(stage(path, &["alias".into()]).is_err());
        Ok(())
    }

    #[test]
    fn head_symlinks_are_not_materialized() -> Result<()> {
        let dir = tempfile::tempdir()?;
        symlink("../outside", dir.path().join("via"))?;
        commit(dir.path())?;
        assert!(stage(dir.path(), &[]).is_err());
        Ok(())
    }
}
