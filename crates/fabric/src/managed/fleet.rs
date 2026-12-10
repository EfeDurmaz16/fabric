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

use super::{AdmissionFailure, PolicyArgs, Submitted, submit_one};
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
    #[serde(default)]
    capsule: Vec<CapsuleRoute>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CapsuleRoute {
    goal_index: usize,
    primary: String,
    replay_safe: bool,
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

    fn requests(self) -> Result<(SnapshotId, impl Iterator<Item = Result<Request>>)> {
        let base = self
            .base
            .parse::<SnapshotId>()
            .context("invalid base snapshot")?;
        let harness = harness_arg(&self.harness).map_err(anyhow::Error::msg)?;
        let namespace = ChunkId::of(self.operation_key.as_str().as_bytes());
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
            let primary = route.primary.parse::<NodeId>()?;
            ensure!(
                !pins.contains(&Some(primary)),
                "keep Capsule primaries out of runners"
            );
            ensure!(primaries.insert(primary), "duplicate Capsule primary");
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
                let primary = routes.get(&index).copied();
                Ok(Request::ManagedSubmit {
                    operation_key: OperationKey::parse(&format!(
                        "managed-fleet-v1:{namespace}:{index}"
                    ))?,
                    goal,
                    harness: harness.clone(),
                    acceptance: Vec::new(),
                    source: ManagedSource::Snapshot { snapshot: base },
                    policy: PolicyArgs {
                        pin: primary.or(pin),
                        recovery: primary.map(|_| RecoveryName::RestartFromAcknowledged),
                        ..Default::default()
                    }
                    .policy(),
                })
            });
        Ok((base, requests))
    }
}

pub(crate) async fn submit(client: &Client, path: &Path, run: &contract::Run) -> Result<ExitCode> {
    let mut text = String::new();
    let size = std::fs::File::open(path)
        .with_context(|| format!("open fleet manifest {}", path.display()))?
        .take(MAX_BYTES + 1)
        .read_to_string(&mut text)?;
    ensure!(size as u64 <= MAX_BYTES, "fleet manifest exceeds 4 MiB");
    let file = Manifest::parse(&text)?;
    let key = file.operation_key.as_str().to_owned();
    let mut jobs = Vec::with_capacity(file.goals.len());
    let (base, requests) = file.requests()?;
    for request in requests {
        match submit_one(client, &request?, run).await {
            Ok(job) => jobs.push(job.to_string()),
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
