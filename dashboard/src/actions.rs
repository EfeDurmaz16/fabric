//! Session, origin and content type are checked by the HTTP gate.
//! The sole local browser session can approve only what it previewed.
use axum::http::StatusCode;
use serde_json::{Value, json};
use std::{
    collections::{HashSet, VecDeque},
    path::Path,
    process::Stdio,
    time::Duration,
};
use tokio::{io::AsyncReadExt, process::Command, sync::Mutex, time::timeout};

use crate::fleet::batch_id;

type Reply = (StatusCode, Value);

fn error(code: StatusCode, message: &str) -> Reply {
    (code, json!({"error": message}))
}

// One writer at a time. A new server has a new session and no approvals.
static PREVIEWS: Mutex<VecDeque<Preview>> = Mutex::const_new(VecDeque::new());

struct Preview {
    approval: Approval,
    // Compare only immutable fields across rebind and verification. Limit cache
    // size by keeping a compact encoding instead of cloning each JSON tree.
    binding: String,
    submission: Option<(String, usize)>,
}

impl Preview {
    fn matches_submission(&self, data: &Value) -> bool {
        self.submission.as_ref().is_some_and(|(batch, count)| {
            data["batch"].as_str() == Some(batch)
                && data["jobs"]
                    .as_array()
                    .is_some_and(|jobs| jobs.len() == *count)
        })
    }
}

#[derive(PartialEq, Clone, Copy)]
enum Permit {
    Existing,
    Fixed,
    Automatic,
    Verify,
    Apply,
}

#[derive(PartialEq)]
struct Approval {
    digest: String,
    permit: Permit,
    selection: Option<(String, Vec<String>)>,
}

enum Action {
    Plan {
        args: Vec<String>,
        agents: u64,
        capsule: Value,
    },
    Automatic {
        from_plan: String,
        route: Capsule,
        eligible: Vec<u64>,
    },
    Run {
        digest: String,
        permit: Permit,
    },
    Review {
        batch: String,
        jobs: Vec<String>,
        step: Step,
    },
}

enum Step {
    Preview,
    Verify(String),
    Apply(String),
}

fn model_name(name: &str) -> bool {
    (1..=128).contains(&name.len())
        && !name.starts_with('-')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._:/@[]-".contains(&b))
}

// The browser may opt in, but only the operator can choose the paid route.
pub(crate) struct Capsule {
    primary: String,
    model: String,
}

impl Capsule {
    pub(crate) fn configured() -> Option<Self> {
        Self::new(
            std::env::var("FABRIC_DASHBOARD_CAPSULE_PRIMARY").ok()?,
            std::env::var("FABRIC_DASHBOARD_CAPSULE_MODEL").ok()?,
        )
    }

    fn new(primary: String, model: String) -> Option<Self> {
        let encoded = primary.strip_prefix("fab1")?;
        // Canonical unpadded base32 of a 32-byte Fabric node ID.
        (encoded.len() == 52
            && encoded.ends_with(['a', 'q'])
            && encoded
                .bytes()
                .all(|b| b.is_ascii_lowercase() || (b'2'..=b'7').contains(&b))
            && model_name(&model))
        .then_some(Self { primary, model })
    }

    pub(crate) fn info(&self) -> Value {
        json!({"primary": self.primary, "model": self.model})
    }
}

fn job_id(name: &str) -> bool {
    name.len() == 26
        && name.as_bytes()[0] <= b'7'
        && name
            .bytes()
            .all(|b| b"0123456789ABCDEFGHJKMNPQRSTVWXYZ".contains(&b))
}

// Never project unknown fields (including CLI diagnostics) into a plan. A
// scoped preview must enumerate the actual input to every goal.
fn valid_scope(data: &Value, goals: usize, files: &[Value]) -> Option<()> {
    let scope = data["scope"].as_object()?;
    let groups = scope.get("goals")?.as_array()?;
    if scope.len() != 1 || groups.len() != goals {
        return None;
    }
    let staged: HashSet<_> = files.iter().filter_map(Value::as_str).collect();
    for group in groups {
        let paths = group.as_array()?;
        let mut seen = HashSet::new();
        if paths.is_empty() {
            return None;
        }
        for path in paths {
            let name = path.as_str()?;
            if !staged.contains(name) || !seen.insert(name) {
                return None;
            }
        }
    }
    Some(())
}

