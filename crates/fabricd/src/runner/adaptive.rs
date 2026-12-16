//! Experimental local admission for dedicated hosts. `FABRIC_RUNNER_ADAPTIVE=1`
//! only applies with both a resource budget and multiple local slots. Host
//! signals include unrelated activity and cannot attribute a wait to a job.
//! With an explicit busy-attempt budget, only fresh, grant-scoped waits
//! can leave room in that budget. Each attempt keeps its full reservation.

use fabric_core::managed::launch::{AgentActivity, AgentState};
use std::num::NonZeroU16;
use std::path::Path;
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Duration, Instant};
use tokio::sync::{Notify, watch};

use super::{AttemptId, BTreeMap, Ctl, Runner};

#[cfg(any(target_os = "linux", test))]
mod linux;
#[cfg(any(target_os = "macos", test))]
mod macos;

const MAX_AGE: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, Default)]
struct Sample {
    cpu_busy_pct: Option<u64>,
    memory_free_pct: Option<u64>,
    io_wait_pct: Option<u64>,
    disk_free_bytes: Option<u64>,
    // Host totals, including loopback. Traffic alone says nothing about
    // saturation or model waits, so this counter never changes admission.
    network_packets: Option<u64>,
}

type Reading = Option<(Instant, Sample)>;

fn free_bytes(root: &Path) -> Option<u64> {
    let stat = rustix::fs::statvfs(root).ok()?;
    Some(stat.f_bavail.saturating_mul(stat.f_frsize))
}

fn limit(reading: Reading, cap: usize, disk: u64, available: Option<u64>) -> (usize, &'static str) {
    if disk > 0 && available.is_none_or(|bytes| bytes < disk) {
        return (0, "disk");
    }
    let Some((_, s)) = reading.filter(|(at, _)| at.elapsed() <= MAX_AGE) else {
        return (1, "cold_or_stale");
    };
    match (s.cpu_busy_pct, s.memory_free_pct, s.io_wait_pct) {
        (None, _, _) | (_, None, _) => (1, "unknown"),
        (_, Some(0..=10), _) => (1, "memory"),
        (Some(85..), _, _) => (1, "cpu"),
        (_, _, Some(20..)) => (cap / 2, "io_wait"),
        _ => (cap, "headroom"),
    }
}

/// One update per host sample, never per admission. A burst of retries must
/// not open every slot on the first low CPU reading after saturation.
#[derive(Default)]
struct Recovery {
    previous: Option<usize>,
}

impl Recovery {
    fn sample(&mut self, reading: Reading, cap: usize) -> (usize, &'static str) {
        let (limit, reason) = limit(reading, cap, 0, None);
        let next = self
            .previous
            .map_or(limit, |prev| limit.min(prev.saturating_mul(2).max(1)));
        self.previous = Some(next);
        (next, if next < limit { "recovering" } else { reason })
    }
}

