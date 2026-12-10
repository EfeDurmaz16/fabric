//! Startup-only policy for the managed authority.

use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Read};
use std::num::{NonZeroU16, NonZeroU32, NonZeroU64};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::Arc;

use fabric_core::id::NodeId;
use fabric_journal::{Journal, ResourceLimits, Workload};
use rustix::fs::{Mode, OFlags};
use serde::Deserialize;

use crate::error::NodeError;

#[derive(Debug)]
pub(crate) struct RunnerLimits {
    slots: Arc<HashMap<NodeId, NonZeroU16>>,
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
        }
    }

    pub(crate) fn apply(&self, journal: &mut Journal) {
        journal.set_runner_limits(Some(self.slots.clone()));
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
    runner_resources: HashMap<String, Budget>,
    #[serde(default)]
    workload_resources: HashMap<String, Compute>,
}

pub(crate) fn load_runner_limits(path: &Path) -> Result<Option<Arc<RunnerLimits>>, NodeError> {
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let fd = match rustix::fs::open(path, flags, Mode::empty()) {
        Ok(fd) => fd,
        Err(rustix::io::Errno::NOENT) => return Ok(None),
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
    Ok((!limits.is_empty() || resources.is_some()).then(|| {
        Arc::new(RunnerLimits {
            slots: Arc::new(limits),
            resources,
        })
    }))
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
    fn runner_slots_require_distinct_canonical_nodes_and_positive_u16_limits() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("authority.toml");
        let node = NodeId::from_bytes([1; 32]);
        let other = NodeId::from_bytes([2; 32]);
        assert!(load_runner_limits(&path).unwrap().is_none());
        fs::write(&path, "[runner_slots]\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(load_runner_limits(&path).unwrap().is_none());

        let valid = format!("[runner_slots]\n\"{node}\" = 1\n\"{other}\" = 65535\n");
        fs::write(&path, valid).unwrap();
        let slots = load_runner_limits(&path).unwrap().unwrap();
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
            assert!(load_runner_limits(&path).is_err(), "accepted {invalid}");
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
        let config = load_runner_limits(&path).unwrap().unwrap();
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
            assert!(load_runner_limits(&path).is_err());
        }
    }

    #[test]
    fn runner_policy_requires_an_owner_controlled_regular_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("authority.toml");
        let source = dir.path().join("valid.toml");
        fs::write(&source, "").unwrap();
        symlink(&source, &path).unwrap();
        assert!(load_runner_limits(&path).is_err());

        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        assert!(load_runner_limits(&path).is_err());

        fs::set_permissions(&source, fs::Permissions::from_mode(0o622)).unwrap();
        assert!(
            load_runner_limits(&source)
                .unwrap_err()
                .to_string()
                .contains("group and other write bits off")
        );
    }
}
