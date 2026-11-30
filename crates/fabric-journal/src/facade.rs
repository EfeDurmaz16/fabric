//! The facade tokens (ADR 0027): rows of `facade_tokens`, authority state
//! beside the job history.
//!
//! Invariant: the journal holds a bearer's digest and never the bearer. A
//! token id and a digest are each unique, so a mint that repeats either
//! is refused rather than overwritten, and a revoke writes the time once:
//! a second revoke of the same token answers `false` and changes nothing.
//! The scopes are stored in a one-byte-tagged form of their own, so a
//! future scope kind is a new tag and an old row still reads.

use std::collections::BTreeSet;

use fabric_core::id::{JobId, NodeId};
use fabric_core::managed::facade::{
    Actor, FacadeOperation, FacadeTokenRecord, JobScope, ResourceScope, TokenDigest, TokenId,
};
use rusqlite::{OptionalExtension, params};

use fabric_core::managed::{OperationKey, StoredResult};

use crate::project::{get_u64, sql_u64};
use crate::{Answer, CommitError, Journal};

/// `JobScope::AnyOwned` and `ResourceScope::Any`: one byte.
const TAG_ANY: u8 = 0;
/// `JobScope::Jobs` and `ResourceScope::Nodes`: the tag, then the ids back to back.
const TAG_LIST: u8 = 1;

fn encode_jobs(scope: &JobScope) -> Vec<u8> {
    match scope {
        JobScope::AnyOwned => vec![TAG_ANY],
        JobScope::Jobs(jobs) => {
            let mut out = Vec::with_capacity(1 + jobs.len() * 16);
            out.push(TAG_LIST);
            for job in jobs {
                out.extend_from_slice(&job.to_bytes());
            }
            out
        }
    }
}

fn encode_resources(scope: &ResourceScope) -> Vec<u8> {
    match scope {
        ResourceScope::Any => vec![TAG_ANY],
        ResourceScope::Nodes(nodes) => {
            let mut out = Vec::with_capacity(1 + nodes.len() * 32);
            out.push(TAG_LIST);
            for node in nodes {
                out.extend_from_slice(&node.to_bytes());
            }
            out
        }
    }
}

fn corrupt(reason: &str) -> CommitError {
    CommitError::Corrupt {
        job: None,
        reason: format!("facade_tokens: {reason}"),
    }
}

fn decode_jobs(bytes: &[u8]) -> Result<JobScope, CommitError> {
    match bytes.split_first() {
        Some((&TAG_ANY, [])) => Ok(JobScope::AnyOwned),
        Some((&TAG_LIST, rest)) if rest.len().is_multiple_of(16) => Ok(JobScope::Jobs(
            rest.chunks_exact(16)
                .map(|chunk| {
                    let mut id = [0u8; 16];
                    id.copy_from_slice(chunk);
                    JobId::from_bytes(id)
                })
                .collect(),
        )),
        _ => Err(corrupt("jobs scope")),
    }
}

fn decode_resources(bytes: &[u8]) -> Result<ResourceScope, CommitError> {
    match bytes.split_first() {
        Some((&TAG_ANY, [])) => Ok(ResourceScope::Any),
        Some((&TAG_LIST, rest)) if rest.len().is_multiple_of(32) => Ok(ResourceScope::Nodes(
            rest.chunks_exact(32)
                .map(|chunk| {
                    let mut id = [0u8; 32];
                    id.copy_from_slice(chunk);
                    NodeId::from_bytes(id)
                })
                .collect(),
        )),
        _ => Err(corrupt("resources scope")),
    }
}

// A new reader accepts legacy rows. An old reader refuses the new outer tag,
// so even a binary downgrade cannot discard the grant and widen the token.
const TAG_OPERATIONS: u8 = 2;

fn encode_grant(record: &FacadeTokenRecord) -> Vec<u8> {
    let jobs = encode_jobs(&record.jobs);
    let Some(operations) = &record.operations else {
        return jobs;
    };
    let mask = operations.iter().fold(0u8, |mask, op| mask | *op as u8);
    let mut grant = Vec::with_capacity(jobs.len() + 2);
    grant.extend([TAG_OPERATIONS, mask]);
    grant.extend(jobs);
    grant
}

fn decode_grant(
    bytes: &[u8],
) -> Result<(JobScope, Option<BTreeSet<FacadeOperation>>), CommitError> {
    let [TAG_OPERATIONS, mask, rest @ ..] = bytes else {
        return Ok((decode_jobs(bytes)?, None));
    };
    let mut remaining = *mask;
    let mut operations = BTreeSet::new();
    for op in FacadeOperation::ALL {
        if remaining & op as u8 != 0 {
            operations.insert(op);
            remaining &= !(op as u8);
        }
    }
    if remaining != 0 {
        return Err(corrupt("operation scope"));
    }
    Ok((decode_jobs(rest)?, Some(operations)))
}

