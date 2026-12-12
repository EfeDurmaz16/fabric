//! Startup-only policy for the managed authority.

use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io::{self, Read};
use std::num::{NonZeroU16, NonZeroU32, NonZeroU64};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::Arc;

use fabric_core::id::NodeId;
use fabric_core::managed::place::{Routing, RunnerRoute};
use fabric_journal::{Journal, ResourceLimits, Workload};
use rustix::fs::{Mode, OFlags};
use serde::Deserialize;

use crate::error::NodeError;

#[derive(Debug)]
pub(crate) struct RunnerLimits {
    slots: Arc<HashMap<NodeId, NonZeroU16>>,
    adaptive: Option<Arc<HashMap<NodeId, NonZeroU32>>>,
    pub(crate) resources: Option<Arc<ResourceLimits>>,
}

impl RunnerLimits {
    pub(crate) fn slots_for(&self, node: NodeId) -> Option<NonZeroU16> {
        self.slots.get(&node).copied()
    }

    #[cfg(test)]
    pub(crate) fn slots_only(slots: HashMap<NodeId, NonZeroU16>) -> Self {
        Self {
            slots: Arc::new(slots),
            resources: None,
            adaptive: None,
        }
    }

    /// Whether any runner has a load threshold.
    pub(crate) fn adaptive(&self) -> bool {
        self.adaptive.is_some()
    }