fn parse(route: &str, data: &[u8]) -> Option<Action> {
    parse_with(route, data, Capsule::configured())
}

fn parse_with(route: &str, data: &[u8], configured: Option<Capsule>) -> Option<Action> {
    if data.len() > 16384 {
        return None;
    }
    let Value::Object(mut fields) = serde_json::from_slice(data).ok()? else {
        return None;
    };
    let rebind = fields.contains_key("from_plan");
    let mut take = |key: &str| fields.remove(key);
    let hash = |x: Value| x.as_str().filter(|s| batch_id(s)).map(str::to_owned);
    let action = match route {
        "plan" if rebind => {
            let from_plan = hash(take("from_plan")?)?;
            let indices = take("eligible_goals")?;
            let mut eligible = Vec::new();
            for value in indices.as_array()? {
                let index = value.as_u64().filter(|i| *i < 10)?;
                if eligible.contains(&index) {
                    return None;
                }
                eligible.push(index);
            }
            if eligible.is_empty() {
                return None;
            }
            eligible.sort_unstable();
            Action::Automatic {
                from_plan,
                route: configured?,
                eligible,
            }
        }
        "plan" => {
            let objective = take("objective")?;
            let objective = objective.as_str()?.trim();
            if !(1..=4096).contains(&objective.len())
                || objective
                    .chars()
                    .any(|c| c.is_control() && !matches!(c, '\n' | '\t'))
            {
                return None;
            }
            let count = take("agents")?.as_u64().filter(|n| (1..=10).contains(n))?;
            let mut args = vec!["run".into(), "--agents".into(), count.to_string()];
            if let Some(model) = take("model").filter(|v| !v.is_null()) {
                let model = model.as_str().filter(|name| model_name(name))?;
                args.extend(["--model".into(), model.into()]);
            }
            let mut capsule = Value::Null;
            if take("capsule").unwrap_or(Value::Bool(false)).as_bool()? {
                let route = configured.filter(|_| count >= 2)?;
                capsule = route.info();
                capsule["goal_index"] = json!(count - 1);
                capsule["replay_safe"] = json!(true);
                args.extend([
                    "--capsule-last".into(),
                    route.primary,
                    "--capsule-model".into(),
                    route.model,
                    "--replay-safe".into(),
                ]);
            }
            args.extend(["--json".into(), "--".into(), objective.into()]);
            Action::Plan {
                args,
                agents: count,
                capsule,
            }
        }
        "run" => {
            let replay_safe = take("replay_safe").unwrap_or(json!(false)).as_bool()?;
            let automatic = take("automatic").unwrap_or(json!(false)).as_bool()?;
            let permit = match (replay_safe, automatic) {
                (false, false) => Permit::Existing,
                (true, false) => Permit::Fixed,
                (true, true) => Permit::Automatic,
                (false, true) => return None,
            };
            Action::Run {
                digest: hash(take("digest")?)?,
                permit,
            }
        }
        "preview" | "verify" | "accept" => {
            let batch = hash(take("batch")?)?;
            let selected = take("jobs")?;
            let ids = selected
                .as_array()
                .filter(|ids| (1..=100).contains(&ids.len()))?;
            let mut jobs = Vec::new();
            for value in ids {
                let id = value.as_str().filter(|name| job_id(name))?.to_owned();
                if jobs.contains(&id) {
                    return None;
                }
                jobs.push(id);
            }
            let step = match route {
                "accept" => Step::Apply(hash(take("digest")?)?),
                "verify" => Step::Verify(hash(take("digest")?)?),
                _ => Step::Preview,
            };
            Action::Review { batch, jobs, step }
        }
        _ => return None,
    };
    fields.is_empty().then_some(action)
}

impl Action {
    fn binding(&self, data: &Value, include_scope: bool) -> String {
        let fields: &[&Value] = match self {
            Self::Plan { .. } | Self::Automatic { .. } => &[
                &data["goals"],
                &data["files"],
                &data["model"],
                if include_scope {
                    &data["scope"]
                } else {
                    &Value::Null
                },
            ],
            Self::Review { .. } => &[
                &data["verification"]["script_digest"],
                &data["head"],
                &data["project"],
                &data["files"],
                &data["patch"],
            ],
            Self::Run { .. } => &[],
        };
        serde_json::to_string(fields).expect("JSON values are serializable")
    }

