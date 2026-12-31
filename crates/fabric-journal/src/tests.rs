//! The journal's contract: idempotent commands, restart recovery,
//! tamper evidence and the file's version checks.

use std::path::{Path, PathBuf};

use fabric_core::harness::HarnessKind;
use fabric_core::id::{JobId, NodeId, SnapshotId};
use fabric_core::managed::{
    AttemptId, AttemptStatus, CheckpointAck, Command, CoveredPath, CutDigest, DomainError,
    Envelope, FenceVerdict, Generation, GrantToken, Intent, JobPolicy, ManagedEvent, NewIds,
    Observation, OperationKey, OperationMark, OperationStatus, ResourceRef, RestartPolicy,
    SourceBinding, StoredResult, TaskId, TaskState, WorkRevision,
};
use fabric_core::path::AbsPath;
use rusqlite::Connection;

use super::*;
use crate::audit::EVIDENCE_OF_JOB;

mod list;

pub(crate) const NODE: NodeId = NodeId::from_bytes([4; 32]);

/// A fresh journal in a temp directory.
pub(crate) struct Fixture {
    pub dir: tempfile::TempDir,
    pub journal: Journal,
    pub next: u8,
}

impl Fixture {
    pub(crate) fn new() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let journal = Journal::create(&dir.path().join(FILE_NAME), NODE, 1).unwrap();
        Fixture {
            dir,
            journal,
            next: 0,
        }
    }

    pub(crate) fn path(&self) -> PathBuf {
        self.dir.path().join(FILE_NAME)
    }

    pub(crate) fn reopen(&mut self) {
        self.journal = Journal::open(&self.path()).unwrap();
    }

    pub(crate) fn ids(&mut self) -> NewIds {
        self.next += 1;
        ids(self.next)
    }

    pub(crate) fn submit(&mut self, key: &str, job: Option<JobId>, body: Command) -> Answer {
        let ids = self.ids();
        self.journal.submit(&envelope(key, job, body), ids).unwrap()
    }
}

/// Deterministic ids for step `n`; the job id is the same every time.
pub(crate) fn ids(n: u8) -> NewIds {
    NewIds {
        job: JobId::from_bytes([0x01; 16]),
        task: fabric_core::managed::TaskId::from_bytes([n; 16]),
        attempt: fabric_core::managed::AttemptId::from_bytes([n; 16]),
        operation: fabric_core::managed::OperationId::from_bytes([n; 16]),
        at_ms: 1_000 + u64::from(n),
    }
}

pub(crate) fn envelope(key: &str, job: Option<JobId>, body: Command) -> Envelope<Command> {
    Envelope {
        key: OperationKey::parse(key).unwrap(),
        job,
        expected: None,
        body,
    }
}

pub(crate) fn create() -> Command {
    Command::CreateJob {
        intent: Intent {
            goal: "make the greeting louder".into(),
            harness: HarnessKind::Codex,
            acceptance: Vec::new(),
        },
        source: SourceBinding::Repository {
            path: AbsPath::parse("/src/repo").unwrap(),
        },
        policy: JobPolicy::m2_defaults(RestartPolicy::ExplicitOnly),
    }
}

pub(crate) fn start(task: fabric_core::managed::TaskId) -> Command {
    Command::StartAttempt {
        task,
        resource: ResourceRef::Node { node: NODE },
        initial_checkpoint: None,
    }
}

pub(crate) fn accepted(answer: &Answer) -> &fabric_core::managed::AcceptedOperation {
    match &answer.result {
        StoredResult::Accepted(a) => a,
        StoredResult::Rejected(e) => panic!("rejected: {e}"),
    }
}

pub(crate) fn count(path: &Path, table: &str) -> i64 {
    let conn = Connection::open(path).unwrap();
    conn.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
        .unwrap()
}

#[test]
fn a_new_journal_has_its_version_its_authority_and_nothing_else() {
    let f = Fixture::new();
    assert_eq!(f.journal.schema_version().unwrap(), SCHEMA_VERSION);
    assert_eq!(f.journal.authority().unwrap(), NODE);
    assert_eq!(
        f.journal.verify().unwrap(),
        VerifyReport {
            jobs: 0,
            events: 0,
            operations: 0
        }
    );
    assert!(matches!(
        Journal::create(&f.path(), NODE, 1),
        Err(OpenError::Exists(_))
    ));
    let mut tmp = f.path().into_os_string();
    tmp.push(".tmp");
    assert!(!Path::new(&tmp).exists());
}

/// `.cargo/config.toml` sees to this. A node keeps what is set aside for
/// each open database, whether it needs it or not.
#[test]
fn an_open_database_sets_no_pages_aside() {
    let fixture = Fixture::new();
    let options: Vec<String> = fixture
        .journal
        .conn
        .prepare("PRAGMA compile_options")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert!(
        options.iter().any(|o| o == "DEFAULT_PCACHE_INITSZ=0"),
        "{options:?}"
    );
}

#[test]
fn a_duplicate_command_gets_the_same_identity_and_bytes_before_and_after_a_restart() {
    let mut f = Fixture::new();
    let first = f.submit("create-1", None, create());
    assert!(!first.replayed);
    let job = accepted(&first).job;
    let events = count(&f.path(), "events");

    let again = f.submit("create-1", None, create());
    assert!(again.replayed);
    assert_eq!(again.bytes, first.bytes);
    assert_eq!(accepted(&again).job, job);

    f.reopen();
    let after_restart = f.submit("create-1", None, create());
    assert!(after_restart.replayed);
    assert_eq!(after_restart.bytes, first.bytes);
    assert_eq!(f.journal.jobs().unwrap(), vec![job]);
    assert_eq!(count(&f.path(), "events"), events);
    assert_eq!(count(&f.path(), "operations"), 1);

    // The same key with another command is a conflict and writes nothing.
    let other = Command::CancelJob {
        reason: "no".into(),
    };
    let ids = f.ids();
    let conflict = f
        .journal
        .submit(&envelope("create-1", Some(job), other), ids);
    assert!(matches!(
        conflict,
        Err(CommitError::Domain(DomainError::OperationConflict { .. }))
    ));
    assert_eq!(count(&f.path(), "operations"), 1);
    f.journal.verify().unwrap();
}

#[test]
fn a_refusal_is_stored_under_its_key_and_changes_no_job() {
    let mut f = Fixture::new();
    let made = f.submit("create", None, create());
    let job = accepted(&made).job;
    let primary = f.journal.job(job).unwrap().unwrap().job.primary;
    let mut wrong = envelope("start", Some(job), start(primary));
    wrong.expected = Some(WorkRevision::new(9).unwrap());
    let ids = f.ids();
    let refused = f.journal.submit(&wrong, ids).unwrap();
    assert!(matches!(
        refused.result,
        StoredResult::Rejected(DomainError::RevisionMismatch { .. })
    ));
    let ids = f.ids();
    let retry = f.journal.submit(&wrong, ids).unwrap();
    assert!(retry.replayed);
    assert_eq!(retry.bytes, refused.bytes);
    let op = f
        .journal
        .operation(&OperationKey::parse("start").unwrap())
        .unwrap()
        .unwrap();
    assert!(matches!(op.status, OperationStatus::Rejected { .. }));
    assert_eq!(op.expected_revision, WorkRevision::new(9));
    let state = f.journal.job(job).unwrap().unwrap();
    assert_eq!(state.job.revision, WorkRevision::FIRST);
    assert!(state.attempts.is_empty());
    // A command for a job the journal does not have is refused and stored too.
    let ids = f.ids();
    let unknown = f
        .journal
        .submit(
            &envelope(
                "elsewhere",
                Some(JobId::from_bytes([9; 16])),
                Command::CancelJob { reason: "x".into() },
            ),
            ids,
        )
        .unwrap();
    assert!(matches!(
        unknown.result,
        StoredResult::Rejected(DomainError::UnknownJob { .. })
    ));
    f.journal.verify().unwrap();
}

#[test]
fn a_restart_keeps_identity_and_progress_and_makes_a_dispatch_unknown() {
    let mut f = Fixture::new();
    let job = accepted(&f.submit("create", None, create())).job;
    let primary = f.journal.job(job).unwrap().unwrap().job.primary;
    let grant = accepted(&f.submit("start-1", Some(job), start(primary))).operation;
    f.journal
        .mark_authority(job, grant, OperationMark::Dispatched, 2_000)
        .unwrap();
    let before = f.journal.job(job).unwrap().unwrap();

    f.reopen();
    f.journal.verify().unwrap();
    assert_eq!(f.journal.job(job).unwrap().unwrap(), before);
    let recovery = f.journal.recover(3_000, |_| Liveness::CannotTell).unwrap();
    assert_eq!(recovery.unknown, vec![(job, grant)]);
    assert!(
        recovery.to_dispatch.is_empty(),
        "a dispatched grant was offered again"
    );
    let after = f.journal.job(job).unwrap().unwrap();
    assert_eq!(after.job.id, before.job.id);
    assert_eq!(after.job.primary, before.job.primary);
    assert_eq!(after.attempts[0].id, before.attempts[0].id);
    assert_eq!(after.attempts[0].status, AttemptStatus::Granted);
    assert_eq!(
        after.operation(grant).unwrap().status,
        OperationStatus::Unknown
    );
    assert_eq!(after.job.revision.get(), before.job.revision.get() + 1);

    // The unknown grant may still run: no replacement.
    let refused = f.submit("start-2", Some(job), start(primary));
    assert!(matches!(
        refused.result,
        StoredResult::Rejected(DomainError::AttemptStillLive { .. })
    ));
    // A second recovery changes nothing more; the explicit grant stood in
    // for the create's initial placement, so no effect waits.
    let again = f.journal.recover(4_000, |_| Liveness::CannotTell).unwrap();
    assert_eq!(again, Recovery::default());
    // The executor's late report settles it.
    let attempt = after.attempts[0].clone();
    f.journal
        .observe_authority(
            job,
            &Observation::Started {
                attempt: attempt.id,
                generation: attempt.generation,
            },
            5_000,
        )
        .unwrap();
    let settled = f.journal.job(job).unwrap().unwrap();
    assert_eq!(
        settled.operation(grant).unwrap().status,
        OperationStatus::Succeeded
    );
    f.journal.verify().unwrap();
}

