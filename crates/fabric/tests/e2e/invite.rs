//! A second machine joins with one command: `fabric invite` here, `fabric
//! join <CODE>` there (ADR 0033). Nobody copies a node id.
use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant};

use fabric_net::invite::{InviteCode, Secret};
use serde_json::Value;

use crate::init::User;
use crate::placement::answer;
use crate::world::{Env, Fallible, Node, Wire, finish, free_port, text};

fn string(document: &Value, field: &str) -> Fallible<String> {
    Ok(document[field]
        .as_str()
        .ok_or_else(|| format!("no {field} in {document}"))?
        .to_owned())
}

/// The ids `machine` is paired with.
fn peers(machine: &User) -> Fallible<Vec<String>> {
    let listed = machine.ok(&["node", "ls", "--json"])?;
    listed["peers"]
        .as_array()
        .ok_or_else(|| format!("no peers in {listed}"))?
        .iter()
        .map(|peer| string(peer, "node"))
        .collect()
}

/// Invites at a loopback address, so the test needs no network.
fn invite(host: &User, port: u16) -> Fallible<Value> {
    host.ok(&["invite", "--addr", &format!("127.0.0.1:{port}"), "--json"])
}

/// Runs a command whose words do not matter, only that it passes.
fn said(machine: &User, args: &[&str]) -> Fallible {
    match machine.fabric(args)? {
        (true, _) => Ok(()),
        (false, text) => Err(text.into()),
    }
}

fn saved(machine: &User) -> Fallible<Value> {
    Ok(serde_json::from_slice(&fs::read(
        machine.state.join("serve.json"),
    )?)?)
}

/// Whether any file under `dir` holds `needle`.
fn holds(dir: &Path, needle: &[u8]) -> Fallible<bool> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let found = if kind.is_dir() {
            holds(&entry.path(), needle)?
        } else {
            kind.is_file()
                && fs::read(entry.path())?
                    .windows(needle.len())
                    .any(|window| window == needle)
        };
        if found {
            return Ok(true);
        }
    }
    Ok(false)
}

#[test]
fn a_second_machine_joins_with_one_command_and_stays_paired() -> Fallible {
    let env = Env::new()?;
    env.install_fake_claude()?;
    let (host, guest) = (User::on(&env, "host"), User::on(&env, "guest"));
    let first = host.ok(&["init", "--json"])?;
    let port = free_port()?;
    let invited = invite(&host, port)?;
    let code = string(&invited, "code")?;
    assert_eq!(string(&invited, "command")?, format!("fabric join {code}"));

    // The guest has no node yet: joining starts one.
    let joined = guest.ok(&["join", &code, "--json"])?;
    assert_eq!(joined["node"], first["node"], "{joined}");
    assert_eq!(joined["started"], true, "{joined}");
    assert_eq!(joined["connected"], true, "{joined}");
    assert_eq!(joined["ready"], true, "{joined}");
    let guest_id = string(&guest.ok(&["init", "--json"])?, "node")?;
    let host_id = string(&first, "node")?;
    assert_eq!(peers(&host)?, [guest_id.as_str()]);
    assert_eq!(peers(&guest)?, [host_id.as_str()]);
    // Work can go either way over the connection the guest opened.
    said(&host, &["node", "ping", &guest_id])?;

    // Only the host opened a port, and neither machine kept the code.
    assert_eq!(saved(&host)?["listen"], format!("0.0.0.0:{port}"));
    assert_eq!(saved(&guest)?["listen"], "127.0.0.1:0");
    for state in [&host.state, &guest.state] {
        assert!(!holds(state, code.as_bytes())?, "{}", state.display());
    }

    // The address the guest saved still leads to the host after both
    // restart. The guest dials: only the host listens where it can be reached.
    host.reboot()?;
    guest.reboot()?;
    let again = host.ok(&["init", "--json"])?;
    assert_eq!(again["listen"], format!("0.0.0.0:{port}"), "{again}");
    guest.ok(&["init", "--json"])?;
    said(&guest, &["node", "ping", &host_id])?;

    // Only the host goes away. The guest finds it again on its own, and the
    // host, which has no address for the guest, can use it again.
    host.reboot()?;
    host.ok(&["init", "--json"])?;
    // A killed host says nothing: a quiet connection sends its keep-alive
    // after up to 10 s, ends 30 s later, and the guest looks every 2 s.
    let began = Instant::now();
    while let Err(e) = said(&host, &["node", "ping", &guest_id]) {
        assert!(began.elapsed() < Duration::from_mins(1), "{e}");
        std::thread::sleep(Duration::from_millis(200));
    }
    Ok(())
}