    fn args(&self) -> Vec<String> {
        match self {
            Self::Plan { args, .. } => args.clone(),
            Self::Automatic {
                from_plan,
                route,
                eligible,
            } => {
                let mut args = vec![
                    "run".into(),
                    "--from-plan".into(),
                    from_plan.clone(),
                    "--capsule-auto".into(),
                    route.primary.clone(),
                ];
                for index in eligible {
                    args.extend(["--eligible-goal".into(), (index + 1).to_string()]);
                }
                args.extend(["--replay-safe".into(), "--json".into()]);
                args
            }
            Self::Run { digest, .. } => vec![
                "run".into(),
                "--approve".into(),
                digest.clone(),
                "--json".into(),
            ],
            Self::Review { batch, jobs, step } => {
                // A merge by an agent takes minutes and spends the user's quota, so
                // only the terminal starts one. The dashboard shows a finished one.
                let mut args = vec![
                    "accept".into(),
                    batch.clone(),
                    "--json".into(),
                    "--no-merge".into(),
                ];
                for job in jobs {
                    args.extend(["--job".into(), job.clone()]);
                }
                match step {
                    Step::Preview => (),
                    Step::Verify(digest) => args.extend(["--verify".into(), digest.clone()]),
                    Step::Apply(digest) => args.extend(["--apply".into(), digest.clone()]),
                }
                args
            }
        }
    }

    fn approval(&self, digest: &str) -> Approval {
        let selection = match self {
            Self::Review { batch, jobs, .. } => Some((batch.clone(), jobs.clone())),
            _ => None,
        };
        let permit = match self {
            Self::Plan { capsule, .. } if !capsule.is_null() => Permit::Fixed,
            Self::Plan { .. } => Permit::Existing,
            Self::Automatic { .. } => Permit::Automatic,
            Self::Run { permit, .. } => *permit,
            Self::Review { .. } => Permit::Apply,
        };
        Approval {
            digest: digest.into(),
            permit,
            selection,
        }
    }

    fn required(&self) -> Option<Approval> {
        match self {
            Self::Automatic { from_plan, .. } => Some(Approval {
                digest: from_plan.clone(),
                permit: Permit::Existing,
                selection: None,
            }),
            Self::Run { digest, .. }
            | Self::Review {
                step: Step::Apply(digest),
                ..
            } => Some(self.approval(digest)),
            Self::Review {
                step: Step::Verify(digest),
                ..
            } => Some(Approval {
                permit: Permit::Verify,
                ..self.approval(digest)
            }),
            _ => None,
        }
    }

    fn expects_preview(&self) -> bool {
        matches!(
            self,
            Self::Plan { .. }
                | Self::Automatic { .. }
                | Self::Review {
                    step: Step::Preview | Step::Verify(_),
                    ..
                }
        )
    }

