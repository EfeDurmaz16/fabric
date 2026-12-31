//! `Journal::each_job`: a list reads the rows it shows, and says of them
//! what a load of each job says.

use std::sync::atomic::{AtomicBool, Ordering};

use fabric_core::managed::{
    AttemptId, CheckpointAck, EffectRequest, EventDigest, EventFrame, ExitOutcome, ManagedJob,
    OperationId, PACKAGE_VERSION, PortableCut, Program, Task, TaskClass, TaskId, TaskKind,
    WorkPackage, WorkspaceRevision,
};

use super::*;

fn id(first: u8) -> JobId {
    JobId::from_bytes([first; 16])
}

/// Three jobs, the oldest with the lowest id. It has three tasks and two
/// attempts, the next one was never started, and the newest runs. Later
/// tasks and attempts have lower ids, so an order by those ids shows.
fn three_jobs() -> Fixture {
    let mut f = Fixture::new();
    let mut n = 0;
    let mut submit = |f: &mut Fixture, job: u8, made: bool, body: Command| {
        n += 1;
        let ids = NewIds {
            job: id(job),
            task: TaskId::from_bytes([200 - n; 16]),
            attempt: AttemptId::from_bytes([200 - n; 16]),
            operation: OperationId::from_bytes([n; 16]),
            at_ms: 1_000 + u64::from(n),
        };
        let envelope = envelope(&format!("key-{n}"), made.then_some(id(job)), body);
        accepted(&f.journal.submit(&envelope, ids).unwrap());
    };
    for job in [1, 3, 2] {
        submit(&mut f, job, false, create());
    }
    let primary = |f: &Fixture, job| f.journal.job(id(job)).unwrap().unwrap().job.primary;
    let task = primary(&f, 1);
    submit(&mut f, 1, true, start(task));
    for label in ["build", "test"] {
        let register = Command::RegisterTask {
            parent: task,
            kind: TaskKind::Child {
                label: label.into(),
            },
            restart: RestartPolicy::ExplicitOnly,
            class: TaskClass::Build,
            program: Some(Program {
                argv: vec!["cargo".into(), label.into()],
                cwd: None,
                env_allowlist: Vec::new(),
            }),
        };
        submit(&mut f, 1, true, register);
    }
    let attempt = f.journal.job(id(1)).unwrap().unwrap().attempts[0].clone();
    let failed = Observation::Exited {
        attempt: attempt.id,
        generation: attempt.generation,
        outcome: ExitOutcome::Failed { code: Some(1) },
    };
    f.journal.observe_authority(id(1), &failed, 2_000).unwrap();
    submit(&mut f, 1, true, start(task));
    let task = primary(&f, 2);
    submit(&mut f, 2, true, start(task));
    f
}

type Shown = (ManagedJob, Vec<Task>, Vec<Attempt>);

/// What `each_job` gives, put in the order of `jobs`.
fn listed(journal: &Journal) -> Result<Vec<Shown>, CommitError> {
    let mut rows = Vec::new();
    journal.each_job(|job| rows.push(job))?;
    rows.sort_by_key(|rows| (rows.created_ms, rows.job.id));
    Ok(rows
        .into_iter()
        .map(|rows| (rows.job, rows.tasks, rows.attempts))
        .collect())
}

/// What a load of each job in `jobs` gives.
fn loaded(journal: &Journal) -> Result<Vec<Shown>, CommitError> {
    let mut states = Vec::new();
    for job in journal.jobs()? {
        let state = journal.job(job)?.unwrap();
        states.push((state.job, state.tasks, state.attempts));
    }
    Ok(states)
}

#[test]
fn a_list_gives_each_job_as_a_load_gives_it() {
    let f = three_jobs();
    let shown = listed(&f.journal).unwrap();
    assert_eq!(shown, loaded(&f.journal).unwrap());
    let sizes = shown
        .iter()
        .map(|(job, tasks, attempts)| (job.id, tasks.len(), attempts.len()));
    assert_eq!(
        sizes.collect::<Vec<_>>(),
        [(id(1), 3, 2), (id(3), 1, 0), (id(2), 1, 1)]
    );
    assert!(listed(&Fixture::new().journal).unwrap().is_empty());
}

/// Rows of a job that is gone, before, between and after the others, stay
/// out of every other job and hide none of the rows that follow.
#[test]
fn a_list_passes_over_the_rows_of_no_job() {
    let f = three_jobs();
    let expected = loaded(&f.journal).unwrap();
    let conn = Connection::open(f.path()).unwrap();
    conn.pragma_update(None, "foreign_keys", false).unwrap();
    for stray in ["00", "0101010101010101010101010101ffff", "ff"] {
        let stray = format!("{stray:0<32}");
        for (table, rest) in [
            (
                "tasks",
                "task_id, parent_id, kind, kind_body, restart, state, created_rev, class, program",
            ),
            (
                "attempts",
                "attempt_id, task_id, generation, resource, granted_by, status, status_body,
                 granted_ms",
            ),
        ] {
            let after_id = rest.split_once(',').unwrap().1;
            let copies = conn
                .execute(
                    &format!(
                        "INSERT INTO {table} (job_id, {rest})
                         SELECT x'{stray}', randomblob(16), {after_id} FROM {table}
                         WHERE job_id = ?1"
                    ),
                    [id(1).to_bytes()],
                )
                .unwrap();
            assert!(copies > 1);
        }
        let damaged = format!(
            "INSERT INTO events (job_id, revision, kind, body, digest, at_ms)
             VALUES (x'{stray}', 1, 'checkpoint_captured', x'00', zeroblob(32), 1)"
        );
        conn.execute(&damaged, []).unwrap();
    }
    assert_eq!(listed(&f.journal).unwrap(), expected);
}