    pub(crate) fn apply(&self, journal: &mut Journal) {
        journal.set_runner_limits(Some(self.slots.clone()));
        journal.set_adaptive_load_milli(self.adaptive.clone());
        journal.set_resource_limits(self.resources.clone());
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Compute {
    cpu_millis: NonZeroU32,
    memory_mib: NonZeroU32,
    #[serde(default)]
    gpus: u16,
}

impl From<Compute> for Workload {
    fn from(v: Compute) -> Self {
        Self {
            cpu_millis: v.cpu_millis.get(),
            memory_mib: v.memory_mib.get(),
            gpus: v.gpus,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Budget {
    cpu_millis: NonZeroU32,
    memory_mib: NonZeroU32,
    #[serde(default)]
    gpus: u16,
    disk_bytes: NonZeroU64,
}

fn budgets(
    path: &Path,
    configured: HashMap<String, Budget>,
    mut profiles: HashMap<String, Compute>,
) -> Result<Option<Arc<ResourceLimits>>, NodeError> {
    if configured.is_empty() && profiles.is_empty() {
        return Ok(None);
    }
    if configured.is_empty() {
        return Err(invalid(
            path,
            "workload_resources requires runner_resources",
        ));
    }
    let default = profiles
        .remove("default")
        .ok_or_else(|| invalid(path, "runner_resources requires workload_resources.default"))?;
    for name in profiles.keys() {
        if !matches!(
            name.as_str(),
            "codex" | "claude-code" | "opencode" | "pi" | "gemini-cli" | "cursor-agent" | "acp"
        ) {
            return Err(invalid(
                path,
                format!("unknown workload_resources class {name:?}"),
            ));
        }
    }
    let mut runners = HashMap::new();
    for (key, budget) in configured {
        let node = key
            .parse::<NodeId>()
            .map_err(|e| invalid(path, format!("invalid runner_resources key {key:?}: {e}")))?;
        if key != node.to_string() {
            return Err(invalid(
                path,
                "runner_resources requires canonical node IDs",
            ));
        }
        runners.insert(
            node,
            (
                Workload {
                    cpu_millis: budget.cpu_millis.get(),
                    memory_mib: budget.memory_mib.get(),
                    gpus: budget.gpus,
                },
                budget.disk_bytes.get(),
            ),
        );
    }
    Ok(Some(Arc::new(ResourceLimits {
        runners,
        default: default.into(),
        profiles: profiles.into_iter().map(|(k, v)| (k, v.into())).collect(),
    })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AuthorityConfig {
    #[serde(default)]
    runner_slots: HashMap<String, NonZeroU16>,
    #[serde(default)]
    adaptive_load_milli: HashMap<String, NonZeroU32>,
    #[serde(default)]
    fair_dispatch: bool,
    locality: Option<LocalityConfig>,
    routing: Option<RoutingConfig>,
    #[serde(default)]
    runner_resources: HashMap<String, Budget>,
    #[serde(default)]
    workload_resources: HashMap<String, Compute>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RoutingConfig {
    #[serde(default)]
    strict_price: bool,
    #[serde(default)]
    runners: BTreeMap<String, RunnerRoute>,
}

impl RoutingConfig {
    fn parse(self, path: &Path) -> Result<Routing, NodeError> {
        let mut runners = BTreeMap::new();
        for (key, profile) in self.runners {
            let node = key
                .parse::<NodeId>()
                .map_err(|e| invalid(path, format!("invalid routing runner: {e}")))?;
            if key != node.to_string() {
                return Err(invalid(path, "routing requires canonical node IDs"));
            }
            runners.insert(node, profile);
        }
        Ok(Routing {
            strict_price: self.strict_price,
            runners,
        })
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LocalityConfig {
    pub(crate) transfer_mib_per_second: NonZeroU32,
    pub(crate) load_unit_ms: NonZeroU32,
    #[serde(default, deserialize_with = "runner_rates")]
    pub(crate) runner_mib_per_second: BTreeMap<NodeId, NonZeroU32>,
}

fn runner_rates<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<BTreeMap<NodeId, NonZeroU32>, D::Error> {
    use serde::de::Error;
    BTreeMap::<String, NonZeroU32>::deserialize(deserializer)?
        .into_iter()
        .map(|(key, rate)| {
            let node = key.parse::<NodeId>().map_err(D::Error::custom)?;
            if key != node.to_string() {
                return Err(D::Error::custom(format!(
                    "runner_mib_per_second requires canonical node ID {node}"
                )));
            }
            Ok((node, rate))
        })
        .collect()
}

#[derive(Debug, Default)]
pub(crate) struct Policy {
    pub(crate) runner_limits: Option<Arc<RunnerLimits>>,
    pub(crate) locality: Option<LocalityConfig>,
    pub(crate) routing: Option<Routing>,
    pub(crate) fair_dispatch: bool,
}

pub(crate) fn load(path: &Path) -> Result<Policy, NodeError> {
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let fd = match rustix::fs::open(path, flags, Mode::empty()) {
        Ok(fd) => fd,
        Err(rustix::io::Errno::NOENT) => return Ok(Policy::default()),
        Err(e) => return Err(NodeError::io(path, e.into())),
    };
    let mut file = File::from(fd);
    let meta = file.metadata().map_err(|e| NodeError::io(path, e))?;
    if !meta.is_file() {
        return Err(invalid(path, "authority config must be a regular file"));
    }
    if meta.uid() != rustix::process::geteuid().as_raw() || meta.mode() & 0o022 != 0 {
        return Err(invalid(
            path,
            "authority config must be owned by you and have group and other write bits off",
        ));
    }

    let mut text = String::new();
    file.read_to_string(&mut text)
        .map_err(|e| NodeError::io(path, e))?;
    let config: AuthorityConfig =
        toml::from_str(&text).map_err(|e| invalid(path, e.to_string()))?;
    let mut limits = HashMap::new();
    for (key, limit) in config.runner_slots {
        let node = key.parse::<NodeId>().map_err(|e| {
            invalid(
                path,
                format!("runner_slots key {key:?} is not a node ID: {e}"),
            )
        })?;
        if key != node.to_string() {
            return Err(invalid(
                path,
                format!("runner_slots key {key:?} must use canonical node ID {node}"),
            ));
        }
        limits.insert(node, limit);
    }
    let resources = budgets(path, config.runner_resources, config.workload_resources)?;
    let mut adaptive = HashMap::new();
    for (key, threshold) in config.adaptive_load_milli {
        let node = key.parse::<NodeId>().map_err(|e| {
            invalid(
                path,
                format!("invalid adaptive_load_milli key {key:?}: {e}"),
            )
        })?;
        if key != node.to_string()
            || limits.get(&node).is_none_or(|slots| slots.get() <= 1)
            || !resources
                .as_ref()
                .is_some_and(|r| r.runners.contains_key(&node))
        {
            return Err(invalid(
                path,
                format!(
                    "adaptive_load_milli requires canonical node {node}, runner_slots > 1 and runner_resources for that node"
                ),
            ));
        }
        adaptive.insert(node, threshold);
    }
    Ok(Policy {
        runner_limits: (!limits.is_empty() || resources.is_some()).then(|| {
            Arc::new(RunnerLimits {
                slots: Arc::new(limits),
                adaptive: (!adaptive.is_empty()).then(|| Arc::new(adaptive)),
                resources,
            })
        }),
        locality: config.locality,
        routing: config.routing.map(|r| r.parse(path)).transpose()?,
        fair_dispatch: config.fair_dispatch,
    })
}

fn invalid(path: &Path, reason: impl Into<String>) -> NodeError {
    NodeError::io(
        path,
        io::Error::new(io::ErrorKind::InvalidData, reason.into()),
    )
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};

    use super::*;

    #[test]
    fn routing_distinguishes_missing_and_free_prices_and_rejects_bad_profiles() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("authority.toml");
        let node = NodeId::from_bytes([1; 32]);
        let header = format!("[routing]\nstrict_price = true\n[routing.runners.{node}]");
        fs::write(
            &path,
            format!("{header}\nscarce=true\nestimated_cost_microusd=0"),
        )
        .unwrap();
        let routing = load(&path).unwrap().routing.unwrap();
        assert!(!routing.excludes(node));
        assert!(routing.excludes(NodeId::from_bytes([2; 32])));
        for bad in [
            "startup_ms=-1",
            "wat_ms=1",
            "estimated_cost_microusd=-1",
            "scarce=1",
        ] {
            fs::write(&path, format!("{header}\n{bad}")).unwrap();
            assert!(load(&path).is_err(), "{bad}");
        }
        fs::write(&path, "[routing.runners.invalid]").unwrap();
        assert!(load(&path).is_err());
    }

    #[test]
    fn runner_slots_require_distinct_canonical_nodes_and_positive_u16_limits() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("authority.toml");
        let node = NodeId::from_bytes([1; 32]);
        let other = NodeId::from_bytes([2; 32]);
        assert!(load(&path).unwrap().runner_limits.is_none());
        fs::write(&path, "[runner_slots]\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(load(&path).unwrap().runner_limits.is_none());

        let valid = format!("[runner_slots]\n\"{node}\" = 1\n\"{other}\" = 65535\n");
        fs::write(&path, valid).unwrap();
        let slots = load(&path).unwrap().runner_limits.unwrap();
        let slots = &slots.slots;
        assert_eq!(slots.len(), 2);
        assert_eq!(slots[&node].get(), 1);
        assert_eq!(slots[&other].get(), u16::MAX);

        let upper = node.to_string();
        let upper = format!("fab1{}", upper[4..].to_uppercase());
        for invalid in [
            format!("[runner_slots]\n\"{node}\" = 0"),
            format!("[runner_slots]\n\"{node}\" = -1"),
            format!("[runner_slots]\n\"{node}\" = 65536"),
            format!("[runner_slots]\n\"{node}\" = \"1\""),
            format!("[runner_slots]\n\"{node}\" = 1\n\"{node}\" = 2"),
            format!("[runner_slots]\n\"{upper}\" = 1"),
            "[runner_slots]\n\"not-a-node\" = 1".into(),
            "[runner_slot]\n".into(),
        ] {
            fs::write(&path, &invalid).unwrap();
            assert!(load(&path).is_err(), "accepted {invalid}");
        }
    }

    #[test]
    fn locality_requires_both_positive_calibration_values() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("authority.toml");
        assert!(load(&path).unwrap().locality.is_none());
        fs::write(
            &path,
            "[locality]\ntransfer_mib_per_second = 64\nload_unit_ms = 200",
        )
        .unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let policy = load(&path).unwrap();
        assert!(policy.runner_limits.is_none());
        assert_eq!(policy.locality.unwrap().transfer_mib_per_second.get(), 64);
        for body in [
            "load_unit_ms = 1",
            "transfer_mib_per_second = 0\nload_unit_ms = 1",
            "transfer_mib_per_second = 1\nload_unit_ms = 0",
            "load_unit_ms = 2\ntransfer_mib_per_second = 1\nother = 1",
        ] {
            fs::write(&path, format!("[locality]\n{body}")).unwrap();
            assert!(load(&path).is_err());
        }
    }

    #[test]
    fn locality_runner_rates_require_canonical_ids_and_positive_values() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("authority.toml");
        let node = NodeId::from_bytes([1; 32]);
        let body = "[locality]\ntransfer_mib_per_second = 5\nload_unit_ms = 200\n[locality.runner_mib_per_second]";
        fs::write(&path, format!("{body}\n{node} = 100")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let policy = load(&path).unwrap().locality.unwrap();
        assert_eq!(policy.runner_mib_per_second[&node].get(), 100);
        assert_eq!(policy.transfer_mib_per_second.get(), 5);
        for invalid in [
            format!("{node} = 0"),
            format!("fab1{} = 10", node.to_string()[4..].to_uppercase()),
            "unknown = 10".into(),
            format!("{node} = 10\n{node} = 20"),
        ] {
            fs::write(&path, format!("{body}\n{invalid}")).unwrap();
            assert!(load(&path).is_err(), "accepted {invalid}");
        }
    }

    #[test]
    fn fair_dispatch_is_an_explicit_boolean() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("authority.toml");
        assert!(!load(&path).unwrap().fair_dispatch);
        let node = NodeId::from_bytes([1; 32]);
        fs::write(
            &path,
            format!(
                r#"fair_dispatch = true
[locality]
transfer_mib_per_second = 64
load_unit_ms = 200
[runner_slots]
"{node}" = 2
[runner_resources.{node}]
cpu_millis = 2000
memory_mib = 2048
disk_bytes = 4096
[workload_resources.default]
cpu_millis = 500
memory_mib = 512
"#
            ),
        )
        .unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let policy = load(&path).unwrap();
        assert!(policy.fair_dispatch);
        assert_eq!(policy.locality.unwrap().load_unit_ms.get(), 200);
        let limits = policy.runner_limits.unwrap();
        assert_eq!(limits.slots_for(node).unwrap().get(), 2);
        assert_eq!(limits.resources.as_ref().unwrap().default.cpu_millis, 500);
        fs::write(&path, "fair_dispatch = 1").unwrap();
        assert!(load(&path).is_err());
    }

    #[test]
    fn adaptive_load_requires_a_hard_limit_and_budget_for_the_same_runner() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("authority.toml");
        let node = NodeId::from_bytes([1; 32]);
        let other = NodeId::from_bytes([2; 32]);
        let slots = format!("[runner_slots]\n{node}=2\n");
        let budget = format!(
            "[runner_resources.{node}]\ncpu_millis=2000\nmemory_mib=2048\ndisk_bytes=4096\n[workload_resources.default]\ncpu_millis=500\nmemory_mib=512\n"
        );
        let adaptive = format!("[adaptive_load_milli]\n{node}=1500\n");
        let valid = format!("{slots}{budget}{adaptive}");
        fs::write(&path, &valid).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let limits = load(&path).unwrap().runner_limits.unwrap();
        assert_eq!(limits.adaptive.as_ref().unwrap()[&node].get(), 1500);
        for bad in [
            format!("{slots}{adaptive}"),
            format!("{budget}{adaptive}"),
            valid.replace("1500", "0"),
            valid.replace(&slots, &slots.replace("=2", "=1")),
            valid.replace(
                &budget,
                &budget.replace(&node.to_string(), &other.to_string()),
            ),
        ] {
            fs::write(&path, bad).unwrap();
            assert!(load(&path).is_err());
        }
    }

    #[test]
    fn strict_pool_configuration_requires_complete_positive_profiles() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("authority.toml");
        let node = NodeId::from_bytes([1; 32]);
        let budget = format!(
            "[runner_resources.{node}]\ncpu_millis=2000\nmemory_mib=2048\ndisk_bytes=4096\ngpus=1\n"
        );
        let profile = "[workload_resources.default]\ncpu_millis=500\nmemory_mib=512\n";
        let valid = format!(
            "{budget}{profile}[workload_resources.codex]\ncpu_millis=700\nmemory_mib=512\ngpus=1\n"
        );
        fs::write(&path, &valid).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let config = load(&path).unwrap().runner_limits.unwrap();
        let limits = config.resources.as_ref().unwrap();
        assert_eq!(limits.runners[&node].1, 4096);
        assert_eq!(limits.profiles["codex"].gpus, 1);
        assert_eq!(limits.default.gpus, 0);
        for bad in [
            budget,
            profile.into(),
            valid.replace("codex", "codez"),
            valid.replace("2000", "0"),
            valid.replace("4096", "-1"),
            valid.replace("gpus=1", "gpus=65536"),
            valid.replace(&node.to_string(), "bad"),
        ] {
            fs::write(&path, bad).unwrap();
            assert!(load(&path).is_err());
        }
    }

    #[test]
    fn runner_policy_requires_an_owner_controlled_regular_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("authority.toml");
        let source = dir.path().join("valid.toml");
        fs::write(&source, "").unwrap();
        symlink(&source, &path).unwrap();
        assert!(load(&path).is_err());

        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        assert!(load(&path).is_err());

        fs::set_permissions(&source, fs::Permissions::from_mode(0o622)).unwrap();
        assert!(
            load(&source)
                .unwrap_err()
                .to_string()
                .contains("group and other write bits off")
        );
    }
}
