//! Startup-only policy for the managed authority.

use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Read};
use std::num::{NonZeroU16, NonZeroU32};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::Arc;

use fabric_core::id::NodeId;
use rustix::fs::{Mode, OFlags};
use serde::Deserialize;

use crate::error::NodeError;

pub(crate) type RunnerLimits = HashMap<NodeId, NonZeroU16>;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AuthorityConfig {
    #[serde(default)]
    runner_slots: HashMap<String, NonZeroU16>,
    #[serde(default)]
    fair_dispatch: bool,
    locality: Option<LocalityConfig>,
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LocalityConfig {
    pub(crate) transfer_mib_per_second: NonZeroU32,
    pub(crate) load_unit_ms: NonZeroU32,
}

#[derive(Debug, Default)]
pub(crate) struct Policy {
    pub(crate) runner_limits: Option<Arc<RunnerLimits>>,
    pub(crate) locality: Option<LocalityConfig>,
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
    let mut limits = RunnerLimits::new();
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
    Ok(Policy {
        runner_limits: (!limits.is_empty()).then(|| Arc::new(limits)),
        locality: config.locality,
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
"#
            ),
        )
        .unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let policy = load(&path).unwrap();
        assert!(policy.fair_dispatch);
        assert_eq!(policy.locality.unwrap().load_unit_ms.get(), 200);
        assert!(policy.runner_limits.is_some());
        fs::write(&path, "fair_dispatch = 1").unwrap();
        assert!(load(&path).is_err());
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
