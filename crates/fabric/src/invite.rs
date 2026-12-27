//! `fabric invite` and `fabric join`: add a second machine without copying
//! a node id (ADR 0033).
use std::io::{BufRead, Read, Write};
use std::path::Path;
use std::process::ExitCode;

use anyhow::Result;
use fabric_client::Client;
use fabric_client::api::{JoinCode, Peer, RefusalKind};
use fabric_net::invite::InviteCode;
use fabric_net::peers::HostPort;
use fabricd::paths::StateDir;
use serde_json::json;

use crate::setup::{self, Serve};
use crate::{Notes, Refused, contract, init, names};

/// The longest an invite stays open, in milliseconds.
const MAX_TTL_MS: u64 = 600_000;

/// The most bytes read for a code on standard input.
const MAX_LINE: u64 = 16 * 1024;

#[derive(Debug, clap::Args)]
pub(crate) struct InviteArgs {
    /// Where the other machine reaches this one. Without it, the code holds this machine's own network addresses.
    #[arg(long, value_name = "HOST:PORT")]
    addr: Option<HostPort>,
    /// The address leads here through a tunnel, such as ssh -L. No port is opened to the network, and this node keeps its port after a restart.
    #[arg(long, requires = "addr")]
    tunnel: bool,
    /// Close the invite sooner than after 10 minutes, in milliseconds.
    #[arg(long, value_name = "MS", default_value_t = MAX_TTL_MS, value_parser = clap::value_parser!(u64).range(1..=MAX_TTL_MS))]
    ttl_ms: u64,
    /// Stop listening for other machines, also after a restart, and close the open invite. Connections that are open stay.
    #[arg(long, conflicts_with_all = ["addr", "ttl_ms", "tunnel"])]
    close: bool,
}

#[derive(Debug, clap::Args)]
pub(crate) struct JoinArgs {
    /// The code fabric invite printed on the other machine. Without it, the code is read from the terminal or stdin.
    code: Option<String>,
}

pub(crate) async fn invite(
    client: &Client,
    state: &StateDir,
    args: InviteArgs,
    run: &contract::Run,
) -> Result<ExitCode> {
    let before = client.node_id(|_| {}).await.map_err(Refused::from_client)?;
    if args.close {
        return close(client, state, run).await;
    }
    let invited = client
        .node_invite(
            args.addr.as_ref().map(ToString::to_string),
            Some(args.ttl_ms),
            args.tunnel,
            |_| {},
        )
        .await
        .map_err(Refused::from_client)?;
    let listen = invited.listen;
    let mut notes = Vec::new();
    if before.listen != listen {
        notes.push(format!(
            "This node now also listens on {listen}, so other machines can reach it. Only paired machines get an answer from it."
        ));
    } else if listen.ip().is_loopback() {
        notes.push(format!(
            "This node listens on {listen} only. The address you named has to lead there."
        ));
    } else if let Some(named) = args.addr.filter(|named| named.port() != listen.port()) {
        notes.push(format!(
            "This node listens on {listen}. The address you named, {named}, has to lead there."
        ));
    }
    // Before the code is shown: a machine that pairs keeps this address, so
    // the next start has to use it again.
    let kept = if args.tunnel {
        Serve::pin(state.root(), listen)
    } else {
        Serve::widen(state.root(), listen)
    };
    match kept {
        Ok(true) => {}
        Ok(false) => notes.push(format!(
            "This node has no saved start settings. After a stop, start it with fabric serve --listen {listen}."
        )),
        Err(error) => notes.push(format!(
            "The address {listen} was not saved for the next start: {error:#}. After a stop, start this node with fabric serve --listen {listen}."
        )),
    }
    let command = format!("fabric join {}", invited.code.as_str());
    if run.modes.json {
        contract::print_document(
            run.modes,
            &json!({
                "code": invited.code.as_str(), "command": command,
                "listen": listen.to_string(), "addrs": invited.addrs, "ttl_ms": invited.ttl_ms,
                "notes": notes,
            }),
        )?;
        return Ok(ExitCode::SUCCESS);
    }
    notes.push(format!(
        "Run this on the other machine within {}. It works once, and lets that machine and this one run work on each other. fabric node ls shows who joined.",
        lifetime(invited.ttl_ms)
    ));
    Notes::Stderr.print(&notes)?;
    Notes::Stdout.print(&[command])?;
    Ok(ExitCode::SUCCESS)
}

