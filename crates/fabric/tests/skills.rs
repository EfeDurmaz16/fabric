//! `fabric skills`: one file where coding agents read skills, written and
//! removed without touching a file Fabric did not write.
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use anyhow::{Context, Result, ensure};
use serde_json::Value;

/// A home of its own; no test here reads or writes the user's.
struct Home {
    _dir: tempfile::TempDir,
    root: PathBuf,
}

impl Home {
    fn new() -> Result<Self> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        Ok(Self { _dir: dir, root })
    }

    fn claude(&self) -> PathBuf {
        self.root.join(".claude/skills/fabric/SKILL.md")
    }

    /// Codex and Cursor both read this one.
    fn agents(&self) -> PathBuf {
        self.root.join(".agents/skills/fabric/SKILL.md")
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_fabric"));
        command
            .env("HOME", &self.root)
            .env("FABRIC_HOME", self.root.join("state"))
            .env_remove("CLAUDE_CONFIG_DIR")
            .env_remove("FABRIC_IN_JOB")
            .arg("skills")
            .args(args);
        command
    }

    fn run(&self, args: &[&str]) -> Result<Output> {
        Ok(self.command(args).output()?)
    }

    fn json(&self, args: &[&str]) -> Result<Value> {
        let output = self.command(args).arg("--json").output()?;
        ensure!(output.status.success(), "{args:?}: {output:?}");
        assert!(output.stderr.is_empty(), "{output:?}");
        Ok(serde_json::from_slice(&output.stdout)?)
    }
}

fn states(doc: &Value) -> Vec<&str> {
    doc["skills"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|skill| skill["state"].as_str())
        .collect()
}

/// The one line that holds what the file's text is checked against.
fn edited(path: &Path) -> Result<()> {
    let text = fs::read_to_string(path)?;
    fs::write(path, text.replacen("# Fabric", "# My Fabric", 1))?;
    Ok(())
}

#[test]
fn add_writes_where_the_agents_read_and_rm_takes_it_back() -> Result<()> {
    let home = Home::new()?;
    // Preview: the paths and the text, and nothing written.
    let plan = home.json(&["add", "--plan"])?;
    assert_eq!(states(&plan), ["absent", "absent"]);
    assert!(plan.get("outcome").is_none(), "{plan}");
    let text = plan["text"].as_str().context("no text")?;
    assert!(!home.root.join(".claude").exists());
    assert!(!home.root.join(".agents").exists());

    let output = home.run(&["add"])?;
    ensure!(output.status.success(), "{output:?}");
    let shown = String::from_utf8(output.stdout)?;
    for path in [home.claude(), home.agents()] {
        assert_eq!(fs::read_to_string(&path)?, text);
        assert!(shown.lines().any(|l| l == path.display().to_string()));
    }
    assert!(text.starts_with("---\nname: fabric\ndescription: "));

    // Again: nothing to do, and nothing done.
    let again = home.json(&["add"])?;
    assert_eq!(states(&again), ["unchanged", "unchanged"]);
    assert_eq!(again["outcome"], "unchanged");

    let removed = home.json(&["rm"])?;
    assert_eq!(states(&removed), ["removed", "removed"]);
    assert_eq!(removed["outcome"], "removed");
    assert!(!home.claude().parent().context("dir")?.exists());
    assert!(home.root.join(".claude/skills").exists());
    assert_eq!(home.json(&["rm"])?["outcome"], "unchanged");
    Ok(())
}

/// A skill the user wrote, one they edited and a link they made are theirs:
/// `add` changes nothing at all, and `rm` leaves them where they are.
#[test]
fn a_file_fabric_did_not_write_is_never_overwritten_or_removed() -> Result<()> {
    for kind in ["theirs", "edited", "link"] {
        let home = Home::new()?;
        let path = home.agents();
        let dir = path.parent().context("dir")?;
        fs::create_dir_all(dir)?;
        match kind {
            "theirs" => fs::write(&path, "---\nname: fabric\n---\nmine\n")?,
            "edited" => {
                home.json(&["add"])?;
                edited(&path)?;
                fs::remove_file(home.claude())?;
            }
            _ => {
                let own = home.root.join("own.md");
                fs::write(&own, "mine\n")?;
                std::os::unix::fs::symlink(&own, &path)?;
            }
        }
        let before = fs::read(&path)?;

        let output = home.command(&["add", "--json"]).output()?;
        assert_eq!(output.status.code(), Some(1), "{kind}");
        assert!(output.stdout.is_empty(), "{kind}");
        let doc: Value = serde_json::from_slice(&output.stderr)?;
        assert_eq!(doc["reason"], "skill_not_ours", "{kind}: {doc}");
        assert!(!home.claude().exists(), "{kind}: wrote one of two");

        let removed = home.json(&["rm"])?;
        assert_eq!(states(&removed), ["absent", "not_ours"], "{kind}");
        assert_eq!(fs::read(&path)?, before, "{kind}");
        assert!(path.symlink_metadata().is_ok(), "{kind}");
    }
    Ok(())
}

/// A file an earlier release wrote is replaced, and Claude Code's own
/// variable moves its directory.
#[test]
fn an_earlier_release_is_updated_and_claude_config_dir_is_followed() -> Result<()> {
    let home = Home::new()?;
    let config = home.root.join("work-claude");
    let add = || -> Result<Value> {
        let output = home
            .command(&["add", "--json"])
            .env("CLAUDE_CONFIG_DIR", &config)
            .output()?;
        ensure!(output.status.success(), "{output:?}");
        Ok(serde_json::from_slice(&output.stdout)?)
    };
    let path = config.join("skills/fabric/SKILL.md");
    // The shape of every file Fabric writes: its text, then its check.
    let earlier = "---\nname: fabric\ndescription: old\n---\n";
    let check = fabric_core::id::ChunkId::of(earlier.as_bytes()).to_string();
    fs::create_dir_all(path.parent().context("dir")?)?;
    fs::write(
        &path,
        format!(
            "{earlier}<!-- Written by fabric skills add. fabric skills rm removes it. Check {check} -->\n"
        ),
    )?;
    assert_eq!(states(&add()?), ["updated", "written"]);
    assert!(!fs::read_to_string(&path)?.contains("description: old"));
    assert!(!home.claude().exists());
    Ok(())
}