impl Journal {
    /// Stores a minted token. Refuses a token id or a digest the table
    /// already holds, as `CommitError::Domain` would a used key: nothing
    /// is overwritten.
    pub fn token_mint(&mut self, record: &FacadeTokenRecord) -> Result<(), CommitError> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let known: Option<i64> = tx
            .query_row(
                "SELECT 1 FROM facade_tokens WHERE token_id = ?1 OR digest = ?2",
                params![record.id.to_bytes(), record.digest.to_bytes()],
                |r| r.get(0),
            )
            .optional()?;
        if known.is_some() {
            return Err(CommitError::Encode(format!(
                "facade token {} or its digest is already minted",
                record.id
            )));
        }
        tx.execute(
            "INSERT INTO facade_tokens (token_id, digest, actor, jobs, resources, minted_ms, expires_ms, revoked_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                record.id.to_bytes(),
                record.digest.to_bytes(),
                record.actor.as_str(),
                encode_grant(record),
                encode_resources(&record.resources),
                sql_u64(record.minted_ms)?,
                sql_u64(record.expires_ms)?,
                record.revoked_ms.map(sql_u64).transpose()?,
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// The token whose bearer has this digest, if any.
    pub fn token_by_digest(
        &self,
        digest: &TokenDigest,
    ) -> Result<Option<FacadeTokenRecord>, CommitError> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT token_id, actor, jobs, resources, minted_ms, expires_ms, revoked_ms
             FROM facade_tokens WHERE digest = ?1",
        )?;
        let row = stmt
            .query_row(params![digest.to_bytes()], |r| {
                Ok((
                    r.get::<_, Vec<u8>>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Vec<u8>>(2)?,
                    r.get::<_, Vec<u8>>(3)?,
                    get_u64(r, 4)?,
                    get_u64(r, 5)?,
                    r.get::<_, Option<i64>>(6)?,
                ))
            })
            .optional()?;
        let Some((id, actor, jobs, resources, minted_ms, expires_ms, revoked)) = row else {
            return Ok(None);
        };
        let id: [u8; 16] = id.try_into().map_err(|_| corrupt("token_id"))?;
        let revoked_ms = revoked
            .map(|ms| u64::try_from(ms).map_err(|_| corrupt("revoked_ms")))
            .transpose()?;
        let (jobs, operations) = decode_grant(&jobs)?;
        Ok(Some(FacadeTokenRecord {
            id: TokenId::from_bytes(id),
            digest: *digest,
            actor: Actor::parse(&actor).map_err(|_| corrupt("actor"))?,
            jobs,
            operations,
            resources: decode_resources(&resources)?,
            minted_ms,
            expires_ms,
            revoked_ms,
        }))
    }

    /// Revokes a token at `at_ms`: `true` when it was live, `false` when
    /// the id is unknown or already revoked, which changes nothing.
    pub fn token_revoke(&mut self, id: TokenId, at_ms: u64) -> Result<bool, CommitError> {
        let changed = self.conn.execute(
            "UPDATE facade_tokens SET revoked_ms = ?2 WHERE token_id = ?1 AND revoked_ms IS NULL",
            params![id.to_bytes(), sql_u64(at_ms)?],
        )?;
        Ok(changed == 1)
    }
}

/// What the journal knows of a key a client's request was made under.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyedRequest {
    /// No request was recorded under the key.
    New,
    /// The same request was.
    Same,
    /// Another request was.
    Other,
}

impl Journal {
    /// Whether `key` holds the request whose digest is `digest`. A command
    /// whose body the authority derives from the job's state (a checkpoint
    /// names the live attempt, a continue its task) is deduplicated by the
    /// caller's request, not by the derived body, which a retry after the
    /// job moved would derive anew (ADR 0027: same key, same request).
    pub fn keyed_request(
        &self,
        key: &OperationKey,
        digest: &[u8; 32],
    ) -> Result<KeyedRequest, CommitError> {
        crate::checkpoint_consumer::refuse_reserved_key(&self.conn, key)?;
        crate::review_approval::refuse_approval_key(&self.conn, key)?;
        let stored = self
            .conn
            .query_row(
                "SELECT request_digest FROM request_keys WHERE op_key = ?1",
                [key.as_str()],
                |r| r.get::<_, [u8; 32]>(0),
            )
            .optional()?;
        Ok(match stored {
            None => KeyedRequest::New,
            Some(stored) if stored == *digest => KeyedRequest::Same,
            Some(_) => KeyedRequest::Other,
        })
    }

