//! Local workspaces persist across CLI invocations without starting a daemon.

use std::fs;
use std::os::unix::fs::symlink;
use std::process::{Command, Stdio};

use anyhow::{Context, Result, ensure};
use fabric_core::id::ChunkId;
use serde_json::Value;

struct Sandbox(tempfile::TempDir);

impl Sandbox {
    fn git(&self, path: &str, args: &[&str]) -> Result<Vec<u8>> {
        let out = Command::new("git")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .current_dir(self.0.path().join(path))
            .args([
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=test@example.org",
            ])
            .args(args)
            .output()?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(out.stdout)
    }

    fn command(&self, args: &[&str]) -> Command {
        self.invocation(args, true)
    }

    fn invocation(&self, args: &[&str], json: bool) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_fabric"));
        cmd.env_remove("FABRIC_IN_JOB")
            .env("HOME", self.0.path())
            .env("FABRIC_HOME", self.0.path().join("state"))
            .current_dir(self.0.path())
            .args(json.then_some("--json"))
            .arg("workspace")
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        cmd
    }

    fn run(&self, args: &[&str]) -> Result<Value> {
        let result = self.command(args).output()?;
        ensure!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert!(result.stderr.is_empty(), "{args:?}");
        assert!(result.stdout.ends_with(b"\n"));
        Ok(serde_json::from_slice(&result.stdout)?)
    }

    fn refused(&self, args: &[&str]) -> Result<Value> {
        let result = self.command(args).output()?;
        assert_eq!(result.status.code(), Some(1), "{args:?}");
        assert!(result.stdout.is_empty());
        let error: Value = serde_json::from_slice(&result.stderr)?;
        assert_eq!(error["reason"], "failed");
        Ok(error)
    }

    fn create() -> Result<(Self, String)> {
        let tmp = Self(tempfile::tempdir()?);
        fs::create_dir(tmp.0.path().join("source"))?;
        fs::write(tmp.0.path().join("source/data"), "original")?;
        fs::write(tmp.0.path().join("source/.env"), "redacted")?;
        let created = tmp.run(&["create", "project", "--path", "source"])?;
        Ok((
            tmp,
            created["version"]
                .as_str()
                .context("missing version")?
                .to_owned(),
        ))
    }

    fn branch(&self, name: &str, base: &str) -> Result<String> {
        let fork = self.run(&["fork", "project", "--revision", base, "--branch", name])?;
        let revision = fork["version"].as_str().context("missing version")?;
        assert_ne!(revision, base);
        assert_eq!(fork["source"]["version"], base);
        self.run(&["restore", name, "--revision", revision, "--path", name])?;
        let path = self.0.path().join(name);
        assert!(!path.join(".env").exists());
        fs::write(path.join("data"), name)?;
        let result = self.run(&["save", name, "--base", revision, "--path", name])?;
        self.refused(&["save", name, "--base", revision, "--path", name])?;
        assert_eq!(result["parent"], revision);
        Ok(result["version"]
            .as_str()
            .context("missing version")?
            .to_owned())
    }
}

fn accept<'a>(base: &'a str, branch: &'a str, candidate: &'a str) -> [&'a str; 8] {
    [
        "accept",
        "project",
        "--base",
        base,
        "--branch",
        branch,
        "--candidate",
        candidate,
    ]
}

