//! Optional gate at the last point before an automatic start is spent.
//! The operator may replace the observation atomically without restarting.
//! Neither a forecast nor a refresh can create new authority for a job.
use std::fs::File;
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use fabric_core::managed::launch::{AutomaticPlacement, DIRECT_CODEX_MODEL};
use fabric_core::managed::{CommandKind, ManagedState};
use rustix::fs::{Mode, OFlags};
use serde::Deserialize;

use super::{Authority, NodeError, check_owner, invalid};

const MAX_BYTES: u64 = 64 * 1024;

pub(super) fn resolve(pool: &Path, filename: &str) -> Result<PathBuf, NodeError> {
    if filename.is_empty()
        || filename.len() > 128
        || filename.starts_with('.')
        || !filename
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))
    {
        return Err(invalid(
            pool,
            "forecast_file must be a simple sibling filename",
        ));
    }
    Ok(pool.with_file_name(filename))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Forecast {
    schema: u8,
    batch_id: String,
    goal_index: u16,
    model: String,
    observed_at_ms: u64,
    valid_for_ms: u32,
    comparable: bool,
    trusted_slot_ms: u32,
    private_remaining_ms: u32,
    local_ms: Vec<u32>,
    cloud_ms: Vec<u32>,
    estimated_cost_microusd: u64,
    max_estimated_capsule_microusd: u64,
    #[serde(default, deserialize_with = "deadline")]
    deadline_ms: Option<u32>,
    #[serde(default = "minimum")]
    min_savings_ms: u32,
}

// A malformed supplied deadline must not silently become an open-ended run.
fn deadline<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<u32>, D::Error> {
    u32::deserialize(d).map(Some)
}

fn minimum() -> u32 {
    1
}

fn read(path: &Path) -> Option<Forecast> {
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let fd = rustix::fs::open(path, flags, Mode::empty()).ok()?;
    let file = File::from(fd);
    let metadata = file.metadata().ok()?;
    check_owner(path, &metadata, false).ok()?;
    if metadata.mode() & 0o077 != 0 || metadata.nlink() != 1 || metadata.len() > MAX_BYTES {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > MAX_BYTES || bytes.trim_ascii_start().first() != Some(&b'{') {
        return None;
    }
    serde_json::from_slice(&bytes).ok()
}

// Nearest rank as in scripts/fleet_forecast.py. Never count a missing
// duration as a zero cost sample. Bound work under the lease lock.
fn p95(samples: &mut [u32]) -> Result<u64, &'static str> {
    if !(3..=1024).contains(&samples.len()) || samples.contains(&0) {
        return Err("invalid_samples");
    }
    let rank = (samples.len() * 95).div_ceil(100);
    Ok(u64::from(*samples.select_nth_unstable(rank - 1).1))
}

impl Forecast {
    fn matches(&self, request: &ManagedState, auto: AutomaticPlacement) -> bool {
        let Some(index) = self.goal_index.checked_sub(1) else {
            return false;
        };
        let key = format!("direct-fleet-v1:{}:{index}", auto.batch);
        self.schema == 1
            && self.batch_id == auto.batch.to_string()
            && request
                .operations
                .iter()
                .any(|op| op.kind == CommandKind::CreateJob && op.key.as_str() == key)
            && request
                .job
                .intent
                .acceptance
                .first()
                .and_then(|s| s.strip_prefix(DIRECT_CODEX_MODEL))
                == Some(self.model.as_str())
    }

    /// Both finishes are offsets from the observation. The private sibling
    /// continues during grace and probes. A new cloud lease starts only now.
    fn decide(
        &mut self,
        now: u64,
        ttl_ms: u64,
        route_cost: Option<u64>,
    ) -> Result<(u64, u64), &'static str> {
        let age = now.checked_sub(self.observed_at_ms).ok_or("future")?;
        if !(1..=60_000).contains(&self.valid_for_ms) || age >= u64::from(self.valid_for_ms) {
            return Err("stale");
        }
        if !self.comparable || self.min_savings_ms == 0 {
            return Err("invalid_comparison");
        }
        let price = self
            .estimated_cost_microusd
            .max(route_cost.unwrap_or_default());
        if price > self.max_estimated_capsule_microusd {
            return Err("over_budget");
        }
        let private = u64::from(self.private_remaining_ms);
        let local =
            private.max(age.max(u64::from(self.trusted_slot_ms)) + p95(&mut self.local_ms)?);
        let duration = p95(&mut self.cloud_ms)?;
        if duration >= ttl_ms {
            return Err("lease_too_short");
        }
        let cloud = private.max(age + duration);
        if let Some(deadline) = self.deadline_ms {
            if local <= u64::from(deadline) {
                return Err("local_meets_deadline");
            }
            if cloud > u64::from(deadline) {
                return Err("deadline_unreachable");
            }
        }
        if cloud + u64::from(self.min_savings_ms) > local {
            return Err("insufficient_savings");
        }
        Ok((local, cloud))
    }
}

pub(super) fn allows(
    path: &Path,
    authority: &Authority,
    request: &ManagedState,
    auto: AutomaticPlacement,
    ttl_ms: u64,
) -> bool {
    let job = request.job.id;
    // A strict routing policy already filtered unpriced candidates.
    let price = authority
        .routing
        .as_ref()
        .and_then(|r| r.runners.get(&auto.primary))
        .and_then(|r| r.estimated_cost_microusd);
    let decision = read(path)
        .ok_or("missing_or_invalid")
        .and_then(|mut forecast| {
            if !forecast.matches(request, auto) {
                return Err("wrong_target");
            }
            forecast.decide(crate::clock::now_ms(), ttl_ms, price)
        });
    match decision {
        Ok((local_ms, cloud_ms)) => {
            tracing::info!(%job, local_ms, cloud_ms, "forecast permits automatic start");
            true
        }
        Err(reason) => {
            tracing::info!(%job, reason, "forecast keeps job on steady capacity");
            false
        }
    }
}

#[test]
fn forecast_charges_grace_once_and_uses_nearest_rank_on_both_routes() {
    let mut sample = Forecast {
        schema: 1,
        batch_id: String::new(),
        goal_index: 1,
        model: String::new(),
        observed_at_ms: 10_000,
        valid_for_ms: 5000,
        comparable: true,
        trusted_slot_ms: 3000,
        private_remaining_ms: 1000,
        local_ms: (1..=20).map(|n| n * 100).rev().collect(),
        cloud_ms: vec![1000, 1500, 2000],
        estimated_cost_microusd: 1,
        max_estimated_capsule_microusd: 1,
        deadline_ms: Some(4500),
        min_savings_ms: 400,
    };
    assert_eq!(sample.decide(10_500, 30_000, None), Ok((4900, 2500)));
    assert_eq!(sample.decide(12_500, 30_000, None), Ok((4900, 4500)));
    assert_eq!(
        sample.decide(12_501, 30_000, None),
        Err("deadline_unreachable")
    );
    assert_eq!(sample.decide(15_000, 30_000, None), Err("stale"));
}
