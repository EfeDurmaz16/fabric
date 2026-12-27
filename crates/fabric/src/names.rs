//! Machine names on the command line (ADR 0033).
//!
//! Invariant: a name is turned into a node id here, before a command does
//! anything, from what this machine keeps. One that fits two machines is
//! refused with both ids, never guessed.

use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use fabric_client::api::{Peer, RefusalKind};
use fabric_core::id::NodeId;
use fabric_net::names::{Named, Names, NodeName};
use fabric_net::peers::{PeerEntry, Peers};
use fabricd::paths::StateDir;
use serde_json::json;

use crate::{Notes, Refused, contract};

/// How much of a node id a person sees beside a name.
const SHORT: usize = 11;

/// The least of an id that stands for the whole: `fab1` and four more.
const MIN_PREFIX: usize = 8;

/// A node as a person writes it: an id, the start of one, or a name.
pub(crate) fn node_arg(text: &str) -> Result<NodeId, String> {
    let whole = text.parse::<NodeId>();
    if let Ok(node) = whole {
        return Ok(node);
    }
    let state = crate::home()
        .and_then(|home| crate::state_dir(&home))
        .map_err(|e| format!("{e:#}"))?;
    let names = Names::of(state.root()).all();
    let start = text.trim_end_matches('.');
    let found: Vec<NodeId> = if start.starts_with("fab1") {
        let peers = Peers::open(state.peers()).map_err(|e| e.to_string())?;
        let mut known: Vec<_> = peers.snapshot().iter().map(PeerEntry::node).collect();
        known.extend(names.iter().map(|one| one.node));
        known.sort_unstable();
        known.dedup();
        known.retain(|node| start.len() >= MIN_PREFIX && node.to_string().starts_with(start));
        known
    } else {
        named(&names, text).map(|one| one.node).collect()
    };
    match (found.as_slice(), whole) {
        ([node], _) => Ok(*node),
        ([], Err(error)) if start.starts_with("fab1") => Err(error.to_string()),
        ([], _) => Err("no machine has this name here; fabric node ls lists them".to_owned()),
        (nodes, _) => {
            let ids: Vec<_> = nodes.iter().map(ToString::to_string).collect();
            Err(format!(
                "it fits {} machines, so name one by its id: {}",
                ids.len(),
                ids.join(", ")
            ))
        }
    }
}

fn named<'a>(names: &'a [Named], text: &'a str) -> impl Iterator<Item = &'a Named> {
    names
        .iter()
        .filter(move |one| one.name.as_str().eq_ignore_ascii_case(text))
}

/// `fabric node rename`. It needs no node: the file is all there is.
pub(crate) fn rename(
    state: &StateDir,
    node: NodeId,
    name: &NodeName,
    run: &contract::Run,
) -> Result<ExitCode> {
    let names = Names::of(state.root());
    let all = names.all();
    let own = all.iter().any(|one| one.own && one.node == node);
    if !own && !Peers::open(state.peers())?.snapshot().is_paired(node) {
        return Err(Refused::local(
            RefusalKind::Failed,
            "unknown_peer",
            format!("{node} is not paired with this node"),
        )
        .into());
    }
    if let Some(other) = named(&all, name.as_str()).find(|one| one.node != node) {
        return Err(Refused::local(
            RefusalKind::Failed,
            "name_taken",
            format!("{} is already called {name}", other.node),
        )
        .into());
    }
    names.choose(node, name).context("the name was not saved")?;
    if run.modes.json {
        let doc = json!({ "node": node.to_string(), "name": name.as_str() });
        contract::print_document(run.modes, &doc)?;
    } else {
        Notes::Stdout.print(&[node])?;
        run.notes()
            .print(&[format!("It is called {name} here now.")])?;
    }
    Ok(ExitCode::SUCCESS)
}

/// The start of a node id, as commands take it back.
pub(crate) fn short(node: NodeId) -> String {
    format!("{:.SHORT$}..", node.to_string())
}

/// A machine for a person: its name and a short id, or the whole id.
pub(crate) fn label(name: Option<&str>, node: NodeId) -> String {
    name.map_or_else(
        || node.to_string(),
        |name| format!("{name} ({})", short(node)),
    )
}

/// The peers, the one that joined last first.
pub(crate) fn newest_first(peers: &[Peer]) -> impl Iterator<Item = &Peer> {
    let mut peers: Vec<_> = peers.iter().collect();
    peers.sort_by_key(|peer| std::cmp::Reverse(peer.joined_ms));
    peers.into_iter()
}

/// How many milliseconds ago `ms` was.
pub(crate) fn since(ms: u64) -> u64 {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|since| u64::try_from(since.as_millis()).ok());
    now.map_or(0, |now| now.saturating_sub(ms))
}

/// How long ago `ms` was, in words.
pub(crate) fn ago(ms: u64) -> String {
    let (count, unit) = match since(ms) / 1000 {
        s if s < 60 => return "just now".to_owned(),
        s if s < 3600 => (s / 60, "minute"),
        s if s < 86_400 => (s / 3600, "hour"),
        s => (s / 86_400, "day"),
    };
    format!("{count} {unit}{} ago", if count == 1 { "" } else { "s" })
}