#[test]
fn recovery_offers_an_accepted_grant_once_and_acts_only_on_a_verified_probe() {
    let mut f = Fixture::new();
    let job = accepted(&f.submit("create", None, create())).job;
    let primary = f.journal.job(job).unwrap().unwrap().job.primary;
    let grant = accepted(&f.submit("start-1", Some(job), start(primary))).operation;
    f.reopen();
    let recovery = f.journal.recover(2_000, |_| Liveness::CannotTell).unwrap();
    assert_eq!(recovery.to_dispatch, vec![(job, grant)]);
    f.journal
        .mark_authority(job, grant, OperationMark::Dispatched, 2_001)
        .unwrap();
    assert!(matches!(
        f.journal.mark_authority(job, grant, OperationMark::Dispatched, 2_002),
        Ok(t) if t.events.is_empty()
    ));

    // The group is verified gone: lost, the task stays open, no new grant.
    f.reopen();
    let recovery = f.journal.recover(3_000, |_| Liveness::Gone).unwrap();
    let state = f.journal.job(job).unwrap().unwrap();
    assert_eq!(recovery.lost, vec![(job, state.attempts[0].id)]);
    assert_eq!(state.attempts[0].status, AttemptStatus::Lost);
    assert_eq!(state.task(primary).unwrap().state, TaskState::Open);
    assert_eq!(state.attempts.len(), 1);

    // Only an explicit command grants again, at the next generation.
    let second = f.submit("start-2", Some(job), start(primary));
    accepted(&second);
    let state = f.journal.job(job).unwrap().unwrap();
    assert_eq!(state.attempts[1].generation, Generation::new(2).unwrap());
    // A report from the lost attempt is recorded as stale and changes nothing.
    let old = state.attempts[0].clone();
    let t = f
        .journal
        .observe_authority(
            job,
            &Observation::Exited {
                attempt: old.id,
                generation: old.generation,
                outcome: fabric_core::managed::ExitOutcome::Succeeded,
            },
            4_000,
        )
        .unwrap();
    assert!(matches!(
        t.events.as_slice(),
        [ManagedEvent::StaleObservationRefused { .. }]
    ));
    let after = f.journal.job(job).unwrap().unwrap();
    assert_eq!(after.attempts, state.attempts);
    f.journal.verify().unwrap();
}

#[test]
fn a_running_probe_marks_a_granted_attempt_running() {
    let mut f = Fixture::new();
    let job = accepted(&f.submit("create", None, create())).job;
    let primary = f.journal.job(job).unwrap().unwrap().job.primary;
    f.submit("start-1", Some(job), start(primary));
    let recovery = f.journal.recover(2_000, |_| Liveness::Running).unwrap();
    assert_eq!(recovery.running.len(), 1);
    let state = f.journal.job(job).unwrap().unwrap();
    assert_eq!(state.attempts[0].status, AttemptStatus::Running);
    f.journal.verify().unwrap();
}

#[test]
fn recovery_never_offers_a_lost_grant_and_it_cannot_run_next_to_its_replacement() {
    let mut f = Fixture::new();
    let job = accepted(&f.submit("create", None, create())).job;
    let primary = f.journal.job(job).unwrap().unwrap().job.primary;
    let first = accepted(&f.submit("start-1", Some(job), start(primary))).operation;

    // Crash before dispatch; the probe verifies nothing runs.
    f.reopen();
    let recovery = f.journal.recover(2_000, |_| Liveness::Gone).unwrap();
    assert_eq!(recovery.lost.len(), 1);
    assert!(
        recovery.to_dispatch.is_empty(),
        "the grant of a lost attempt was offered"
    );

    let second = accepted(&f.submit("start-2", Some(job), start(primary))).operation;
    f.reopen();
    let recovery = f.journal.recover(3_000, |_| Liveness::CannotTell).unwrap();
    assert_eq!(recovery.to_dispatch, vec![(job, second)]);
    assert!(matches!(
        f.journal
            .mark_authority(job, first, OperationMark::Dispatched, 3_001),
        Err(CommitError::Domain(DomainError::OperationState { .. }))
    ));
    f.journal
        .mark_authority(job, second, OperationMark::Dispatched, 3_002)
        .unwrap();
    f.journal.verify().unwrap();
}

#[test]
fn recovery_never_offers_the_grant_of_an_attempt_it_saw_running() {
    let mut f = Fixture::new();
    let job = accepted(&f.submit("create", None, create())).job;
    let primary = f.journal.job(job).unwrap().unwrap().job.primary;
    let grant = accepted(&f.submit("start-1", Some(job), start(primary))).operation;
    let recovery = f.journal.recover(2_000, |_| Liveness::Running).unwrap();
    assert_eq!(recovery.running.len(), 1);
    assert!(
        recovery.to_dispatch.is_empty(),
        "a running attempt was offered for a second launch"
    );
    assert!(matches!(
        f.journal
            .mark_authority(job, grant, OperationMark::Dispatched, 2_001),
        Err(CommitError::Domain(DomainError::OperationState { .. }))
    ));
    f.journal.verify().unwrap();
}

#[test]
fn events_and_evidence_are_append_only_and_tampering_is_found() {
    let mut f = Fixture::new();
    let job = accepted(&f.submit("create", None, create())).job;
    let primary = f.journal.job(job).unwrap().unwrap().job.primary;
    f.submit("start", Some(job), start(primary));
    let attempt = f.journal.job(job).unwrap().unwrap().attempts[0].clone();
    let snapshot = SnapshotId::of(b"manifest");
    f.journal
        .observe_authority(
            job,
            &Observation::Checkpointed {
                attempt: attempt.id,
                generation: attempt.generation,
                snapshot,
                cut: fabric_core::managed::CheckpointCut {
                    snapshot,
                    receipts: vec![fabric_core::managed::TaskReceipt {
                        task: attempt.task,
                        class: fabric_core::managed::TaskClass::Harness,
                        status: fabric_core::managed::ReceiptStatus::Checkpointed { snapshot },
                        exit: None,
                        interrupted: true,
                        workspace: None,
                    }],
                    facts: Vec::new(),
                    evidence: Vec::new(),
                },
            },
            2_000,
        )
        .unwrap();
    // The snapshot's evidence row, the cut's, and the capture the cut is
    // (ADR 0028).
    assert_eq!(count(&f.path(), "evidence"), 3);

    let conn = Connection::open(f.path()).unwrap();
    assert!(conn.execute("UPDATE events SET at_ms = 0", []).is_err());
    assert!(conn.execute("DELETE FROM events", []).is_err());
    assert!(conn.execute("DELETE FROM evidence", []).is_err());
    // Two grants at one generation are impossible in the file itself.
    let dup = conn.execute(
        "INSERT INTO attempts (attempt_id, task_id, job_id, generation, resource, granted_by,
                               status, status_body, granted_ms)
         SELECT randomblob(16), task_id, job_id, generation, resource, granted_by, status,
                status_body, granted_ms FROM attempts",
        [],
    );
    assert!(dup.is_err());

    // A projection that disagrees with the events stops verify.
    conn.execute("UPDATE jobs SET revision = revision + 1", [])
        .unwrap();
    assert!(matches!(
        f.journal.verify(),
        Err(CommitError::ProjectionMismatch { .. })
    ));
    conn.execute("UPDATE jobs SET revision = revision - 1", [])
        .unwrap();
    f.journal.verify().unwrap();

    // An edited event body breaks its digest.
    conn.execute_batch("DROP TRIGGER events_append_only_update")
        .unwrap();
    conn.execute(
        "UPDATE events SET body = zeroblob(length(body)) WHERE seq = (SELECT max(seq) FROM events)",
        [],
    )
    .unwrap();
    assert!(matches!(
        f.journal.verify(),
        Err(CommitError::Corrupt { .. })
    ));
}

#[test]
fn files_that_are_not_journals_or_are_newer_are_refused_unwritten() {
    let dir = tempfile::tempdir().unwrap();
    let text = dir.path().join("text");
    std::fs::write(&text, "hello").unwrap();
    assert!(matches!(
        Journal::open(&text),
        Err(OpenError::NotAJournal(_))
    ));
    let other = dir.path().join("other.sqlite");
    Connection::open(&other)
        .unwrap()
        .execute_batch("CREATE TABLE t (x INTEGER); PRAGMA user_version = 1;")
        .unwrap();
    assert!(matches!(
        Journal::open(&other),
        Err(OpenError::NotAJournal(_))
    ));
    assert!(matches!(
        Journal::open(&dir.path().join("missing")),
        Err(OpenError::NotAJournal(_))
    ));

    let f = Fixture::new();
    let newer = dir.path().join(FILE_NAME);
    f.journal.backup_to(&newer).unwrap();
    Connection::open(&newer)
        .unwrap()
        .pragma_update(None, "user_version", SCHEMA_VERSION + 1)
        .unwrap();
    let bytes = std::fs::read(&newer).unwrap();
    assert!(matches!(
        Journal::open(&newer),
        Err(OpenError::NewerSchema { found, known })
            if found == SCHEMA_VERSION + 1 && known == SCHEMA_VERSION
    ));
    assert_eq!(std::fs::read(&newer).unwrap(), bytes);
}

/// A journal an unreleased build made with the draft version 2 table,
/// before ADR 0022 completed it, is refused at open with what to do,
/// rather than failing later on a missing column.
#[test]
fn a_draft_version_2_journal_is_refused_at_open() {
    let f = Fixture::new();
    let path = f.path();
    drop(f.journal);
    let conn = Connection::open(&path).unwrap();
    // The draft table as an unreleased build wrote it.
    conn.execute_batch(
        "DROP TABLE provider_operations;
         CREATE TABLE provider_operations (
           operation_id BLOB PRIMARY KEY, op_key TEXT NOT NULL UNIQUE,
           request_digest BLOB NOT NULL, job_id BLOB NOT NULL, task_id BLOB NOT NULL,
           attempt_id BLOB NOT NULL, generation INTEGER NOT NULL, action TEXT NOT NULL,
           target TEXT, status TEXT NOT NULL, code TEXT, reason TEXT, effect TEXT,
           locator TEXT, dispatched_ms INTEGER NOT NULL, updated_ms INTEGER NOT NULL
         ) STRICT;",
    )
    .unwrap();
    drop(conn);
    assert!(matches!(
        Journal::open(&path),
        Err(OpenError::DraftSchema { version: 2 })
    ));
}

#[test]
fn a_backup_opens_and_holds_the_same_jobs() {
    let mut f = Fixture::new();
    let job = accepted(&f.submit("create", None, create())).job;
    let target = f.dir.path().join("backup.sqlite");
    f.journal.backup_to(&target).unwrap();
    let copy = Journal::open(&target).unwrap();
    copy.verify().unwrap();
    assert_eq!(copy.job(job).unwrap(), f.journal.job(job).unwrap());
}

#[test]
fn a_repeated_job_load_compiles_no_cached_statement_again() {
    let mut f = Fixture::new();
    let (job, _) = running(&mut f);
    f.reopen();
    for _ in 0..3 {
        f.journal.job(job).unwrap().unwrap();
    }
    // The texts come from the code that loads a job, so each lookup below
    // finds the statement the loads ran, with its own counters. A job that
    // never changed harness does not run the one for portable cuts.
    let counters: Vec<(i32, i32)> = include_str!("project.rs")
        .split("prepare_cached(")
        .skip(1)
        .map(|call| {
            let text = call.split('"').nth(1).unwrap();
            let statement = f.journal.conn.prepare_cached(text).unwrap();
            (
                statement.get_status(rusqlite::StatementStatus::Run),
                statement.get_status(rusqlite::StatementStatus::RePrepare),
            )
        })
        .filter(|(runs, _)| *runs > 0)
        .collect();
    assert_eq!(counters, [(3, 0); 6], "(runs, compiled again)");
}

