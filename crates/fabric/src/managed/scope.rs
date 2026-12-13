//! An owner policy projects the same immutable source into separate job inputs.
use std::{
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use fabric_core::path::RelPath;
use serde::{Deserialize, Serialize};

use super::{accept, source};

#[derive(Serialize, Deserialize, PartialEq, Eq, Debug)]
#[serde(deny_unknown_fields)]
pub(super) struct Scope {
    pub(super) goals: Vec<Vec<String>>,
}

impl Scope {
    pub(super) fn load(root: &Path, count: usize) -> Result<Option<Self>> {
        // An explicit --include can work without Git. Never treat unreadable
        // Git metadata or a dangling policy link as an absent policy.
        match fs::symlink_metadata(root.join(".git")) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
            Ok(meta) => ensure!(!meta.is_symlink(), "refusing linked .git for scope"),
        }
        let path = accept::git_dir(root)?.join("fabric-scope.json");
        let Some(bytes) = accept::read_owned(&path).context("read Git-local fabric-scope.json")?
        else {
            return Ok(None);
        };
        let mut scope: Self =
            serde_json::from_slice(&bytes).context("invalid fabric-scope.json")?;
        ensure!(
            scope.goals.len() == count,
            "expected one scope per goal ({count})"
        );
        for names in &mut scope.goals {
            names.sort_unstable();
            ensure!(
                !names.is_empty() && names.windows(2).all(|pair| pair[0] != pair[1]),
                "each goal scope must contain distinct regular files"
            );
            for name in names {
                RelPath::parse(name).context("invalid scope path")?;
            }
        }
        Ok(Some(scope))
    }

    pub(super) fn check(&self, staged: &source::Staged) -> Result<()> {
        for name in self.goals.iter().flatten() {
            ensure!(
                staged.files.binary_search(name).is_ok(),
                "scope path {name:?} is not an available staged file"
            );
        }
        Ok(())
    }

    // Never read from the live project again after approval. stage() performs
    // no-follow copies into a new private directory without .git or siblings.
    pub(super) fn project(staged: &source::Staged, paths: &[String]) -> Result<source::Staged> {
        ensure!(!paths.is_empty(), "empty scope");
        let files: Vec<_> = paths.iter().map(PathBuf::from).collect();
        source::stage(staged.path(), &files)
    }
}

pub(super) fn policy(
    root: &Path,
    count: usize,
    automatic: bool,
    staged: &source::Staged,
) -> Result<Option<Scope>> {
    let scope = Scope::load(root, count)?;
    ensure!(
        !automatic || scope.is_some(),
        "automatic placement requires .git/fabric-scope.json with an exact file list for each goal"
    );
    if let Some(scope) = &scope {
        scope.check(staged)?;
    }
    Ok(scope)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        os::unix::fs::{PermissionsExt, symlink},
        process::Command,
    };

    fn repo() -> Result<tempfile::TempDir> {
        let dir = tempfile::tempdir()?;
        let init = Command::new("git")
            .env_clear()
            .env("PATH", std::env::var_os("PATH").context("missing PATH")?)
            .args(["init", "-q"])
            .current_dir(dir.path())
            .status()?;
        ensure!(init.success(), "Git fixture failed");
        Ok(dir)
    }

    #[test]
    fn scope_is_an_exact_owner_controlled_file_list() -> Result<()> {
        let dir = repo()?;
        let root = dir.path().canonicalize()?;
        let file = root.join(".git/fabric-scope.json");
        fs::write(root.join("public"), "original")?;
        fs::write(root.join("private"), "canary")?;
        let staged = source::stage(&root, &["public".into(), "private".into()])?;
        assert!(policy(&root, 1, false, &staged)?.is_none());
        assert!(policy(&root, 1, true, &staged).is_err());
        for bad in [
            r#"{"goals":[]}"#,
            r#"{"goals":[[]]}"#,
            r#"{"goals":[["../private"]]}"#,
            r#"{"goals":[[".git/config"]]}"#,
            r#"{"goals":[["public","public"]]}"#,
            r#"{"goals":[["Public"]]}"#,
            r#"{"goals":[["public"]],"other":true}"#,
        ] {
            fs::write(&file, bad)?;
            assert!(policy(&root, 1, true, &staged).is_err(), "{bad}");
        }
        fs::write(&file, r#"{"goals":[["public"]]}"#)?;
        let scope = policy(&root, 1, true, &staged)?.context("missing scope")?;
        fs::write(root.join("public"), "dirty")?;
        let job = Scope::project(&staged, &scope.goals[0])?;
        assert_eq!(fs::read(job.path().join("public"))?, b"original");
        assert!(!job.path().join("private").exists());
        assert!(!job.path().join(".git").exists());
        fs::set_permissions(&file, fs::Permissions::from_mode(0o666))?;
        assert!(policy(&root, 1, false, &staged).is_err());
        fs::remove_file(&file)?;
        symlink(root.join("public"), &file)?;
        assert!(policy(&root, 1, false, &staged).is_err());
        Ok(())
    }
}
