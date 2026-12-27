//! Machines have names a person can read and type. A name is a label: it
//! comes from another machine, so it is never an identity.

use std::fs;

use serde_json::Value;

use crate::init::User;
use crate::invite::{invite, said, string};
use crate::world::{Env, Fallible, free_port};

fn named(user: &User, name: &str) -> Result<String, Box<dyn std::error::Error>> {
    let id = string(&user.ok(&["init", "--json"])?, "node")?;
    let own = user.ok(&["node", "id", "--json"])?;
    let default = own["node"]["name"].as_str().ok_or("no default name")?;
    said(user, &["node", "rename", default, name])?;
    Ok(id)
}

fn peer<'a>(listed: &'a Value, id: &str) -> Result<&'a Value, String> {
    listed["peers"]
        .as_array()
        .and_then(|peers| peers.iter().find(|peer| peer["node"] == id))
        .ok_or_else(|| format!("{id} is not in {listed}"))
}

#[test]
fn a_machine_is_shown_and_named_by_its_name() -> Fallible {
    let env = Env::new()?;
    env.install_fake_claude()?;
    let (host, first) = (User::on(&env, "host"), User::on(&env, "first"));
    let second = User::on(&env, "second");
    let port = free_port()?;
    let host_id = named(&host, "desk")?;
    let first_id = named(&first, "laptop")?;
    let second_id = named(&second, "laptop")?;

    let code = string(&invite(&host, port)?, "code")?;
    let joined = first.ok(&["join", &code, "--json"])?;
    assert_eq!(joined["node"], host_id.as_str());
    assert_eq!(joined["name"], "desk", "{joined}");
    let listed = host.ok(&["node", "ls", "--json"])?;
    assert_eq!(peer(&listed, &first_id)?["name"], "laptop", "{listed}");
    assert!(peer(&listed, &first_id)?["joined_ms"].is_u64(), "{listed}");
    let short = &first_id[..11];
    let (_, words) = host.fabric(&["node", "ls"])?;
    assert!(words.contains(&format!("laptop ({short}..)")), "{words}");
    assert!(words.contains("joined"), "{words}");
    said(&host, &["node", "ping", "laptop"])?;
    said(&host, &["node", "ping", &format!("{short}...")])?;
    said(&first, &["node", "ping", "desk"])?;
    said(&host, &["doctor", "--peer", "LAPTOP"])?;
    // The other commands take one too: each fails on its job or its token.
    let job = "01JABCDEFGHJKMNPQRSTVWXYZ0";
    for args in [
        &["job", "move", job, "--to", "laptop"][..],
        &["job", "resume", job, "--on", "laptop"],
    ] {
        let refused = host.refused(args)?;
        assert!(!refused.contains("invalid value"), "{refused}");
    }

    // Two machines with one name are told apart, never guessed.
    let code = string(&invite(&host, port)?, "code")?;
    let words = said(&second, &["join", &code]).map(|()| second.fabric(&["node", "ls"]))??;
    assert!(words.1.contains("desk (fab1"), "{}", words.1);
    let refused = host.refused(&["node", "ping", "laptop"])?;
    for id in [&first_id, &second_id] {
        assert!(refused.contains(id.as_str()), "{refused}");
    }
    let taken = host.refused(&["node", "rename", &second_id, "desk"])?;
    assert!(taken.contains("already"), "{taken}");
    let bad = host.refused(&["node", "rename", &second_id, "a\u{1b}[31mb"])?;
    assert!(!bad.contains('\u{1b}'), "{bad}");
    let renamed = host.ok(&["node", "rename", &second_id, "tower", "--json"])?;
    assert_eq!(renamed["node"], second_id.as_str(), "{renamed}");
    said(&host, &["node", "ping", "laptop"])?;
    said(&host, &["node", "ping", "tower"])?;
    assert!(
        host.refused(&["node", "ping", "nobody"])?
            .contains("nobody")
    );

    // A name given here stays when the machine joins again.
    let code = string(&invite(&host, port)?, "code")?;
    second.ok(&["join", &code, "--json"])?;
    let listed = host.ok(&["node", "ls", "--json"])?;
    assert_eq!(peer(&listed, &second_id)?["name"], "tower", "{listed}");

    said(&host, &["node", "rm", "tower"])?;
    assert!(!fs::read_to_string(host.state.join("names"))?.contains("tower"));

    // A state directory from before names has none, and still works.
    host.ok(&["stop", "--json"])?;
    fs::remove_file(host.state.join("names"))?;
    host.ok(&["init", "--json"])?;
    let listed = host.ok(&["node", "ls", "--json"])?;
    assert!(peer(&listed, &first_id)?.get("name").is_none(), "{listed}");
    assert!(host.fabric(&["node", "ls"])?.1.contains(&first_id));
    Ok(())
}