#[test]
fn competing_forks_have_one_winner_and_replay_does_not_duplicate_it() -> Result<()> {
    let (tmp, base) = Sandbox::create()?;
    let a = tmp.branch("a", &base)?;
    let b = tmp.branch("b", &base)?;
    fs::remove_dir_all(tmp.0.path().join("source"))?;
    fs::write(tmp.0.path().join("a/data"), "post-review edit")?;
    let first = tmp.command(&accept(&base, "a", &a)).spawn()?;
    let second = tmp.command(&accept(&base, "b", &b)).spawn()?;
    let first = first.wait_with_output()?;
    let second = second.wait_with_output()?;
    assert_ne!(first.status.success(), second.status.success());
    let (winner, candidate, loser, stale) = if first.status.success() {
        ("a", &a, "b", &b)
    } else {
        ("b", &b, "a", &a)
    };
    tmp.refused(&accept(&base, loser, stale))?;
    let accepted = tmp.run(&accept(&base, winner, candidate))?;
    let history = tmp.run(&["history", "project"])?;
    assert_eq!(history["versions"].as_array().unwrap().len(), 2);
    assert_eq!(history["version"], accepted["version"]);
    assert_eq!(history["parent"], base);
    assert_eq!(history["source"]["version"], *candidate);
    assert_eq!(history["source"]["workspace"], winner);
    let version = accepted["version"].as_str().context("missing version")?;
    tmp.run(&["restore", "project", "--revision", version, "--path", "new"])?;
    assert_eq!(fs::read_to_string(tmp.0.path().join("new/data"))?, winner);
    tmp.run(&["restore", "project", "--revision", &base, "--path", "old"])?;
    assert_eq!(
        fs::read_to_string(tmp.0.path().join("old/data"))?,
        "original"
    );
    assert_eq!(tmp.run(&["history", loser])?["version"], *stale);
    Ok(())
}

#[test]
fn changed_fork_wrong_origin_and_corrupt_input_cannot_advance_a_head() -> Result<()> {
    let (tmp, base) = Sandbox::create()?;
    let a = tmp.branch("a", &base)?;
    let result = tmp.run(&["save", "a", "--base", &a, "--path", "source"])?;
    tmp.refused(&accept(&base, "a", &a))?;
    let other = tmp.run(&["create", "other", "--path", "source"])?;
    let other = other["version"].as_str().context("missing version")?;
    let latest = result["version"].as_str().context("missing version")?;
    let mut wrong = accept(other, "a", latest);
    wrong[1] = "other";
    tmp.refused(&wrong)?;
    let b = tmp.branch("b", &base)?;
    for bytes in [b"b".as_slice(), b"original".as_slice()] {
        let id = ChunkId::of(bytes).to_string();
        let object = tmp
            .0
            .path()
            .join("state/workspaces/store/objects")
            .join(&id[..2])
            .join(id);
        let backup = fs::read(&object)?;
        fs::write(&object, b"corrupt")?;
        tmp.refused(&accept(&base, "b", &b))?;
        assert_eq!(tmp.run(&["history", "project"])?["version"], base);
        fs::write(&object, backup)?;
    }
    tmp.run(&accept(&base, "b", &b))?;
    Ok(())
}

#[test]
fn restore_never_clobbers_and_invalid_inputs_do_not_publish() -> Result<()> {
    let (tmp, base) = Sandbox::create()?;
    let root = tmp.0.path();
    fs::create_dir(root.join("empty"))?;
    symlink("missing", root.join("dangling"))?;
    for path in ["empty", "dangling", "source", "state/new", "missing/sub"] {
        tmp.refused(&["restore", "project", "--revision", &base, "--path", path])?;
    }
    assert_eq!(fs::read_to_string(root.join("source/data"))?, "original");
    assert!(root.join("dangling").is_symlink());
    assert!(fs::read_dir(root.join("empty"))?.next().is_none());
    tmp.refused(&["create", "../escape", "--path", "source"])?;
    tmp.refused(&["create", "overlap", "--path", "."])?;
    tmp.refused(&["create", "project", "--path", "source"])?;
    symlink("../state", root.join("source/link"))?;
    tmp.refused(&["save", "project", "--base", &base, "--path", "source"])?;
    assert_eq!(tmp.run(&["history", "project"])?["version"], base);
    let file = root.join("state/workspaces/project.json");
    let mut rows: Value = serde_json::from_slice(&fs::read(&file)?)?;
    rows[0]["snapshot"] = Value::String("ab".repeat(32));
    fs::write(file, serde_json::to_vec(&rows)?)?;
    tmp.refused(&["history", "project"])?;
    Ok(())
}

