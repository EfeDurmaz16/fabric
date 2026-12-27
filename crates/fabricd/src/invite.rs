//! `fabric invite` and `fabric join` on the node: opening an invite and
//! spending one made elsewhere (ADR 0033). The exchange itself, and every
//! check that lets a stranger pair, is `fabric_net::invite`.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Weak};
use std::time::Duration;

use fabric_client::api::{Invited, JoinCode, Paired};
use fabric_net::invite::{InviteCode, JoinError, MAX_TTL};
use fabric_net::peers::{HostPort, MAX_ADDRS, Peers};

use crate::error::NodeError;
use crate::node::{Node, lock};
use crate::ops::host_port;

/// Interfaces that lead to containers or virtual machines on this machine,
/// where no other machine is.
const LOCAL_ONLY: [&str; 6] = ["docker", "br-", "veth", "virbr", "bridge", "vmnet"];

/// How often a joined node looks whether it still has its connections, and
/// how far apart its attempts get while the other machine does not answer.
const REJOIN_MIN: Duration = Duration::from_secs(2);
const REJOIN_MAX: Duration = Duration::from_secs(30);

/// Opens the connection to each machine this node joined again when it
/// ends. That machine has no address for this one, so nobody else can: a
/// laptop that slept would stay away until its user ran a command.
pub(crate) async fn stay_joined(node: Weak<Node>) {
    let mut wait = REJOIN_MIN;
    loop {
        let Some(node) = node.upgrade() else { return };
        let joined = lock(&node.joined).clone();
        let mut missing = false;
        for peer in joined {
            // Its tunnel wakes this loop once it is up.
            if node.tunnel_to(peer).is_some_and(|one| one.up().is_err()) {
                continue;
            }
            if node.open_session(peer).is_some() || !node.peers.snapshot().is_paired(peer) {
                continue;
            }
            if let Err(error) = node.session(peer).await {
                tracing::debug!(%peer, %error, "a joined machine does not answer");
                missing = true;
            }
        }
        let rejoin = Arc::clone(&node.rejoin);
        drop(node);
        wait = if missing {
            (wait * 2).min(REJOIN_MAX)
        } else {
            REJOIN_MIN
        };
        let _ = tokio::time::timeout(wait, rejoin.notified()).await;
    }
}

impl Node {
    pub(crate) fn node_invite(
        self: &Arc<Self>,
        addr: Option<&str>,
        ttl_ms: Option<u64>,
        tunnel: bool,
    ) -> Result<Invited, NodeError> {
        let named = addr.map(host_port).transpose()?;
        if named.as_ref().is_some_and(|addr| addr.port() == 0) {
            return Err(NodeError::BadAddress {
                text: addr.unwrap_or_default().to_owned(),
                reason: "port 0 names no port".to_owned(),
            });
        }
        if tunnel && named.is_none() {
            return Err(NodeError::NoInviteAddress(
                "an invite through a tunnel needs the address of the tunnel's other end; name it with --addr HOST:PORT".to_owned(),
            ));
        }
        // Checked before a port opens, so a machine with no network opens none.
        if named.is_none() && self.local_addr()?.ip().is_loopback() && lan_ips().is_empty() {
            return Err(no_network());
        }
        let listen = if tunnel {
            self.keep_port()?
        } else {
            self.open_to_network(named.as_ref())?
        };
        let addrs = named.map_or_else(|| addresses(listen), |addr| vec![addr]);
        if addrs.is_empty() {
            return Err(no_network());
        }
        let ttl = ttl_ms.map_or(MAX_TTL, |ms| Duration::from_millis(ms).min(MAX_TTL));
        let secret = self
            .peers
            .invite(ttl)
            .map_err(|e| NodeError::Task(e.to_string()))?;
        let shown = addrs.iter().map(ToString::to_string).collect();
        let code = InviteCode::new(self.id, secret, addrs)
            .to_text()
            .map_err(|e| NodeError::Task(e.to_string()))?;
        Ok(Invited {
            code: JoinCode::new(code),
            listen,
            addrs: shown,
            ttl_ms: u64::try_from(ttl.as_millis()).unwrap_or(u64::MAX),
        })
    }

