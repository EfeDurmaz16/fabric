use serde_json::{Value, json};
use std::{
    collections::HashMap, env, ffi::OsString, path::PathBuf, process::Stdio, time::Duration,
};
use tokio::{io::AsyncReadExt, process::Command, sync::Semaphore, time::timeout};

const LIMIT: u64 = 8 << 20;
static READERS: Semaphore = Semaphore::const_new(4);

pub fn batch_id(name: &str) -> bool {
    name.len() == 64
        && name
            .bytes()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
}

async fn command(args: &[&str]) -> Option<Value> {
    let _permit = READERS.try_acquire().ok()?;
    let exe = env::var_os("FABRIC_BIN").unwrap_or_else(|| OsString::from("fabric"));
    timeout(Duration::from_secs(10), async {
        let mut child = Command::new(exe)
            .args(args)
            .arg("--json")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .ok()?;
        let mut data = Vec::new();
        let n = child
            .stdout
            .take()?
            .take(LIMIT + 1)
            .read_to_end(&mut data)
            .await
            .ok()?;
        if n as u64 > LIMIT || !child.wait().await.ok()?.success() {
            return None;
        }
        serde_json::from_slice(&data).ok()
    })
    .await
    .ok()
    .flatten()
}

fn read_batches(home: PathBuf) -> HashMap<String, String> {
    let mut groups = HashMap::new();
    let Ok(files) = std::fs::read_dir(home.join("batches")) else {
        return groups;
    };
    for file in files.flatten().take(4096) {
        let Ok(name) = file.file_name().into_string() else {
            continue;
        };
        if !batch_id(&name)
            || !file.file_type().is_ok_and(|t| t.is_file())
            || !file.metadata().is_ok_and(|m| m.len() <= 65536)
        {
            continue;
        }
        let Ok(data) = std::fs::read(file.path()) else {
            continue;
        };
        let Ok(index) = serde_json::from_slice::<Value>(&data) else {
            continue;
        };
        if let Some(ids) = index["jobs"].as_array() {
            for id in ids.iter().take(1000).filter_map(Value::as_str) {
                groups.insert(id.to_owned(), name.clone());
            }
        }
    }
    groups
}

fn project(ps: &Value, groups: &HashMap<String, String>) -> Option<Value> {
    let rows: Vec<Value> = ps["outcomes"].as_array()?.iter().map(|row| {
        let job = row["job"].as_str()?;
        let mut result = json!({
            "job":job,
            "state":row["state"].as_str()?,
            "job_state":row["job_state"].as_str()?,
            "harness":row["harness"].as_str()?,
            "attempt": row["attempt"].as_str(),
            "runner": row["runner"].as_str(),
            "batch": groups.get(job),
        });
        if let (Some(reason),Some(hint))=(row["diagnostic"]["reason"].as_str(),row["diagnostic"]["hint"].as_str()) {
            result["reason"]=json!(reason);
            result["next_action"]=json!(hint);
            result["diagnostic"]=json!({"reason":reason,"hint":hint,"exit_code":row["diagnostic"]["exit_code"].as_i64()});
        }
        Some(result)
    }).collect::<Option<_>>()?;
    let jobs: Vec<_> = rows.iter().map(|row| &row["job"]).collect();
    Some(json!({"jobs":jobs,"outcomes":rows,"left_out":ps["left_out"].as_u64()?}))
}

pub async fn snapshot() -> Value {
    let mut doc = read_status().await;
    let project = env::var_os("FABRIC_PROJECT").map(PathBuf::from);
    let name = project
        .as_ref()
        .and_then(|p| p.file_name())
        .and_then(|s| s.to_str())
        .unwrap_or("Local fleet");
    doc["project"] = json!(name);
    doc["writable"] = json!(project.is_some());
    if project.is_some()
        && let Some(route) = crate::actions::Capsule::configured()
    {
        doc["capsule"] = route.info();
    }
    doc
}

async fn read_status() -> Value {
    let home = env::var_os("FABRIC_HOME")
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|h| PathBuf::from(h).join(".fabric")));
    if let Some(ps) = command(&["ps"]).await {
        let groups =
            tokio::task::spawn_blocking(move || home.map(read_batches).unwrap_or_default())
                .await
                .unwrap_or_default();
        if let Some(fleet) = project(&ps, &groups) {
            return json!({"fleet":fleet,"error":null});
        }
    }
    json!({"fleet":{"jobs":[],"outcomes":[],"left_out":0},"error":"Cannot read local jobs. Check fabric ps --json and the Fabric home used by this dashboard."})
}

pub async fn diff(batch: &str) -> Option<Value> {
    if !batch_id(batch) {
        return None;
    }
    let doc = command(&["diff", batch]).await?;
    (doc["batch"].as_str() == Some(batch) && doc["alternatives"].is_array()).then_some(doc)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batch_names_are_canonical() {
        assert!(batch_id(&"a1".repeat(32)));
        for value in [
            "--help",
            "../state",
            "bad",
            &"A".repeat(64),
            &"a".repeat(65),
        ] {
            assert!(!batch_id(value));
        }
    }

    #[test]
    fn keep_only_safe_fields_and_local_groups() {
        let sample = json!({"outcomes":[{"job":"J","state":"failed","job_state":"active","harness":"codex","goal":"private","diagnostic":{"reason":"exit","hint":"doctor","detail":"private"}}],"left_out":2,"log":"private"});
        let data = project(&sample, &HashMap::from([("J".into(), "f".repeat(64))])).unwrap();
        assert_eq!(data["outcomes"][0]["batch"], "f".repeat(64));
        assert_eq!(data["outcomes"][0]["next_action"], "doctor");
        assert!(!data.to_string().contains("private"));
        assert_eq!(data["left_out"], 2);
    }
}
