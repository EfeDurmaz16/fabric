use axum::{Json, extract::Query, http::StatusCode};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap},
    env,
    ffi::OsString,
    path::PathBuf,
    process::Stdio,
    time::Duration,
};
use tokio::{
    io::AsyncReadExt,
    process::Command,
    sync::{Mutex, Semaphore},
    time::timeout,
};

const LIMIT: u64 = 8 << 20;
static READERS: Semaphore = Semaphore::const_new(4);

/// The jobs that were looked for, each with the title a listing gave it.
type Titles = BTreeMap<String, Option<String>>;
static TITLES: Mutex<Titles> = Mutex::const_new(BTreeMap::new());
/// More jobs than one listing can hold.
const KEPT: usize = 1 << 16;

pub fn batch_id(name: &str) -> bool {
    lower_hex(name, 64)
}

fn lower_hex(name: &str, width: usize) -> bool {
    name.len() == width
        && name
            .bytes()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
}

fn agent_state(value: &Value) -> Option<&str> {
    match value.as_str()? {
        state @ ("idle"
        | "running"
        | "requires_action"
        | "unknown"
        | "waiting_for_model"
        | "generating"
        | "executing_tool"
        | "waiting_for_permission"
        | "waiting_for_input"
        | "waiting_for_auth"
        | "waiting_for_dependency"
        | "checkpointing"
        | "restoring") => Some(state),
        _ => None,
    }
}

// Allowlist observations. Never forward provider payloads or approval nonces.
fn project_activity(value: &Value) -> Option<Value> {
    let seq = value["seq"].as_u64()?;
    let sessions = value["children"].as_array()?;
    if seq == 0 || sessions.len() > 32 {
        return None;
    }
    let mut children = Vec::new();
    for child in sessions {
        let mut row = json!({
            "id":child["id"].as_str().filter(|id| lower_hex(id, 32))?,
            "state":agent_state(&child["state"])?,
        });
        if !child["parent"].is_null() {
            row["parent"] = json!(child["parent"].as_str().filter(|id| lower_hex(id, 32))?);
        }
        children.push(row);
    }
    let mut activity = json!({
        "state":agent_state(&value["state"])?,
        "seq":seq,
        "elapsed_ms":value["elapsed_ms"].as_u64()?,
        "background":u32::try_from(value["background"].as_u64()?).ok()?,
        "children":children,
    });
    if let (Some(done), Some(total)) = (value["plan_done"].as_u64(), value["plan_total"].as_u64())
        && done <= total
        && u32::try_from(total).is_ok()
    {
        activity["plan_done"] = json!(done);
        activity["plan_total"] = json!(total);
    }
    Some(activity)
}

/// A machine's facts. They have their own places, so the job list never waits
/// for a tool on another machine. A comparison that finds a difference a move
/// would refuse, such as another home directory, is a failure to the CLI. Its
/// error line still holds the whole report, which is all that is asked here.
pub(crate) async fn doctor(args: &[&str]) -> Option<Value> {
    static DOCTORS: Semaphore = Semaphore::const_new(2);
    let (done, out, err) = read(args, &DOCTORS, Duration::from_secs(30)).await?;
    if done {
        return serde_json::from_slice(&out).ok();
    }
    let mut refused: Value = serde_json::from_slice(&err).ok()?;
    (refused["reason"] == "preflight").then(|| refused["data"].take())
}

pub(crate) async fn command(args: &[&str]) -> Option<Value> {
    let (done, out, _) = read(args, &READERS, Duration::from_secs(10)).await?;
    done.then(|| serde_json::from_slice(&out).ok())?
}