    fn failure(&self) -> &'static str {
        match self {
            Self::Plan { .. } => {
                "No jobs started. Check codex login status, your model and the Git project. If .git/fabric-scope.json exists, check the file list for each job."
            }
            Self::Automatic { .. } => {
                "No jobs started. Check .git/fabric-scope.json for one list of exact Git paths per job and retry. If the source or an existing scope changed, preview the plan again."
            }
            Self::Run { .. } => {
                "Could not confirm submission. Check fabric ps before retrying the same plan."
            }
            Self::Review {
                step: Step::Verify(_),
                ..
            } => {
                "Verification failed or the selection changed. No edits applied. Check fabric accept in the terminal."
            }
            Self::Review { .. } => {
                "Check for local edits, conflicts or stale results. Preview the selection again."
            }
        }
    }

    // Return only the protocol fields consumed by the UI, never CLI diagnostics.
    fn project(&self, data: &Value) -> Option<Value> {
        let mut result = json!({});
        let keys: &[&str] = match self {
            Self::Plan { .. } | Self::Automatic { .. } => {
                let goals = data["goals"].as_array()?;
                let files = data["files"].as_array()?;
                if data["submitted"] != false
                    || !batch_id(data["batch"].as_str()?)
                    || files.is_empty()
                    || !files
                        .iter()
                        .all(|f| f.as_str().is_some_and(|name| !name.is_empty()))
                    || !goals
                        .iter()
                        .all(|goal| goal.as_str().is_some_and(|s| !s.trim().is_empty()))
                {
                    return None;
                }
                if matches!(self, Self::Automatic { .. }) || !data["scope"].is_null() {
                    valid_scope(data, goals.len(), files)?;
                }
                let matches_plan = match self {
                    Self::Plan {
                        agents, capsule, ..
                    } => {
                        goals.len() as u64 == *agents
                            && &data["capsule"] == capsule
                            && data["automatic"].is_null()
                    }
                    Self::Automatic {
                        eligible,
                        route,
                        from_plan,
                    } => {
                        data["capsule"].is_null()
                            && data["model"] == route.model
                            && data["digest"].as_str()? != from_plan
                            && eligible.iter().all(|i| *i < goals.len() as u64)
                            && data["automatic"]
                                == json!({
                                    "primary":route.primary, "model":route.model, "goal_indices":eligible,
                                    "max_starts":1, "replay_safe":true
                                })
                    }
                    _ => false,
                };
                if !matches_plan {
                    return None;
                }
                &[
                    "digest",
                    "goals",
                    "model",
                    "submitted",
                    "batch",
                    "capsule",
                    "automatic",
                    "scope",
                    "files",
                ]
            }
            Self::Run { .. } => {
                let ids = data["jobs"].as_array()?;
                if !batch_id(data["batch"].as_str()?)
                    || !(1..=10).contains(&ids.len())
                    || !ids
                        .iter()
                        .enumerate()
                        .all(|(i, id)| id.as_str().is_some_and(job_id) && !ids[..i].contains(id))
                {
                    return None;
                }
                &["batch", "base", "jobs"]
            }
            Self::Review { batch, jobs, step } => {
                if data["batch"].as_str()? != batch
                    || data["applied"] != matches!(step, Step::Apply(_))
                    || data["jobs"] != json!(jobs)
                    || !data["files"].as_array()?.iter().all(Value::is_string)
                {
                    return None;
                }
                let verification = &data["verification"];
                if !verification.is_null() {
                    let status = if matches!(step, Step::Preview) {
                        "pending"
                    } else {
                        "passed"
                    };
                    let script = verification["script_digest"]
                        .as_str()
                        .filter(|s| batch_id(s))?;
                    if *verification != json!({"status":status, "script_digest":script}) {
                        return None;
                    }
                }
                let digest = data["digest"].as_str()?;
                match step {
                    Step::Verify(id) if verification.is_null() || digest == id => return None,
                    Step::Apply(id) if digest != id => return None,
                    _ => (),
                }
                &[
                    "batch",
                    "jobs",
                    "files",
                    "digest",
                    "applied",
                    "patch",
                    "head",
                    "project",
                    "verification",
                ]
            }
        };
        for &key in keys {
            result[key] = data[key].clone();
        }
        Some(result)
    }
}

async fn invoke(binary: &Path, project: &Path, action: &Action) -> Option<Value> {
    const LIMIT: u64 = 2 << 20;
    let mut child = Command::new(binary)
        .current_dir(project)
        .args(action.args())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .ok()?;
    let mut data = Vec::new();
    let len = child
        .stdout
        .take()?
        .take(LIMIT + 1)
        .read_to_end(&mut data)
        .await
        .ok()?;
    if len as u64 > LIMIT || !child.wait().await.ok()?.success() {
        return None;
    }
    action.project(&serde_json::from_slice(&data).ok()?)
}