#[test]
fn events_page_in_order() {
    let mut f = Fixture::new();
    let job = accepted(&f.submit("create", None, create())).job;
    f.submit(
        "cancel",
        Some(job),
        Command::CancelJob {
            reason: "done".into(),
        },
    );
    let all = f.journal.events(job, None, 100).unwrap();
    assert_eq!(all.len(), 5);
    let page = f.journal.events(job, Some(all[1].seq), 2).unwrap();
    assert_eq!(page, all[2..4].to_vec());
    assert!(all.windows(2).all(|w| w[0].seq < w[1].seq));
    assert_eq!(all[0].frame.prev, None);
}

// M6 (ADR 0028): the fence on every journal operation, acknowledgements,
// loss as availability and the derived key of an automatic recover.

/// A job whose first attempt is dispatched and running on `NODE`.
fn running(f: &mut Fixture) -> (JobId, GrantToken) {
    let job = accepted(&f.submit("create", None, create())).job;
    let primary = f.journal.job(job).unwrap().unwrap().job.primary;
    let grant = accepted(&f.submit("start-1", Some(job), start(primary))).operation;
    f.journal
        .mark_authority(job, grant, OperationMark::Dispatched, 2_000)
        .unwrap();
    let attempt = f.journal.job(job).unwrap().unwrap().attempts[0].clone();
    let token = GrantToken {
        job,
        attempt: attempt.id,
        generation: attempt.generation,
    };
    f.journal
        .observe(
            &token,
            Some(NODE),
            &Observation::Started {
                attempt: attempt.id,
                generation: attempt.generation,
            },
            2_001,
        )
        .unwrap()
        .unwrap();
    (job, token)
}

#[test]
fn a_job_counts_as_unfinished_until_it_can_no_longer_run() {
    let mut f = Fixture::new();
    let path = f.path();
    assert_eq!(Journal::count_unfinished(&path).unwrap(), 0);
    let job = accepted(&f.submit("create", None, create())).job;
    assert_eq!(Journal::count_unfinished(&path).unwrap(), 1, "waiting");
    f.submit(
        "cancel",
        Some(job),
        Command::CancelJob {
            reason: "done".into(),
        },
    );
    assert_eq!(Journal::count_unfinished(&path).unwrap(), 0, "cancelled");

    let mut f = Fixture::new();
    running(&mut f);
    let path = f.path();
    assert_eq!(Journal::count_unfinished(&path).unwrap(), 1, "running");
}

fn captured(f: &mut Fixture, token: &GrantToken, n: u8) -> (SnapshotId, CutDigest) {
    let snapshot = SnapshotId::of(&[n; 3]);
    let cut = CutDigest::from_bytes([n; 32]);
    f.journal
        .observe(
            token,
            Some(NODE),
            &Observation::Captured {
                attempt: token.attempt,
                generation: token.generation,
                snapshot,
                cut,
            },
            2_100 + u64::from(n),
        )
        .unwrap()
        .unwrap();
    (snapshot, cut)
}

fn ack(token: &GrantToken, snapshot: SnapshotId, cut: CutDigest) -> CheckpointAck {
    CheckpointAck {
        attempt: token.attempt,
        generation: token.generation,
        snapshot,
        cut,
        manifests: 2,
        chunks: 7,
        bytes: 4_096,
        fetched_from: NODE,
    }
}

fn silent(f: &mut Fixture, token: &GrantToken, at_ms: u64) {
    f.journal
        .observe_authority(
            token.job,
            &Observation::ResourceUnavailable {
                attempt: token.attempt,
                generation: token.generation,
                last_heartbeat_ms: Some(at_ms - 10_000),
                at_ms,
            },
            at_ms,
        )
        .unwrap();
}

fn rows(path: &Path, sql: &str) -> Vec<String> {
    let conn = Connection::open(path).unwrap();
    let mut stmt = conn.prepare(sql).unwrap();
    stmt.query_map([], |r| r.get::<_, String>(0))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
}

#[test]
fn acknowledge_writes_the_event_the_evidence_and_the_column() {
    let mut f = Fixture::new();
    let (job, token) = running(&mut f);
    let (snapshot, cut) = captured(&mut f, &token, 1);
    let path = f.path();
    assert_eq!(
        rows(&path, "SELECT kind FROM evidence ORDER BY rowid"),
        vec!["checkpoint"]
    );
    assert_eq!(
        rows(&path, "SELECT hex(last_acknowledged) FROM attempts"),
        vec![""],
        "captured is not acknowledged"
    );
    assert!(f.journal.acknowledged(job).unwrap().is_empty());
    let a = ack(&token, snapshot, cut);
    let t = f.journal.acknowledge(job, &a, 3_000).unwrap();
    assert!(matches!(
        t.events.as_slice(),
        [ManagedEvent::CheckpointAcknowledged { .. }]
    ));
    assert_eq!(f.journal.acknowledged(job).unwrap(), vec![a.clone()]);
    assert_eq!(
        rows(&path, "SELECT kind FROM evidence ORDER BY rowid"),
        vec!["checkpoint", "checkpoint_ack"]
    );
    assert_eq!(
        rows(
            &path,
            "SELECT hex(digest) FROM evidence WHERE kind = 'checkpoint_ack'"
        ),
        vec![format!("{cut}").to_uppercase()]
    );
    assert_eq!(
        rows(&path, "SELECT hex(last_acknowledged) FROM attempts"),
        vec![format!("{snapshot}").to_uppercase()]
    );
    assert_eq!(
        rows(&path, "SELECT kind FROM events ORDER BY seq")
            .last()
            .map(String::as_str),
        Some("checkpoint_acknowledged")
    );
    // Again: nothing more written.
    let events = count(&path, "events");
    assert!(
        f.journal
            .acknowledge(job, &a, 3_001)
            .unwrap()
            .events
            .is_empty()
    );
    assert_eq!(count(&path, "events"), events);
    // The projection is the replay, before and after a reopen.
    f.journal.verify().unwrap();
    f.reopen();
    f.journal.verify().unwrap();
    assert_eq!(f.journal.acknowledged(job).unwrap(), vec![a]);
}

#[test]
#[allow(
    clippy::too_many_lines,
    reason = "every covered path and verdict is walked in one place"
)]
fn a_refused_covered_write_changes_nothing_else() {
    let mut f = Fixture::new();
    let (job, token) = running(&mut f);
    let path = f.path();
    let before = f.journal.job(job).unwrap().unwrap();
    let other = NodeId::from_bytes([0x77; 32]);
    // Every covered path from the wrong node: refused, recorded, nothing else.
    for path_kind in CoveredPath::ALL {
        let verdict = f
            .journal
            .fence(&token, path_kind, Some(other), 2_500)
            .unwrap()
            .unwrap_err();
        assert_eq!(
            verdict,
            FenceVerdict::WrongNode {
                granted: NODE,
                from: other
            }
        );
    }
    let after = f.journal.job(job).unwrap().unwrap();
    assert_eq!(after.attempts, before.attempts);
    assert_eq!(after.tasks, before.tasks);
    assert_eq!(after.operations, before.operations);
    assert_eq!(after.job.generation, before.job.generation);
    assert_eq!(after.job.revision.get(), before.job.revision.get() + 4);
    let kinds = rows(&path, "SELECT kind FROM events ORDER BY seq");
    assert_eq!(
        kinds
            .iter()
            .filter(|k| *k == "covered_write_refused")
            .count(),
        4
    );
    // A live token from its node writes nothing for a bare fence.
    let events = count(&path, "events");
    f.journal
        .fence(&token, CoveredPath::LedgerAppend, Some(NODE), 2_501)
        .unwrap()
        .unwrap();
    assert_eq!(count(&path, "events"), events);
    // Superseded: the report is refused on the journal path and the
    // attempt's exit never reaches the projection.
    silent(&mut f, &token, 12_600);
    let superseded = f.submit(
        "supersede",
        Some(job),
        Command::Supersede {
            attempt: token.attempt,
            reason: "test".into(),
        },
    );
    accepted(&superseded);
    let refused = f
        .journal
        .observe(
            &token,
            Some(NODE),
            &Observation::Exited {
                attempt: token.attempt,
                generation: token.generation,
                outcome: fabric_core::managed::ExitOutcome::Succeeded,
            },
            12_700,
        )
        .unwrap()
        .unwrap_err();
    assert_eq!(refused, FenceVerdict::Superseded { by: None });
    let s = f.journal.job(job).unwrap().unwrap();
    assert_eq!(
        s.attempt(token.attempt).unwrap().status,
        AttemptStatus::Superseded { by: None }
    );
    assert!(
        rows(&path, "SELECT kind FROM evidence")
            .iter()
            .all(|k| k != "exit"),
        "the superseded exit left no evidence"
    );
    // A mark through the fence is refused the same way.
    let refused = f
        .journal
        .mark(
            &token,
            Some(NODE),
            s.attempts[0].granted_by,
            OperationMark::Failed,
            12_701,
        )
        .unwrap()
        .unwrap_err();
    assert_eq!(refused, FenceVerdict::Superseded { by: None });
    // A later generation makes the old token stale, and a stale report is
    // recorded as the M2 refusal.
    let primary = s.job.primary;
    accepted(&f.submit("start-2", Some(job), start(primary)));
    let refused = f
        .journal
        .observe(
            &token,
            Some(NODE),
            &Observation::Started {
                attempt: token.attempt,
                generation: token.generation,
            },
            12_800,
        )
        .unwrap()
        .unwrap_err();
    assert_eq!(
        refused,
        FenceVerdict::Superseded { by: None },
        "superseded wins over stale: it names the reason"
    );
    let ghost = GrantToken {
        attempt: fabric_core::managed::AttemptId::from_bytes([0xee; 16]),
        ..token
    };
    assert_eq!(
        f.journal
            .fence(&ghost, CoveredPath::FacadeOutcome, None, 12_801)
            .unwrap()
            .unwrap_err(),
        FenceVerdict::UnknownAttempt
    );
    let no_job = GrantToken {
        job: JobId::from_bytes([0xdd; 16]),
        ..token
    };
    let events = count(&path, "events");
    assert_eq!(
        f.journal
            .fence(&no_job, CoveredPath::FacadeOutcome, None, 12_802)
            .unwrap()
            .unwrap_err(),
        FenceVerdict::UnknownJob
    );
    assert_eq!(
        count(&path, "events"),
        events,
        "no job, nothing to record against"
    );
    f.journal.verify().unwrap();
}

