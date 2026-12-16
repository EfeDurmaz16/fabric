//! Submit a bounded set of independent jobs under stable, positional keys.
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::Path;
use std::process::ExitCode;

use anyhow::{Context, Result, ensure};
use fabric_client::Client;
use fabric_client::api::{ManagedSource, RecoveryName, Request};
use fabric_core::harness::HarnessKind;
use fabric_core::id::{ChunkId, NodeId, SnapshotId};
use fabric_core::managed::OperationKey;
use serde::Deserialize;

pub(crate) use super::batch::{batch_base, batch_jobs};
use super::{AdmissionFailure, PolicyArgs, Submitted, submit_ready};
use crate::{Notes, contract, harness_arg};

const MAX_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    version: u32,
    operation_key: OperationKey,
    base: String,
    harness: String,
    runners: Option<Vec<String>>,
    goals: Vec<String>,
    max_capsule_goals: Option<usize>,
    max_estimated_capsule_microusd: Option<u64>,
    #[serde(default)]
    capsule: Vec<CapsuleRoute>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CapsuleRoute {
    goal_index: usize,
    primary: Option<String>,
    overflow: Option<bool>,
    replay_safe: bool,
    estimated_cost_microusd: Option<u64>,
}

impl Manifest {
    fn parse(text: &str) -> Result<Self> {
        let file: Self = toml::from_str(text).map_err(|err: toml::de::Error| {
            // The TOML error's source excerpt can contain a private goal.
            anyhow::anyhow!("invalid fleet manifest: {}", err.message())
        })?;
        ensure!(file.version == 1, "expected fleet manifest version 1");
        ensure!(
            (1..=1000).contains(&file.goals.len()),
            "expected 1 to 1000 goals"
        );
        ensure!(
            file.goals.iter().all(|goal| !goal.trim().is_empty()),
            "every goal needs text"
        );
        Ok(file)
    }

    // This only constrains explicit Capsule routes in this file. The
    // authority still owns the lease limits. No estimate is a bill.
    fn estimated_capsule_cost(&self) -> Result<Option<u64>> {
        if let Some(limit) = self.max_capsule_goals {
            ensure!(
                self.capsule.len() <= limit,
                "{} Capsule goals exceed max_capsule_goals = {limit}",
                self.capsule.len()
            );
        }
        let mut total = 0_u64;
        let mut complete = true;
        for route in &self.capsule {
            if let Some(cost) = route.estimated_cost_microusd {
                total = total
                    .checked_add(cost)
                    .context("Capsule estimate overflow")?;
            } else {
                ensure!(
                    self.max_estimated_capsule_microusd.is_none(),
                    "Capsule goal {} needs estimated_cost_microusd under a cost limit",
                    route.goal_index
                );
                complete = false;
            }
        }
        if let Some(limit) = self.max_estimated_capsule_microusd {
            ensure!(
                total <= limit,
                "Capsule estimate {total} exceeds max_estimated_capsule_microusd = {limit}"
            );
        }
        Ok(complete.then_some(total))
    }

