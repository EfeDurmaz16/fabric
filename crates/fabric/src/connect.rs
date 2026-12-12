//! Explicitly pair a verified address or check a peer without changing trust.
use std::process::ExitCode;
use std::sync::Arc;

use anyhow::{Result, ensure};
use fabric_client::Client;
use fabric_client::api::{ClientEnv, DoctorReport, DrainAction, PreflightRow, RefusalKind};
use fabric_core::id::{JobId, NodeId};
use fabric_net::endpoint::{DialOrder, Endpoint};
use fabric_net::identity::NodeIdentity;
use fabric_net::peers::HostPort;
use fabric_net::tls::Trust;

use crate::{Notes, Refused, contract, render};

#[derive(Debug, clap::Args)]
pub(crate) struct Args {
    /// The peer ID verified out of band with fabric node id.
    node: NodeId,
    /// Peer address for initial verification (requires TCP). Only with --pair.
    #[arg(requires = "pair", value_name = "HOST:PORT")]
    addr: Option<HostPort>,
    /// Trust this ID after a pinned handshake. First add our ID on the peer.
    #[arg(long, requires = "addr")]
    pair: bool,
    /// Check continuity for a local movable job with this peer.
    #[arg(long)]
    job: Option<JobId>,
}

/// The throwaway probe neither accepts inbound peers nor reads the daemon key.
#[derive(Debug)]
struct RejectInbound;

impl Trust for RejectInbound {
    fn is_paired(&self, _: NodeId) -> bool {
        false
    }
}

/// Verify the server signature before changing the peer book. The temporary
/// client is not paired on the server. Only the daemon can establish a usable
/// session, which is why we still require a successful authenticated ping.
async fn verify(node: NodeId, addr: &HostPort) -> Result<()> {
    let trust: Arc<dyn Trust> = Arc::new(RejectInbound);
    let probe = Endpoint::bind(
        &NodeIdentity::generate()?,
        &trust,
        ([127, 0, 0, 1], 0).into(),
    )?
    .with_dial_order(DialOrder::TcpOnly);
    let dialed = probe
        .dial_any(node, std::slice::from_ref(addr))
        .await
        .map_err(|_| Refused::local(
            RefusalKind::Unreachable,
            "peer_unverified",
            format!("Cannot verify {node} over TCP/TLS. Check the address and ID. Pairing unchanged."),
        ))?;
    dialed.connection().close();
    ensure!(dialed.connection().peer() == node, "peer identity mismatch");
    Ok(())
}

// Never print arbitrary fact values, account names or preflight notes.
fn login(rows: &[PreflightRow], fact: &str) -> &'static str {
    match rows
        .iter()
        .find(|row| row.fact == fact)
        .and_then(|row| row.peer.as_deref())
    {
        Some("yes") => "yes",
        Some("no") => "no",
        _ => "unknown",
    }
}