/// A runner that keeps writing under a grant it lost, or any peer that
/// makes tokens up, cannot grow a job's history without bound: the same
/// refusal is recorded once per attempt, path and verdict while the
/// journal is open, a token that names no attempt of the job is refused
/// without a record, and a different verdict for the same attempt is
/// recorded again.
#[test]
fn two_wrong_nodes_alternating_are_recorded_once() {
    let mut f = Fixture::new();
    let (job, token) = running(&mut f);
    let x = NodeId::from_bytes([0x77; 32]);
    let y = NodeId::from_bytes([0x78; 32]);
    let revision = |f: &Fixture| f.journal.job(job).unwrap().unwrap().job.revision.get();
    let before = revision(&f);
    for i in 0..6 {
        let from = if i % 2 == 0 { x } else { y };
        let verdict = f
            .journal
            .fence(&token, CoveredPath::LedgerAppend, Some(from), 3_000 + i)
            .unwrap()
            .unwrap_err();
        assert!(matches!(verdict, FenceVerdict::WrongNode { .. }));
    }
    assert_eq!(
        revision(&f),
        before + 1,
        "a wrong node is one refusal whichever peer sent it"
    );
}

#[test]
fn a_repeated_refusal_is_recorded_once_and_a_made_up_attempt_never() {
    let mut f = Fixture::new();
    let (job, token) = running(&mut f);
    let path = f.path();
    let other = NodeId::from_bytes([0x77; 32]);
    let revision = |f: &Fixture| f.journal.job(job).unwrap().unwrap().job.revision.get();
    let before = revision(&f);
    for i in 0..5 {
        let verdict = f
            .journal
            .fence(&token, CoveredPath::LedgerAppend, Some(other), 3_000 + i)
            .unwrap()
            .unwrap_err();
        assert!(matches!(verdict, FenceVerdict::WrongNode { .. }));
    }
    assert_eq!(
        revision(&f),
        before + 1,
        "five identical refusals, one record"
    );
    // Another path for the same token: its own record, once.
    for i in 0..3 {
        f.journal
            .fence(&token, CoveredPath::BundlePublish, Some(other), 3_100 + i)
            .unwrap()
            .unwrap_err();
    }
    assert_eq!(revision(&f), before + 2);
    // A token for an attempt the job does not have: refused, never recorded.
    let ghost = GrantToken {
        attempt: fabric_core::managed::AttemptId::from_bytes([0xee; 16]),
        ..token
    };
    for i in 0..5 {
        let verdict = f
            .journal
            .fence(&ghost, CoveredPath::LedgerAppend, Some(NODE), 3_200 + i)
            .unwrap()
            .unwrap_err();
        assert_eq!(verdict, FenceVerdict::UnknownAttempt);
        let ghost_report = f
            .journal
            .observe(
                &ghost,
                Some(NODE),
                &Observation::Started {
                    attempt: ghost.attempt,
                    generation: ghost.generation,
                },
                3_300 + i,
            )
            .unwrap()
            .unwrap_err();
        assert_eq!(ghost_report, FenceVerdict::UnknownAttempt);
    }
    assert_eq!(revision(&f), before + 2);
    // A new verdict for the same attempt and path is recorded again.
    silent(&mut f, &token, 13_000);
    let supersede = f.submit(
        "supersede",
        Some(job),
        Command::Supersede {
            attempt: token.attempt,
            reason: "test".into(),
        },
    );
    accepted(&supersede);
    let after_supersede = revision(&f);
    for i in 0..3 {
        let verdict = f
            .journal
            .fence(&token, CoveredPath::LedgerAppend, Some(NODE), 13_100 + i)
            .unwrap()
            .unwrap_err();
        assert_eq!(verdict, FenceVerdict::Superseded { by: None });
    }
    assert_eq!(revision(&f), after_supersede + 1);
    let kinds = rows(&path, "SELECT kind FROM events ORDER BY seq");
    assert_eq!(
        kinds
            .iter()
            .filter(|k| *k == "covered_write_refused")
            .count(),
        3
    );
    // After a reopen the memory is gone: the first repeat is recorded
    // once more, and the next ones are not.
    f.reopen();
    for i in 0..3 {
        f.journal
            .fence(&token, CoveredPath::LedgerAppend, Some(NODE), 13_200 + i)
            .unwrap()
            .unwrap_err();
    }
    assert_eq!(revision(&f), after_supersede + 2);
}

#[test]
fn recover_never_marks_lost_from_a_missed_heartbeat() {
    let mut f = Fixture::new();
    let (job, token) = running(&mut f);
    silent(&mut f, &token, 20_000);
    let s = f.journal.job(job).unwrap().unwrap();
    assert_eq!(s.attempts[0].status, AttemptStatus::Unknown);
    assert_eq!(s.attempts[0].unavailable_since_ms, Some(20_000));
    // Restart recovery probes only what it can verify: an unknown attempt
    // is not granted, running or lost; nothing is offered for dispatch.
    f.reopen();
    let recovery = f.journal.recover(21_000, |_| Liveness::Gone).unwrap();
    assert_eq!(recovery, Recovery::default());
    let s = f.journal.job(job).unwrap().unwrap();
    assert_eq!(s.attempts[0].status, AttemptStatus::Unknown);
    // The heartbeat returns: running again, the column cleared.
    f.journal
        .observe_authority(
            job,
            &Observation::ResourceReachable {
                attempt: token.attempt,
                generation: token.generation,
            },
            22_000,
        )
        .unwrap();
    let s = f.journal.job(job).unwrap().unwrap();
    assert_eq!(s.attempts[0].status, AttemptStatus::Running);
    assert_eq!(s.attempts[0].unavailable_since_ms, None);
    assert_eq!(
        rows(
            &f.path(),
            "SELECT CASE WHEN unavailable_since_ms IS NULL THEN 'null' ELSE 'set' END FROM attempts"
        ),
        vec!["null"]
    );
    f.journal.verify().unwrap();
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "the recovery's replay, placement, and late acknowledgements share one journal"
)]
fn an_automatic_recover_replays_under_its_derived_key() {
    let mut f = Fixture::new();
    let (job, token) = running(&mut f);
    let (snapshot, cut) = captured(&mut f, &token, 1);
    f.journal
        .acknowledge(job, &ack(&token, snapshot, cut), 3_000)
        .unwrap();
    // A second capture's verifier can still be running when recovery takes the grant.
    let (late_snapshot, late_cut) = captured(&mut f, &token, 2);
    let late = ack(&token, late_snapshot, late_cut);
    silent(&mut f, &token, 20_000);
    let decided = fabric_core::managed::recovery_decision(
        &f.journal.job(job).unwrap().unwrap(),
        token.attempt,
        fabric_core::managed::OutcomePolicy::Checkpoint,
        &[],
    )
    .unwrap();
    // The key is derived from (job, attempt, generation): the same decision
    // after a restart replays the same operation and takes nothing twice.
    let key = format!("recover.{job}.{}.{}", token.attempt, token.generation.get());
    let first = f.submit(&key, Some(job), decided.clone());
    assert!(!first.replayed);
    let again = f.submit(&key, Some(job), decided);
    assert!(again.replayed);
    assert_eq!(again.bytes, first.bytes);
    let s = f.journal.job(job).unwrap().unwrap();
    assert_eq!(s.attempts.len(), 1, "the grant follows the placement");
    assert_eq!(s.attempts[0].status, AttemptStatus::Superseded { by: None });
    let events = count(&f.path(), "events");
    assert!(matches!(
        f.journal.acknowledge(job, &late, 20_001),
        Err(CommitError::Domain(DomainError::NotLive { attempt })) if attempt == token.attempt
    ));
    assert_eq!(count(&f.path(), "events"), events);
    // The failover placement grants once, from the acknowledged checkpoint.
    let StoredResult::Accepted(accepted) = &first.result else {
        panic!("not accepted: {:?}", first.result);
    };
    let here = NodeId::from_bytes([0x11; 32]);
    f.journal
        .observe_authority(
            job,
            &Observation::Placed {
                operation: accepted.operation,
                task: s.attempts[0].task,
                decision: fabric_core::managed::PlacementDecision {
                    kind: fabric_core::managed::PlacementKind::Failover,
                    decided_at_ms: 21_000,
                    candidates: Vec::new(),
                    chosen: Some(here),
                },
            },
            21_000,
        )
        .unwrap();
    let s = f.journal.job(job).unwrap().unwrap();
    assert_eq!(s.attempts.len(), 2);
    assert_eq!(s.job.generation.get(), 2);
    assert_eq!(s.attempts[1].resource, ResourceRef::Node { node: here });
    assert_eq!(s.attempts[1].initial_checkpoint, Some(snapshot));
    assert_eq!(
        rows(
            &f.path(),
            "SELECT kind FROM operations WHERE op_key LIKE 'recover.%'"
        ),
        vec!["recover"]
    );
    let events = count(&f.path(), "events");
    assert!(matches!(
        f.journal.acknowledge(job, &late, 21_001),
        Err(CommitError::Domain(DomainError::StaleGeneration { given, current }))
            if given == token.generation && current == s.job.generation
    ));
    assert_eq!(count(&f.path(), "events"), events);
    // A blocked decision is recorded and the job stays as it was.
    let token2 = GrantToken {
        job,
        attempt: s.attempts[1].id,
        generation: s.attempts[1].generation,
    };
    f.journal
        .mark_authority(
            job,
            s.attempts[1].granted_by,
            OperationMark::Dispatched,
            20_001,
        )
        .unwrap();
    silent(&mut f, &token2, 40_000);
    let t = f
        .journal
        .recovery_blocked(
            job,
            token2.attempt,
            fabric_core::managed::RecoveryBlock::NoAcknowledgedCheckpoint,
            40_001,
        )
        .unwrap();
    assert!(matches!(
        t.events.as_slice(),
        [ManagedEvent::RecoveryBlocked { .. }]
    ));
    let s = f.journal.job(job).unwrap().unwrap();
    assert_eq!(s.attempts[1].status, AttemptStatus::Unknown);
    f.journal.verify().unwrap();
    f.reopen();
    f.journal.verify().unwrap();
    assert_eq!(
        f.journal.acknowledged(job).unwrap(),
        vec![ack(&token, snapshot, cut)]
    );
    assert_eq!(
        rows(
            &f.path(),
            "SELECT kind FROM evidence WHERE kind = 'checkpoint_ack'"
        ),
        vec!["checkpoint_ack"]
    );
}

/// The receipts read of one job never scans the events table: it searches
/// `events_by_job` for that job alone, whatever other jobs hold.
#[test]
fn the_receipts_read_searches_one_jobs_events() {
    let dir = tempfile::tempdir().unwrap();
    let journal = Journal::create(&dir.path().join(FILE_NAME), NODE, 1).unwrap();
    let plan: Vec<String> = journal
        .conn
        .prepare(&format!("EXPLAIN QUERY PLAN {RECEIPTS_SQL}"))
        .unwrap()
        .query_map([JobId::from_bytes([1; 16]).to_bytes()], |r| {
            r.get::<_, String>(3)
        })
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert!(
        plan.iter().any(|step| step.contains("events_by_job")),
        "{plan:?}"
    );
    assert!(
        !plan.iter().any(|step| step.starts_with("SCAN events")),
        "{plan:?}"
    );
}

