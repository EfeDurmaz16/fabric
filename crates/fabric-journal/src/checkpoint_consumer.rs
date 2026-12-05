//! Durable reservations and admissions for a single downstream checkpoint consumer.

use fabric_core::id::{JobId, SnapshotId};
use fabric_core::managed::{
    AcceptedCheckpointPair, AttemptId, AttemptStatus, Command, DomainError, Envelope, Generation,
    GrantToken, Intent, JobPolicy, ManagedEvent, NewIds, OperationId, OperationKey, RequestDigest,
    SourceBinding, StoredResult, request_digest,
};
use fabric_core::managed::{CheckpointPairError, ManagedState};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

use crate::{Answer, CommitError, Journal, load_state, provider, write_accepted};

/// The immutable definition the owner reserves before selecting child results.
#[derive(Debug, Clone)]
pub struct CheckpointConsumerPlan {
    /// Two distinct child jobs, in either order.
    pub children: [JobId; 2],
    /// The starting snapshot shared by both child lineages.
    pub base: SnapshotId,
    /// What the downstream job will do.
    pub intent: Intent,
    /// The downstream job's execution policy.
    pub policy: JobPolicy,
}

/// An exact child attempt and its acknowledged result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CheckpointSelection {
    /// The expected grant, including its generation.
    pub token: GrantToken,
    /// The specific acknowledged output to consume.
    pub result: SnapshotId,
}

impl From<AcceptedCheckpointPair> for CheckpointSelection {
    fn from(pair: AcceptedCheckpointPair) -> Self {
        Self {
            token: pair.token(),
            result: pair.result(),
        }
    }
}

/// Either return the durable answer or prepare these inputs for admission.
#[derive(Debug)]
pub enum CheckpointConsumerState {
    /// An exact retry for which a job already exists.
    Admitted(Answer),
    /// The authority's current eligible pairs, ordered by child job ID.
    Prepare([AcceptedCheckpointPair; 2]),
}

impl CheckpointConsumerPlan {
    fn create(&self, key: &OperationKey, snapshot: SnapshotId) -> Envelope<Command> {
        Envelope {
            key: key.clone(),
            job: None,
            expected: None,
            body: Command::CreateJob {
                intent: self.intent.clone(),
                source: SourceBinding::Snapshot { snapshot },
                policy: self.policy.clone(),
            },
        }
    }

    fn commitment(&self, key: &OperationKey) -> Result<[u8; 32], CommitError> {
        // The real source is assembled after reservation. Using the base in
        // this envelope binds the intent and policy with the existing codec.
        request_digest(&self.create(key, self.base))
            .map(RequestDigest::to_bytes)
            .map_err(|e| CommitError::Encode(e.to_string()))
    }

    fn children(&self) -> [JobId; 2] {
        let mut children = self.children;
        children.sort_unstable();
        children
    }
}

fn conflict(key: &OperationKey) -> CommitError {
    DomainError::OperationConflict { key: key.clone() }.into()
}

type StoredPlan = ([u8; 16], [u8; 16], [u8; 32], [u8; 32]);

