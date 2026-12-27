//! What a machine says about an agent it has installed: ready to run a
//! turn, signed out, or out of quota until a time; and the reason a job
//! that met the limit leaves behind.
//!
//! Invariant: an advert carries the state in the place of the version, in
//! the text [`HarnessState`] prints. A node of an earlier release parses
//! that text as a version, fails, and takes the agent as not installed, so
//! it never places a job there (`the_unready_texts_are_no_version`).

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::harness::HarnessKind;
use crate::id::NodeId;
use crate::time::{iso_utc, parse_iso_utc};
use crate::version::HarnessVersion;

/// What a node says about one installed harness.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HarnessState {
    /// It can start a turn.
    Ready(HarnessVersion),
    /// It is installed and cannot.
    Unready(Unready),
}

/// Why an installed harness cannot run a turn now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Unready {
    /// Its own status command says that nobody is signed in.
    SignedOut,
    /// Its account met a usage limit on this node.
    Limited {
        /// When the node tries it again, Unix milliseconds of its clock.
        until_ms: u64,
    },
}

const SIGNED_OUT: &str = "signed-out";
const LIMITED: &str = "limited:";

impl fmt::Display for Unready {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Unready::SignedOut => f.write_str(SIGNED_OUT),
            Unready::Limited { until_ms } => write!(f, "{LIMITED}{until_ms}"),
        }
    }
}

impl HarnessState {
    /// The state an advert's text names; `None` for text that is neither a
    /// version nor a state this release knows.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        if text == SIGNED_OUT {
            return Some(Self::Unready(Unready::SignedOut));
        }
        if let Some(until) = text.strip_prefix(LIMITED) {
            let until_ms = until.parse().ok()?;
            return Some(Self::Unready(Unready::Limited { until_ms }));
        }
        HarnessVersion::parse(text).ok().map(Self::Ready)
    }
}

/// Why a job's turn ended when its agent met a usage limit: the reason of
/// its blocked receipt. A client reads it back with [`UsageLimit::parse`]
/// and shows only what it names, never other text a runner wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageLimit {
    /// The agent, as [`HarnessKind`] prints it.
    pub agent: String,
    /// The machine it ran on.
    pub node: NodeId,
    /// When the limit resets, Unix milliseconds, when the agent said so.
    pub until_ms: Option<u64>,
}

const LIMIT_PREFIX: &str = "usage limit: ";
const LIMIT_UNKNOWN: &str = ", no reset time given";

impl fmt::Display for UsageLimit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{LIMIT_PREFIX}{} on {}", self.agent, self.node)?;
        match self.until_ms {
            Some(until) => write!(f, " until {}", iso_utc(until)),
            None => f.write_str(LIMIT_UNKNOWN),
        }
    }
}

impl UsageLimit {
    /// The limit `reason` names; `None` for any other reason.
    #[must_use]
    pub fn parse(reason: &str) -> Option<Self> {
        let (agent, rest) = reason.strip_prefix(LIMIT_PREFIX)?.split_once(" on ")?;
        if ![HarnessKind::ClaudeCode, HarnessKind::Codex]
            .iter()
            .any(|kind| kind.to_string() == agent)
        {
            return None;
        }
        let (node, until_ms) = match rest.split_once(" until ") {
            Some((node, until)) => (node, Some(parse_iso_utc(until)?)),
            None => (rest.strip_suffix(LIMIT_UNKNOWN)?, None),
        };
        Some(Self {
            agent: agent.to_owned(),
            node: node.parse().ok()?,
            until_ms,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A node of an earlier release reads the text with these two parsers.
    #[test]
    fn the_unready_texts_are_no_version() {
        for state in [
            Unready::SignedOut,
            Unready::Limited { until_ms: 0 },
            Unready::Limited {
                until_ms: 1_798_300_000_000,
            },
            Unready::Limited { until_ms: u64::MAX },
        ] {
            let text = state.to_string();
            assert!(HarnessVersion::parse(&text).is_err(), "{text}");
            assert!(HarnessVersion::from_output(&text).is_err(), "{text}");
            assert!(text.len() <= 64, "{text}");
            assert_eq!(
                HarnessState::parse(&text),
                Some(HarnessState::Unready(state))
            );
        }
        assert_eq!(
            HarnessState::parse("0.155.1"),
            HarnessVersion::parse("0.155.1")
                .ok()
                .map(HarnessState::Ready)
        );
        for unknown in ["", "limited:", "limited:soon", "signed-out 1.2.3", "paused"] {
            assert_eq!(HarnessState::parse(unknown), None, "{unknown}");
        }
    }

    #[test]
    fn only_a_limit_reason_reads_back() {
        for until_ms in [None, Some(1_798_300_000_000)] {
            let limit = UsageLimit {
                agent: "codex".into(),
                node: NodeId::from_bytes([3; 32]),
                until_ms,
            };
            assert_eq!(UsageLimit::parse(&limit.to_string()), Some(limit.clone()));
            assert_eq!(UsageLimit::parse(&format!("{limit} PRIVATE")), None);
        }
        let node = NodeId::from_bytes([3; 32]);
        for other in [
            "PRIVATE".to_owned(),
            format!("usage limit: PRIVATE on {node}, no reset time given"),
            "usage limit: codex on PRIVATE, no reset time given".to_owned(),
        ] {
            assert_eq!(UsageLimit::parse(&other), None, "{other}");
        }
    }
}