#[test]
fn a_wrong_expired_or_used_code_pairs_nobody() -> Fallible {
    let env = Env::new()?;
    env.install_fake_claude()?;
    let (host, first) = (User::on(&env, "host"), User::on(&env, "first"));
    let late = User::on(&env, "late");
    host.ok(&["init", "--json"])?;
    late.ok(&["init", "--json"])?;
    let port = free_port()?;
    let refused = |code: &str| -> Fallible {
        let said = late.refused(&["join", code])?;
        assert!(said.contains("did not accept this code"), "{said}");
        assert!(!said.contains(code), "{said}");
        assert!(peers(&late)?.is_empty());
        Ok(())
    };

    let code = string(&invite(&host, port)?, "code")?;
    let real = InviteCode::parse(&code)?;
    let wrong = InviteCode::new(real.node(), Secret::generate()?, real.addrs().to_vec());
    refused(&wrong.to_text()?)?;
    assert!(peers(&host)?.is_empty());

    let brief = host.ok(&[
        "invite",
        "--addr",
        &format!("127.0.0.1:{port}"),
        "--ttl-ms",
        "1",
        "--json",
    ])?;
    std::thread::sleep(Duration::from_millis(50));
    refused(&string(&brief, "code")?)?;
    assert!(peers(&host)?.is_empty());

    let once = string(&invite(&host, port)?, "code")?;
    first.ok(&["join", &once, "--json"])?;
    refused(&once)?;
    assert_eq!(peers(&host)?.len(), 1);

    // Unpaired, the first machine is cut off and stays out, though it keeps
    // trying. A new invite lets it back in.
    let (id, host_id) = (peers(&host)?.remove(0), peers(&first)?.remove(0));
    said(&host, &["node", "rm", &id])?;
    assert!(peers(&host)?.is_empty());
    let began = Instant::now();
    while began.elapsed() < Duration::from_secs(6) {
        let listed = first.ok(&["node", "ls", "--json"])?;
        assert_eq!(listed["peers"][0]["node"], host_id, "{listed}");
        assert!(said(&host, &["node", "ping", &id]).is_err());
        std::thread::sleep(Duration::from_millis(500));
    }
    assert!(said(&first, &["node", "ping", &host_id]).is_err());
    let again = string(&invite(&host, port)?, "code")?;
    first.ok(&["join", &again, "--json"])?;
    said(&host, &["node", "ping", &id])?;
    Ok(())
}

/// The machines that joined saved the port, so the node does not move by
/// itself when another program took it.
#[test]
fn a_taken_port_is_named_when_the_node_starts_again() -> Fallible {
    let env = Env::new()?;
    env.install_fake_claude()?;
    let host = User::on(&env, "host");
    host.ok(&["init", "--json"])?;
    let port = free_port()?;
    invite(&host, port)?;
    host.reboot()?;
    let other = std::net::TcpListener::bind(("0.0.0.0", port))?;
    let said = host.refused(&["init"])?;
    assert!(said.contains(&format!("uses port {port}")), "{said}");
    drop(other);
    host.ok(&["init", "--json"])?;
    Ok(())
}