    fn requests(self) -> Result<(SnapshotId, impl Iterator<Item = Result<Request>>)> {
        self.estimated_capsule_cost()?;
        let base = self
            .base
            .parse::<SnapshotId>()
            .context("invalid base snapshot")?;
        let harness = harness_arg(&self.harness).map_err(anyhow::Error::msg)?;
        let namespace = ChunkId::of(self.operation_key.as_str().as_bytes());
        let automatic = self.runners.is_none();
        let pins = if let Some(ids) = self.runners {
            ensure!(!ids.is_empty(), "omit runners for automatic placement");
            let pins = ids
                .iter()
                .map(|id| id.parse::<NodeId>())
                .collect::<Result<Vec<_>, _>>()?;
            ensure!(
                pins.iter().collect::<HashSet<_>>().len() == pins.len(),
                "duplicate runner"
            );
            pins.into_iter().map(Some).collect()
        } else {
            vec![None]
        };
        // Fully validate local policy before admitting even the first goal.
        // The authority owns the primary to replacement mapping and provider limit.
        let mut routes = HashMap::new();
        let mut primaries = HashSet::new();
        for route in self.capsule {
            ensure!(
                harness == HarnessKind::Codex,
                "Capsule routes require codex"
            );
            ensure!(route.replay_safe, "Capsule requires replay_safe = true");
            ensure!(
                route.goal_index < self.goals.len(),
                "unknown Capsule goal index"
            );
            let primary = match (route.primary, route.overflow) {
                (Some(id), None) => {
                    let primary = id.parse::<NodeId>()?;
                    ensure!(
                        !pins.contains(&Some(primary)),
                        "keep Capsule primaries out of runners"
                    );
                    ensure!(primaries.insert(primary), "duplicate Capsule primary");
                    Some(primary)
                }
                (None, Some(true)) => {
                    ensure!(automatic, "omit runners for Capsule overflow");
                    None
                }
                _ => anyhow::bail!("set exactly one of primary or overflow = true"),
            };
            ensure!(
                routes.insert(route.goal_index, primary).is_none(),
                "duplicate Capsule goal index"
            );
        }
        let requests = self
            .goals
            .into_iter()
            .zip(pins.into_iter().cycle())
            .enumerate()
            .map(move |(index, (goal, pin))| {
                let route = routes.get(&index);
                Ok(Request::ManagedSubmit {
                    operation_key: OperationKey::parse(&format!(
                        "managed-fleet-v1:{namespace}:{index}"
                    ))?,
                    goal,
                    harness: harness.clone(),
                    acceptance: Vec::new(),
                    source: ManagedSource::Snapshot { snapshot: base },
                    policy: PolicyArgs {
                        pin: route.copied().flatten().or(pin),
                        recovery: route.map(|_| RecoveryName::RestartFromAcknowledged),
                        ..Default::default()
                    }
                    .policy(),
                })
            });
        Ok((base, requests))
    }
}

fn read(path: &Path) -> Result<Manifest> {
    let mut text = String::new();
    let size = std::fs::File::open(path)
        .with_context(|| format!("open fleet manifest {}", path.display()))?
        .take(MAX_BYTES + 1)
        .read_to_string(&mut text)?;
    ensure!(size as u64 <= MAX_BYTES, "fleet manifest exceeds 4 MiB");
    Manifest::parse(&text)
}

/// Preview exactly the local requests without exposing goals or operation keys.
pub(crate) fn plan(path: &Path) -> Result<serde_json::Value> {
    let file = read(path)?;
    let estimates: HashMap<_, _> = file
        .capsule
        .iter()
        .map(|r| (r.goal_index, r.estimated_cost_microusd))
        .collect();
    let mut summary = serde_json::json!({
        "base": file.base,
        "harness": file.harness,
        "goals": file.goals.len(),
        "runners": file.runners.as_ref().map(Vec::len),
        "capsule_goals": file.capsule.len(),
        "max_capsule_goals": file.max_capsule_goals,
        "estimated_capsule_microusd": file.estimated_capsule_cost()?,
        "max_estimated_capsule_microusd": file.max_estimated_capsule_microusd,
    });
    let (_, requests) = file.requests()?;
    let mut placements = Vec::new();
    for (index, request) in requests.enumerate() {
        let Request::ManagedSubmit { policy, .. } = request? else {
            anyhow::bail!("unexpected fleet request");
        };
        let node = policy.and_then(|p| p.pin);
        let mode = match (estimates.contains_key(&index), node.is_some()) {
            (true, true) => "capsule",
            (true, false) => "overflow",
            (false, true) => "pin",
            (false, false) => "automatic",
        };
        placements.push(serde_json::json!({
            "goal_index": index,
            "mode": mode,
            "node": node.map(|id| id.to_string()),
            "estimated_cost_microusd": estimates.get(&index),
        }));
    }
    summary["placements"] = placements.into();
    Ok(summary)
}

