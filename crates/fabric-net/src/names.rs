//! What people call the machines: this node and the peers it knows.
//!
//! Invariant: a name is a label for a person and never an identity. Trust
//! reads the peer book alone, two machines may have one name, and what a
//! name leads to is always a node id kept here. A machine that joins sends
//! its own name, so every name is cut to a few plain characters before it
//! is kept: none can reach a terminal as an escape, look like a node id, or
//! grow the file. A name the user gave wins over one a machine sends.
//!
//! The file sits beside the peer book, not in it, so an older Fabric still
//! reads the book. Losing it, or a line that does not read, loses names
//! and nothing else.

use std::fmt;
use std::fs::{self, File};
use std::io::{self, Write};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::{SystemTime, UNIX_EPOCH};

use fabric_core::id::NodeId;

use crate::durable::{sync_parent, temp_sibling};
use crate::peers::{LockFile, read_bytes};

/// The longest name kept.
pub const MAX_NAME: usize = 40;

/// The name of a machine that gives none that can be kept.
const NAMELESS: &str = "machine";

/// Words a command takes where it takes a node.
const RESERVED: [&str; 1] = ["pool"];

/// A machine's name: 1 to 40 letters, digits, dots, dashes and underscores.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeName(String);

/// Why a name is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error(
    "a name is 1 to {MAX_NAME} letters, digits, dots, dashes and underscores, starts with a letter or a digit, and is neither pool nor like a node id"
)]
pub struct BadName;

impl NodeName {
    /// The closest name to `text`, which another machine or its system chose.
    #[must_use]
    pub fn clean(text: &str) -> Self {
        let kept: String = text
            .chars()
            .take(MAX_NAME)
            .map(|c| if allowed(c) { c } else { '-' })
            .collect();
        kept.trim_matches(['-', '.', '_'])
            .parse()
            .unwrap_or_else(|_| Self(NAMELESS.to_owned()))
    }

    /// The name of the computer called `host`: what comes before its domain.
    #[must_use]
    pub fn of_host(host: &str) -> Self {
        Self::clean(host.split('.').next().unwrap_or_default())
    }

    /// The name as text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

fn allowed(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_')
}

impl FromStr for NodeName {
    type Err = BadName;

    fn from_str(text: &str) -> Result<Self, BadName> {
        let lower = text.to_ascii_lowercase();
        let fits = (1..=MAX_NAME).contains(&text.len())
            && text.chars().all(allowed)
            && text.starts_with(|c: char| c.is_ascii_alphanumeric())
            && !lower.starts_with("fab1")
            && !RESERVED.contains(&lower.as_str());
        fits.then(|| Self(text.to_owned())).ok_or(BadName)
    }
}

impl fmt::Display for NodeName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// One machine with a name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Named {
    /// The machine.
    pub node: NodeId,
    /// Its name.
    pub name: NodeName,
    /// Whether it is this node itself.
    pub own: bool,
    /// Whether the user gave the name here.
    pub chosen: bool,
    /// When it and this node paired with a join code, in Unix milliseconds.
    pub joined_ms: Option<u64>,
}

impl fmt::Display for Named {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let whose = if self.own { "self" } else { "peer" };
        let from = if self.chosen { "user" } else { "host" };
        write!(f, "{} {whose} {from} ", self.node)?;
        match self.joined_ms {
            Some(ms) => write!(f, "{ms} {}", self.name),
            None => write!(f, "- {}", self.name),
        }
    }
}

fn parse(line: &str) -> Option<Named> {
    let mut words = line.split_ascii_whitespace();
    let mut word = || words.next();
    let named = Named {
        node: word()?.parse().ok()?,
        own: word()? == "self",
        chosen: word()? == "user",
        joined_ms: word()?.parse().ok(),
        name: word()?.parse().ok()?,
    };
    words.next().is_none().then_some(named)
}

/// The names file. It is read anew each time, by the node and by commands.
#[derive(Debug, Clone)]
pub struct Names(PathBuf);

impl Names {
    /// The names kept in the state directory `root`.
    #[must_use]
    pub fn of(root: &Path) -> Self {
        Self(root.join("names"))
    }

    /// Every machine with a name; none when the file does not read.
    #[must_use]
    pub fn all(&self) -> Vec<Named> {
        let bytes = read_bytes(&self.0).unwrap_or_else(|error| {
            tracing::warn!(path = %self.0.display(), %error, "the names of the machines do not read");
            Vec::new()
        });
        String::from_utf8_lossy(&bytes)
            .lines()
            .filter_map(parse)
            .collect()
    }