/// Starts `task`'s next attempt under `key` and reports it running.
fn next_running(f: &mut Fixture, key: &str, job: JobId, task: TaskId) -> GrantToken {
    let grant = accepted(&f.submit(key, Some(job), start(task))).operation;
    f.journal
        .mark_authority(job, grant, OperationMark::Dispatched, 3_000)
        .unwrap();
    let state = f.journal.job(job).unwrap().unwrap();
    let attempt = state.attempts.last().unwrap();
    let (attempt, generation) = (attempt.id, attempt.generation);
    f.journal
        .observe_authority(
            job,
            &Observation::Started {
                attempt,
                generation,
            },
            3_001,
        )
        .unwrap();
    GrantToken {
        job,
        attempt,
        generation,
    }
}

/// Two jobs with their evidence interleaved. The first has every kind of
/// it over two attempts: one captured, acknowledged and checkpointed with
/// a cut, one that exited.
fn two_jobs_with_evidence(f: &mut Fixture) -> [GrantToken; 3] {
    let (job, first) = running(f);
    let (other, other_task) = second_capacity_job(f, "create-2");
    let neighbor = next_running(f, "start-other", other, other_task);
    let (snapshot, cut) = captured(f, &first, 1);
    captured(f, &neighbor, 2);
    f.journal
        .acknowledge(job, &ack(&first, snapshot, cut), 3_002)
        .unwrap();
    let state = f.journal.job(job).unwrap().unwrap();
    let left = SnapshotId::of(b"left");
    f.journal
        .observe_authority(
            job,
            &Observation::Checkpointed {
                attempt: first.attempt,
                generation: first.generation,
                snapshot: left,
                cut: fabric_core::managed::CheckpointCut {
                    snapshot: left,
                    receipts: vec![fabric_core::managed::TaskReceipt {
                        task: state.job.primary,
                        class: fabric_core::managed::TaskClass::Harness,
                        status: fabric_core::managed::ReceiptStatus::Checkpointed {
                            snapshot: left,
                        },
                        exit: None,
                        interrupted: false,
                        workspace: None,
                    }],
                    facts: Vec::new(),
                    evidence: Vec::new(),
                },
            },
            3_003,
        )
        .unwrap();
    captured(f, &neighbor, 3);
    let second = next_running(f, "start-2", job, state.job.primary);
    f.journal
        .observe_authority(
            job,
            &Observation::Exited {
                attempt: second.attempt,
                generation: second.generation,
                outcome: fabric_core::managed::ExitOutcome::Succeeded,
            },
            3_004,
        )
        .unwrap();
    [first, second, neighbor]
}

/// `evidence_rows` finds a job's rows through its events, not by the
/// `job_id` column. What it returns is what a filter on that column holds:
/// every kind of evidence, no other job's, and the count of a cut page.
#[test]
fn evidence_rows_are_those_a_filter_on_the_job_finds() {
    let mut f = Fixture::new();
    let [first, second, neighbor] = two_jobs_with_evidence(&mut f);
    assert_eq!(
        rows(
            &f.path(),
            "SELECT DISTINCT e.kind || ' ' || v.kind FROM evidence v JOIN events e USING (seq) ORDER BY 1"
        ),
        vec![
            "attempt_observed checkpoint",
            "attempt_observed exit",
            "checkpoint_acknowledged checkpoint_ack",
            "checkpoint_captured checkpoint",
            "checkpoint_cut_recorded checkpoint",
        ]
    );
    let conn = Connection::open(f.path()).unwrap();
    for (job, attempt) in [
        (first.job, None),
        (first.job, Some(first.attempt)),
        (first.job, Some(second.attempt)),
        (first.job, Some(neighbor.attempt)),
        (neighbor.job, None),
    ] {
        let filtered: Vec<(Vec<u8>, u64, String, String, u64)> = conn
            .prepare(
                "SELECT v.evidence_id, v.seq, v.kind, v.ref, e.at_ms
                 FROM evidence v JOIN events e ON e.seq = v.seq
                 WHERE v.job_id = ?1 AND (?2 IS NULL OR v.attempt_id = ?2) ORDER BY v.seq",
            )
            .unwrap()
            .query_map(
                rusqlite::params![job.to_bytes(), attempt.map(AttemptId::to_bytes)],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get::<_, i64>(1)?.unsigned_abs(),
                        r.get(2)?,
                        r.get(3)?,
                        r.get::<_, i64>(4)?.unsigned_abs(),
                    ))
                },
            )
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        for limit in 0..=7u32 {
            let (rows, total) = f.journal.evidence_rows(job, attempt, limit).unwrap();
            assert_eq!(total, filtered.len() as u64, "{attempt:?}, limit {limit}");
            let rows: Vec<_> = rows
                .into_iter()
                .map(|r| (r.evidence.to_vec(), r.seq, r.kind, r.reference, r.at_ms))
                .collect();
            let cut = filtered.len().saturating_sub(limit as usize);
            assert_eq!(rows, filtered[cut..], "{attempt:?}, limit {limit}");
        }
    }
}

/// Neither statement of `evidence_rows` scans a table, with no statistics
/// in the file or with those taken when one job had one evidence row.
#[test]
fn the_evidence_reads_search_one_jobs_events() {
    let mut f = Fixture::new();
    let [first, ..] = two_jobs_with_evidence(&mut f);
    for analyzed in [false, true] {
        if analyzed {
            f.journal
                .conn
                .execute_batch(
                    "ANALYZE;
                     UPDATE sqlite_stat1 SET stat = '9 9 1' WHERE idx = 'events_by_job';
                     UPDATE sqlite_stat1 SET stat = '1 1' WHERE tbl = 'evidence';",
                )
                .unwrap();
            f.reopen();
        }
        for sql in [
            format!("SELECT v.seq, e.at_ms {EVIDENCE_OF_JOB} ORDER BY e.seq DESC LIMIT 9"),
            format!("SELECT COUNT(*) {EVIDENCE_OF_JOB}"),
        ] {
            let plan: Vec<String> = f
                .journal
                .conn
                .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .unwrap()
                .query_map(
                    rusqlite::params![first.job.to_bytes(), None::<[u8; 16]>],
                    |r| r.get(3),
                )
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            assert!(
                !plan.is_empty() && !plan.iter().any(|step| step.starts_with("SCAN")),
                "analyzed {analyzed}: {plan:?}"
            );
        }
    }
}

pub(crate) fn second_capacity_job(
    fixture: &mut Fixture,
    key: &str,
) -> (JobId, fabric_core::managed::TaskId) {
    let mut ids = fixture.ids();
    ids.job = JobId::from_bytes([0x02; 16]);
    let answer = fixture
        .journal
        .submit(&envelope(key, None, create()), ids)
        .unwrap();
    let job = accepted(&answer).job;
    (job, ids.task)
}

#[test]
fn heartbeat_saturation_needs_an_idle_alternative_and_confirmed_claims() {
    let mut f = Fixture::new();
    let idle = NodeId::from_bytes([5; 32]);
    let defer = |j: &Journal| j.can_defer_probes(&[idle], &[NODE]).unwrap();
    assert!(!defer(&f.journal));
    f.journal
        .set_runner_limits(Some(Arc::new(HashMap::from([(NODE, NonZeroU16::MIN)]))));
    assert!(!defer(&f.journal));
    let job = accepted(&f.submit("hint-job", None, create())).job;
    let task = f.journal.job(job).unwrap().unwrap().job.primary;
    accepted(&f.submit("hint-start", Some(job), start(task)));
    let attempt = f.journal.job(job).unwrap().unwrap().attempts.remove(0);
    assert!(defer(&f.journal));
    assert!(!f.journal.can_defer_probes(&[NODE], &[]).unwrap());
    f.journal.set_runner_draining(idle, true).unwrap();
    assert!(!defer(&f.journal));
    f.journal.set_runner_draining(idle, false).unwrap();
    f.journal.set_runner_limits(Some(Arc::new(HashMap::from([(
        NODE,
        NonZeroU16::new(2).unwrap(),
    )]))));
    assert!(!defer(&f.journal));
    f.journal
        .set_runner_limits(Some(Arc::new(HashMap::from([(NODE, NonZeroU16::MIN)]))));
    assert!(defer(&f.journal));
    f.journal
        .observe_authority(
            job,
            &Observation::Exited {
                attempt: attempt.id,
                generation: attempt.generation,
                outcome: fabric_core::managed::ExitOutcome::Failed { code: None },
            },
            2000,
        )
        .unwrap();
    assert!(!defer(&f.journal));
    assert!(f.journal.can_defer_probes(&[NODE], &[]).unwrap());
}

#[test]
fn runner_capacity_survives_reopen_and_start_keys_remain_retryable() {
    let mut f = Fixture::new();
    let limits = Some(Arc::new(HashMap::from([(NODE, NonZeroU16::MIN)])));
    f.journal.set_runner_limits(limits.clone());
    let first = accepted(&f.submit("capacity-first", None, create())).job;
    let first_task = f.journal.job(first).unwrap().unwrap().job.primary;
    let first_start = f.submit("capacity-first-start", Some(first), start(first_task));
    let attempt = f.journal.job(first).unwrap().unwrap().attempts.remove(0);

    let (second, second_task) = second_capacity_job(&mut f, "capacity-second");
    let waiting = envelope("capacity-second-start", Some(second), start(second_task));
    // Migrating older schemas keeps the existing format-1 resource bytes.
    // Capacity must count this grant by logical runner identity.
    let conn = Connection::open(f.path()).unwrap();
    let mut resource: Vec<u8> = conn
        .query_row(
            "SELECT resource FROM attempts WHERE attempt_id = ?1",
            [attempt.id.to_bytes()],
            |row| row.get(0),
        )
        .unwrap();
    resource[0] = 1;
    conn.execute(
        "UPDATE attempts SET resource = ?1 WHERE attempt_id = ?2",
        params![resource, attempt.id.to_bytes()],
    )
    .unwrap();
    drop(conn);
    let event_count = count(&f.path(), "events");
    let operation_count = count(&f.path(), "operations");
    f.reopen();
    f.journal.set_runner_limits(limits);
    assert!(matches!(
        f.journal.submit(&waiting, ids(12)),
        Err(CommitError::RunnerCapacity {
            node: NODE,
            limit: NonZeroU16::MIN
        })
    ));
    assert_eq!(count(&f.path(), "events"), event_count);
    assert_eq!(count(&f.path(), "operations"), operation_count);
    let dup = f
        .journal
        .submit(
            &envelope("capacity-first-start", Some(first), start(first_task)),
            ids(13),
        )
        .unwrap();
    assert!(dup.replayed);
    assert_eq!(dup.bytes, first_start.bytes);

    f.journal
        .observe_authority(
            first,
            &Observation::Exited {
                attempt: attempt.id,
                generation: attempt.generation,
                outcome: fabric_core::managed::ExitOutcome::Failed { code: None },
            },
            2_000,
        )
        .unwrap();
    let admitted = f.journal.submit(&waiting, ids(14)).unwrap();
    assert!(!admitted.replayed);
    assert_eq!(accepted(&admitted).job, second);
    f.journal.verify().unwrap();
}

