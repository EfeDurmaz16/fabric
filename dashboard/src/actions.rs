//! Session, origin and content type are checked by the HTTP gate.
//! The sole local browser session can approve only what it previewed.
use axum::http::StatusCode;
use serde_json::{Value, json};
use std::{collections::VecDeque, path::Path, process::Stdio, time::Duration};
use tokio::{io::AsyncReadExt, process::Command, sync::Mutex, time::timeout};

use crate::fleet::batch_id;

type Reply = (StatusCode, Value);

fn error(code: StatusCode, message: &str) -> Reply {
    (code, json!({"error": message}))
}

// One writer at a time. A new server has a new session and no approvals.
static PREVIEWS: Mutex<VecDeque<Approval>> = Mutex::const_new(VecDeque::new());

#[derive(PartialEq)]
struct Approval {
    digest: String,
    selection: Option<(String, Vec<String>)>,
}

enum Action {
    Plan(Vec<String>),
    Run(String),
    Review {
        batch: String,
        jobs: Vec<String>,
        digest: Option<String>,
    },
}

fn model_name(name: &str) -> bool {
    (1..=128).contains(&name.len())
        && !name.starts_with('-')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._:/@[]-".contains(&b))
}

fn job_id(name: &str) -> bool {
    name.len() == 26
        && name.as_bytes()[0] <= b'7'
        && name
            .bytes()
            .all(|b| b"0123456789ABCDEFGHJKMNPQRSTVWXYZ".contains(&b))
}

fn parse(route: &str, data: &[u8]) -> Option<Action> {
    if data.len() > 16384 {
        return None;
    }
    let Value::Object(mut fields) = serde_json::from_slice(data).ok()? else {
        return None;
    };
    let mut take = |key: &str| fields.remove(key);
    let hash = |x: Value| x.as_str().filter(|s| batch_id(s)).map(str::to_owned);
    let action = match route {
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
            args.extend(["--json".into(), "--".into(), objective.into()]);
            Action::Plan(args)
        }
        "run" => Action::Run(hash(take("digest")?)?),
        "preview" | "accept" => {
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
            let digest = if route == "accept" {
                Some(hash(take("digest")?)?)
            } else {
                None
            };
            Action::Review {
                batch,
                jobs,
                digest,
            }
        }
        _ => return None,
    };
    fields.is_empty().then_some(action)
}

impl Action {
    fn args(&self) -> Vec<String> {
        match self {
            Self::Plan(args) => args.clone(),
            Self::Run(digest) => vec![
                "run".into(),
                "--approve".into(),
                digest.clone(),
                "--json".into(),
            ],
            Self::Review {
                batch,
                jobs,
                digest,
            } => {
                let mut args = vec!["accept".into(), batch.clone(), "--json".into()];
                for job in jobs {
                    args.extend(["--job".into(), job.clone()]);
                }
                if let Some(digest) = digest {
                    args.extend(["--apply".into(), digest.clone()]);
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
        Approval {
            digest: digest.into(),
            selection,
        }
    }

    fn required(&self) -> Option<Approval> {
        match self {
            Self::Run(digest)
            | Self::Review {
                digest: Some(digest),
                ..
            } => Some(self.approval(digest)),
            _ => None,
        }
    }

    fn failure(&self) -> &'static str {
        match self {
            Self::Plan(_) => {
                "No jobs started. Check codex login status and the Git project. Choose a model your account can run, then preview again. For custom providers use fabric run --goal."
            }
            Self::Run(_) => {
                "Could not confirm submission. Check fabric ps before retrying the same plan."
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
            Self::Plan(_) => {
                let goals = data["goals"].as_array()?;
                if data["submitted"] != false
                    || !(1..=10).contains(&goals.len())
                    || !goals
                        .iter()
                        .all(|goal| goal.as_str().is_some_and(|s| !s.trim().is_empty()))
                {
                    return None;
                }
                &["digest", "goals", "model", "submitted", "batch"]
            }
            Self::Run(_) => {
                let ids = data["jobs"].as_array()?;
                if !batch_id(data["batch"].as_str()?)
                    || ids.is_empty()
                    || !ids.iter().all(|id| id.as_str().is_some_and(job_id))
                {
                    return None;
                }
                &["batch", "base", "jobs"]
            }
            Self::Review {
                batch,
                digest,
                jobs,
            } => {
                if data["batch"].as_str()? != batch
                    || data["applied"] != digest.is_some()
                    || data["jobs"] != json!(jobs)
                    || !data["files"].as_array()?.iter().all(Value::is_string)
                    || digest
                        .as_ref()
                        .is_some_and(|id| data["digest"].as_str() != Some(id))
                {
                    return None;
                }
                &[
                    "batch", "jobs", "files", "digest", "applied", "patch", "head", "project",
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
    if let Some(approval) = action.required()
        && !previews.contains(&approval)
    {
        return error(
            StatusCode::CONFLICT,
            "Preview this exact selection in this session first.",
        );
    }
    let project = project.to_owned();
    let binary = binary.to_owned();
    // Finish a started write even when a browser disconnects mid request.
    tokio::spawn(async move {
        let result = timeout(Duration::from_secs(150), invoke(&binary, &project, &action)).await;
        let Ok(Some(data)) = result else {
            return error(StatusCode::CONFLICT, action.failure());
        };
        if matches!(action, Action::Review { digest: None, .. }) && (!data["patch"].is_string() || !data["head"].is_string() || !data["project"].is_string()) {
            return error(StatusCode::CONFLICT, "Full preview unavailable. Review this selection with fabric accept in the terminal.");
        }
        if action.required().is_none() {
            let Some(digest) = data["digest"].as_str().filter(|v| batch_id(v)) else {
                return error(StatusCode::BAD_GATEWAY, "No valid preview returned.");
            };
            if previews.len() >= 32 {
                previews.pop_front();
            }
            previews.push_back(action.approval(digest));
        }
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
            ["accept", &batch, "--json", "--job", JOB, "--apply", &digest]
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
