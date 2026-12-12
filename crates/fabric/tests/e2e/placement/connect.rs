//! Pair over loopback using only a previously verified peer ID.
use crate::world::{Env, Fallible, Node, Wire};

#[test]
fn connect_checks_the_endpoint_before_saving_trust() -> Fallible {
    let env = Env::new()?;
    env.install_fake_codex()?;
    let mut owner = Node::new(&env, "owner", Wire::TcpTls)?;
    let mut worker = Node::new(&env, "worker", Wire::TcpTls)?;
    let mut other = Node::new(&env, "other", Wire::TcpTls)?;
    worker.start(None)?;
    super::write_authority_config(&owner, &format!("[runner_slots]\n\"{}\" = 3\n", worker.id))?;
    owner.start(None)?;
    other.start(None)?;
    let before = owner.ok(&["node", "ls", "--json"])?;
    owner.fails(&["connect", &worker.id, &worker.addr()])?;
    let mismatch = owner.fails(&["connect", &worker.id, &other.addr(), "--pair", "--json"])?;
    assert_eq!(super::answer(&mismatch)?["reason"], "peer_unverified");
    other.kill()?;
    owner.fails(&["connect", &worker.id, &other.addr(), "--pair"])?;
    assert_eq!(owner.ok(&["node", "ls", "--json"])?, before);

    worker.ok(&["node", "add", &owner.id])?;
    let pair = ["connect", &worker.id, &worker.addr(), "--pair", "--json"];
    let response = super::answer(&owner.ok(&pair)?)?;
    assert_eq!(response["node"], worker.id);
    assert_eq!(response["reachable"], true);
    assert_eq!(response["wire"], "tcp_tls");
    assert_eq!(response["login"]["codex"], "yes");
    assert_eq!(response["cordoned"], false);
    assert_eq!(response["blockers"], 0);
    assert_eq!(response["configured_slots"], 3);
    assert_eq!(response["estimated_available_slots"], 3);
    let peers = owner.ok(&["node", "ls", "--json"])?;
    owner.ok(&pair)?;
    assert_eq!(peers, owner.ok(&["node", "ls", "--json"])?);
    owner.ok(&["managed", "drain", &worker.id])?;
    let check = super::answer(&owner.ok(&["connect", &worker.id, "--json"])?)?;
    assert_eq!(check["cordoned"], true);
    assert_eq!(check["estimated_available_slots"], 0);
    Ok(())
}