#[test]
fn a_dirty_git_index_and_worktree_survive_source_removal() -> Result<()> {
    let tmp = Sandbox(tempfile::tempdir()?);
    let root = tmp.0.path();
    fs::create_dir(root.join("src"))?;
    tmp.git("src", &["init", "-q"])?;
    fs::write(root.join("src/tracked"), "base")?;
    tmp.git("src", &["add", "tracked"])?;
    tmp.git("src", &["commit", "-qm", "fixture"])?;
    fs::write(root.join("src/tracked"), "index")?;
    tmp.git("src", &["add", "tracked"])?;
    fs::write(root.join("src/tracked"), "tree")?;
    fs::write(root.join("src/note"), "untracked")?;
    let saved = tmp.run(&["create", "repo", "--path", "src"])?;
    fs::remove_dir_all(root.join("src"))?;
    let version = saved["version"].as_str().context("missing version")?;
    tmp.run(&["restore", "repo", "--revision", version, "--path", "out"])?;
    assert_eq!(tmp.git("out", &["show", "HEAD:tracked"])?, b"base");
    assert_eq!(tmp.git("out", &["show", ":tracked"])?, b"index");
    assert_eq!(fs::read(root.join("out/tracked"))?, b"tree");
    assert_eq!(fs::read(root.join("out/note"))?, b"untracked");
    Ok(())
}

#[test]
fn incomplete_git_captures_never_publish_a_version() -> Result<()> {
    let tmp = Sandbox(tempfile::tempdir()?);
    let source = tmp.0.path().join("source");
    fs::create_dir(&source)?;
    tmp.git("source", &["init", "-q"])?;
    tmp.git("source", &["commit", "-qm", "fixture", "--allow-empty"])?;
    let created = tmp.run(&["create", "project", "--path", "source"])?;
    let base = created["version"].as_str().context("missing version")?;
    let refuse = |message: &str| -> Result<()> {
        for args in [
            &["create", "new", "--path", "source"][..],
            &["save", "project", "--path", "source", "--base", base][..],
        ] {
            let err = tmp.refused(args)?;
            assert!(
                err["message"].as_str().is_some_and(|m| m.contains(message)),
                "{err}"
            );
        }
        let history = tmp.run(&["history", "project"])?;
        assert_eq!(history["version"], base);
        assert_eq!(history["versions"].as_array().unwrap().len(), 1);
        tmp.refused(&["history", "new"])?;
        Ok(())
    };
    tmp.git("source", &["init", "-q", "nested"])?;
    fs::write(source.join("nested/note"), "uncommitted")?;
    refuse("nested repository at nested")?;
    assert_eq!(fs::read(source.join("nested/note"))?, b"uncommitted");
    fs::rename(source.join("nested"), tmp.0.path().join("separate"))?;
    // Git converts CRLF during check-in, but the filter attribute
    // prevents capture from substituting raw working-tree bytes.
    fs::write(
        source.join(".gitattributes"),
        "*.txt text eol=lf filter=fixture\n",
    )?;
    fs::write(source.join("note.txt"), b"uncommitted\r\n")?;
    refuse("filtered file at note.txt")?;
    assert_eq!(fs::read(source.join("note.txt"))?, b"uncommitted\r\n");
    Ok(())
}

#[test]
fn workspace_streams_hold_versions_in_words_and_json() -> Result<()> {
    let tmp = Sandbox(tempfile::tempdir()?);
    let words = |args: &[&str]| -> Result<String> {
        let out = tmp.invocation(args, false).output()?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.stderr.is_empty());
        let text = String::from_utf8(out.stdout)?;
        Ok(text
            .strip_suffix('\n')
            .context("missing newline")?
            .to_owned())
    };
    fs::create_dir(tmp.0.path().join("src"))?;
    fs::write(tmp.0.path().join("src/note"), "base")?;
    let base = words(&["create", "project", "--path", "src"])?;
    let fork = words(&["fork", "project", "--revision", &base, "--branch", "trial"])?;
    assert_eq!(
        words(&["restore", "trial", "--revision", &fork, "--path", "edit"])?,
        fork
    );
    fs::write(tmp.0.path().join("edit/note"), "changed")?;
    let next = words(&["save", "trial", "--base", &fork, "--path", "edit"])?;
    let accepted = words(&accept(&base, "trial", &next))?;
    let history = tmp.run(&["history", "project"])?;
    assert_eq!(history["version"], accepted);
    let rows = words(&["history", "project"])?;
    assert_eq!(rows.lines().count(), 2);
    for (line, version) in rows.lines().zip([base, accepted]) {
        assert!(line.starts_with(&format!("project {version} snapshot ")));
    }
    Ok(())
}