    pub(crate) async fn node_join(self: &Arc<Self>, code: &JoinCode) -> Result<Paired, NodeError> {
        let code = InviteCode::parse(code.as_str()).map_err(|_| {
            NodeError::InviteRefused("this is not a whole join code; copy the whole code again")
        })?;
        let node = code.node();
        if node == self.id {
            return Err(NodeError::InviteRefused(
                "this code was made on this machine; run fabric join on the other one",
            ));
        }
        let tunnel = self.tunnel_at(code.addrs());
        let listen = self.local_addr()?;
        // Behind a tunnel, the other machine never dials this one.
        let ours = if listen.ip().is_loopback() || tunnel.is_some() {
            Vec::new()
        } else {
            addresses(listen)
        };
        let reached = self
            .endpoint()
            .join(&code, &ours, &self.peers.own_name())
            .await
            .map_err(|e| match e {
                JoinError::Refused => NodeError::InviteRefused(
                    "the other machine did not accept this code; a code works once and for at most 10 minutes. Run fabric invite there again and use the new code. If you did not use this one, look at fabric node ls there: another machine may have",
                ),
                JoinError::Unreachable(e) => NodeError::Unreachable {
                    peer: node,
                    reason: format!(
                        "{e}. Tried {}. Check that both machines are on the same network and that no firewall blocks the port, or run fabric invite --addr HOST:PORT there with an address this machine can reach",
                        listed(code.addrs())
                    ),
                },
                JoinError::NoAnswer(e) => NodeError::Unreachable {
                    peer: node,
                    reason: format!(
                        "the connection broke before it answered ({e}), so it may have paired this machine already. Run fabric invite there again and use the new code"
                    ),
                },
            })?;
        // The address that worked first, then the others it named, for a
        // machine that moves between its networks.
        let mut addrs = vec![reached.addr.clone()];
        addrs.extend(
            code.addrs()
                .iter()
                .filter(|addr| **addr != reached.addr)
                .cloned(),
        );
        let shown = reached.addr.to_string();
        let peers: Arc<Peers> = Arc::clone(&self.peers);
        tokio::task::spawn_blocking(move || {
            peers.update(|book| book.pair_at(node, &addrs))?;
            if let Err(error) = peers.names().joined(node, &reached.name) {
                tracing::warn!(peer = %node, %error, "the name of the inviting node was not kept");
            }
            Ok::<_, NodeError>(())
        })
        .await
        .map_err(|e| NodeError::Task(e.to_string()))??;
        if let Some(tunnel) = &tunnel {
            self.adopt_tunnel(tunnel, node).await?;
        }
        if ours.is_empty() {
            self.keep_joined(node, true)?;
        }
        Ok(Paired {
            node,
            addr: Some(shown),
            name: self.name_of(node),
        })
    }
}

fn no_network() -> NodeError {
    NodeError::NoInviteAddress(
        "this machine has no network address to put in a code; connect it to a network, or name one with --addr HOST:PORT".to_owned(),
    )
}

fn listed(addrs: &[HostPort]) -> String {
    let texts: Vec<String> = addrs.iter().map(ToString::to_string).collect();
    texts.join(", ")
}

/// Where other machines may dial a node that listens on `listen`.
fn addresses(listen: SocketAddr) -> Vec<HostPort> {
    if !listen.ip().is_unspecified() {
        return vec![listen.into()];
    }
    lan_ips()
        .into_iter()
        .map(|ip| SocketAddr::new(IpAddr::V4(ip), listen.port()).into())
        .collect()
}

/// This machine's IPv4 addresses that others may reach, the local network's
/// first and then an overlay's.
fn lan_ips() -> Vec<Ipv4Addr> {
    use nix::net::if_::InterfaceFlags;
    let found = match nix::ifaddrs::getifaddrs() {
        Ok(found) => found,
        Err(e) => {
            tracing::warn!(error = %e, "could not list this machine's addresses");
            return Vec::new();
        }
    };
    let ips = found
        .filter(|interface| interface.flags.contains(InterfaceFlags::IFF_UP))
        .filter_map(|interface| {
            let ip = interface.address?.as_sockaddr_in()?.ip();
            Some((interface.interface_name, ip))
        });
    usable(ips)
}

/// Keeps the addresses worth dialing from another machine, in the order to try them.
fn usable(found: impl Iterator<Item = (String, Ipv4Addr)>) -> Vec<Ipv4Addr> {
    let mut ips: Vec<Ipv4Addr> = found
        .filter(|(name, ip)| {
            !LOCAL_ONLY.iter().any(|prefix| name.starts_with(prefix))
                && !ip.is_loopback()
                && !ip.is_link_local()
                && !ip.is_unspecified()
        })
        .map(|(_, ip)| ip)
        .collect();
    // Stable, so within a rank the system's own order stays.
    ips.sort_by_key(|ip| {
        if ip.is_private() {
            0
        } else if is_shared(*ip) {
            1
        } else {
            2
        }
    });
    let mut kept = Vec::new();
    for ip in ips {
        if !kept.contains(&ip) && kept.len() < MAX_ADDRS {
            kept.push(ip);
        }
    }
    kept
}

/// 100.64.0.0/10, which overlay networks such as Tailscale give out.
fn is_shared(ip: Ipv4Addr) -> bool {
    let [first, second, ..] = ip.octets();
    first == 100 && second & 0xc0 == 64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_code_names_the_local_network_then_an_overlay_and_no_local_bridge() {
        let found = [
            ("lo0", [127, 0, 0, 1]),
            ("utun4", [100, 101, 1, 2]),
            ("en5", [169, 254, 3, 4]),
            ("docker0", [172, 17, 0, 1]),
            ("eth1", [203, 0, 113, 9]),
            ("en0", [192, 168, 1, 20]),
            ("en0", [192, 168, 1, 20]),
        ];
        let kept = usable(
            found
                .into_iter()
                .map(|(name, ip)| (name.to_owned(), Ipv4Addr::from(ip))),
        );
        assert_eq!(
            kept,
            [[192, 168, 1, 20], [100, 101, 1, 2], [203, 0, 113, 9]].map(Ipv4Addr::from)
        );
    }

    #[test]
    fn a_node_bound_to_one_address_names_that_one() {
        let bound: SocketAddr = ([192, 0, 2, 7], 7000).into();
        assert_eq!(addresses(bound), [HostPort::from(bound)]);
    }
}