fn reject_mismatched_stops(journal: &mut Journal, attempt: &Attempt, spare: NodeId, other: JobId) {
    for (j, id, operation, node) in [
        (attempt.job, attempt.id, attempt.granted_by, spare),
        (other, attempt.id, attempt.granted_by, NODE),
        (attempt.job, attempt.id, ids(17).operation, NODE),
        (attempt.job, ids(17).attempt, attempt.granted_by, NODE),
    ] {
        assert!(
            !journal
                .confirm_runner_release(j, id, operation, node)
                .unwrap()
        );
    }
}

#[test]
fn resource_budget_reclaims_only_an_exact_confirmed_superseded_grant() {
    let mut f = Fixture::new();
    let charge = Workload {
        cpu_millis: 1000,
        memory_mib: 1024,
        gpus: 1,
    };
    let limits = Arc::new(ResourceLimits {
        runners: HashMap::from([(NODE, (charge, u64::MAX))]),
        default: charge,
        profiles: HashMap::new(),
    });
    f.journal.set_resource_limits(Some(limits.clone()));
    let job = accepted(&f.submit("first", None, create())).job;
    let task = f.journal.job(job).unwrap().unwrap().job.primary;
    f.submit("first-start", Some(job), start(task));
    let attempt = f.journal.job(job).unwrap().unwrap().attempts.remove(0);
    let token = GrantToken {
        job,
        attempt: attempt.id,
        generation: attempt.generation,
    };
    let (other, task) = second_capacity_job(&mut f, "second");
    let waiting = envelope("second-start", Some(other), start(task));
    silent(&mut f, &token, 13_000);
    assert!(!f.journal.runner_available_for(NODE, other).unwrap());
    f.submit(
        "supersede",
        Some(job),
        Command::Supersede {
            attempt: attempt.id,
            reason: "unreachable".into(),
        },
    );
    reject_mismatched_stops(
        &mut f.journal,
        &attempt,
        NodeId::from_bytes([81; 32]),
        other,
    );
    assert!(matches!(
        f.journal.submit(&waiting, ids(14)),
        Err(CommitError::RunnerResources { node: NODE, .. })
    ));
    assert!(
        f.journal
            .confirm_runner_release(job, attempt.id, attempt.granted_by, NODE)
            .unwrap()
    );
    f.reopen();
    f.journal.set_resource_limits(Some(limits));
    assert!(f.journal.runner_available_for(NODE, other).unwrap());
    f.journal.set_runner_draining(NODE, true).unwrap();
    assert!(!f.journal.runner_available_for(NODE, other).unwrap());
    f.journal.set_runner_draining(NODE, false).unwrap();
    assert!(!f.journal.submit(&waiting, ids(15)).unwrap().replayed);
    assert!(!f.journal.runner_available_for(NODE, other).unwrap());
    f.journal.verify().unwrap();
}

#[test]
fn preemption_waits_for_confirmed_release_of_an_older_claim() {
    let mut f = Fixture::new();
    // Two occupants predate the single-slot policy.
    let first = accepted(&f.submit("first", None, create())).job;
    let task = f.journal.job(first).unwrap().unwrap().job.primary;
    f.submit("first-start", Some(first), start(task));
    let older = f.journal.job(first).unwrap().unwrap().attempts.remove(0);
    let (source, task) = second_capacity_job(&mut f, "source");
    f.submit("source-start", Some(source), start(task));
    let live = f.journal.job(source).unwrap().unwrap().attempts.remove(0);
    f.journal
        .observe_authority(
            source,
            &Observation::Started {
                attempt: live.id,
                generation: live.generation,
            },
            2_000,
        )
        .unwrap();
    let mut next = f.ids();
    next.job = JobId::from_bytes([0x03; 16]);
    f.journal
        .submit(&envelope("urgent", None, create()), next)
        .unwrap();
    let urgent = f.journal.job(next.job).unwrap().unwrap();
    let source = f.journal.job(source).unwrap().unwrap();
    f.journal
        .set_runner_limits(Some(Arc::new(HashMap::from([(NODE, NonZeroU16::MIN)]))));
    let token = GrantToken {
        job: first,
        attempt: older.id,
        generation: older.generation,
    };
    silent(&mut f, &token, 13_000);
    assert!(!f.journal.can_yield_runner(NODE, &source, &urgent).unwrap());
    f.submit(
        "supersede",
        Some(first),
        Command::Supersede {
            attempt: older.id,
            reason: "unreachable".into(),
        },
    );
    assert!(!f.journal.can_yield_runner(NODE, &source, &urgent).unwrap());
    assert!(
        f.journal
            .confirm_runner_release(first, older.id, older.granted_by, NODE)
            .unwrap()
    );
    assert!(f.journal.can_yield_runner(NODE, &source, &urgent).unwrap());
    f.journal.verify().unwrap();
}

#[test]
fn runner_capacity_survives_unavailable_and_superseded_attempts() {
    let mut f = Fixture::new();
    f.journal
        .set_runner_limits(Some(Arc::new(HashMap::from([(NODE, NonZeroU16::MIN)]))));
    let job = accepted(&f.submit("capacity-create", None, create())).job;
    let task = f.journal.job(job).unwrap().unwrap().job.primary;
    f.submit("capacity-start", Some(job), start(task));
    let attempt = f.journal.job(job).unwrap().unwrap().attempts.remove(0);
    let token = GrantToken {
        job,
        attempt: attempt.id,
        generation: attempt.generation,
    };
    silent(&mut f, &token, 13_000);
    assert_eq!(
        f.journal.runner_blockers(NODE).unwrap(),
        vec![(job, attempt.id, "unknown".into())]
    );
    assert!(
        !f.journal
            .confirm_runner_release(job, attempt.id, attempt.granted_by, NODE)
            .unwrap()
    );
    let (other, other_task) = second_capacity_job(&mut f, "capacity-other");
    let waiting = envelope("capacity-retry", Some(other), start(other_task));
    assert!(matches!(
        f.journal.submit(&waiting, ids(14)),
        Err(CommitError::RunnerCapacity { node: NODE, .. })
    ));
    f.submit(
        "capacity-supersede",
        Some(job),
        Command::Supersede {
            attempt: token.attempt,
            reason: "lost link".into(),
        },
    );
    let spare = NodeId::from_bytes([81; 32]);
    assert_eq!(
        f.journal.idle_runners(vec![NODE, spare]).unwrap(),
        vec![spare]
    );
    assert_eq!(
        f.journal.runner_blockers(NODE).unwrap(),
        vec![(job, attempt.id, "superseded".into())]
    );
    assert!(!f.journal.runner_available(NODE).unwrap());
    let before = f.journal.job(job).unwrap().unwrap().job.revision;
    assert!(matches!(
        f.journal.submit(&waiting, ids(15)),
        Err(CommitError::RunnerCapacity { node: NODE, .. })
    ));
    assert_eq!(f.journal.job(job).unwrap().unwrap().job.revision, before);
    assert_eq!(
        f.journal
            .observe(
                &token,
                Some(NODE),
                &Observation::Exited {
                    attempt: token.attempt,
                    generation: token.generation,
                    outcome: fabric_core::managed::ExitOutcome::Succeeded,
                },
                14_000,
            )
            .unwrap()
            .unwrap_err(),
        FenceVerdict::Superseded { by: None }
    );
    assert!(matches!(
        f.journal.submit(&waiting, ids(16)),
        Err(CommitError::RunnerCapacity { node: NODE, .. })
    ));
    reject_mismatched_stops(&mut f.journal, &attempt, spare, other);
    assert!(!f.journal.runner_available(NODE).unwrap());
    assert!(
        f.journal
            .confirm_runner_release(job, attempt.id, attempt.granted_by, NODE)
            .unwrap()
    );
    f.reopen();
    f.journal
        .set_runner_limits(Some(Arc::new(HashMap::from([(NODE, NonZeroU16::MIN)]))));
    assert!(
        !f.journal
            .confirm_runner_release(job, attempt.id, attempt.granted_by, NODE)
            .unwrap()
    );
    assert!(f.journal.runner_blockers(NODE).unwrap().is_empty());
    assert!(f.journal.runner_available(NODE).unwrap());
    assert_eq!(f.journal.idle_runners(vec![NODE]).unwrap(), vec![NODE]);
    f.journal.submit(&waiting, ids(18)).unwrap();
    assert!(!f.journal.runner_available(NODE).unwrap());
    f.journal.verify().unwrap();
}

#[test]
fn runner_capacity_preserves_cut_ready_continue_on_recovery() {
    check_pinned_continue(false);
}

#[test]
fn runner_capacity_respects_harness_switch_destination() {
    check_pinned_continue(true);
}