/// Undoes what an invite opened.
async fn close(client: &Client, state: &StateDir, run: &contract::Run) -> Result<ExitCode> {
    // Saved first: a crash in between leaves the next start closed.
    let saved = Serve::narrow(state.root())?;
    let closed = client
        .node_close(|_| {})
        .await
        .map_err(Refused::from_client)?;
    let peers = client
        .node_list(|_| {})
        .await
        .map_err(Refused::from_client)?
        .peers;
    // This node has no address for these, so only they could connect.
    let cut = |peer: &&Peer| peer.addrs.is_empty();
    let mut notes = Vec::new();
    if !saved {
        notes.push("This node has no saved start settings. After a stop, start it with fabric serve --listen 127.0.0.1:0.".to_owned());
    }
    if run.modes.json {
        let peers: Vec<_> = peers
            .iter()
            .map(|peer| {
                json!({
                    "node": peer.node.to_string(), "name": peer.name, "connected": peer.connected,
                    "dials_in_only": cut(&peer),
                })
            })
            .collect();
        contract::print_document(
            run.modes,
            &json!({
                "listen": closed.listen.to_string(),
                "closed": closed.closed.iter().map(ToString::to_string).collect::<Vec<_>>(),
                "peers": peers, "notes": notes,
            }),
        )?;
        return Ok(ExitCode::SUCCESS);
    }
    if closed.closed.is_empty() {
        notes.push(format!(
            "This node listens on {} only, which other machines cannot reach. No invite is open.",
            closed.listen
        ));
    } else {
        let addrs: Vec<_> = closed.closed.iter().map(ToString::to_string).collect();
        notes.push(format!(
            "Closed {}, also for the next start. No other machine can open a connection to this node, and no invite is open. Jobs here go on.",
            addrs.join(", ")
        ));
    }
    for peer in &peers {
        let who = names::label(peer.name.as_deref(), peer.node);
        notes.push(match (cut(&peer), peer.connected) {
            (true, true) => format!(
                "{who} is still connected and keeps working. Once that connection ends it cannot come back until you run fabric invite again. `fabric node rm {}` ends it now.",
                names::short(peer.node)
            ),
            (true, false) => {
                format!("{who} cannot connect until you run fabric invite again.")
            }
            (false, _) => format!("{who} works as before, because this node connects to it."),
        });
    }
    Notes::Stdout.print(&notes)?;
    Ok(ExitCode::SUCCESS)
}

fn lifetime(ms: u64) -> String {
    match ms / 1000 {
        s if s >= 120 => format!("{} minutes", s / 60),
        s => format!("{} seconds", s.max(1)),
    }
}

/// The code from standard input, asked for when a person is there to type it.
fn read_code(run: &contract::Run) -> Result<String> {
    let stdin = std::io::stdin();
    if rustix::termios::isatty(&stdin) {
        if !run.modes.interactive {
            return Err(no_code());
        }
        let mut stderr = std::io::stderr();
        write!(stderr, "Code from fabric invite on the other machine: ")?;
        stderr.flush()?;
    }
    let mut line = String::new();
    stdin.lock().take(MAX_LINE).read_line(&mut line)?;
    if line.trim().is_empty() {
        return Err(no_code());
    }
    Ok(line)
}

fn no_code() -> anyhow::Error {
    contract::Usage(
        "Give the code: fabric join CODE. fabric invite prints it on the other machine.".to_owned(),
    )
    .into()
}

pub(crate) async fn join(
    client: &Client,
    home: &Path,
    state: &StateDir,
    args: JoinArgs,
    run: &contract::Run,
) -> Result<ExitCode> {
    let text = match args.code {
        Some(code) => code,
        None => read_code(run)?,
    };
    // Read here first, so a damaged code starts no node.
    let code = InviteCode::parse(&text).map_err(|error| {
        Refused::local(RefusalKind::Failed, "invite_refused", error.to_string())
    })?;
    let (local, pid) = init::local_node(client, home, state, false).await?;
    let joined = client
        .node_join(JoinCode::new(text), |_| {})
        .await
        .map_err(Refused::from_client)?;
    // An ordinary session, over which either side can now send work.
    client.node_ping(code.node(), |_| {}).await.map_err(|_| {
        Refused::local(
            RefusalKind::Unreachable,
            "peer_unreachable",
            format!(
                "This machine and {0} are paired, but the connection did not open. Try fabric node ping {0}.",
                code.node()
            ),
        )
    })?;
    let agents = init::ready_agents(client, None, pid.is_some()).await?;
    let mut info = json!({
        "node": joined.node.to_string(), "name": joined.name, "addr": joined.addr, "local": local.node.to_string(),
        "started": pid.is_some(), "pid": pid, "connected": true, "ready": agents.is_ok(),
    });
    let line = match agents {
        Ok(ready) => {
            let harness = init::chosen(state, &ready);
            setup::save_agent(state.root(), harness)?;
            info["harness"] = harness.into();
            info["agents"] = json!(ready);
            init::agents_line(&ready, harness)
        }
        // The machines are paired, which is what was asked for; the agent
        // can come later, so this is told and is no failure.
        Err((reason, fix)) => {
            info["reason"] = reason.into();
            info["message"] = fix.as_str().into();
            format!("No agent is ready on this machine yet. {fix}")
        }
    };
    if run.modes.json {
        contract::print_document(run.modes, &info)?;
    } else {
        let mut lines = Vec::new();
        if let Some(pid) = pid {
            lines.push(format!("Started node (PID {pid})."));
        }
        lines.push(format!(
            "Paired and connected with {} at {}.",
            names::label(joined.name.as_deref(), joined.node),
            joined.addr.as_deref().unwrap_or("an unknown address")
        ));
        lines.push(line);
        Notes::Stdout.print(&lines)?;
    }
    Ok(ExitCode::SUCCESS)
}
