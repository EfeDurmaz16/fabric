//! Bounded observations from committed projections. No auxiliary cache.
use fabric_core::harness::HarnessKind;
use fabric_core::id::NodeId;
use fabric_core::managed::launch::{DIRECT_CODEX_MODEL, direct_fleet_key};
use fabric_core::managed::{Intent, ResourceRef, StoredPart};

use crate::{CommitError, Journal};

impl Journal {
    /// Successful first attempts, newest grants first, as (steady, primary) milliseconds.
    /// Steady duration begins at grant to exclude waiting behind other local work.
    /// Primary duration includes queueing and provisioning from job creation.
    /// Consider the newest 128 attempts and take at most 16 observations per lane.
    pub fn direct_history(
        &self,
        model: &str,
        primary: NodeId,
        steady: &[NodeId],
    ) -> Result<(Vec<u64>, Vec<u64>), CommitError> {
        let mut statement=self.conn.prepare_cached(
            "WITH recent AS MATERIALIZED (
               SELECT rowid AS n, task_id, job_id, resource, generation, status, granted_ms, ended_ms
               FROM attempts ORDER BY rowid DESC LIMIT 128
             )
             SELECT o.op_key, j.intent, a.resource, a.granted_ms, a.ended_ms, j.created_ms
             FROM recent a JOIN jobs j ON j.job_id=a.job_id
             JOIN operations o ON o.job_id=j.job_id AND o.kind='create_job' AND o.accepted_rev=1
             WHERE a.status='succeeded' AND a.generation=1 AND j.generation=1
               AND j.primary_task=a.task_id AND a.ended_ms IS NOT NULL
             ORDER BY a.n DESC"
        )?;
        let mut rows = statement.query([])?;
        let (mut local, mut cloud) = (Vec::new(), Vec::new());
        while let Some(row) = rows.next()? {
            if !direct_fleet_key(&row.get::<_, String>(0)?) {
                continue;
            }
            let Ok(intent) = Intent::from_stored(&row.get::<_, Vec<u8>>(1)?) else {
                continue;
            };
            if intent.harness != HarnessKind::Codex
                || intent
                    .acceptance
                    .first()
                    .and_then(|s| s.strip_prefix(DIRECT_CODEX_MODEL))
                    != Some(model)
            {
                continue;
            }
            let Ok(ResourceRef::Node { node }) =
                ResourceRef::from_stored(&row.get::<_, Vec<u8>>(2)?)
            else {
                continue;
            };
            let (lane, start) = if node == primary {
                (&mut cloud, 5)
            } else if steady.contains(&node) {
                (&mut local, 3)
            } else {
                continue;
            };
            let end = crate::get_u64(row, 4)?;
            if lane.len() < 16
                && let Some(ms @ 1..=86_400_000) = end.checked_sub(crate::get_u64(row, start)?)
            {
                lane.push(ms);
            }
        }
        Ok((local, cloud))
    }
}