#[expect(
    clippy::too_many_lines,
    reason = "the test follows a single handoff through two grants and reopen"
)]
fn check_pinned_continue(switch_harness: bool) {
    use fabric_core::managed::placement::{Candidate, PlacementKind, Verdict};
    use fabric_core::managed::{
        AllowedFidelity, CheckpointCut, ExitOutcome, ReceiptStatus, TaskClass,
    };

    let mut f = Fixture::new();
    let limits = Some(Arc::new(HashMap::from([(NODE, NonZeroU16::MIN)])));
    f.journal.set_runner_limits(limits.clone());
    let first = accepted(&f.submit("occupant", None, create())).job;
    let first_task = f.journal.job(first).unwrap().unwrap().job.primary;
    f.submit("occupy", Some(first), start(first_task));
    let occupant = f.journal.job(first).unwrap().unwrap().attempts.remove(0);

    let (job, task) = second_capacity_job(&mut f, "to-move");
    f.submit(
        "start-on-source",
        Some(job),
        Command::StartAttempt {
            task,
            resource: ResourceRef::Node {
                node: NodeId::from_bytes([0x77; 32]),
            },
            initial_checkpoint: None,
        },
    );
    let source = f.journal.job(job).unwrap().unwrap().attempts.remove(0);
    let submit_continue =
        |f: &mut Fixture, command| accepted(&f.submit("move", Some(job), command)).operation;
    let dispatched = (!switch_harness).then(|| {
        let operation = submit_continue(
            &mut f,
            Command::Continue {
                task,
                fidelity: AllowedFidelity::DEFAULT,
                pin: Some(NODE),
            },
        );
        f.journal
            .mark_authority(job, operation, OperationMark::Dispatched, 1_500)
            .unwrap();
        operation
    });
    let snapshot = SnapshotId::of(b"capacity cut");
    f.journal
        .observe_authority(
            job,
            &Observation::Checkpointed {
                attempt: source.id,
                generation: source.generation,
                snapshot,
                cut: CheckpointCut {
                    snapshot,
                    receipts: vec![TaskReceipt {
                        task,
                        class: TaskClass::Harness,
                        status: ReceiptStatus::Checkpointed { snapshot },
                        exit: None,
                        interrupted: true,
                        workspace: None,
                    }],
                    facts: Vec::new(),
                    evidence: Vec::new(),
                },
            },
            1_600,
        )
        .unwrap();

    let operation = dispatched.unwrap_or_else(|| {
        submit_continue(
            &mut f,
            Command::ContinueWithHarness {
                task,
                target_harness: HarnessKind::ClaudeCode,
                fidelity: AllowedFidelity::PACKAGE_ONLY,
                pin: Some(NODE),
            },
        )
    });
    let placement = Observation::Placed {
        operation,
        task,
        decision: PlacementDecision {
            kind: PlacementKind::PlannedHandoff,
            decided_at_ms: 1_700,
            chosen: Some(NODE),
            candidates: [NODE, NodeId::from_bytes([5; 32])]
                .map(|node| Candidate {
                    node,
                    verdict: Verdict::Eligible { rank: vec![] },
                })
                .to_vec(),
        },
    };
    assert!(matches!(
        f.journal.observe_authority(job, &placement, 1_700),
        Err(CommitError::RunnerCapacity { node: NODE, .. })
    ));
    let before = f.journal.job(job).unwrap().unwrap();
    f.reopen();
    f.journal.set_runner_limits(limits);
    let recovery = f.journal.recover(1_800, |_| Liveness::CannotTell).unwrap();
    assert!(!recovery.unknown.contains(&(job, operation)));
    assert_eq!(f.journal.job(job).unwrap(), Some(before));

    f.journal
        .observe_authority(
            first,
            &Observation::Exited {
                attempt: occupant.id,
                generation: occupant.generation,
                outcome: ExitOutcome::Failed { code: None },
            },
            1_900,
        )
        .unwrap();
    f.journal.observe_authority(job, &placement, 2_000).unwrap();
    let attempts = f.journal.job(job).unwrap().unwrap().attempts;
    assert_eq!(attempts.len(), 2);
    assert_eq!(attempts[1].granted_by, operation);
    assert_eq!(attempts[1].initial_checkpoint, Some(snapshot));
    f.journal.verify().unwrap();
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "the test keeps rank, grant, all-full and replay on the same journal"
)]
fn capacity_fallback_keeps_rank_and_records_the_runner_that_received_the_grant() {
    use fabric_core::managed::placement::{
        Candidate, Exclusion, PlacementKind, RankReason, Verdict,
    };

    let mut f = Fixture::new();
    let first = accepted(&f.submit("occupant", None, create())).job;
    let task = f.journal.job(first).unwrap().unwrap().job.primary;
    f.submit("occupy", Some(first), start(task));
    let next = NodeId::from_bytes([5; 32]);
    let later = NodeId::from_bytes([6; 32]);
    let unreachable = NodeId::from_bytes([7; 32]);
    f.journal.set_runner_limits(Some(Arc::new(HashMap::from([
        (NODE, NonZeroU16::MIN),
        (next, NonZeroU16::MIN),
    ]))));

    let (job, task) = second_capacity_job(&mut f, "fallback");
    let waiting = f.journal.job(job).unwrap().unwrap().operations[0].id;
    let ranked = |node, milli| Candidate {
        node,
        verdict: Verdict::Eligible {
            rank: vec![RankReason::Load { milli }],
        },
    };
    let no_answer = Candidate {
        node: unreachable,
        verdict: Verdict::Excluded {
            reasons: vec![Exclusion::NoAnswer { within_ms: 5_000 }],
        },
    };
    let place = |operation, task, candidates| Observation::Placed {
        operation,
        task,
        decision: PlacementDecision {
            kind: PlacementKind::Initial,
            decided_at_ms: 1_700,
            chosen: Some(NODE),
            candidates,
        },
    };
    let result = f
        .journal
        .observe_authority(
            job,
            &place(
                waiting,
                task,
                vec![
                    ranked(NODE, 1),
                    ranked(next, 2),
                    ranked(later, 3),
                    no_answer.clone(),
                ],
            ),
            1_700,
        )
        .unwrap();
    assert!(result.events.iter().any(|event| matches!(
        event,
        ManagedEvent::AttemptGranted { resource: ResourceRef::Node { node }, .. }
            if *node == next
    )));
    let recorded = f.journal.placements(job).unwrap().remove(0).1;
    assert_eq!(recorded.chosen, Some(next));
    assert_eq!(
        recorded.candidates,
        vec![
            ranked(next, 2),
            ranked(later, 3),
            Candidate {
                node: NODE,
                verdict: Verdict::Excluded {
                    reasons: vec![Exclusion::RunnerCapacity {
                        limit: 1,
                        occupied: 1
                    }],
                }
            },
            no_answer,
        ]
    );

    let mut third_ids = f.ids();
    third_ids.job = JobId::from_bytes([0x03; 16]);
    let all_full = accepted(
        &f.journal
            .submit(&envelope("all-full", None, create()), third_ids)
            .unwrap(),
    )
    .job;
    let before = f.journal.job(all_full).unwrap().unwrap();
    assert!(matches!(
        f.journal.observe_authority(
            all_full,
            &place(
                before.operations[0].id,
                third_ids.task,
                vec![ranked(NODE, 1), ranked(next, 2)]
            ),
            1_800
        ),
        Err(CommitError::RunnerCapacity { node: NODE, .. })
    ));
    assert_eq!(f.journal.job(all_full).unwrap(), Some(before));

    f.reopen();
    f.journal.verify().unwrap();
    assert_eq!(f.journal.placements(job).unwrap()[0].1, recorded);
}

#[test]
fn capacity_fallback_never_moves_a_pinned_job_to_a_different_runner() {
    use fabric_core::managed::placement::{Candidate, PlacementKind, Verdict};

    let mut f = Fixture::new();
    let first = accepted(&f.submit("occupant", None, create())).job;
    let task = f.journal.job(first).unwrap().unwrap().job.primary;
    f.submit("occupy", Some(first), start(task));
    f.journal
        .set_runner_limits(Some(Arc::new(HashMap::from([(NODE, NonZeroU16::MIN)]))));
    let mut pinned = create();
    let Command::CreateJob { policy, .. } = &mut pinned else {
        panic!("create fixture must return CreateJob")
    };
    policy.placement.pin = Some(NODE);
    let mut ids = f.ids();
    ids.job = JobId::from_bytes([0x02; 16]);
    let op = f
        .journal
        .submit(&envelope("pinned", None, pinned), ids)
        .unwrap();
    let candidate = |node| Candidate {
        node,
        verdict: Verdict::Eligible { rank: Vec::new() },
    };
    let placement = Observation::Placed {
        operation: accepted(&op).operation,
        task: ids.task,
        decision: PlacementDecision {
            kind: PlacementKind::Initial,
            decided_at_ms: 1_700,
            chosen: Some(NODE),
            // Even when given a list with a spare entry, the journal
            // must enforce the effective pin before considering fallback.
            candidates: vec![candidate(NODE), candidate(NodeId::from_bytes([5; 32]))],
        },
    };
    assert!(matches!(
        f.journal.observe_authority(ids.job, &placement, 1_700),
        Err(CommitError::RunnerCapacity { node: NODE, .. })
    ));
    assert!(f.journal.job(ids.job).unwrap().unwrap().attempts.is_empty());
    assert!(f.journal.placements(ids.job).unwrap().is_empty());
    f.journal.set_runner_limits(None);
    f.journal.set_runner_draining(NODE, true).unwrap();
    assert!(matches!(
        f.journal.observe_authority(ids.job, &placement, 1_800),
        Err(CommitError::RunnerDraining { node: NODE })
    ));
    assert!(f.journal.job(ids.job).unwrap().unwrap().attempts.is_empty());
    f.journal.set_runner_draining(NODE, false).unwrap();
    f.journal
        .observe_authority(ids.job, &placement, 1_900)
        .unwrap();
    assert_eq!(
        f.journal.placements(ids.job).unwrap()[0].1.chosen,
        Some(NODE)
    );
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "the cases share one assertion path and separate journals"
)]
fn a_configured_pin_only_waits_on_temporary_probes_before_its_durable_deadline() {
    use fabric_core::managed::placement::{Candidate, Exclusion, PlacementKind, Verdict};

    let no_answer = Exclusion::NoAnswer { within_ms: 5_000 };
    let old_facts = Exclusion::Stale { age_ms: 8_000 };
    let hard = Exclusion::HarnessMissing {
        kind: HarnessKind::Codex,
    };
    let elsewhere = NodeId::from_bytes([6; 32]);
    let limits = Some(Arc::new(HashMap::from([(NODE, NonZeroU16::MIN)])));
    for (label, configured, pin, candidate, reasons, waits) in [
        (
            "offline",
            true,
            Some(NODE),
            NODE,
            vec![no_answer.clone()],
            true,
        ),
        (
            "stale",
            true,
            Some(NODE),
            NODE,
            vec![old_facts.clone()],
            true,
        ),
        (
            "unconfigured",
            false,
            Some(NODE),
            NODE,
            vec![no_answer.clone()],
            false,
        ),
        (
            "unpaired",
            true,
            Some(NODE),
            elsewhere,
            vec![no_answer],
            false,
        ),
        (
            "incompatible",
            true,
            Some(NODE),
            NODE,
            vec![old_facts, hard],
            false,
        ),
        (
            "unpinned",
            true,
            None,
            NODE,
            vec![Exclusion::NoAnswer { within_ms: 5_000 }],
            false,
        ),
    ] {
        let mut f = Fixture::new();
        let mut command = create();
        let Command::CreateJob { policy, source, .. } = &mut command else {
            panic!("fixture must make a create");
        };
        policy.placement.pin = pin;
        *source = SourceBinding::Empty;
        let ids = f.ids();
        let answer = f
            .journal
            .submit(&envelope(label, None, command), ids)
            .unwrap();
        let observation = Observation::Placed {
            operation: accepted(&answer).operation,
            task: ids.task,
            decision: PlacementDecision {
                kind: PlacementKind::Initial,
                decided_at_ms: ids.at_ms + 10,
                chosen: None,
                candidates: vec![Candidate {
                    node: candidate,
                    verdict: Verdict::Excluded { reasons },
                }],
            },
        };
        f.journal
            .set_runner_limits(if configured { limits.clone() } else { None });
        let before = f.journal.job(ids.job).unwrap();
        let at = ids.at_ms + PINNED_PROBE_WAIT_MS - 1;
        let result = f.journal.observe_authority(ids.job, &observation, at);
        if waits {
            assert!(
                matches!(result, Err(CommitError::RunnerProbeDeferred { node: NODE })),
                "{label}: {result:?}"
            );
            assert_eq!(f.journal.job(ids.job).unwrap(), before);
            f.reopen();
            f.journal.set_runner_limits(limits.clone());
            f.journal
                .observe_authority(ids.job, &observation, at + 1)
                .unwrap();
        } else {
            result.unwrap();
        }
        assert_eq!(f.journal.placements(ids.job).unwrap().len(), 1);
        let state = f.journal.job(ids.job).unwrap().unwrap();
        assert!(state.attempts.is_empty());
        assert_eq!(state.operations[0].status, OperationStatus::Succeeded);
    }
}