pub(crate) async fn submit(
    client: &Client,
    path: &Path,
    run: &contract::Run,
    follow: bool,
) -> Result<ExitCode> {
    let file = read(path)?;
    let key = file.operation_key.as_str().to_owned();
    let mut jobs = Vec::with_capacity(file.goals.len());
    // Explicit routes may have different owners and availability. Preserve
    // the per-position acknowledgement boundary across these submissions.
    let mut grouped = file.runners.is_none() && file.capsule.is_empty();
    let (base, requests) = file.requests()?;
    let requests = requests.collect::<Result<Vec<_>>>()?;
    while jobs.len() < requests.len() {
        match submit_ready(client, &requests[jobs.len()..], run, &mut grouped).await {
            Ok(accepted) => jobs.extend(accepted.into_iter().map(|job| job.to_string())),
            Err(error) => {
                return Err(AdmissionFailure {
                    key,
                    submitted: Submitted::Fleet(jobs),
                    error,
                }
                .into());
            }
        }
    }
    if follow {
        return super::follow::follow(client, &jobs, run).await;
    }
    if run.modes.json {
        contract::print_document(
            run.modes,
            &serde_json::json!({
                "base": base.to_string(), "jobs": jobs,
            }),
        )?;
    } else {
        Notes::Stdout.print(&jobs)?;
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hundred_goals_cycle_over_ten_distinct_runners() -> Result<()> {
        let runners: Vec<_> = (1..=10).map(|n| NodeId::from_bytes([n; 32])).collect();
        let names: Vec<_> = runners.iter().map(ToString::to_string).collect();
        let goals: Vec<_> = (0..100).map(|n| format!("test shard {n}")).collect();
        let source = format!(
            r#"version = 1
operation_key = "shards"
base = "{}"
harness = "codex"
runners = {names:?}
goals = {goals:?}
"#,
            "cd".repeat(32)
        );
        let (_, requests) = Manifest::parse(&source)?.requests()?;
        let mut keys = HashSet::new();
        for (i, req) in requests.enumerate() {
            let Request::ManagedSubmit {
                policy,
                operation_key,
                goal,
                ..
            } = req?
            else {
                panic!("expected managed submission");
            };
            assert_eq!(policy.and_then(|p| p.pin), Some(runners[i % 10]));
            assert_eq!(goal, goals[i]);
            assert!(keys.insert(operation_key.as_str().to_owned()));
        }
        assert_eq!(keys.len(), 100);
        Ok(())
    }

    #[test]
    fn ready_prefix_bounds_both_count_and_encoded_bytes() -> Result<()> {
        use super::super::ready_prefix;
        use fabric_client::{api::MAX_SUBMIT_GROUP, frame::MAX_REQUEST};

        let source = format!(
            "version=1\noperation_key='many'\nbase='{}'\nharness='codex'\ngoals={:?}",
            "cd".repeat(32),
            vec!["check"; MAX_SUBMIT_GROUP + 1],
        );
        let (_, requests) = Manifest::parse(&source)?.requests()?;
        let mut requests = requests.collect::<Result<Vec<_>>>()?;
        assert_eq!(ready_prefix(&requests)?.len(), MAX_SUBMIT_GROUP);
        for request in &mut requests {
            let Request::ManagedSubmit { goal, .. } = request else {
                panic!("expected submit")
            };
            *goal = "\"".repeat(8192);
        }
        let mut jobs = ready_prefix(&requests)?;
        assert!((2..MAX_SUBMIT_GROUP).contains(&jobs.len()));
        let size = |jobs| {
            serde_json::to_vec(&Request::ManagedSubmitGroup { jobs })
                .unwrap()
                .len()
        };
        assert!(size(jobs.clone()) <= MAX_REQUEST);
        jobs.push(ready_prefix(&requests[jobs.len()..])?[0].clone());
        assert!(size(jobs) > MAX_REQUEST);
        Ok(())
    }

    #[test]
    fn an_explicit_empty_pool_never_falls_back_to_automatic_placement() -> Result<()> {
        let source = format!(
            r#"version = 1
operation_key = "placement"
base = "{}"
harness = "codex"
goals = ["check"]
"#,
            "cd".repeat(32)
        );
        let (_, mut auto) = Manifest::parse(&source)?.requests()?;
        assert!(matches!(
            auto.next(),
            Some(Ok(Request::ManagedSubmit { policy: None, .. }))
        ));
        assert!(
            Manifest::parse(&format!("{source}runners = []"))?
                .requests()
                .is_err()
        );
        assert!(Manifest::parse(&format!("{source}runner = []")).is_err());
        assert!(Manifest::parse(&source.replace("version = 1", "version = 2")).is_err());
        Ok(())
    }
}

#[cfg(test)]
mod capsule_tests {
    use super::*;

    #[test]
    fn routes_are_explicit_and_cannot_change_a_replay_key() -> Result<()> {
        let primary = NodeId::from_bytes([1; 32]);
        let steady = NodeId::from_bytes([2; 32]);
        let source = format!(
            r#"version = 1
operation_key = "replay"
base = "{}"
harness = "codex"
runners = ["{steady}"]
goals = ["steady", "burst"]
"#,
            "cd".repeat(32)
        );
        let route = format!(
            r#"[[capsule]]
goal_index = 1
replay_safe = true
primary = "{primary}"
"#
        );
        let manifest = format!("{source}{route}");
        let (_, normal) = Manifest::parse(&source)?.requests()?;
        let (_, mixed) = Manifest::parse(&manifest)?.requests()?;
        for (i, (normal, mixed)) in normal.zip(mixed).enumerate() {
            let Request::ManagedSubmit {
                operation_key: first,
                ..
            } = normal?
            else {
                panic!()
            };
            let Request::ManagedSubmit {
                operation_key: replay,
                policy: Some(policy),
                ..
            } = mixed?
            else {
                panic!()
            };
            assert_eq!(first, replay);
            assert_eq!(policy.pin, Some(if i == 0 { steady } else { primary }));
            assert_eq!(
                policy.recovery,
                (i == 1).then_some(RecoveryName::RestartFromAcknowledged)
            );
        }
        for bad in [
            manifest.replace("true", "false"),
            manifest.replace("replay_safe = true", ""),
            manifest.replace("codex", "claude"),
            manifest.replace("goal_index = 1", "goal_index = 2"),
            manifest.replace(&primary.to_string(), &steady.to_string()),
            format!(
                "{manifest}{}",
                route.replace("goal_index = 1", "goal_index = 0")
            ),
            format!(
                "{manifest}{}",
                route.replace(
                    &primary.to_string(),
                    &NodeId::from_bytes([3; 32]).to_string()
                )
            ),
            format!("{manifest}budget = 1"),
        ] {
            assert!(
                Manifest::parse(&bad).and_then(Manifest::requests).is_err(),
                "{bad}"
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod budget_tests {
    use super::*;

    fn fleet() -> String {
        format!(
            r#"version = 1
operation_key = "secret-key"
base = "{}"
harness = "codex"
goals = ["private-goal", "build", "test"]
max_capsule_goals = 2
max_estimated_capsule_microusd = 30000

[[capsule]]
goal_index = 2
primary = "{}"
replay_safe = true
estimated_cost_microusd = 20000

[[capsule]]
goal_index = 1
primary = "{}"
replay_safe = true
estimated_cost_microusd = 10000
"#,
            "cd".repeat(32),
            NodeId::from_bytes([1; 32]),
            NodeId::from_bytes([2; 32])
        )
    }

    #[test]
    fn refuse_incomplete_excessive_and_overflowing_plans_before_iteration() {
        let source = fleet();
        for rejected in [
            source.replace("goals = 2", "goals = 1"),
            source.replace("30000", "29999"),
            source.replace("estimated_cost_microusd = 10000", ""),
            source.replace("20000", "-1"),
            source.replace("20000", "0.1"),
            source
                .replace("20000", "9223372036854775807")
                .replace("10000", "9223372036854775807")
                .replace("30000", "9223372036854775807"),
        ] {
            assert!(
                Manifest::parse(&rejected)
                    .and_then(Manifest::requests)
                    .is_err()
            );
        }
    }

    #[test]
    fn reject_an_overflow_instead_of_wrapping_to_a_small_total() -> Result<()> {
        let mut file = Manifest::parse(&fleet())?;
        file.capsule[0].estimated_cost_microusd = Some(u64::MAX);
        assert!(
            file.estimated_capsule_cost()
                .unwrap_err()
                .to_string()
                .contains("overflow")
        );
        Ok(())
    }

    #[test]
    fn preview_uses_submission_pins_and_hides_goal_and_key() -> Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        let runner = NodeId::from_bytes([3; 32]);
        let source = fleet().replace("goals = [", &format!("runners = [\"{runner}\"]\ngoals = ["));
        std::fs::write(file.path(), &source)?;
        let preview = plan(file.path())?;
        assert_eq!(preview["estimated_capsule_microusd"], 30000);
        assert_eq!(preview["capsule_goals"], 2);
        assert_eq!(preview["placements"][0]["mode"], "pin");
        assert_eq!(preview["placements"][2]["mode"], "capsule");
        assert_eq!(preview["placements"][1]["estimated_cost_microusd"], 10000);
        assert!(!preview.to_string().contains("private-goal"));
        assert!(!preview.to_string().contains("secret-key"));
        let (_, requests) = Manifest::parse(&source)?.requests()?;
        for (i, req) in requests.enumerate() {
            let Request::ManagedSubmit { policy, .. } = req? else {
                panic!()
            };
            assert_eq!(
                preview["placements"][i]["node"],
                policy.unwrap().pin.unwrap().to_string()
            );
        }
        Ok(())
    }

    #[test]
    fn overflow_is_explicit_unpinned_and_counts_against_both_limits() -> Result<()> {
        let primary = format!("primary = \"{}\"", NodeId::from_bytes([1; 32]));
        let source = fleet().replace(&primary, "overflow = true");
        let file = tempfile::NamedTempFile::new()?;
        std::fs::write(file.path(), &source)?;
        let preview = plan(file.path())?;
        assert_eq!(preview["placements"][2]["mode"], "overflow");
        assert!(preview["placements"][2]["node"].is_null());
        let (_, mut requests) = Manifest::parse(&source)?.requests()?;
        let Request::ManagedSubmit {
            policy: Some(policy),
            operation_key,
            ..
        } = requests.nth(2).unwrap()?
        else {
            panic!()
        };
        assert_eq!(policy.pin, None);
        assert_eq!(policy.recovery, Some(RecoveryName::RestartFromAcknowledged));
        let (_, mut original) = Manifest::parse(&fleet())?.requests()?;
        let Request::ManagedSubmit {
            operation_key: old, ..
        } = original.nth(2).unwrap()?
        else {
            panic!()
        };
        assert_eq!(operation_key, old);
        for rejected in [
            source.replace("goals = 2", "goals = 1"),
            source.replace("30000", "29999"),
            source.replace("overflow = true", "overflow = false"),
            source.replace("overflow = true", &format!("overflow = true\n{primary}")),
            source.replace(
                "goals = [",
                &format!("runners = [\"{}\"]\ngoals = [", NodeId::from_bytes([3; 32])),
            ),
            source.replacen("replay_safe = true", "replay_safe = false", 1),
            source.replace("codex", "claude"),
        ] {
            assert!(
                Manifest::parse(&rejected)
                    .and_then(Manifest::requests)
                    .is_err()
            );
        }
        Ok(())
    }

    #[test]
    fn unknown_cost_is_not_free_and_automatic_placement_is_not_a_prediction() -> Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        let source = fleet()
            .replace("max_estimated_capsule_microusd = 30000", "")
            .replace("estimated_cost_microusd = 10000", "");
        std::fs::write(file.path(), source)?;
        let preview = plan(file.path())?;
        assert!(preview["estimated_capsule_microusd"].is_null());
        assert_eq!(preview["placements"][0]["mode"], "automatic");
        assert!(preview["placements"][0]["node"].is_null());
        Ok(())
    }
}