/// Gives the newest and then the oldest job one event of each kind that a
/// load reads. Both name the same attempt, snapshot and operation.
fn with_every_event(f: &Fixture) -> Connection {
    let conn = Connection::open(f.path()).unwrap();
    conn.execute_batch(
        "PRAGMA ignore_check_constraints = ON;
         DROP TRIGGER events_append_only_update;",
    )
    .unwrap();
    let state = f.journal.job(id(1)).unwrap().unwrap();
    let (attempt, generation) = (state.attempts[0].id, state.attempts[0].generation);
    let (snapshot, cut) = (SnapshotId::of(b"cut"), CutDigest::from_bytes([7; 32]));
    let operation = OperationId::from_bytes([9; 16]);
    for job in [2, 1] {
        let mut frame = f.journal.events(id(job), None, 1).unwrap()[0].frame.clone();
        for event in [
            ManagedEvent::EffectRequested {
                operation,
                request: EffectRequest::ContinueWithHarness {
                    task: state.job.primary,
                    pin: None,
                    target_harness: HarnessKind::Codex,
                },
            },
            ManagedEvent::CheckpointCaptured {
                attempt,
                generation,
                snapshot,
                cut,
            },
            ManagedEvent::CheckpointAcknowledged {
                ack: CheckpointAck {
                    attempt,
                    generation,
                    snapshot,
                    cut,
                    manifests: 1,
                    chunks: 1,
                    bytes: 1,
                    fetched_from: NODE,
                },
            },
            ManagedEvent::PortableCutPrepared {
                prepared: PortableCut {
                    operation,
                    attempt,
                    generation,
                    snapshot,
                    cut,
                    package: None,
                },
            },
            ManagedEvent::PortableCutApproved {
                operation,
                package: Box::new(WorkPackage {
                    version: PACKAGE_VERSION,
                    job: id(job),
                    revision: frame.revision,
                    intent: state.job.intent.clone(),
                    decisions: Vec::new(),
                    tasks: Vec::new(),
                    workspace: WorkspaceRevision {
                        bundle_head: snapshot,
                        ledger_head: EventDigest::from_bytes([2; 32]),
                    },
                    evidence: Vec::new(),
                    questions: Vec::new(),
                    artifacts: Vec::new(),
                    next_actions: Vec::new(),
                }),
            },
            ManagedEvent::CheckpointCutRecorded {
                attempt,
                snapshot,
                cut,
                receipts: Vec::new(),
            },
        ] {
            let kind = event.name();
            frame.event = event;
            let body = frame.encode().unwrap();
            conn.execute(
                "INSERT INTO events (job_id, revision, kind, body, digest, at_ms)
                 VALUES (?1, 1, ?2, ?3, ?4, 1)",
                rusqlite::params![
                    id(job).to_bytes(),
                    kind,
                    body,
                    EventFrame::digest(&body).to_bytes()
                ],
            )
            .unwrap();
        }
    }
    conn
}