type Window = (Reading, usize, &'static str);

#[derive(Default)]
pub(super) struct Monitor {
    latest: OnceLock<watch::Receiver<Window>>,
    wake: Arc<Notify>,
    active_slots: Option<NonZeroU16>,
}

impl Monitor {
    pub(super) fn configured() -> Self {
        let active_slots = std::env::var_os("FABRIC_RUNNER_ACTIVE_SLOTS").and_then(|raw| {
            let slots = raw.to_str().and_then(|s| s.parse::<NonZeroU16>().ok());
            if slots.is_none() {
                tracing::warn!("ignoring invalid FABRIC_RUNNER_ACTIVE_SLOTS (expected 1 to 65535)");
            }
            slots
        });
        Self {
            active_slots,
            ..Self::default()
        }
    }

    fn activity_limit(
        &self,
        host_limit: usize,
        observations: impl Iterator<Item = Option<AgentActivity>>,
    ) -> usize {
        let Some(budget) = self.active_slots else {
            return host_limit;
        };
        let budget = usize::from(budget.get());
        // No activity lookup under pressure when the host is already stricter.
        if budget >= host_limit {
            return host_limit;
        }
        let waiting = observations
            .flatten()
            .filter(|a| {
                a.background == 0
                    && a.children.is_empty()
                    && a.valid()
                    && matches!(
                        a.state,
                        AgentState::WaitingForModel
                            | AgentState::WaitingForPermission
                            | AgentState::WaitingForInput
                            | AgentState::WaitingForAuth
                            | AgentState::WaitingForDependency
                    )
            })
            .take(host_limit - budget)
            .count();
        budget + waiting
    }

    // A launch record may not exist yet. Check the state volume directly
    // under the attempts lock, independently of the background readings.
    pub(super) fn permits(
        &self,
        runner: &Arc<Runner>,
        attempts: &BTreeMap<AttemptId, Arc<Ctl>>,
        cap: usize,
        disk: u64,
    ) -> bool {
        let latest = self.latest.get_or_init(|| {
            let (tx, rx) = watch::channel((None, 1, "cold_or_stale"));
            tokio::spawn(observe(Arc::downgrade(runner), self.wake.clone(), tx, cap));
            rx
        });
        self.wake.notify_one();
        let (reading, window, signal) = *latest.borrow();
        let available = if disk > 0 {
            runner
                .host
                .get()
                .and_then(|host| host.state_root())
                .as_deref()
                .and_then(free_bytes)
        } else {
            None
        };
        let (host_limit, host_reason) = limit(reading, cap, disk, available);
        let (host_limit, host_reason) = if window < host_limit {
            (window, signal)
        } else {
            (host_limit, host_reason)
        };
        let active = attempts.len();
        let effective = self.activity_limit(
            host_limit,
            attempts
                .values()
                .map(|ctl| runner.first_activity.current(&ctl.token)),
        );
        let reason = if effective < host_limit {
            "active_slots"
        } else {
            host_reason
        };
        tracing::info!(
            active,
            cap,
            host_limit,
            host_reason,
            effective,
            reason,
            "runner adaptive admission"
        );
        active < effective
    }
}

// One sampler per opted-in runner. Stop probing when idle and do not keep
// the runner alive. A launch wakes the loop even after a disk refusal.
async fn observe(runner: Weak<Runner>, wake: Arc<Notify>, tx: watch::Sender<Window>, cap: usize) {
    let mut recovery = Recovery::default();
    while let Some(owner) = runner.upgrade() {
        let idle = owner.attempts.lock().await.is_empty();
        let Some(path) = owner.host.get().and_then(|host| host.state_root()) else {
            return;
        };
        drop(owner);
        if idle {
            tokio::select! {
                () = tx.closed() => return,
                () = wake.notified() => {}
            }
        }
        let at = Instant::now();
        let sample = measure(path).await;
        tracing::debug!(
            cpu_busy_pct = sample.cpu_busy_pct,
            memory_free_pct = sample.memory_free_pct,
            io_wait_pct = sample.io_wait_pct,
            disk_free_bytes = sample.disk_free_bytes,
            network_packets = sample.network_packets,
            "runner host sample"
        );
        let reading = Some((at, sample));
        let (window, signal) = recovery.sample(reading, cap);
        if tx.send((reading, window, signal)).is_err() {
            return;
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

async fn measure(path: std::path::PathBuf) -> Sample {
    let mut sample = tokio::time::timeout(Duration::from_secs(3), host())
        .await
        .unwrap_or_default();
    sample.disk_free_bytes = tokio::task::spawn_blocking(move || free_bytes(&path))
        .await
        .ok()
        .flatten();
    sample
}

#[cfg(target_os = "linux")]
use linux::host;
#[cfg(target_os = "macos")]
use macos::host;
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
async fn host() -> Sample {
    Sample::default()
}

#[cfg(test)]
impl Monitor {
    pub(super) fn with_active_slots(mut self, slots: NonZeroU16) -> Self {
        self.active_slots = Some(slots);
        self
    }

    pub(super) fn controlled() -> (Self, impl Fn(u64)) {
        let (tx, rx) = watch::channel((None, 1, "cold_or_stale"));
        let monitor = Self {
            latest: OnceLock::from(rx),
            ..Self::default()
        };
        (monitor, move |cpu| {
            let sample = Sample {
                cpu_busy_pct: Some(cpu),
                memory_free_pct: Some(40),
                disk_free_bytes: Some(u64::MAX),
                ..Sample::default()
            };
            tx.send((Some((Instant::now(), sample)), usize::MAX, "test"))
                .unwrap();
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_activity(state: AgentState) -> AgentActivity {
        AgentActivity {
            seq: 1,
            state,
            ..AgentActivity::default()
        }
    }

    #[test]
    fn only_explicit_waits_can_leave_a_busy_slot_available() {
        let monitor = Monitor::default().with_active_slots(NonZeroU16::MIN);
        let limit_for = |activity| monitor.activity_limit(4, std::iter::once(activity));
        // Missing, expired or wrong-grant readings all resolve to None.
        assert_eq!(limit_for(None), 1);
        for state in [
            AgentState::Idle,
            AgentState::Unknown,
            AgentState::Running,
            AgentState::Generating,
            AgentState::ExecutingTool,
            AgentState::RequiresAction,
            AgentState::Restoring,
            AgentState::Checkpointing,
        ] {
            assert_eq!(limit_for(Some(sample_activity(state))), 1);
        }
        for state in [
            AgentState::WaitingForModel,
            AgentState::WaitingForInput,
            AgentState::WaitingForPermission,
            AgentState::WaitingForAuth,
            AgentState::WaitingForDependency,
        ] {
            let mut wait = sample_activity(state);
            assert_eq!(limit_for(Some(wait.clone())), 2);
            wait.background = 1;
            assert_eq!(limit_for(Some(wait)), 1);
        }
        let mut wait = sample_activity(AgentState::WaitingForInput);
        wait.children
            .push(fabric_core::managed::launch::AgentChild {
                id: "e".repeat(32),
                parent: None,
                state: AgentState::ExecutingTool,
            });
        assert!(wait.valid());
        assert_eq!(limit_for(Some(wait)), 1);
        let mut invalid = sample_activity(AgentState::WaitingForPermission);
        invalid.seq = 0;
        assert_eq!(limit_for(Some(invalid)), 1);
    }

    #[test]
    fn activity_never_increases_the_host_limit_and_is_opt_in() {
        let monitor = Monitor::default().with_active_slots(NonZeroU16::MIN);
        for host in 0..=6 {
            for waiting in 0..=6 {
                let readings = (0..waiting)
                    .map(|_| Some(sample_activity(AgentState::WaitingForModel)))
                    .chain([None, Some(sample_activity(AgentState::Generating))]);
                assert_eq!(
                    monitor.activity_limit(host, readings.clone()),
                    host.min(1 + waiting)
                );
                assert_eq!(Monitor::default().activity_limit(host, readings), host);
            }
        }
    }

    #[test]
    fn one_slot_can_reopen_after_io_pressure() {
        let mut recovery = Recovery::default();
        let sample = |wait| {
            Some((
                Instant::now(),
                Sample {
                    cpu_busy_pct: Some(5),
                    memory_free_pct: Some(50),
                    io_wait_pct: Some(wait),
                    ..Sample::default()
                },
            ))
        };
        assert_eq!(recovery.sample(sample(30), 1), (0, "io_wait"));
        assert_eq!(recovery.sample(sample(0), 1), (1, "headroom"));
    }

    #[test]
    fn recovery_advances_once_per_fresh_sample_and_drops_immediately() {
        let mut recovery = Recovery::default();
        let mut read = |cpu| {
            recovery.sample(
                Some((
                    Instant::now(),
                    Sample {
                        cpu_busy_pct: Some(cpu),
                        memory_free_pct: Some(50),
                        ..Sample::default()
                    },
                )),
                7,
            )
        };
        assert_eq!(read(5), (7, "headroom"));
        assert_eq!(read(99), (1, "cpu"));
        assert_eq!(read(5), (2, "recovering"));
        assert_eq!(read(5), (4, "recovering"));
        assert_eq!(read(90), (1, "cpu"));
        assert_eq!(read(10).0, 2);
        assert_eq!(read(10).0, 4);
        assert_eq!(read(10), (7, "headroom"));
        assert_eq!(recovery.sample(None, 7), (1, "cold_or_stale"));
    }

    #[test]
    fn adaptive_limits_require_fresh_evidence() {
        let mut s = Sample {
            cpu_busy_pct: Some(20),
            memory_free_pct: Some(30),
            disk_free_bytes: Some(100),
            network_packets: Some(u64::MAX),
            io_wait_pct: None,
        };
        let decide = |sample| limit(Some((Instant::now(), sample)), 6, 100, Some(100));
        assert_eq!(limit(None, 6, 100, Some(100)), (1, "cold_or_stale"));
        let stale = Instant::now()
            .checked_sub(MAX_AGE + Duration::from_secs(1))
            .unwrap();
        assert_eq!(
            limit(Some((stale, s)), 6, 100, Some(100)),
            (1, "cold_or_stale")
        );
        for reading in [None, Some((stale, s)), Some((Instant::now(), s))] {
            assert_eq!(limit(reading, 6, 100, None), (0, "disk"));
            assert_eq!(limit(reading, 6, 100, Some(99)), (0, "disk"));
        }
        assert_eq!(decide(s), (6, "headroom"));
        s.io_wait_pct = Some(20);
        assert_eq!(decide(s), (3, "io_wait"));
        s.io_wait_pct = Some(0);
        s.cpu_busy_pct = Some(85);
        assert_eq!(decide(s), (1, "cpu"));
        s.memory_free_pct = Some(10);
        assert_eq!(decide(s), (1, "memory"));
        s.memory_free_pct = None;
        assert_eq!(decide(s), (1, "unknown"));
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    #[ignore = "requires unrestricted access to host counters"]
    async fn live_host_counters() {
        let dir = tempfile::tempdir().unwrap();
        let s = measure(dir.path().to_owned()).await;
        println!("{s:?}");
        assert!(s.cpu_busy_pct.is_some_and(|v| v <= 100));
        assert!(s.memory_free_pct.is_some_and(|v| v <= 100));
        assert!(s.network_packets.is_some());
        assert!(s.disk_free_bytes.is_some());
    }
}
