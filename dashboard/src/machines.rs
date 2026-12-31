//! The machines of this fleet, what their agents answer, and the three
//! writes the browser may ask for about them: invite, remove and cancel.
//! Session, origin and content type are checked by the HTTP gate.
use axum::{Json, extract::Path, http::StatusCode};
use serde_json::{Value, json};
use std::{collections::HashMap, process::Stdio, time::Duration};
use tokio::{io::AsyncReadExt, process::Command, sync::Mutex, time::timeout};

use crate::{
    Project,
    actions::job_id,
    fleet::{command, doctor},
};

/// The agents a node reports a version and a sign-in for.
const AGENTS: [&str; 2] = ["claude", "codex"];

pub(crate) fn node_id(name: &str) -> bool {
    // Canonical unpadded base32 of a 32-byte Fabric node ID.
    name.strip_prefix("fab1").is_some_and(|id| {
        id.len() == 52
            && id.ends_with(['a', 'q'])
            && id
                .bytes()
                .all(|b| b.is_ascii_lowercase() || (b'2'..=b'7').contains(&b))
    })
}

fn machines(own: &Value, peers: &Value) -> Option<Value> {
    let this = own["node"]["node"].as_str().filter(|id| node_id(id))?;
    let mut rows = vec![json!({"node":this,"this":true,"connected":true})];
    for peer in peers["peers"].as_array()? {
        // Labels from the other machine: short, and shown as text only.
        let label = |key: &str| peer[key].as_str().filter(|text| text.len() <= 64);
        rows.push(json!({
            "node":peer["node"].as_str().filter(|id| node_id(id))?,
            "this":false,
            "connected":peer["connected"].as_bool()?,
            "name":label("name"),
            "version":label("version"),
            "incompatible":peer["incompatible"] == true,
        }));
    }
    Some(json!(rows))
}

pub async fn list() -> Json<Value> {
    let (own, peers) = tokio::join!(command(&["node", "id"]), command(&["node", "ls"]));
    let rows = own
        .zip(peers)
        .and_then(|(own, peers)| machines(&own, &peers));
    Json(match rows {
        Some(rows) => json!({"machines":rows,"error":null}),
        None => {
            json!({"machines":[],"error":"Cannot read the machines. Check fabric node ls."})
        }
    })
}

/// One machine's facts. A comparison holds this node's beside the peer's.
fn facts(doc: &Value, peer: Option<&str>) -> Option<HashMap<String, String>> {
    let report = &doc["report"];
    let (rows, value) = match peer {
        None => (report["facts"].as_array()?, "value"),
        Some(peer) => {
            if report["peer"].as_str()? != peer {
                return None;
            }
            (report["rows"].as_array()?, "peer")
        }
    };
    let name = if peer.is_some() { "fact" } else { "name" };
    let mut found: HashMap<_, _> = rows
        .iter()
        .filter_map(|row| Some((row[name].as_str()?.into(), row[value].as_str()?.into())))
        .collect();
    // This node, not the peer, decides how many jobs run there at once.
    if peer.is_some() {
        let limit = rows
            .iter()
            .find(|row| row["fact"] == "authority.runner_slots")
            .and_then(|row| row["here"].as_str());
        found.extend(limit.map(|n| ("authority.runner_slots".into(), n.into())));
    }
    Some(found)
}

fn agent(facts: &HashMap<String, String>, name: &str) -> &'static str {
    let fact = |key: &str| facts.get(&format!("{name}.{key}")).map(String::as_str);
    match (fact("version"), fact("login")) {
        (None, _) => "missing",
        (_, Some("yes")) => "ready",
        // The sign-in may be there, but a node started over SSH cannot read it.
        (_, Some("no")) if fact("keychain") == Some("locked") => "locked",
        (_, Some("no")) => "signed_out",
        _ => "unknown",
    }
}