#[test]
fn an_invite_does_not_interrupt_the_node_or_its_peers() -> Fallible {
    let env = Env::new()?;
    env.install_fake_claude()?;
    let host = User::on(&env, "host");
    let started = host.ok(&["init", "--json"])?;
    let host_id = string(&started, "node")?;
    let mut old = Node::new(&env, "old", Wire::TcpTls)?;
    old.start(None)?;
    old.ok(&["node", "add", &host_id, &string(&started, "listen")?])?;
    said(&host, &["node", "add", &old.id])?;
    old.ok(&["node", "ping", &host_id])?;
    let pid = host.pid();

    invite(&host, free_port()?)?;
    assert_eq!(host.pid(), pid);
    // The host has no address for this peer, so the ping needs the
    // connection made before the invite.
    said(&host, &["node", "ping", &old.id])?;
    assert!(!old.log().contains("session ended"), "{}", old.log());
    Ok(())
}

#[test]
fn a_reachable_node_keeps_its_address_and_a_code_can_come_on_stdin() -> Fallible {
    let env = Env::new()?;
    env.install_fake_claude()?;
    let mut host = Node::new(&env, "host", Wire::TcpTls)?;
    host.start(None)?;
    // In words, standard output is the one line to run on the other machine.
    let words = host.run(&["invite", "--addr", &host.addr()])?;
    let line = String::from_utf8(words.stdout)?;
    assert!(line.starts_with("fabric join fabjoin1"), "{line}");
    assert_eq!(line.lines().count(), 1, "{line}");
    // The user says where this node is reached, so it opens nothing.
    let said = host.ok(&["invite", "--addr", &host.addr(), "--json"])?;
    let code = string(&answer(&said)?, "code")?;
    let kept: Value = serde_json::from_slice(&fs::read(host.state().join("serve.json"))?)?;
    assert_eq!(kept["listen"], host.addr());

    let guest = User::on(&env, "guest");
    let mut command = env.command(env.fabric(), &guest.state);
    let mut child = command
        .args(["join", "--json"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .ok_or("no stdin")?
        .write_all(format!("{code}\n").as_bytes())?;
    let output = finish(child, Duration::from_mins(1))?;
    assert!(output.status.success(), "{}", text(&output));
    assert_eq!(peers(&guest)?, [host.id.as_str()]);
    assert!(!host.log().contains(&code), "the log holds the code");
    Ok(())
}

#[test]
fn an_unreachable_or_damaged_code_says_what_to_do() -> Fallible {
    let env = Env::new()?;
    env.install_fake_claude()?;
    let guest = User::on(&env, "guest");
    // A damaged code starts no node.
    let said = guest.refused(&["join", "fabjoin1abc"])?;
    assert!(said.contains("copy the whole code"), "{said}");
    assert!(!guest.state.exists());

    let nobody = InviteCode::new(
        "fab1aibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaiba".parse()?,
        Secret::generate()?,
        vec![format!("127.0.0.1:{}", free_port()?).parse()?],
    );
    let began = Instant::now();
    let said = guest.refused(&["join", &nobody.to_text()?])?;
    assert!(began.elapsed() < Duration::from_secs(30));
    for part in ["same network", "firewall", "--addr"] {
        assert!(said.contains(part), "{said}");
    }
    assert!(peers(&guest)?.is_empty());
    Ok(())
}

/// Without `--addr` the code carries this machine's own network addresses.
#[test]
fn an_invite_finds_this_machines_addresses() -> Fallible {
    let env = Env::new()?;
    env.install_fake_claude()?;
    let (host, guest) = (User::on(&env, "host"), User::on(&env, "guest"));
    host.ok(&["init", "--json"])?;
    let (passed, said) = host.fabric(&["invite", "--json"])?;
    if !passed {
        // A machine with no network has nothing to put in a code.
        assert!(said.contains("no_invite_address"), "{said}");
        assert_eq!(saved(&host)?["listen"], "127.0.0.1:0");
        return Ok(());
    }
    let code = InviteCode::parse(&string(&answer(&said)?, "code")?)?;
    for addr in code.addrs() {
        let addr = addr.socket_addr().ok_or("an address without an IP")?;
        assert!(!addr.ip().is_loopback() && !addr.ip().is_unspecified());
    }
    guest.ok(&["join", &code.to_text()?, "--json"])?;
    Ok(())
}
