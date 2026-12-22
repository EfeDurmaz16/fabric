//! Choose one bounded timer per approved create. No policy can grant a lease.
use super::{Authority, AuthorityError, AutomaticPlacement, PlacementDecision, Pool};
use fabric_core::managed::launch::{AutoPolicy, DIRECT_CODEX_MODEL};
use std::time::Duration;

const COST_FLOOR: Duration = Duration::from_secs(10);

fn balance(steady: Vec<u64>, cloud: &[u64], fallback: Duration) -> Duration {
    // Require cloud to beat local execution plus a quarter-slot queue.
    // Otherwise give a recently occupied slot one full job to drain.
    let mut durations = steady.clone();
    let local: Vec<_> = steady
        .into_iter()
        .map(|ms| ms.saturating_add(ms / 4))
        .collect();
    AutoPolicy::Balance
        .reserve_ms(cloud, &local, None)
        .map_or(fallback, |ms| {
            if ms == 0 {
                return Duration::ZERO;
            }
            let n = durations.len();
            let typical = *durations.select_nth_unstable(n / 2).1;
            Duration::from_millis(typical.saturating_add(ms)).min(COST_FLOOR)
        })
}

pub(super) async fn grace(
    authority: &Authority,
    pool: &Pool,
    auto: Option<AutomaticPlacement>,
    model: Option<&String>,
    decision: &PlacementDecision,
) -> Result<Duration, AuthorityError> {
    let fallback = pool.steady_wait();
    let Some(auto) = auto else {
        return Ok(fallback);
    };
    match auto.policy {
        None => Ok(fallback),
        Some(AutoPolicy::Cost) => Ok(fallback.max(COST_FLOOR)),
        Some(AutoPolicy::Performance) => Ok(Duration::ZERO),
        Some(AutoPolicy::Balance) => {
            let Some(model) = model.and_then(|m| m.strip_prefix(DIRECT_CODEX_MODEL)) else {
                return Ok(fallback);
            };
            let model = model.to_owned();
            let nodes: Vec<_> = decision
                .candidates
                .iter()
                .map(|c| c.node)
                .filter(|&n| !pool.contains(n))
                .collect();
            let (steady, cloud) = authority
                .read_journal(move |journal| {
                    let Some(journal) = journal else {
                        return Ok((Vec::new(), Vec::new()));
                    };
                    Ok(journal.direct_history(&model, auto.primary, &nodes)?)
                })
                .await?;
            let counts = (steady.len(), cloud.len());
            let grace = balance(steady, &cloud, fallback);
            tracing::info!(steady_samples=counts.0,cloud_samples=counts.1,wait_ms=?grace.as_millis(),"automatic balance decision");
            Ok(grace)
        }
    }
}

#[test]
fn balance_waits_only_when_steady_is_competitive() {
    let fallback = Duration::from_secs(3);
    assert_eq!(balance(vec![1000; 3], &[100; 2], fallback), fallback);
    assert_eq!(
        balance(vec![1000; 3], &[100, 200, 99999], fallback),
        Duration::ZERO
    );
    assert_eq!(
        balance(vec![1000; 3], &[2000; 3], fallback),
        Duration::from_millis(1750)
    );
    assert_eq!(
        balance(vec![1000; 3], &[1_000_000; 3], fallback),
        COST_FLOOR
    );
}