pub async fn execute(route: &str, project: &Path, binary: &Path, body: &[u8]) -> Reply {
    let Some(action) = parse(route, body) else {
        return error(
            StatusCode::BAD_REQUEST,
            "Check the task, agent count, model or selected results.",
        );
    };
    if !project.is_absolute() || !binary.is_absolute() {
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            "Start the dashboard with a project and Fabric binary.",
        );
    }
    let Ok(mut previews) = PREVIEWS.try_lock() else {
        return error(
            StatusCode::CONFLICT,
            "Another request is running. Wait for it to finish.",
        );
    };
    let original = if let Some(required) = action.required() {
        // The same writer holds the lock through validation of the CLI reply.
        let Some(index) = previews.iter().position(|p| p.approval == required) else {
            return error(
                StatusCode::CONFLICT,
                "Preview this exact selection in this session first.",
            );
        };
        Some(index)
    } else {
        None
    };
    let project = project.to_owned();
    let binary = binary.to_owned();
    // Finish a started write even when a browser disconnects mid request.
    tokio::spawn(async move {
        let result = timeout(Duration::from_secs(150), invoke(&binary, &project, &action)).await;
        let Ok(Some(data)) = result else {
            return error(StatusCode::CONFLICT, action.failure());
        };
        if matches!(action, Action::Run { .. })
            && !original.is_some_and(|index| previews[index].matches_submission(&data))
        {
            return error(StatusCode::CONFLICT, action.failure());
        }
        if !action.expects_preview() {
            return (StatusCode::OK, data);
        }
        if let Some(index) = original
            && previews[index].binding != action.binding(&data, true)
            // An unscoped draft can gain explicit file lists on the second
            // preview. Never let an already scoped draft change its lists.
            && !(matches!(action, Action::Automatic { .. })
                && previews[index].binding == action.binding(&data, false))
        {
            return error(
                StatusCode::CONFLICT,
                "Preview changed. Review the current selection again.",
            );
        }
        if matches!(action, Action::Review { .. })
            && (!data["patch"].is_string()
                || !data["head"].is_string()
                || !data["project"].is_string())
        {
            return error(
                StatusCode::CONFLICT,
                "Full preview unavailable. Review this selection with fabric accept in the terminal.",
            );
        }
        let Some(digest) = data["digest"].as_str().filter(|v| batch_id(v)) else {
            return error(StatusCode::BAD_GATEWAY, "No valid preview returned.");
        };
        if previews.len() >= 32 {
            previews.pop_front();
        }
        let mut approval = action.approval(digest);
        if data["verification"]["status"] == "pending" {
            approval.permit = Permit::Verify;
        }
        let binding = match approval.permit {
            Permit::Existing | Permit::Verify => action.binding(&data, true),
            _ => String::new(),
        };
        let submission = data["goals"].as_array().and_then(|goals| {
            Some((data["batch"].as_str()?.to_owned(), goals.len()))
        });
        previews.push_back(Preview { approval, binding, submission });
        (StatusCode::OK, data)
    })
    .await
    .unwrap_or_else(|_| {
        error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Check the current project state before retrying.",
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const JOB: &str = "01J123456789ABCDEFGHJKMNPQ";

    fn action(name: &str, fields: Value) -> Action {
        parse(name, &serde_json::to_vec(&fields).unwrap()).unwrap()
    }

    #[test]
    fn objective_is_one_positional_argument() {
        let task = "--approve x; echo hello\nnext line";
        let plan = action("plan", json!({"objective":task,"agents":2,"model":"codex"}));
        assert_eq!(
            plan.args(),
            [
                "run", "--agents", "2", "--model", "codex", "--json", "--", task
            ]
        );
        for fields in [
            json!({"objective":"x","agents":1,"cwd":"/tmp"}),
            json!({"objective":"x","agents":1,"model":"--help"}),
            json!({"objective":"x","agents":0}),
            json!({"objective":"x","agents":11}),
            json!({"objective":" ","agents":1}),
            json!({"objective":"ö".repeat(2049),"agents":1}),
        ] {
            assert!(parse("plan", &serde_json::to_vec(&fields).unwrap()).is_none());
        }
    }

    #[test]
    fn capsule_requires_explicit_opt_in_and_an_exact_operator_route() {
        let primary = "fab1aeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaq";
        let config = || Capsule::new(primary.into(), "cloud".into());
        assert!(Capsule::new("bad-id".into(), "cloud".into()).is_none());
        assert!(Capsule::new(primary.into(), "--help".into()).is_none());
        let request = br#"{"objective":"test","agents":2,"capsule":true}"#;
        assert!(parse_with("plan", request, None).is_none());
        for invalid in [
            json!({"objective":"test","agents":1,"capsule":true}),
            json!({"objective":"test","agents":2,"capsule":{"primary":primary}}),
            json!({"objective":"test","agents":2,"capsule":true,"primary":primary}),
            json!({"objective":"test","agents":2,"capsule":true,"capsule_model":"other"}),
        ] {
            assert!(parse_with("plan", &serde_json::to_vec(&invalid).unwrap(), config()).is_none());
        }
        let plan = parse_with("plan", request, config()).unwrap();
        assert_eq!(
            plan.args(),
            [
                "run",
                "--agents",
                "2",
                "--capsule-last",
                primary,
                "--capsule-model",
                "cloud",
                "--replay-safe",
                "--json",
                "--",
                "test"
            ]
        );
        let plain = parse_with("plan", br#"{"objective":"test","agents":2}"#, config()).unwrap();
        let digest = "d".repeat(64);
        let local = action("run", json!({"digest": digest})).required().unwrap();
        let paid = action("run", json!({"digest": digest, "replay_safe": true}))
            .required()
            .unwrap();
        assert!(local == plain.approval(&digest));
        assert!(local != plan.approval(&digest));
        assert!(paid == plan.approval(&digest));
        assert!(paid != plain.approval(&digest));
        let mut preview = json!({"batch":"b".repeat(64), "goals":["A","B"], "submitted":false, "files":["src/lib.rs"]});
        assert!(plain.project(&preview).is_some());
        assert!(plan.project(&preview).is_none());
        preview["capsule"] =
            json!({"primary":primary,"model":"cloud","goal_index":1,"replay_safe":true});
        assert!(plain.project(&preview).is_none());
        assert_eq!(
            plan.project(&preview).unwrap()["capsule"],
            preview["capsule"]
        );
        for (field, value) in [
            ("primary", json!("other")),
            ("model", json!("other")),
            ("goal_index", json!(0)),
            ("replay_safe", json!(false)),
        ] {
            let mut bad = preview.clone();
            bad["capsule"][field] = value;
            assert!(plan.project(&bad).is_none());
        }
        preview["goals"] = json!(["A"]);
        assert!(plan.project(&preview).is_none());
    }

    #[test]
    fn automatic_placement_binds_the_operator_route_and_selected_goals() {
        let primary = "fab1aeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaq";
        let request = |goals: Value| {
            serde_json::to_vec(&json!({
                "from_plan":"c".repeat(64), "eligible_goals":goals
            }))
            .unwrap()
        };
        let plan = |goals| {
            parse_with(
                "plan",
                &request(goals),
                Capsule::new(primary.into(), "cloud".into()),
            )
        };
        assert!(parse_with("plan", &request(json!([0])), None).is_none());
        for invalid in [
            json!([]),
            json!([0, 0]),
            json!([-1]),
            json!([10]),
            json!(["1"]),
        ] {
            assert!(plan(invalid).is_none());
        }
        let auto = plan(json!([2, 0])).unwrap();
        assert_eq!(
            auto.args(),
            [
                "run",
                "--from-plan",
                &"c".repeat(64),
                "--capsule-auto",
                primary,
                "--eligible-goal",
                "1",
                "--eligible-goal",
                "3",
                "--replay-safe",
                "--json"
            ]
        );
        let digest = "a".repeat(64);
        let preview = json!({
            "batch":"b".repeat(64), "goals":["A","B","C"], "files":["lib.rs"], "model":"cloud", "submitted":false, "digest":digest,
            "scope":{"goals":[["lib.rs"],["lib.rs"],["lib.rs"]]},
            "automatic":{"primary":primary,"model":"cloud","goal_indices":[0,2],"max_starts":1,"replay_safe":true}
        });
        assert_eq!(auto.project(&preview).unwrap()["scope"], preview["scope"]);
        for scope in [
            Value::Null,
            json!({"goals":[["lib.rs"]]}),
            json!({"goals":[["lib.rs"],[],["lib.rs"]]}),
            json!({"goals":[["lib.rs"],["secret"],["lib.rs"]]}),
            json!({"goals":[["lib.rs"],["lib.rs","lib.rs"],["lib.rs"]]}),
            json!({"goals":preview["scope"]["goals"],"unexpected":true}),
        ] {
            let mut bad = preview.clone();
            bad["scope"] = scope;
            assert!(auto.project(&bad).is_none());
        }
        for (field, value) in [
            ("primary", json!("other")),
            ("model", json!("other")),
            ("goal_indices", json!([0, 1])),
            ("max_starts", json!(2)),
            ("replay_safe", json!(false)),
        ] {
            let mut bad = preview.clone();
            bad["automatic"][field] = value;
            assert!(auto.project(&bad).is_none());
        }
        for body in [
            json!({"digest":digest}),
            json!({"digest":digest,"replay_safe":true}),
        ] {
            assert!(action("run", body).required().unwrap() != auto.approval(&digest));
        }
        let submit = action(
            "run",
            json!({"digest":digest,"automatic":true,"replay_safe":true}),
        );
        assert!(submit.required().unwrap() == auto.approval(&digest));
    }

    #[test]
    fn submission_must_match_preview_batch_and_distinct_job_count() {
        let digest = "d".repeat(64);
        let batch = "b".repeat(64);
        let run = action("run", json!({"digest":digest}));
        let preview = Preview {
            approval: run.required().unwrap(),
            binding: String::new(),
            submission: Some((batch.clone(), 2)),
        };
        let valid = json!({"batch":batch, "jobs":[JOB,"01J123456789ABCDEFGHJKMNPR"]});
        assert!(preview.matches_submission(&run.project(&valid).unwrap()));
        assert!(!preview.matches_submission(&json!({"batch":digest,"jobs":valid["jobs"]})));
        assert!(!preview.matches_submission(&json!({"batch":batch,"jobs":[JOB]})));
        assert!(
            run.project(&json!({"batch":batch,"jobs":[JOB,JOB]}))
                .is_none()
        );
    }

    #[test]
    fn plan_and_accept_approvals_are_distinct_and_bound_to_selection() {
        let batch = "a".repeat(64);
        let digest = "c".repeat(64);
        let preview = action("preview", json!({"batch":batch,"jobs":[JOB]}));
        let approved = preview.approval(&digest);
        let apply = |id: &str| action("accept", json!({"batch":id,"jobs":[JOB],"digest":digest}));
        assert!(apply(&batch).required().unwrap() == approved);
        assert!(apply(&digest).required().unwrap() != approved);
        assert!(action("run", json!({"digest":digest})).required().unwrap() != approved);
        assert_eq!(
            apply(&batch).args(),
            [
                "accept",
                &batch,
                "--json",
                "--no-merge",
                "--job",
                JOB,
                "--apply",
                &digest
            ]
        );
        for jobs in [
            json!([]),
            json!([JOB, JOB]),
            json!(["--help"]),
            json!(["../../../file"]),
        ] {
            assert!(
                parse(
                    "preview",
                    &serde_json::to_vec(&json!({"batch":batch,"jobs":jobs})).unwrap()
                )
                .is_none()
            );
        }
        let mut receipt =
            json!({"jobs":[JOB],"files":["foo"],"digest":digest,"batch":batch,"applied":false});
        assert!(preview.project(&receipt).is_some());
        assert!(apply(&batch).project(&receipt).is_none());
        receipt["jobs"] = json!([]);
        assert!(preview.project(&receipt).is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn invokes_only_configured_binary_in_project_and_discards_diagnostics() {
        use std::{
            fs,
            os::unix::fs::{DirBuilderExt, PermissionsExt},
        };
        let root = std::env::temp_dir().join(format!("fabric-actions-{}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
        let binary = root.join("fake fabric");
        let batch = "a".repeat(64);
        let response = json!({"batch":batch,"jobs":[JOB],"diagnostic":"internal info"});
        fs::write(root.join("reply"), response.to_string()).unwrap();
        fs::write(
            &binary,
            "#!/bin/sh\nset -eu\ntest \"$2\" = --approve\necho diagnostic >&2\ncat reply\n",
        )
        .unwrap();
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).unwrap();
        let submit = action("run", json!({"digest":batch}));
        let data = invoke(&binary, &root, &submit).await.unwrap();
        assert_eq!(data["jobs"], json!([JOB]));
        assert!(data.get("diagnostic").is_none());
        fs::write(root.join("reply"), "internal error").unwrap();
        assert!(invoke(&binary, &root, &submit).await.is_none());
        fs::remove_dir_all(root).unwrap();
    }
}