/// Only these facts leave: never a home directory, a user or a tool path.
fn describe(facts: &HashMap<String, String>) -> Value {
    let short = |key: &str| facts.get(key).filter(|v| v.len() <= 64);
    let agents: serde_json::Map<_, _> = AGENTS
        .iter()
        .map(|name| ((*name).to_owned(), json!(agent(facts, name))))
        .collect();
    json!({
        "os":short("os"),
        "arch":short("arch"),
        "version":short("fabric.version"),
        "slots":short("authority.runner_slots").and_then(|n| n.parse::<u32>().ok()),
        "agents":agents,
    })
}

/// Asks every tool on that machine anew, so the page calls it seldom.
pub async fn detail(Path(node): Path<String>) -> Result<Json<Value>, StatusCode> {
    let peer = match node.as_str() {
        "this" => None,
        id if node_id(id) => Some(id),
        _ => return Err(StatusCode::BAD_REQUEST),
    };
    let doc = match peer {
        None => doctor(&["doctor"]).await,
        Some(peer) => doctor(&["doctor", "--peer", peer]).await,
    };
    doc.and_then(|doc| facts(&doc, peer))
        .map(|facts| Json(describe(&facts)))
        .ok_or(StatusCode::BAD_GATEWAY)
}

#[derive(Debug, PartialEq)]
pub(crate) enum Control {
    Invite,
    Remove(String),
    Cancel(String),
}

/// `None` when the route is another one; `Some(None)` for a bad body.
pub(crate) fn parse(route: &str, body: &[u8]) -> Option<Option<Control>> {
    let known = matches!(route, "invite" | "remove" | "cancel");
    known.then(|| {
        let Value::Object(mut fields) = serde_json::from_slice(body).ok()? else {
            return None;
        };
        let mut id = |key: &str, valid: fn(&str) -> bool| {
            let value = fields.remove(key)?;
            value.as_str().filter(|v| valid(v)).map(str::to_owned)
        };
        let control = match route {
            "invite" => Control::Invite,
            "remove" => Control::Remove(id("node", node_id)?),
            _ => Control::Cancel(id("job", job_id)?),
        };
        fields.is_empty().then_some(control)
    })
}

impl Control {
    fn args(&self) -> Vec<&str> {
        match self {
            Self::Invite => vec!["invite", "--json"],
            Self::Remove(node) => vec!["node", "rm", node, "--json"],
            Self::Cancel(job) => vec![
                "managed",
                "cancel",
                job,
                "--reason",
                "Stopped in the dashboard",
                "--json",
            ],
        }
    }

    fn project(&self, data: &Value) -> Option<Value> {
        match self {
            // The code is a secret for ten minutes. It goes to the page that
            // asked and nowhere else.
            Self::Invite => {
                let command = data["command"].as_str()?;
                let code = command.strip_prefix("fabric join ")?;
                (code.len() <= 1024
                    && code
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"-_.:".contains(&b)))
                .then(|| json!({"command":command,"ttl_ms":data["ttl_ms"].as_u64()}))
            }
            Self::Remove(node) => Some(json!({"node":node})),
            Self::Cancel(job) => Some(json!({"job":job})),
        }
    }

    fn failure(&self) -> &'static str {
        match self {
            Self::Invite => "No invite was made. Run fabric invite in the terminal to see why.",
            Self::Remove(_) => {
                "Could not confirm the removal. Check fabric node ls before trying again."
            }
            Self::Cancel(_) => "Could not confirm the stop. Check fabric ps before trying again.",
        }
    }
}

async fn invoke(project: &Project, control: &Control) -> Option<Value> {
    let mut child = Command::new(&project.binary)
        .current_dir(&project.root)
        .args(control.args())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .ok()?;
    let mut data = Vec::new();
    let out = child.stdout.take()?;
    out.take(1 << 20).read_to_end(&mut data).await.ok()?;
    if !child.wait().await.ok()?.success() {
        return None;
    }
    control.project(&serde_json::from_slice(&data).ok()?)
}