pub(crate) async fn run(client: &Client, args: Args, run: &contract::Run) -> Result<ExitCode> {
    let node = args.node;
    let local = client.node_id(|_| {}).await.map_err(Refused::from_client)?;
    ensure!(local.node != node, "connect needs a different node");
    if let Some(addr) = &args.addr {
        ensure!(args.pair, "adding an address requires --pair");
        verify(node, addr).await?;
        let paired = client
            .node_add(node, Some(addr.to_string()), |_| {})
            .await
            .map_err(Refused::from_client)?;
        ensure!(paired.node == node, "paired peer mismatch");
    }
    let pong = client.node_ping(node, |_| {}).await.map_err(|error| {
        if args.pair {
            Refused::local(
                RefusalKind::Unreachable,
                "peer_pair_incomplete",
                format!("Saved {node} locally. Check reachability and verify our ID before running fabric node add {} on the peer. Retry fabric connect {node}.", local.node),
            ).into()
        } else {
            Refused::from_client(error)
        }
    })?;
    ensure!(pong.node == node, "ping peer mismatch");
    let DoctorReport::Compared { peer, rows, carry } = client
        .doctor(Some(node), args.job, Some(ClientEnv::current()?), |_| {})
        .await
        .map_err(Refused::from_client)?
    else {
        anyhow::bail!("missing peer report");
    };
    ensure!(peer == node, "doctor peer mismatch");
    let drain = client
        .managed_drain(node, DrainAction::Status, |_| {})
        .await
        .map_err(Refused::from_client)?;
    ensure!(drain.node == node, "drain peer mismatch");
    let codex = login(&rows, "codex.login");
    let claude = login(&rows, "claude.login");
    let mode = if render::refused_move(&rows, carry.as_ref()).is_some() {
        "blocked"
    } else {
        match carry.as_ref() {
            Some(report) if report.session_captured => "session",
            Some(report) if report.snapshot.is_some() => "workspace",
            _ => "unknown",
        }
    };
    // The slot limit is local to this authority. Pending claims consume
    // slots even if a runner is down. Load and resource checks still apply.
    let limit = rows
        .iter()
        .find(|row| row.fact == "authority.runner_slots")
        .and_then(|row| row.here.as_deref())
        .and_then(|text| text.parse::<u16>().ok());
    let blockers = drain.blockers.len() + drain.left_out as usize;
    let available = if drain.cordoned {
        Some(0)
    } else {
        limit.map(|n| usize::from(n).saturating_sub(blockers))
    };
    if run.modes.json {
        contract::print_document(
            run.modes,
            &serde_json::json!({
                "node":node.to_string(), "reachable":true, "wire":pong.wire,
                "rtt_ms":pong.rtt_ms, "cordoned":drain.cordoned,
                "blockers":blockers, "configured_slots":limit, "estimated_available_slots":available,
                "login":{"codex":codex, "claude":claude}, "resume":mode,
            }),
        )?;
    } else {
        let slots = if drain.cordoned {
            "0 (cordoned)".to_owned()
        } else {
            available.map_or_else(|| "unknown".to_owned(), |n| n.to_string())
        };
        Notes::Stdout.print(&[
            format!("{node} connected via {} ({} ms)", pong.wire, pong.rtt_ms),
            format!("Login: Codex {codex}, Claude {claude}. Resume: {mode}."),
            format!("Estimated available slots: {slots}. Local authority blockers: {blockers}."),
        ])?;
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use fabric_client::api::Outcome;

    #[test]
    fn new_addresses_require_explicit_trust() {
        #[derive(clap::Parser)]
        struct Probe {
            #[command(flatten)]
            args: Args,
        }
        use clap::Parser;
        let id = NodeId::from_bytes([42; 32]).to_string();
        let addr = "127.0.0.1:7777";
        assert!(Probe::try_parse_from(["connect", &id]).is_ok());
        assert!(Probe::try_parse_from(["connect", &id, "--pair"]).is_err());
        assert!(Probe::try_parse_from(["connect", &id, addr]).is_err());
        assert!(Probe::try_parse_from(["connect", &id, addr, "--pair"]).is_ok());
    }

    #[test]
    fn login_only_exposes_expected_answers() {
        let mut row = PreflightRow {
            fact: "codex.login".into(),
            here: Some("yes".into()),
            peer: Some("private".into()),
            outcome: Outcome::Equal,
            note: "private".into(),
        };
        assert_eq!(login(std::slice::from_ref(&row), "codex.login"), "unknown");
        row.peer = Some("no".into());
        assert_eq!(login(std::slice::from_ref(&row), "codex.login"), "no");
        assert_eq!(login(&[row], "claude.login"), "unknown");
    }

    #[tokio::test]
    async fn only_a_reachable_server_proving_the_expected_id_passes() -> Result<()> {
        let id = NodeIdentity::generate()?;
        let trust: Arc<dyn Trust> = Arc::new(RejectInbound);
        let endpoint = Endpoint::bind(&id, &trust, ([127, 0, 0, 1], 0).into())?;
        let addr = HostPort::from(endpoint.local_addr()?);
        verify(id.node_id(), &addr).await?;
        assert!(
            verify(NodeIdentity::generate()?.node_id(), &addr)
                .await
                .is_err()
        );
        let unused = std::net::TcpListener::bind("127.0.0.1:0")?;
        let closed = HostPort::from(unused.local_addr()?);
        drop(unused);
        assert!(verify(id.node_id(), &closed).await.is_err());
        Ok(())
    }
}