fn reservation(conn: &Connection, key: &OperationKey) -> Result<Option<StoredPlan>, CommitError> {
    Ok(conn
        .query_row(
            "SELECT child_a, child_b, base, intent FROM checkpoint_consumer_plans WHERE op_key = ?1",
            [key.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?)
}

pub(crate) fn refuse_reserved_key(
    conn: &Connection,
    key: &OperationKey,
) -> Result<(), CommitError> {
    if reservation(conn, key)?.is_some() {
        return Err(conflict(key));
    }
    Ok(())
}

fn plan_row(plan: &CheckpointConsumerPlan, key: &OperationKey) -> Result<StoredPlan, CommitError> {
    let [a, b] = plan.children();
    if a == b {
        return Err(DomainError::BadEnvelope.into());
    }
    Ok((
        a.to_bytes(),
        b.to_bytes(),
        plan.base.to_bytes(),
        plan.commitment(key)?,
    ))
}

fn check_plan(
    conn: &Connection,
    key: &OperationKey,
    plan: &CheckpointConsumerPlan,
) -> Result<(), CommitError> {
    let stored = reservation(conn, key)?
        .ok_or_else(|| CommitError::ConsumerUnreserved { key: key.clone() })?;
    if stored != plan_row(plan, key)? {
        return Err(conflict(key));
    }
    Ok(())
}

/// The immutable inputs and prepared source bound to an admitted consumer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CheckpointConsumerProvenance {
    /// The base snapshot shared by both child lineages.
    pub base: SnapshotId,
    /// The assembled snapshot used to create the consumer.
    pub source: SnapshotId,
    /// The original selections, ordered by child job ID.
    pub inputs: [CheckpointSelection; 2],
}

fn ordered(mut selections: [CheckpointSelection; 2]) -> [CheckpointSelection; 2] {
    selections.sort_unstable_by_key(|selection| selection.token.job);
    selections
}

fn encode_selections(selections: [CheckpointSelection; 2]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(144);
    for selection in selections {
        bytes.extend_from_slice(&selection.token.job.to_bytes());
        bytes.extend_from_slice(&selection.token.attempt.to_bytes());
        bytes.extend_from_slice(&selection.token.generation.get().to_be_bytes());
        bytes.extend_from_slice(&selection.result.to_bytes());
    }
    bytes
}

fn decode_selections(bytes: &[u8], jobs: [[u8; 16]; 2]) -> Option<[CheckpointSelection; 2]> {
    let (records, rest) = bytes.as_chunks::<72>();
    let [first, second] = records else {
        return None;
    };
    if !rest.is_empty() || jobs[0] >= jobs[1] {
        return None;
    }
    let decode = |record: &[u8; 72], job| {
        let stored = record[..16].try_into().ok()?;
        if stored != job {
            return None;
        }
        let generation = u64::from_be_bytes(record[32..40].try_into().ok()?);
        // Journal generations are positive SQLite integers.
        i64::try_from(generation).ok()?;
        Some(CheckpointSelection {
            token: GrantToken {
                job: JobId::from_bytes(stored),
                attempt: AttemptId::from_bytes(record[16..32].try_into().ok()?),
                generation: Generation::new(generation)?,
            },
            result: SnapshotId::from_bytes(record[40..].try_into().ok()?),
        })
    };
    Some([decode(first, jobs[0])?, decode(second, jobs[1])?])
}

fn validate(
    conn: &Connection,
    key: &OperationKey,
    plan: &CheckpointConsumerPlan,
    selections: [CheckpointSelection; 2],
) -> Result<[AcceptedCheckpointPair; 2], CommitError> {
    let [a, b] = selections;
    if [a.token.job, b.token.job] != plan.children() {
        return Err(conflict(key));
    }
    Ok([
        eligible_checkpoint_pair(
            conn,
            a,
            plan.base,
            ManagedState::accepted_recovered_checkpoint_pair,
        )?,
        eligible_checkpoint_pair(
            conn,
            b,
            plan.base,
            ManagedState::accepted_recovered_checkpoint_pair,
        )?,
    ])
}

pub(crate) fn current_checkpoint_pair(
    conn: &Connection,
    input: CheckpointSelection,
    base: SnapshotId,
) -> Result<AcceptedCheckpointPair, CommitError> {
    eligible_checkpoint_pair(conn, input, base, ManagedState::accepted_checkpoint_pair)
}

type VerifyCheckpoint = fn(
    &ManagedState,
    GrantToken,
    SnapshotId,
    SnapshotId,
) -> Result<AcceptedCheckpointPair, CheckpointPairError>;

fn eligible_checkpoint_pair(
    conn: &Connection,
    CheckpointSelection { token, result }: CheckpointSelection,
    base: SnapshotId,
    verify: VerifyCheckpoint,
) -> Result<AcceptedCheckpointPair, CommitError> {
    let refuse = |reason| CommitError::ConsumerInput {
        job: token.job,
        reason,
    };
    let state = load_state(conn, token.job)?.ok_or_else(|| refuse("unknown child"))?;
    if state.job.generation != token.generation
        || !state.attempt(token.attempt).is_some_and(|attempt| {
            attempt.task == state.job.primary && attempt.status == AttemptStatus::Succeeded
        })
    {
        return Err(refuse(
            "the selection is not the current successful primary attempt",
        ));
    }
    verify(&state, token, base, result)
        .map_err(|_| refuse("the promised base and acknowledged result do not match the grant"))
}

impl Journal {
    /// Read the original input binding of an admitted consumer by its job ID.
    /// A later attempt on a child cannot change this historical record.
    pub fn checkpoint_consumer_provenance(
        &self,
        job: JobId,
    ) -> Result<Option<CheckpointConsumerProvenance>, CommitError> {
        let corrupt = || CommitError::Corrupt {
            job: Some(job),
            reason: "invalid checkpoint consumer provenance".to_owned(),
        };
        let mut stmt = self.conn.prepare_cached(
            "SELECT p.op_key, a.operation_id, a.selections, a.snapshot, p.base, p.child_a, p.child_b
             FROM operations o JOIN checkpoint_consumer_admissions a USING (op_key)
             JOIN checkpoint_consumer_plans p USING (op_key)
             WHERE o.job_id = ?1 LIMIT 2",
        )?;
        let mut rows = stmt.query_map([job.to_bytes()], |row| {
            Ok((
                row.get::<_, String>(0)?,
                OperationId::from_bytes(row.get(1)?),
                row.get::<_, Vec<u8>>(2)?,
                SnapshotId::from_bytes(row.get(3)?),
                SnapshotId::from_bytes(row.get(4)?),
                [row.get(5)?, row.get(6)?],
            ))
        })?;
        let Some(row) = rows.next() else {
            return Ok(None);
        };
        let (key, operation, selections, source, base, jobs) = row?;
        if rows.next().transpose()?.is_some() {
            return Err(corrupt());
        }
        let inputs = decode_selections(&selections, jobs).ok_or_else(corrupt)?;
        let key = OperationKey::parse(&key).map_err(|_| corrupt())?;
        if !matches!(
            bound_answer(self, &key, operation, source)?.result,
            StoredResult::Accepted(accepted) if accepted.job == job
        ) {
            return Err(corrupt());
        }
        Ok(Some(CheckpointConsumerProvenance {
            base,
            source,
            inputs,
        }))
    }

    /// Read the exact acknowledged result of the current successful primary attempt.
    pub fn current_checkpoint_pair(
        &self,
        input: CheckpointSelection,
        base: SnapshotId,
    ) -> Result<AcceptedCheckpointPair, CommitError> {
        current_checkpoint_pair(&self.conn, input, base)
    }
}

type Binding = (OperationId, Vec<u8>, SnapshotId);

fn binding(conn: &Connection, key: &OperationKey) -> Result<Option<Binding>, CommitError> {
    Ok(conn
        .query_row(
            "SELECT operation_id, selections, snapshot FROM checkpoint_consumer_admissions WHERE op_key = ?1",
            [key.as_str()],
            |r| Ok((OperationId::from_bytes(r.get(0)?), r.get(1)?, SnapshotId::from_bytes(r.get(2)?))),
        )
        .optional()?)
}

fn bound_answer(
    journal: &Journal,
    key: &OperationKey,
    operation: OperationId,
    snapshot: SnapshotId,
) -> Result<Answer, CommitError> {
    let corrupt = || CommitError::Corrupt {
        job: None,
        reason: format!("checkpoint consumer {key} has no matching create answer"),
    };
    let answer = journal.stored_answer(key)?.ok_or_else(corrupt)?;
    let StoredResult::Accepted(accepted) = &answer.result else {
        return Err(corrupt());
    };
    if accepted.operation != operation
        || !accepted.events.iter().any(|event| matches!(
            event,
            ManagedEvent::JobCreated { job, source: SourceBinding::Snapshot { snapshot: source }, .. }
                if *job == accepted.job && *source == snapshot
        ))
    {
        return Err(corrupt());
    }
    Ok(answer)
}

pub(crate) fn verify_bindings(journal: &Journal) -> Result<(), CommitError> {
    let mut stmt = journal.conn.prepare(
        "SELECT p.op_key, a.operation_id, a.selections, a.snapshot, p.child_a, p.child_b
         FROM checkpoint_consumer_plans p JOIN checkpoint_consumer_admissions a USING (op_key)",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            OperationId::from_bytes(r.get(1)?),
            r.get::<_, Vec<u8>>(2)?,
            SnapshotId::from_bytes(r.get(3)?),
            r.get::<_, [u8; 16]>(4)?,
            r.get::<_, [u8; 16]>(5)?,
        ))
    })?;
    for row in rows {
        let (key, operation, selections, snapshot, child_a, child_b) = row?;
        let bad_binding = || CommitError::Corrupt {
            job: None,
            reason: format!("invalid checkpoint consumer binding under {key}"),
        };
        if decode_selections(&selections, [child_a, child_b]).is_none() {
            return Err(bad_binding());
        }
        let key = OperationKey::parse(&key).map_err(|_| bad_binding())?;
        bound_answer(journal, &key, operation, snapshot)?;
    }
    Ok(())
}