    /// Records the request `key` was first used for; recorded before the
    /// command's commit, so a crash between the two leaves the key bound
    /// to the request, and a retry of it is answered by what then commits.
    pub fn record_request(
        &mut self,
        key: &OperationKey,
        digest: &[u8; 32],
    ) -> Result<(), CommitError> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        crate::checkpoint_consumer::refuse_reserved_key(&tx, key)?;
        crate::review_approval::refuse_approval_key(&tx, key)?;
        tx.execute(
            "INSERT INTO request_keys (op_key, request_digest) VALUES (?1, ?2)
             ON CONFLICT (op_key) DO NOTHING",
            params![key.as_str(), digest],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// The answer stored under `key`, as a replay; `None` when no command
    /// was stored under it.
    pub fn stored_answer(&self, key: &OperationKey) -> Result<Option<Answer>, CommitError> {
        let Some(bytes) = self
            .conn
            .query_row(
                "SELECT result FROM operations WHERE op_key = ?1",
                [key.as_str()],
                |r| r.get::<_, Vec<u8>>(0),
            )
            .optional()?
        else {
            return Ok(None);
        };
        let result = StoredResult::decode(&bytes).map_err(|e| CommitError::Corrupt {
            job: None,
            reason: format!("the answer under {key}: {e}"),
        })?;
        Ok(Some(Answer {
            result,
            bytes,
            replayed: true,
        }))
    }
}

#[cfg(test)]
mod tests {
    use fabric_core::managed::facade::token_digest;

    use super::*;

    fn journal() -> (tempfile::TempDir, Journal) {
        let dir = tempfile::tempdir().unwrap();
        let journal = Journal::create(
            &dir.path().join(crate::FILE_NAME),
            NodeId::from_bytes([9; 32]),
            1,
        )
        .unwrap();
        (dir, journal)
    }

    fn record(id: u8, bearer: u8) -> FacadeTokenRecord {
        FacadeTokenRecord {
            id: TokenId::from_bytes([id; 16]),
            digest: token_digest(&[bearer; 32]),
            actor: Actor::parse("ci-bot").unwrap(),
            operations: None,
            jobs: JobScope::Jobs(vec![JobId::from_bytes([1; 16]), JobId::from_bytes([2; 16])]),
            resources: ResourceScope::Nodes(vec![NodeId::from_bytes([3; 32])]),
            minted_ms: 100,
            expires_ms: 1_000,
            revoked_ms: None,
        }
    }

    #[test]
    fn new_grants_roundtrip_without_downgrade_and_unknown_operation_bits_fail_closed() {
        let (_dir, mut journal) = journal();
        let mut grant = record(3, 5);
        grant.operations = Some(FacadeOperation::read_only());
        journal.token_mint(&grant).unwrap();
        assert_eq!(
            journal.token_by_digest(&grant.digest).unwrap(),
            Some(grant.clone())
        );
        let bytes = encode_grant(&grant);
        assert!(
            decode_jobs(&bytes).is_err(),
            "legacy readers refuse the new tag"
        );
        assert!(decode_grant(&[TAG_OPERATIONS, 0x80, TAG_ANY]).is_err());
        assert!(decode_grant(&[TAG_OPERATIONS, 3]).is_err());
        assert!(decode_grant(&[TAG_OPERATIONS, 3, TAG_ANY, 0]).is_err());
        assert_eq!(
            decode_grant(&[TAG_OPERATIONS, 0, TAG_ANY]).unwrap(),
            (JobScope::AnyOwned, Some(BTreeSet::new()))
        );
        assert_eq!(
            decode_grant(&[TAG_ANY]).unwrap(),
            (JobScope::AnyOwned, None)
        );
    }

    /// A minted token reads back whole by its digest, a repeated id or
    /// digest is refused, a revoke writes once, and a journal reopened
    /// still holds the rows: they are state, not history.
    #[test]
    fn tokens_are_minted_once_read_by_digest_and_revoked_once() {
        let (dir, mut journal) = journal();
        let first = record(1, 7);
        journal.token_mint(&first).unwrap();
        assert_eq!(
            journal.token_by_digest(&first.digest).unwrap(),
            Some(first.clone())
        );
        assert_eq!(
            journal.token_by_digest(&token_digest(&[8; 32])).unwrap(),
            None
        );
        assert!(journal.token_mint(&record(1, 8)).is_err(), "the id is used");
        assert!(
            journal.token_mint(&record(2, 7)).is_err(),
            "the digest is used"
        );
        let any = FacadeTokenRecord {
            jobs: JobScope::AnyOwned,
            resources: ResourceScope::Any,
            ..record(2, 8)
        };
        journal.token_mint(&any).unwrap();
        assert_eq!(
            journal.token_by_digest(&any.digest).unwrap(),
            Some(any.clone())
        );

        assert!(journal.token_revoke(first.id, 500).unwrap());
        assert!(
            !journal.token_revoke(first.id, 600).unwrap(),
            "revoked once"
        );
        assert!(
            !journal
                .token_revoke(TokenId::from_bytes([5; 16]), 600)
                .unwrap()
        );
        let revoked = journal.token_by_digest(&first.digest).unwrap().unwrap();
        assert_eq!(revoked.revoked_ms, Some(500));

        drop(journal);
        let reopened = Journal::open(&dir.path().join(crate::FILE_NAME)).unwrap();
        assert_eq!(
            reopened
                .token_by_digest(&first.digest)
                .unwrap()
                .unwrap()
                .revoked_ms,
            Some(500)
        );
        reopened.verify().unwrap();
    }
}
