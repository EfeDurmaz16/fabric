//! `fabric skills`: tells coding agents that Fabric is there.
//!
//! An agent uses a command it knows about. Claude Code, Codex and Cursor
//! each read skills, a `SKILL.md` file in a directory named after the
//! skill, from the user's home, so one text goes where they look
//! ([`places`]). It is short on purpose: its description is in the context
//! of every session, and its body in each one that uses it.
//!
//! Invariant: a file Fabric did not write is never replaced or removed. The
//! last line of what Fabric writes holds a digest of the rest, so an edited
//! file, a skill of the user's own under the same name and a link are all
//! recognized as theirs, whatever release looks at them.

use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result, ensure};
use fabric_client::api::RefusalKind;
use fabric_core::id::ChunkId;
use serde::Serialize;
use serde_json::json;

use crate::{Notes, Refused, contract};

const TEXT: &str = include_str!("skills/SKILL.md");

/// The last line of a file Fabric wrote, around the digest of what is above it.
const CHECK: (&str, &str) = (
    "<!-- Written by fabric skills add. fabric skills rm removes it. Check ",
    " -->\n",
);

#[derive(Debug, clap::Subcommand)]
#[command(defer = true)]
pub(crate) enum Command {
    /// Write the Fabric skill where Claude Code, Codex and Cursor read skills.
    Add {
        /// Print the skill and where it would go. Nothing is written.
        #[arg(long)]
        plan: bool,
    },
    /// Remove the Fabric skill. A file you wrote or edited stays.
    #[command(visible_alias = "remove")]
    Rm,
}

/// One place agents read, and what is or was done there.
#[derive(Serialize)]
struct Skill {
    path: PathBuf,
    agents: &'static [&'static str],
    state: State,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum State {
    /// No file is there.
    Absent,
    /// Fabric's file, with this release's text.
    Unchanged,
    /// Fabric's file, with another release's text.
    Outdated,
    /// A file, or something else, that Fabric did not write as it is now.
    NotOurs,
    Written,
    Updated,
    Removed,
}

impl State {
    fn words(self) -> &'static str {
        match self {
            State::Absent => "not there",
            State::Unchanged => "up to date",
            State::Outdated => "from another release",
            State::NotOurs => "not written by Fabric, left as it is",
            State::Written => "written",
            State::Updated => "updated",
            State::Removed => "removed",
        }
    }
}

/// Where each agent reads a user's skills, from its own documentation, read
/// on 2026-12-27:
///
/// - Claude Code: `~/.claude/skills/<name>/SKILL.md`, and the variable that
///   moves `~/.claude` (<https://code.claude.com/docs/en/skills>,
///   <https://code.claude.com/docs/en/env-vars>).
/// - Codex: `$HOME/.agents/skills` (<https://developers.openai.com/codex/skills>).
/// - Cursor: `~/.agents/skills` and `~/.cursor/skills`, and `~/.claude/skills`
///   for compatibility (<https://cursor.com/docs/context/skills>). A copy in
///   `~/.cursor` as well would only show the skill once more.
fn places(home: &Path) -> Result<[(PathBuf, &'static [&'static str]); 2]> {
    let claude = match std::env::var_os("CLAUDE_CONFIG_DIR").filter(|dir| !dir.is_empty()) {
        Some(dir) => PathBuf::from(dir),
        None => home.join(".claude"),
    };
    ensure!(
        claude.is_absolute(),
        "CLAUDE_CONFIG_DIR is not an absolute path: {}",
        claude.display()
    );
    let file = |root: PathBuf| root.join("skills/fabric/SKILL.md");
    Ok([
        (file(claude), &["claude"]),
        (file(home.join(".agents")), &["codex", "cursor"]),
    ])
}

/// The file this release writes.
fn text() -> String {
    signed(TEXT)
}

fn signed(body: &str) -> String {
    let (before, after) = CHECK;
    format!("{body}{before}{}{after}", ChunkId::of(body.as_bytes()))
}

/// Whether Fabric, of any release, wrote exactly `text`.
fn ours(text: &str) -> bool {
    text.rfind(CHECK.0)
        .is_some_and(|at| signed(&text[..at]) == text)
}

fn look(path: &Path) -> Result<State> {
    let at = || path.display().to_string();
    match path.symlink_metadata() {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(State::Absent),
        Err(e) => return Err(e).with_context(at),
        Ok(meta) if !meta.is_file() => return Ok(State::NotOurs),
        Ok(_) => {}
    }
    let found = std::fs::read(path).with_context(at)?;
    Ok(match std::str::from_utf8(&found) {
        Ok(found) if found == text() => State::Unchanged,
        Ok(found) if ours(found) => State::Outdated,
        _ => State::NotOurs,
    })
}

/// Writes the file whole or not at all; a file that appeared since
/// [`look`] found none is left alone.
fn write(path: &Path, replace: bool) -> Result<()> {
    let dir = path.parent().context("the skill has no directory")?;
    std::fs::create_dir_all(dir)?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.write_all(text().as_bytes())?;
    if replace {
        file.persist(path)?;
    } else {
        file.persist_noclobber(path)?;
    }
    Ok(())
}