/// With two damaged jobs a list names the older one, as the loads in the
/// order of `jobs` do, though the walk meets the other first. The rows of
/// operations and events count too, though a list does not show them.
#[test]
fn a_list_fails_on_a_damaged_row_with_the_error_of_a_load() {
    let f = three_jobs();
    with_every_event(&f);
    assert!(project::rest_reads(&f.journal.conn).unwrap());
    assert_eq!(listed(&f.journal).unwrap(), loaded(&f.journal).unwrap());

    let both: &[u8] = &[1, 2];
    for (table, damage, row, jobs) in [
        ("jobs", "revision = 0", "TRUE", both),
        ("jobs", "state = 'gone'", "TRUE", both),
        ("jobs", "intent = x'00'", "TRUE", both),
        ("jobs", "source = x'00'", "TRUE", both),
        ("jobs", "policy = x'00'", "TRUE", both),
        ("tasks", "kind_body = x'00'", "TRUE", both),
        ("tasks", "restart = 'gone'", "TRUE", both),
        ("tasks", "state = 'gone'", "TRUE", both),
        ("tasks", "class = 'gone'", "TRUE", both),
        ("tasks", "program = x'00'", "TRUE", both),
        ("attempts", "generation = -1", "TRUE", both),
        ("attempts", "resource = x'00'", "TRUE", both),
        ("attempts", "status_body = x'00'", "TRUE", both),
        ("attempts", "unavailable_since_ms = -1", "TRUE", both),
        ("operations", "op_key = '!' || op_key", "TRUE", both),
        ("operations", "request_digest = x'00'", "TRUE", both),
        ("operations", "kind = 'gone'", "TRUE", both),
        ("operations", "accepted_rev = 0", "TRUE", both),
        ("operations", "status = 'gone'", "TRUE", both),
        ("events", "body = x'00'", "kind = 'effect_requested'", both),
        (
            "events",
            "body = x'00'",
            "kind = 'checkpoint_captured'",
            both,
        ),
        (
            "events",
            "body = x'00'",
            "kind = 'checkpoint_acknowledged'",
            both,
        ),
        (
            "events",
            "body = x'00'",
            "kind = 'checkpoint_cut_recorded'",
            both,
        ),
        (
            "events",
            "body = x'00'",
            "kind = 'portable_cut_prepared'",
            both,
        ),
        (
            "events",
            "body = x'00'",
            "kind = 'portable_cut_approved'",
            both,
        ),
        (
            "events",
            "kind = 'checkpoint_captured'",
            "kind = 'job_created'",
            both,
        ),
        // These take from the oldest job a capture and a cut that the newest
        // one still has.
        (
            "events",
            "kind = 'gone'",
            "kind = 'checkpoint_captured'",
            &[1],
        ),
        (
            "events",
            "kind = 'gone'",
            "kind = 'portable_cut_prepared'",
            &[1],
        ),
    ] {
        let f = three_jobs();
        let conn = with_every_event(&f);
        for &job in jobs {
            // One row of each job, so the two differ in what else they hold.
            let changed = conn.execute(
                &format!(
                    "UPDATE {table} SET {damage} WHERE rowid =
                     (SELECT rowid FROM {table} WHERE job_id = ?1 AND {row} LIMIT 1)"
                ),
                [id(job).to_bytes()],
            );
            assert_eq!(changed.unwrap(), 1, "{table} {damage}");
        }
        let expected = loaded(&f.journal).unwrap_err().to_string();
        let error = listed(&f.journal).unwrap_err().to_string();
        assert_eq!(error, expected, "{table} {damage}");
        let newest = id(2).to_string();
        assert!(!error.contains(&newest), "{table} {damage}: {error}");
    }
}

/// A job and its task come and go in one commit, and no list sees one of
/// them alone.
#[test]
fn a_list_is_of_one_state_while_the_journal_is_written() {
    let f = three_jobs();
    let writer = Connection::open(f.path()).unwrap();
    writer
        .execute_batch(
            "PRAGMA synchronous = OFF; PRAGMA foreign_keys = OFF;
             DELETE FROM attempts; DELETE FROM tasks WHERE job_id != x'02020202020202020202020202020202';
             DELETE FROM jobs WHERE job_id != x'02020202020202020202020202020202';
             CREATE TEMP TABLE job AS SELECT * FROM jobs; CREATE TEMP TABLE task AS SELECT * FROM tasks;",
        )
        .unwrap();
    let done = &AtomicBool::new(false);
    let (mut with, mut without, mut split) = (0, 0, 0);
    std::thread::scope(|scope| {
        scope.spawn(move || {
            while !done.load(Ordering::Relaxed) {
                writer
                    .execute_batch(
                        "BEGIN IMMEDIATE; DELETE FROM main.tasks; DELETE FROM main.jobs; COMMIT;
                         BEGIN IMMEDIATE; INSERT INTO main.jobs SELECT * FROM job;
                         INSERT INTO main.tasks SELECT * FROM task; COMMIT;",
                    )
                    .unwrap();
            }
        });
        for _ in 0..20_000 {
            let mut tasks = None;
            let read = f.journal.each_job(|rows| tasks = Some(rows.tasks.len()));
            match (read, tasks) {
                (Ok(()), Some(1)) => with += 1,
                (Ok(()), None) => without += 1,
                _ => split += 1,
            }
        }
        done.store(true, Ordering::Relaxed);
    });
    assert_eq!(split, 0, "lists of a job without its task");
    assert!(with > 0 && without > 0, "{with} with, {without} without");
}

/// Each of the three reads walks an index in the order of the job ids. A
/// sort would hold every row of the journal at once.
#[test]
fn a_list_sorts_nothing() {
    let f = Fixture::new();
    let source = include_str!("../project.rs");
    let walk = &source[source.find("fn each_job(").unwrap()..];
    let plans: Vec<String> = walk
        .split("prepare_cached(")
        .skip(1)
        .take(3)
        .map(|call| {
            let text = call.split('"').nth(1).unwrap();
            let mut plan = f
                .journal
                .conn
                .prepare(&format!("EXPLAIN QUERY PLAN {text}"))
                .unwrap();
            let steps = plan.query_map([], |r| r.get::<_, String>(3)).unwrap();
            steps.map(Result::unwrap).collect::<Vec<_>>().join("; ")
        })
        .collect();
    assert_eq!(
        plans,
        [
            "SCAN jobs USING INDEX sqlite_autoindex_jobs_1",
            "SCAN tasks USING INDEX tasks_by_job",
            "SCAN attempts USING INDEX sqlite_autoindex_attempts_2",
        ]
    );
}