async fn read(
    args: &[&str],
    places: &'static Semaphore,
    limit: Duration,
) -> Option<(bool, Vec<u8>, Vec<u8>)> {
    let exe = env::var_os("FABRIC_BIN").unwrap_or_else(|| OsString::from("fabric"));
    timeout(limit, async {
        let _permit = places.acquire().await.ok()?;
        let mut child = Command::new(exe)
            .args(args)
            .arg("--json")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .ok()?;
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let mut stdout = child.stdout.take()?.take(LIMIT + 1);
        let mut stderr = child.stderr.take()?.take(LIMIT + 1);
        tokio::try_join!(stdout.read_to_end(&mut out), stderr.read_to_end(&mut err)).ok()?;
        if out.len().max(err.len()) as u64 > LIMIT {
            return None;
        }
        Some((child.wait().await.ok()?.success(), out, err))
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

/// The first line of each goal, to name a job by. The rest of a goal, like
/// everything else the listing holds, stays here.
fn titles(listing: &Value) -> Titles {
    let jobs = listing["jobs"].as_array().into_iter().flatten();
    jobs.filter_map(|job| {
        let line = job["goal"].as_str()?.lines().find(|l| !l.trim().is_empty())?;
        // Invisible and direction characters could make one job look like another.
        let title: String = line
            .trim()
            .chars()
            .filter(|c| !c.is_control() && !matches!(*c as u32, 0x200b..=0x200f | 0x202a..=0x202e | 0x2060..=0x206f | 0xfeff))
            .take(160)
            .collect();
        Some((job["job"].as_str()?.to_owned(), Some(title)))
    })
    .collect()
}

/// Names each job. A job's goal never changes and a listing holds every job, so
/// one is read only for a job that no listing was read for yet. Answers at the
/// same time wait here and share it. A job without a name is still shown, so a
/// failed listing is no error: the next answer tries again.
async fn name_jobs(
    fleet: &mut Value,
    known: &Mutex<Titles>,
    listing: impl Future<Output = Option<Value>>,
) {
    let Some(rows) = fleet["outcomes"].as_array_mut() else {
        return;
    };
    let mut known = known.lock().await;
    let mut jobs = rows.iter().filter_map(|row| row["job"].as_str());
    if jobs.any(|job| !known.contains_key(job))
        && let Some(listing) = listing.await
    {
        if known.len() > KEPT {
            known.clear();
        }
        // The listing leaves out the oldest jobs, which a batch can still show.
        for job in rows.iter().filter_map(|row| row["job"].as_str()) {
            known.entry(job.to_owned()).or_default();
        }
        known.extend(titles(&listing));
    }
    for row in rows {
        row["title"] = json!(row["job"].as_str().and_then(|job| known.get(job)));
    }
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
            "queue_ms": row["queue_ms"].as_u64(),
            "active_ms": row["active_ms"].as_u64(),
            "route_reason": row["route_reason"].as_str(),
            "cleanup": row["cleanup"].as_str(),
            // No provider invoice is available in a Fabric inspection.
            "cost_usd": null,
        });
        if let Some(activity) = project_activity(&row["activity"]) {
            result["activity"] = activity;
        }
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

pub async fn snapshot(
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, StatusCode> {
    let batch = query.get("batch").map(String::as_str);
    if batch.is_some_and(|id| !batch_id(id)) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let mut doc = read_status(batch).await;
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
    Ok(Json(doc))
}

fn project_batch(ps: &Value, batch: &str) -> Option<Value> {
    if ps["batch"].as_str()? != batch || ps["left_out"] != 0 {
        return None;
    }
    let mut fleet = project(ps, &HashMap::new())?;
    if fleet["jobs"] != ps["jobs"] {
        return None;
    }
    for row in fleet["outcomes"].as_array_mut()? {
        row["batch"] = json!(batch);
    }
    // Only an exact batch has an authority span. Summing the visible jobs
    // would miss earlier attempts and double count concurrent intervals.
    let usage = &ps["usage"];
    if usage.is_object() {
        fleet["usage"] = json!({
            "attempts": usage["attempts"].as_u64(),
            "retries": usage["retries"].as_u64(),
            "assigned_runners": usage["assigned_runners"].as_u64(),
            "authority_span_ms": usage["authority_span_ms"].as_u64(),
            "attempt_running_ms": usage["attempt_running_ms"].as_u64(),
        });
    }
    Some(fleet)
}

async fn read_status(batch: Option<&str>) -> Value {
    // Ask for the exact batch even after it leaves the authority's list
    // window. A failed lookup must never fall back to unrelated jobs.
    let listing = command(&["managed", "ls"]);
    if let Some(batch) = batch {
        if let Some(ps) = command(&["ps", batch]).await
            && let Some(mut fleet) = project_batch(&ps, batch)
        {
            name_jobs(&mut fleet, &TITLES, listing).await;
            return json!({"fleet":fleet,"error":null});
        }
        return json!({"fleet":{"jobs":[],"outcomes":[],"left_out":0},"error":"Cannot read this batch. Check its ID and the Fabric home used by this dashboard."});
    }
    let home = env::var_os("FABRIC_HOME")
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|h| PathBuf::from(h).join(".fabric")));
    if let Some(ps) = command(&["ps"]).await {
        let groups =
            tokio::task::spawn_blocking(move || home.map(read_batches).unwrap_or_default())
                .await
                .unwrap_or_default();
        if let Some(mut fleet) = project(&ps, &groups) {
            name_jobs(&mut fleet, &TITLES, listing).await;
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
    fn batch_usage_preserves_unknown_and_excludes_private_fields() {
        let batch = "a".repeat(64);
        let mut ps = json!({
            "batch": batch, "jobs":["A","B"], "left_out":0, "outcomes":[
                {"job":"A","state":"running","job_state":"active","harness":"codex"},
                {"job":"B","state":"running","job_state":"active","harness":"codex"}
            ],
            "usage":{"attempts":3,"retries":1,"assigned_runners":2,
                     "authority_span_ms":100,"attempt_running_ms":125,
                     "cost_usd":0,"token":"private"}
        });
        assert!(
            project(&ps, &HashMap::new())
                .unwrap()
                .get("usage")
                .is_none()
        );
        assert_eq!(
            project_batch(&ps, &batch).unwrap()["usage"],
            json!({
                "attempts":3,"retries":1,"assigned_runners":2,
                "authority_span_ms":100,"attempt_running_ms":125
            })
        );
        ps["usage"] = json!({"retries":0,"attempt_running_ms":-1,"assigned_runners":"private"});
        assert_eq!(
            project_batch(&ps, &batch).unwrap()["usage"],
            json!({
                "attempts":null,"retries":0,"assigned_runners":null,
                "authority_span_ms":null,"attempt_running_ms":null
            })
        );
        ps["usage"] = Value::Null;
        assert!(project_batch(&ps, &batch).unwrap().get("usage").is_none());
    }

    #[test]
    fn exact_batch_requires_consistent_rows_and_does_not_infer_cost() {
        let batch = "a".repeat(64);
        let mut ps = json!({
            "batch": batch, "jobs": ["A", "B"], "left_out": 0, "outcomes": [
                {"job":"A","state":"running","job_state":"active","harness":"codex",
                 "queue_ms":0,"active_ms":25,"route_reason":"Available runner",
                 "estimated_cost_microusd":5000,"cost_usd":0,"lease":"private"},
                {"job":"B","state":"parked","job_state":"active","harness":"codex",
                 "active_ms":-1,"cleanup":"Release unconfirmed"}
            ]
        });
        let fleet = project_batch(&ps, &batch).unwrap();
        let rows = &fleet["outcomes"];
        assert_eq!(rows[0]["batch"], batch);
        assert_eq!(rows[0]["queue_ms"], 0);
        assert_eq!(rows[0]["active_ms"], 25);
        assert_eq!(rows[0]["route_reason"], "Available runner");
        assert!(rows[0]["cost_usd"].is_null());
        assert!(rows[1]["active_ms"].is_null());
        assert_eq!(rows[1]["cleanup"], "Release unconfirmed");
        assert!(!fleet.to_string().contains("private"));
        assert!(project_batch(&ps, &"b".repeat(64)).is_none());
        ps["jobs"] = json!(["B", "A"]);
        assert!(project_batch(&ps, &batch).is_none());
    }

    #[test]
    fn activity_is_optional_and_never_carries_provider_payloads() {
        let batch = "a".repeat(64);
        let mut ps = json!({
            "batch": batch, "jobs": ["J"], "left_out": 0, "outcomes": [{
                "job":"J","state":"running","job_state":"active","harness":"codex",
                "activity":{
                    "state":"waiting_for_permission","seq":7,"elapsed_ms":203,"background":2,
                    "plan_done":0,"plan_total":4,"body":"private",
                    "permission":{"request":"d".repeat(32),"kind":"execute"},
                    "children":[{"id":"b".repeat(32),"parent":null,"state":"idle"},
                                {"id":"c".repeat(32),"parent":"b".repeat(32),
                                 "state":"executing_tool","command":"private"}]
                }
            }]
        });
        let fleet = project_batch(&ps, &batch).unwrap();
        let row = &fleet["outcomes"][0];
        assert_eq!(row["state"], "running");
        assert_eq!(
            row["activity"],
            json!({
                "state":"waiting_for_permission","seq":7,"elapsed_ms":203,"background":2,
                "plan_done":0,"plan_total":4,
                "children":[{"id":"b".repeat(32),"state":"idle"},
                            {"id":"c".repeat(32),"parent":"b".repeat(32),"state":"executing_tool"}]
            })
        );
        assert!(!fleet.to_string().contains("private"));
        for key in ["id", "parent", "state"] {
            let mut invalid = ps.clone();
            invalid["outcomes"][0]["activity"]["children"][1][key] = json!("private");
            let fleet = project(&invalid, &HashMap::new()).unwrap();
            assert!(!fleet.to_string().contains("private"));
        }
        ps["outcomes"][0]["activity"]["state"] = json!("private");
        let fleet = project(&ps, &HashMap::new()).unwrap();
        assert!(fleet["outcomes"][0].get("activity").is_none());
    }

    #[tokio::test]
    async fn a_job_is_named_by_the_first_line_of_its_goal() {
        let listing = json!({"jobs":[
            {"job":"J","goal":"\n Fix \u{202e}login\u{7}\nprivate","tasks":["private"]},
            {"job":"K","goal":"x".repeat(500)},
        ]});
        let mut fleet = json!({"outcomes":[{"job":"J"},{"job":"K"},{"job":"L"}]});
        name_jobs(&mut fleet, &Mutex::default(), async { Some(listing) }).await;
        assert_eq!(fleet["outcomes"][0]["title"], "Fix login");
        assert_eq!(fleet["outcomes"][1]["title"].as_str().unwrap().len(), 160);
        assert!(fleet["outcomes"][2]["title"].is_null());
        assert!(!fleet.to_string().contains("private"));
    }

    /// Names `jobs` from a listing of `listed`, or from one that fails.
    /// Returns the titles and whether the jobs were listed.
    async fn name(known: &Mutex<Titles>, jobs: &[&str], listed: Option<&[&str]>) -> (Value, bool) {
        let rows = |key: &str, jobs: &[&str]| -> Vec<Value> {
            jobs.iter().map(|job| json!({"job":job,key:job})).collect()
        };
        let mut fleet = json!({"outcomes":rows("state", jobs)});
        let mut asked = false;
        name_jobs(&mut fleet, known, async {
            asked = true;
            tokio::task::yield_now().await;
            Some(json!({"jobs":rows("goal", listed?)}))
        })
        .await;
        let titles = fleet["outcomes"].as_array().unwrap().iter();
        (titles.map(|row| row["title"].clone()).collect(), asked)
    }

    #[tokio::test]
    async fn jobs_are_listed_again_only_for_one_not_seen_before() {
        let known = Mutex::default();
        // A failed listing leaves a job without its name until the next answer.
        assert_eq!(name(&known, &["A"], None).await, (json!([null]), true));
        let window = Some(&["A", "B"][..]);
        assert_eq!(name(&known, &["A"], window).await, (json!(["A"]), true));
        // The listing leaves out OLD, which is not looked for again.
        let named = (json!(["A", null]), true);
        assert_eq!(name(&known, &["A", "OLD"], window).await, named);
        let named = (json!(["A", null]), false);
        assert_eq!(name(&known, &["A", "OLD"], None).await, named);
        assert_eq!(name(&known, &["B"], None).await, (json!(["B"]), false));
        // Two answers at the same time share one listing.
        let two = tokio::join!(
            name(&known, &["C"], Some(&["C"])),
            name(&known, &["A", "C"], Some(&["C"])),
        );
        assert_eq!(two, ((json!(["C"]), true), (json!(["A", "C"]), false)));
    }

    #[tokio::test]
    async fn names_of_jobs_that_are_gone_do_not_pile_up() {
        let gone = (0..=KEPT).map(|n| (n.to_string(), None)).collect();
        let known = Mutex::new(gone);
        let named = name(&known, &["A", "OLD"], Some(&["A"])).await;
        assert_eq!(named, (json!(["A", null]), true));
        assert_eq!(known.lock().await.len(), 2);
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