pub(crate) async fn execute(project: &Project, control: Option<Control>) -> (StatusCode, Value) {
    static WRITER: Mutex<()> = Mutex::const_new(());
    let Some(control) = control else {
        return (
            StatusCode::BAD_REQUEST,
            json!({"error":"Check the machine or the job."}),
        );
    };
    let project = project.clone();
    // Finish a started write even when a browser disconnects mid request.
    let done = tokio::spawn(async move {
        let _one = WRITER.lock().await;
        let result = timeout(Duration::from_secs(60), invoke(&project, &control)).await;
        match result {
            Ok(Some(data)) => (StatusCode::OK, data),
            _ => (StatusCode::CONFLICT, json!({"error":control.failure()})),
        }
    });
    done.await.unwrap_or_else(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"error":"Check fabric ps and fabric node ls before trying again."}),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const NODE: &str = "fab1aeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaq";

    #[test]
    fn a_machine_lists_its_labels_and_never_its_address() {
        let own = json!({"node":{"node":NODE,"listen":"private"}});
        let peers = json!({"peers":[{"node":NODE,"connected":false,"addrs":["private"],"name":"desk","version":"x".repeat(65)}]});
        let rows = machines(&own, &peers).unwrap();
        assert_eq!(rows[0], json!({"node":NODE,"this":true,"connected":true}));
        assert_eq!(
            rows[1],
            json!({"node":NODE,"this":false,"connected":false,"name":"desk","version":null,"incompatible":false})
        );
        let bad = json!({"peers":[{"node":"--help","connected":true}]});
        assert!(machines(&own, &bad).is_none());
    }

    #[test]
    fn a_peer_is_described_by_its_own_facts_and_our_slot_limit() {
        let doc = json!({"report":{"kind":"compared","peer":NODE,"rows":[
            {"fact":"os","here":"macos","peer":"linux"},
            {"fact":"home","here":"/private","peer":"/private"},
            {"fact":"claude.version","here":"2","peer":"2"},
            {"fact":"claude.login","here":"yes","peer":"no"},
            {"fact":"codex.version","here":"1"},
            {"fact":"authority.runner_slots","here":"3"},
        ]}});
        let seen = describe(&facts(&doc, Some(NODE)).unwrap());
        assert_eq!(seen["os"], "linux");
        assert_eq!(seen["slots"], 3);
        assert_eq!(
            seen["agents"],
            json!({"claude":"signed_out","codex":"missing"})
        );
        assert!(!seen.to_string().contains("private"));
        assert!(facts(&doc, Some("other")).is_none());
    }

    #[test]
    fn a_sign_in_the_node_cannot_read_is_not_called_signed_out() {
        let state = |pairs: &[(&str, &str)]| {
            let own = pairs.iter().map(|(k, v)| ((*k).into(), (*v).into()));
            agent(&own.collect(), "claude")
        };
        let installed = ("claude.version", "2");
        assert_eq!(state(&[]), "missing");
        assert_eq!(state(&[installed]), "unknown");
        assert_eq!(state(&[installed, ("claude.login", "yes")]), "ready");
        assert_eq!(
            state(&[
                installed,
                ("claude.login", "no"),
                ("claude.keychain", "locked")
            ]),
            "locked"
        );
    }

    #[test]
    fn a_write_names_one_machine_or_job_and_nothing_more() {
        let read = |route: &str, body: Value| parse(route, body.to_string().as_bytes());
        assert_eq!(read("run", json!({})), None);
        assert_eq!(read("invite", json!({})), Some(Some(Control::Invite)));
        assert_eq!(read("invite", json!({"addr":"x:1"})), Some(None));
        assert_eq!(read("remove", json!({"node":"--help"})), Some(None));
        assert_eq!(read("cancel", json!({"job":"--help"})), Some(None));
        let remove = read("remove", json!({"node":NODE})).unwrap().unwrap();
        assert_eq!(remove.args(), ["node", "rm", NODE, "--json"]);
    }

    #[test]
    fn an_invite_forwards_only_a_plain_join_command() {
        let reply = json!({"command":"fabric join abc-1","ttl_ms":9,"listen":"private"});
        assert_eq!(
            Control::Invite.project(&reply),
            Some(json!({"command":"fabric join abc-1","ttl_ms":9}))
        );
        for command in ["rm -rf x", "fabric join a; rm x", "fabric join $(x)"] {
            assert!(
                Control::Invite
                    .project(&json!({"command":command}))
                    .is_none()
            );
        }
    }
}