pub(crate) fn run(home: &Path, command: &Command, run: &contract::Run) -> Result<ExitCode> {
    let mut skills = Vec::new();
    for (path, agents) in places(home)? {
        let state = look(&path)?;
        skills.push(Skill {
            path,
            agents,
            state,
        });
    }
    match command {
        Command::Add { plan: true } => plan(&skills, run),
        Command::Add { plan: false } => {
            add(&mut skills)?;
            report(&skills, "added", run)
        }
        Command::Rm => {
            remove(&mut skills)?;
            report(&skills, "removed", run)
        }
    }
}

/// The skill files under `home` that Fabric wrote and nobody edited.
pub(crate) fn written(home: &Path) -> Vec<PathBuf> {
    places(home)
        .into_iter()
        .flatten()
        .map(|(path, _)| path)
        .filter(|path| matches!(look(path), Ok(State::Unchanged | State::Outdated)))
        .collect()
}

/// Removes a file `written` named, and its directory when that is then empty.
pub(crate) fn remove_file(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        // One place can be a link to the other.
        Err(e) if e.kind() != ErrorKind::NotFound => {
            return Err(e).with_context(|| format!("remove {}", path.display()));
        }
        _ => {}
    }
    // What the user keeps there stays.
    if let Some(dir) = path.parent() {
        let _ = std::fs::remove_dir(dir);
    }
    Ok(())
}

fn add(skills: &mut [Skill]) -> Result<()> {
    // Looked at before the first write, so a refusal changes nothing.
    if let Some(theirs) = skills.iter().find(|s| s.state == State::NotOurs) {
        let mut refused = Refused::local(
            RefusalKind::Failed,
            "skill_not_ours",
            format!(
                "{} is not a file Fabric wrote, or it was edited since. Nothing was changed. Move or delete it, then run `fabric skills add` again.",
                theirs.path.display()
            ),
        );
        refused.data = Some(json!({ "path": theirs.path }));
        return Err(refused.into());
    }
    for skill in skills {
        let done = match skill.state {
            State::Absent => State::Written,
            State::Outdated => State::Updated,
            _ => continue,
        };
        write(&skill.path, done == State::Updated)
            .with_context(|| format!("write {}", skill.path.display()))?;
        skill.state = done;
    }
    Ok(())
}

fn remove(skills: &mut [Skill]) -> Result<()> {
    for skill in skills {
        if !matches!(skill.state, State::Unchanged | State::Outdated) {
            continue;
        }
        remove_file(&skill.path)?;
        skill.state = State::Removed;
    }
    Ok(())
}

fn plan(skills: &[Skill], run: &contract::Run) -> Result<ExitCode> {
    let text = text();
    if run.modes.json {
        contract::print_document(run.modes, &json!({ "skills": skills, "text": text }))?;
        return Ok(ExitCode::SUCCESS);
    }
    let lines: Vec<_> = skills.iter().map(line).collect();
    run.notes().print(&lines)?;
    write!(std::io::stdout().lock(), "{text}")?;
    Ok(ExitCode::SUCCESS)
}

fn line(skill: &Skill) -> String {
    format!(
        "{} ({}): {}",
        skill.path.display(),
        skill.agents.join(", "),
        skill.state.words()
    )
}

/// The paths a command changed on standard output, and each place on standard error.
fn report(skills: &[Skill], outcome: &str, run: &contract::Run) -> Result<ExitCode> {
    let changed = |s: &&Skill| matches!(s.state, State::Written | State::Updated | State::Removed);
    let paths: Vec<_> = skills
        .iter()
        .filter(changed)
        .map(|s| s.path.display())
        .collect();
    if run.modes.json {
        let outcome = if paths.is_empty() {
            "unchanged"
        } else {
            outcome
        };
        contract::print_document(run.modes, &json!({ "skills": skills, "outcome": outcome }))?;
        return Ok(ExitCode::SUCCESS);
    }
    let lines: Vec<_> = skills.iter().map(line).collect();
    run.notes().print(&lines)?;
    Notes::Stdout.print(&paths)?;
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every command the skill shows is one this binary accepts, and the
    /// commands it only names exist.
    #[test]
    fn the_skill_names_only_commands_that_exist() {
        let shown: Vec<&str> = TEXT
            .lines()
            .map(str::trim)
            .filter(|line| line.starts_with("fabric "))
            .collect();
        assert!(shown.len() >= 5, "{shown:?}");
        for line in shown {
            let words = line.replace('"', "");
            contract::command()
                .try_get_matches_from(words.split_whitespace())
                .unwrap_or_else(|e| panic!("{line}: {e}"));
        }
        for named in TEXT.split('`').filter(|word| word.starts_with("fabric ")) {
            let mut at = contract::command();
            for word in named
                .split_whitespace()
                .skip(1)
                .take_while(|w| !w.starts_with('-'))
            {
                at = at
                    .find_subcommand(word)
                    .unwrap_or_else(|| panic!("{named} is no command"))
                    .clone();
            }
        }
    }
}