    /// Gives this node the name of its computer, unless the user gave one.
    pub fn name_self(&self, node: NodeId, host: &str) -> io::Result<()> {
        self.change(|all| {
            let kept = all
                .iter()
                .find(|one| one.node == node && one.chosen)
                .map(|one| one.name.clone());
            all.retain(|one| !one.own && one.node != node);
            all.push(Named {
                node,
                chosen: kept.is_some(),
                name: kept.unwrap_or_else(|| NodeName::of_host(host)),
                own: true,
                joined_ms: None,
            });
        })
    }

    /// Keeps the name `sent` by a machine that just paired by a join code.
    pub fn joined(&self, node: NodeId, sent: &str) -> io::Result<()> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()
            .and_then(|since| u64::try_from(since.as_millis()).ok());
        self.change(|all| match all.iter_mut().find(|one| one.node == node) {
            Some(one) => {
                one.joined_ms = now;
                if !one.chosen {
                    one.name = NodeName::clean(sent);
                }
            }
            None => all.push(Named {
                node,
                name: NodeName::clean(sent),
                own: false,
                chosen: false,
                joined_ms: now,
            }),
        })
    }

    /// Sets the name the user gave `node`.
    pub fn choose(&self, node: NodeId, name: &NodeName) -> io::Result<()> {
        self.change(|all| match all.iter_mut().find(|one| one.node == node) {
            Some(one) => {
                one.name = name.clone();
                one.chosen = true;
            }
            None => all.push(Named {
                node,
                name: name.clone(),
                own: false,
                chosen: true,
                joined_ms: None,
            }),
        })
    }

    /// Drops what is kept of `node`.
    pub fn forget(&self, node: NodeId) -> io::Result<()> {
        self.change(|all| all.retain(|one| one.node != node))
    }

    fn change(&self, change: impl FnOnce(&mut Vec<Named>)) -> io::Result<()> {
        let _lock = LockFile::exclusive(&self.0)?;
        let before = self.all();
        let mut all = before.clone();
        change(&mut all);
        if all == before {
            return Ok(());
        }
        // A start finds this computer's own name again, so a file with nothing
        // else in it can be lost to a power cut, and need not slow the start.
        let keep = before.iter().chain(&all).any(|one| !one.own || one.chosen);
        let tmp = temp_sibling(&self.0);
        let written = (|| {
            let mut options = File::options();
            options.write(true).create_new(true);
            #[cfg(unix)]
            options.mode(0o600);
            let mut file = options.open(&tmp)?;
            for one in &all {
                writeln!(file, "{one}")?;
            }
            if keep {
                file.sync_all()?;
            }
            fs::rename(&tmp, &self.0)
        })();
        if written.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        written?;
        if keep { sync_parent(&self.0) } else { Ok(()) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(b: u8) -> NodeId {
        NodeId::from_bytes([b; 32])
    }

    #[test]
    fn a_name_from_elsewhere_is_made_harmless() {
        let long = "a".repeat(5000);
        for (text, kept) in [
            ("mac-mini", "mac-mini"),
            ("Efe's Mac\n", "Efe-s-Mac"),
            ("\u{1b}[31mred\u{7}", "31mred"),
            ("\u{202e}evil", "evil"),
            ("", NAMELESS),
            ("...", NAMELESS),
            ("pool", NAMELESS),
            ("FAB1aibaeaqc", NAMELESS),
            (long.as_str(), &long[..MAX_NAME]),
        ] {
            let name = NodeName::clean(text);
            assert_eq!(name.as_str(), kept, "{text:?}");
            assert_eq!(name.as_str().parse::<NodeName>(), Ok(name));
        }
        assert_eq!(NodeName::of_host("mini.local").as_str(), "mini");
    }

    #[test]
    fn a_chosen_name_stays_and_a_bad_line_costs_only_itself() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let names = Names::of(dir.path());
        assert!(names.all().is_empty());
        names.name_self(node(1), "mini.local")?;
        names.joined(node(2), "air")?;
        names.choose(node(2), &"tower".parse().map_err(io::Error::other)?)?;
        names.joined(node(2), "air")?;
        let mut text = fs::read_to_string(dir.path().join("names"))?;
        text.insert_str(0, "not a line\n");
        fs::write(dir.path().join("names"), text)?;
        // The computer has a new name.
        names.name_self(node(1), "studio.local")?;
        let all = names.all();
        let of = |b| all.iter().find(|one| one.node == node(b));
        assert_eq!(all.len(), 2);
        assert!(of(1).is_some_and(|one| one.own && one.name.as_str() == "studio"));
        assert!(of(2).is_some_and(|one| one.name.as_str() == "tower" && one.joined_ms.is_some()));
        names.choose(node(1), &"desk".parse().map_err(io::Error::other)?)?;
        names.name_self(node(1), "mini")?;
        names.forget(node(2))?;
        assert_eq!(names.all().len(), 1);
        assert_eq!(names.all()[0].name.as_str(), "desk");
        Ok(())
    }
}