#[test]
fn a_drain_survives_restart_and_blocks_direct_grants_until_resume() {
    let mut f = Fixture::new();
    let job = accepted(&f.submit("drain", None, create())).job;
    let before = f.journal.job(job).unwrap().unwrap();
    let request = envelope("wait", Some(job), start(before.job.primary));
    assert!(!f.journal.runner_draining(NODE).unwrap());
    for _ in 0..2 {
        f.journal.set_runner_draining(NODE, true).unwrap();
    }
    f.reopen();
    assert!(f.journal.runner_draining(NODE).unwrap());
    assert!(matches!(
        f.journal.submit(&request, ids(4)),
        Err(CommitError::RunnerDraining { node: NODE })
    ));
    assert_eq!(f.journal.job(job).unwrap(), Some(before));
    f.journal.set_runner_draining(NODE, false).unwrap();
    f.journal.set_runner_draining(NODE, false).unwrap();
    f.reopen();
    assert!(!f.journal.runner_draining(NODE).unwrap());
    f.journal.submit(&request, ids(5)).unwrap();
    f.journal.set_runner_draining(NODE, true).unwrap();
    assert!(f.journal.submit(&request, ids(6)).unwrap().replayed);
    assert_eq!(f.journal.job(job).unwrap().unwrap().attempts.len(), 1);
    f.journal.verify().unwrap();
}

#[test]
fn a_drain_after_probes_excludes_only_that_runner_and_all_drained_waits() {
    use fabric_core::managed::placement::{Candidate, PlacementKind};
    let mut f = Fixture::new();
    let job = accepted(&f.submit("drain-round", None, create())).job;
    let state = f.journal.job(job).unwrap().unwrap();
    let other = NodeId::from_bytes([9; 32]);
    let probe = Observation::Placed {
        operation: state.operations[0].id,
        task: state.job.primary,
        decision: PlacementDecision {
            kind: PlacementKind::Initial,
            decided_at_ms: 1500,
            chosen: Some(NODE),
            candidates: [NODE, other]
                .map(|node| Candidate {
                    node,
                    verdict: Verdict::Eligible { rank: vec![] },
                })
                .to_vec(),
        },
    };
    f.journal.set_runner_draining(NODE, true).unwrap();
    f.journal.set_runner_draining(other, true).unwrap();
    assert!(matches!(
        f.journal.observe_authority(job, &probe, 1600),
        Err(CommitError::RunnerDraining { .. })
    ));
    assert_eq!(f.journal.job(job).unwrap(), Some(state));
    f.journal.set_runner_draining(other, false).unwrap();
    f.journal.observe_authority(job, &probe, 1700).unwrap();
    f.reopen();
    let decision = f.journal.placements(job).unwrap().remove(0).1;
    assert_eq!(decision.chosen, Some(other));
    assert_eq!(
        decision.candidates[1],
        Candidate {
            node: NODE,
            verdict: Verdict::Excluded {
                reasons: vec![Exclusion::RunnerDraining]
            }
        }
    );
    f.journal.verify().unwrap();
}

#[test]
fn model_gate_survives_restart_and_fences_only_an_idle_exact_grant() {
    let mut f = Fixture::new();
    let mut command = create();
    if let Command::CreateJob { policy, .. } = &mut command {
        policy.recovery = fabric_core::managed::RecoveryPolicy::RestartFromAcknowledged;
    }
    let job = accepted(&f.submit("create", None, command)).job;
    let task = f.journal.job(job).unwrap().unwrap().job.primary;
    let operation = accepted(&f.submit("start", Some(job), start(task))).operation;
    f.journal
        .mark_authority(job, operation, OperationMark::Dispatched, 2_000)
        .unwrap();
    let state = f.journal.job(job).unwrap().unwrap();
    let active = state.live_attempt().unwrap();
    let attempt = active.id;
    let token = GrantToken {
        job,
        attempt,
        generation: active.generation,
    };
    let started = Observation::Started {
        attempt,
        generation: token.generation,
    };
    f.journal
        .observe(&token, Some(NODE), &started, 2_001)
        .unwrap()
        .unwrap();
    let digest = [3; 32];
    assert!(
        f.journal
            .register_model_gate(job, attempt, operation, NODE, digest)
            .unwrap()
    );
    assert!(
        !f.journal
            .register_model_gate(job, attempt, operation, NODE, [9; 32])
            .unwrap()
    );
    assert!(
        f.journal
            .record_idle_model_fence(job, attempt, operation, NODE, 2_002)
            .unwrap()
            .is_none()
    );
    let (snapshot, cut) = captured(&mut f, &token, 22);
    f.journal
        .acknowledge(job, &ack(&token, snapshot, cut), 2_200)
        .unwrap();
    let (late_snapshot, late_cut) = captured(&mut f, &token, 23);
    let first = [4; 16];
    assert!(f.journal.admit_model_request(digest, first).unwrap());
    assert!(!f.journal.admit_model_request(digest, first).unwrap());
    f.reopen();
    assert!(
        f.journal
            .record_idle_model_fence(job, attempt, operation, NODE, 2_300)
            .unwrap()
            .is_none()
    );
    assert!(f.journal.complete_model_request(digest, first).unwrap());
    assert!(!f.journal.admit_model_request(digest, first).unwrap());
    let foreign = NodeId::from_bytes([33; 32]);
    assert!(
        f.journal
            .record_idle_model_fence(job, attempt, operation, foreign, 2_301)
            .unwrap()
            .is_none()
    );
    assert!(
        f.journal
            .record_idle_model_fence(job, attempt, operation, NODE, 2_302)
            .unwrap()
            .is_some()
    );
    f.reopen();
    assert!(f.journal.runner_model_fenced(attempt).unwrap());
    assert!(!f.journal.runner_stop_confirmed(attempt).unwrap());
    assert!(!f.journal.admit_model_request(digest, [5; 16]).unwrap());
    assert!(
        f.journal
            .observe(&token, Some(NODE), &started, 2_303)
            .unwrap()
            .is_err()
    );
    assert!(
        f.journal
            .acknowledge(job, &ack(&token, late_snapshot, late_cut), 2_304)
            .is_err()
    );
    f.journal.verify().unwrap();
}

pub(crate) fn ready_create(n: u8) -> (Envelope<Command>, NewIds) {
    let mut fresh = ids(n);
    fresh.job = JobId::from_bytes([n; 16]);
    (envelope(&format!("ready-{n}"), None, create()), fresh)
}

#[test]
fn ready_group_after_lost_reply_replays_the_same_individual_answers() {
    let mut f = Fixture::new();
    let group: Vec<_> = (1..=100).map(ready_create).collect();
    let original = f.submit("ready-1", None, create());
    let committed = f.journal.submit_group(&group).unwrap();
    assert_eq!(committed[0].bytes, original.bytes);
    assert!(committed[0].replayed);
    assert!(committed[1..].iter().all(|a| !a.replayed));
    f.reopen();
    let retry = f.journal.submit_group(&group).unwrap();
    assert_eq!(retry.len(), group.len());
    for ((before, after), (request, fresh)) in committed.iter().zip(retry).zip(&group) {
        assert_eq!(accepted(before).job, fresh.job);
        assert!(after.replayed);
        assert_eq!(before.bytes, after.bytes);
        assert_eq!(
            after.bytes,
            f.journal.submit(request, *fresh).unwrap().bytes
        );
    }
    assert_eq!(count(&f.path(), "operations"), 100);
    f.journal.verify().unwrap();
}

#[test]
fn ready_group_rejects_non_creates_and_rolls_back_a_late_conflict() {
    let mut f = Fixture::new();
    let mut conflict = ready_create(3);
    conflict.0.key = ready_create(1).0.key;
    if let Command::CreateJob { intent, .. } = &mut conflict.0.body {
        intent.goal.push('!');
    }
    assert!(matches!(
        f.journal
            .submit_group(&[ready_create(1), ready_create(2), conflict]),
        Err(CommitError::Domain(DomainError::OperationConflict { .. }))
    ));
    let mut other = ready_create(2);
    other.0.body = Command::CancelJob {
        reason: "cancel".into(),
    };
    assert!(f.journal.submit_group(&[ready_create(1), other]).is_err());
    assert!(f.journal.submit_group(&[]).is_err());
    assert!(
        f.journal
            .submit_group(&(1..=101).map(ready_create).collect::<Vec<_>>())
            .is_err()
    );
    f.reopen();
    assert_eq!(count(&f.path(), "operations"), 0);
    assert_eq!(count(&f.path(), "events"), 0);
    f.journal.verify().unwrap();
}

#[test]
fn direct_history_scopes_model_and_runner_and_excludes_steady_queue() {
    let mut f = Fixture::new();
    let mut command = create();
    if let Command::CreateJob { intent, .. } = &mut command {
        intent.acceptance.push(format!(
            "{}test",
            fabric_core::managed::launch::DIRECT_CODEX_MODEL
        ));
    }
    let key = format!("direct-fleet-v1:{}:0", "0".repeat(64));
    let job = accepted(&f.submit(&key, None, command)).job;
    let primary = f.journal.job(job).unwrap().unwrap().job.primary;
    let grant = accepted(&f.submit("start", Some(job), start(primary))).operation;
    f.journal
        .mark_authority(job, grant, OperationMark::Dispatched, 2000)
        .unwrap();
    let a = f.journal.job(job).unwrap().unwrap().attempts[0].clone();
    let other = NodeId::from_bytes([7; 32]);
    let history =
        |f: &Fixture, model: &str, node| f.journal.direct_history(model, node, &[NODE]).unwrap();
    assert_eq!(history(&f, "test", other), (vec![], vec![]));
    f.journal
        .observe_authority(
            job,
            &Observation::Started {
                attempt: a.id,
                generation: a.generation,
            },
            2001,
        )
        .unwrap();
    f.journal
        .observe_authority(
            job,
            &Observation::Exited {
                attempt: a.id,
                generation: a.generation,
                outcome: fabric_core::managed::ExitOutcome::Succeeded,
            },
            3000,
        )
        .unwrap();
    f.reopen();
    assert_eq!(history(&f, "test", other), (vec![1998], vec![]));
    assert_eq!(history(&f, "test", NODE), (vec![], vec![1999]));
    assert_eq!(history(&f, "other", NODE), (vec![], vec![]));
    assert_eq!(
        f.journal.direct_history("test", other, &[]).unwrap(),
        (vec![], vec![])
    );
}