impl Journal {
    /// Reserve one consumer operation key. Only the original plan may reuse it.
    pub fn reserve_checkpoint_consumer(
        &mut self,
        key: &OperationKey,
        plan: &CheckpointConsumerPlan,
    ) -> Result<(), CommitError> {
        let row = plan_row(plan, key)?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        match reservation(&tx, key)? {
            Some(stored) if stored == row => return Ok(()),
            Some(_) => return Err(conflict(key)),
            None => {}
        }
        provider::refuse_provider_key(&tx, key)?;
        crate::review_approval::refuse_approval_key(&tx, key)?;
        let used = tx
            .query_row(
                "SELECT 1 FROM operations WHERE op_key = ?1
             UNION SELECT 1 FROM request_keys WHERE op_key = ?1",
                [key.as_str()],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        if used {
            return Err(conflict(key));
        }
        tx.execute(
            "INSERT INTO checkpoint_consumer_plans (op_key, child_a, child_b, base, intent)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![key.as_str(), row.0, row.1, row.2, row.3],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Check replay first, or read authority-validated pairs for source assembly.
    pub fn checkpoint_consumer(
        &self,
        key: &OperationKey,
        plan: &CheckpointConsumerPlan,
        selections: [CheckpointSelection; 2],
    ) -> Result<CheckpointConsumerState, CommitError> {
        check_plan(&self.conn, key, plan)?;
        let selections = ordered(selections);
        if let Some((operation, stored, snapshot)) = binding(&self.conn, key)? {
            if stored != encode_selections(selections) {
                return Err(conflict(key));
            }
            return bound_answer(self, key, operation, snapshot)
                .map(CheckpointConsumerState::Admitted);
        }
        validate(&self.conn, key, plan, selections).map(CheckpointConsumerState::Prepare)
    }

    /// Commit a source assembled by the trusted journal owner from these exact pairs.
    ///
    /// The owner must stage, capture and publish the source from the pairs
    /// returned by preflight. Source assembly is outside the journal transaction.
    /// This is an internal owner contract and must never accept a caller-provided
    /// snapshot ID. In the transaction, the pairs are checked against live state
    /// again and the accepted create, pending placement and replay binding commit
    /// together.
    pub fn admit_checkpoint_consumer(
        &mut self,
        key: &OperationKey,
        plan: &CheckpointConsumerPlan,
        mut pairs: [AcceptedCheckpointPair; 2],
        snapshot: SnapshotId,
        ids: NewIds,
    ) -> Result<Answer, CommitError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        check_plan(&tx, key, plan)?;
        pairs.sort_unstable_by_key(|pair| pair.token().job);
        let selections = pairs.map(CheckpointSelection::from);
        let encoded = encode_selections(selections);
        if let Some((operation, stored, bound_snapshot)) = binding(&tx, key)? {
            if stored != encoded {
                return Err(conflict(key));
            }
            drop(tx);
            return bound_answer(self, key, operation, bound_snapshot);
        }
        if validate(&tx, key, plan, selections)? != pairs {
            return Err(conflict(key));
        }
        let envelope = plan.create(key, snapshot);
        let digest = request_digest(&envelope).map_err(|e| CommitError::Encode(e.to_string()))?;
        let transition = provider::accept(&tx, None, &envelope, &ids)??;
        let (result, bytes) = write_accepted(&tx, &envelope, &ids, digest, None, &transition)?;
        tx.execute(
            "INSERT INTO checkpoint_consumer_admissions (op_key, operation_id, selections, snapshot)
             VALUES (?1, ?2, ?3, ?4)",
            params![key.as_str(), ids.operation.to_bytes(), encoded, snapshot.to_bytes()],
        )?;
        tx.commit()?;
        Ok(Answer {
            result,
            bytes,
            replayed: false,
        })
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use fabric_core::managed::{
        CheckpointAck, CutDigest, ExitOutcome, Observation, ResourceRef, RestartPolicy,
    };

    use crate::tests::{Fixture, NODE, accepted, envelope};

    use super::*;

    pub(crate) fn result(
        f: &mut Fixture,
        child: u8,
        plan: &CheckpointConsumerPlan,
    ) -> CheckpointSelection {
        let job = JobId::from_bytes([child; 16]);
        let key = OperationKey::parse(&format!("child-{child}")).unwrap();
        let mut ids = f.ids();
        ids.job = job;
        accepted(
            &f.journal
                .submit(&plan.create(&key, plan.base), ids)
                .unwrap(),
        );
        let task = ids.task;
        let ids = f.ids();
        accepted(
            &f.journal
                .submit(
                    &envelope(
                        &format!("start-{child}"),
                        Some(job),
                        Command::StartAttempt {
                            task,
                            resource: ResourceRef::Node { node: NODE },
                            initial_checkpoint: Some(plan.base),
                        },
                    ),
                    ids,
                )
                .unwrap(),
        );
        let token = GrantToken {
            job,
            attempt: ids.attempt,
            generation: f.journal.job(job).unwrap().unwrap().job.generation,
        };
        let result = SnapshotId::of(&[child]);
        let cut = CutDigest::from_bytes([child; 32]);
        f.journal
            .observe(
                &token,
                Some(NODE),
                &Observation::Captured {
                    attempt: token.attempt,
                    generation: token.generation,
                    snapshot: result,
                    cut,
                },
                ids.at_ms + 1,
            )
            .unwrap()
            .unwrap();
        f.journal
            .acknowledge(
                job,
                &CheckpointAck {
                    attempt: token.attempt,
                    generation: token.generation,
                    snapshot: result,
                    cut,
                    manifests: 1,
                    chunks: 1,
                    bytes: 1,
                    fetched_from: NODE,
                },
                ids.at_ms + 2,
            )
            .unwrap();
        f.journal
            .observe(
                &token,
                Some(NODE),
                &Observation::Exited {
                    attempt: token.attempt,
                    generation: token.generation,
                    outcome: ExitOutcome::Succeeded,
                },
                ids.at_ms + 3,
            )
            .unwrap()
            .unwrap();
        CheckpointSelection { token, result }
    }

    #[test]
    fn provenance_decoder_rejects_out_of_bounds_and_noncanonical_selections() {
        let jobs = [[1; 16], [2; 16]];
        let generations = [Generation::FIRST, Generation::new(i64::MAX as u64).unwrap()];
        let selections = std::array::from_fn(|i| CheckpointSelection {
            token: GrantToken {
                job: JobId::from_bytes(jobs[i]),
                attempt: AttemptId::from_bytes([3; 16]),
                generation: generations[i],
            },
            result: SnapshotId::of(&jobs[i]),
        });
        let mut bytes = encode_selections(selections);
        assert_eq!(decode_selections(&bytes, jobs), Some(selections));
        assert!(decode_selections(&bytes[..143], jobs).is_none());
        bytes.push(0);
        assert!(decode_selections(&bytes, jobs).is_none());
        bytes.pop();
        assert!(decode_selections(&bytes, [jobs[1], jobs[0]]).is_none());
        assert!(decode_selections(&bytes, [jobs[0], [3; 16]]).is_none());
        for generation in [0_u64, u64::MAX] {
            bytes[32..40].copy_from_slice(&generation.to_be_bytes());
            assert!(decode_selections(&bytes, jobs).is_none());
        }
    }

    #[test]
    fn binding_insert_failure_rolls_back_the_create_and_leaves_the_plan_reserved() {
        let mut f = Fixture::new();
        let key = OperationKey::parse("consume").unwrap();
        let plan = CheckpointConsumerPlan {
            children: [JobId::from_bytes([1; 16]), JobId::from_bytes([2; 16])],
            base: SnapshotId::of(b"start"),
            intent: Intent {
                goal: "consume both".into(),
                harness: fabric_core::harness::HarnessKind::Codex,
                acceptance: Vec::new(),
            },
            policy: JobPolicy::m2_defaults(RestartPolicy::ExplicitOnly),
        };
        let selections = [result(&mut f, 1, &plan), result(&mut f, 2, &plan)];
        f.journal.reserve_checkpoint_consumer(&key, &plan).unwrap();
        f.journal
            .conn
            .execute_batch(
                "CREATE TEMP TRIGGER refuse_admission BEFORE INSERT ON checkpoint_consumer_admissions
                    BEGIN SELECT RAISE(ABORT, 'test binding insert failure'); END;",
            )
            .unwrap();
        let CheckpointConsumerState::Prepare(pairs) = f
            .journal
            .checkpoint_consumer(&key, &plan, selections)
            .unwrap()
        else {
            panic!("unadmitted consumer has a replay");
        };
        let mut ids = f.ids();
        ids.job = JobId::from_bytes([3; 16]);
        let prepared = SnapshotId::of(b"trusted owner source id");
        let before = f.journal.verify().unwrap();
        assert!(matches!(
            f.journal
                .admit_checkpoint_consumer(&key, &plan, pairs, prepared, ids),
            Err(CommitError::Sqlite(_))
        ));
        f.reopen();
        assert_eq!(f.journal.verify().unwrap(), before);
        assert!(f.journal.job(ids.job).unwrap().is_none());
        assert!(f.journal.operation(&key).unwrap().is_none());
        assert!(matches!(
            f.journal
                .checkpoint_consumer(&key, &plan, selections)
                .unwrap(),
            CheckpointConsumerState::Prepare(_)
        ));
        let answer = f
            .journal
            .admit_checkpoint_consumer(&key, &plan, pairs, prepared, ids)
            .unwrap();
        assert_eq!(accepted(&answer).job, ids.job);
        let provenance = CheckpointConsumerProvenance {
            base: plan.base,
            source: prepared,
            inputs: selections,
        };
        let child = f.journal.job(plan.children[0]).unwrap().unwrap();
        assert_eq!(
            f.journal
                .checkpoint_consumer_provenance(child.job.id)
                .unwrap(),
            None
        );
        accepted(&f.submit(
            "retry-child",
            Some(child.job.id),
            Command::StartAttempt {
                task: child.job.primary,
                resource: ResourceRef::Node { node: NODE },
                initial_checkpoint: Some(selections[0].result),
            },
        ));
        f.reopen();
        assert_eq!(
            f.journal.checkpoint_consumer_provenance(ids.job).unwrap(),
            Some(provenance)
        );
        f.journal.verify().unwrap();
        assert_wrong_consumer_source_is_rejected(&f.journal, &key, ids.job);
    }

    fn assert_wrong_consumer_source_is_rejected(journal: &Journal, key: &OperationKey, job: JobId) {
        journal
            .conn
            .execute_batch("DROP TRIGGER checkpoint_consumer_admissions_no_update")
            .unwrap();
        journal
            .conn
            .execute(
                "UPDATE checkpoint_consumer_admissions SET snapshot = ?1 WHERE op_key = ?2",
                params![
                    SnapshotId::of(b"a substituted source").to_bytes(),
                    key.as_str()
                ],
            )
            .unwrap();
        assert!(matches!(
            journal.checkpoint_consumer_provenance(job),
            Err(CommitError::Corrupt { .. })
        ));
    }
}
