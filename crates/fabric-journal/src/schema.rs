//! The journal's schema and its migrations.
//!
//! Invariant: a file is a journal only when its `application_id` is
//! [`APPLICATION_ID`]; its `user_version` is the schema version. Version
//! `n` becomes `n + 1` only by running `MIGRATIONS[n - 1]` in its own
//! `BEGIN IMMEDIATE` transaction that ends by setting `user_version`, and
//! no migration rewrites an event's `body` or `digest`.

/// `"FBRJ"`: the `application_id` of every journal.
pub const APPLICATION_ID: i32 = 0x4642_524A;

/// The schema version this crate writes and reads.
pub const SCHEMA_VERSION: u32 = 10;

/// The pragmas every connection runs before anything else.
pub(crate) const CONNECTION_PRAGMAS: &str = "
PRAGMA journal_mode = WAL;
PRAGMA synchronous = FULL;
PRAGMA fullfsync = ON;
PRAGMA foreign_keys = ON;
PRAGMA busy_timeout = 10000;
";

/// Version 1, written whole by `Journal::create`.
pub(crate) const V1: &str = "
CREATE TABLE meta (
  key   TEXT PRIMARY KEY,
  value TEXT NOT NULL
) STRICT;

CREATE TABLE jobs (
  job_id       BLOB PRIMARY KEY CHECK (length(job_id) = 16),
  mode         TEXT NOT NULL CHECK (mode = 'managed'),
  revision     INTEGER NOT NULL CHECK (revision >= 1),
  generation   INTEGER NOT NULL CHECK (generation >= 1),
  state        TEXT NOT NULL CHECK (state IN ('active','finished','cancelled')),
  primary_task BLOB NOT NULL CHECK (length(primary_task) = 16),
  intent       BLOB NOT NULL,
  source       BLOB NOT NULL,
  policy       BLOB NOT NULL,
  head_seq     INTEGER NOT NULL,
  created_ms   INTEGER NOT NULL,
  updated_ms   INTEGER NOT NULL
) STRICT;

CREATE TABLE operations (
  operation_id      BLOB PRIMARY KEY CHECK (length(operation_id) = 16),
  op_key            TEXT NOT NULL UNIQUE,
  request_digest    BLOB NOT NULL CHECK (length(request_digest) = 32),
  job_id            BLOB REFERENCES jobs(job_id),
  kind              TEXT NOT NULL CHECK (kind IN ('create_job','start_attempt','register_task','finish_task','cancel_job')),
  expected_revision INTEGER,
  accepted_rev      INTEGER,
  status            TEXT NOT NULL CHECK (status IN ('accepted','dispatched','succeeded','failed','cancelled','rejected','unknown')),
  result            BLOB NOT NULL,
  first_seq         INTEGER,
  accepted_ms       INTEGER NOT NULL,
  updated_ms        INTEGER NOT NULL,
  CHECK ((status = 'rejected') = (accepted_rev IS NULL))
) STRICT;
CREATE INDEX operations_by_job ON operations (job_id, first_seq);

CREATE TABLE tasks (
  task_id     BLOB PRIMARY KEY CHECK (length(task_id) = 16),
  job_id      BLOB NOT NULL REFERENCES jobs(job_id),
  parent_id   BLOB REFERENCES tasks(task_id),
  kind        TEXT NOT NULL CHECK (kind IN ('primary','child')),
  kind_body   BLOB NOT NULL,
  restart     TEXT NOT NULL CHECK (restart IN ('block','explicit_only')),
  state       TEXT NOT NULL CHECK (state IN ('open','succeeded','failed','cancelled')),
  created_rev INTEGER NOT NULL
) STRICT;
CREATE INDEX tasks_by_job ON tasks (job_id, created_rev);

CREATE TABLE attempts (
  attempt_id         BLOB PRIMARY KEY CHECK (length(attempt_id) = 16),
  task_id            BLOB NOT NULL REFERENCES tasks(task_id),
  job_id             BLOB NOT NULL REFERENCES jobs(job_id),
  generation         INTEGER NOT NULL CHECK (generation >= 1),
  resource           BLOB NOT NULL,
  initial_checkpoint BLOB CHECK (initial_checkpoint IS NULL OR length(initial_checkpoint) = 32),
  granted_by         BLOB NOT NULL REFERENCES operations(operation_id),
  status             TEXT NOT NULL CHECK (status IN ('granted','running','succeeded','failed','cancelled','checkpointed','lost','unknown')),
  status_body        BLOB NOT NULL,
  last_checkpoint    BLOB CHECK (last_checkpoint IS NULL OR length(last_checkpoint) = 32),
  granted_ms         INTEGER NOT NULL,
  ended_ms           INTEGER,
  UNIQUE (job_id, generation)
) STRICT;

CREATE TABLE events (
  seq          INTEGER PRIMARY KEY AUTOINCREMENT,
  job_id       BLOB NOT NULL REFERENCES jobs(job_id),
  revision     INTEGER NOT NULL CHECK (revision >= 1),
  operation_id BLOB REFERENCES operations(operation_id),
  kind         TEXT NOT NULL,
  body         BLOB NOT NULL,
  digest       BLOB NOT NULL CHECK (length(digest) = 32),
  prev_digest  BLOB CHECK (prev_digest IS NULL OR length(prev_digest) = 32),
  at_ms        INTEGER NOT NULL
) STRICT;
CREATE INDEX events_by_job ON events (job_id, seq);

CREATE TABLE evidence (
  evidence_id BLOB PRIMARY KEY CHECK (length(evidence_id) = 16),
  job_id      BLOB NOT NULL REFERENCES jobs(job_id),
  attempt_id  BLOB REFERENCES attempts(attempt_id),
  revision    INTEGER NOT NULL,
  kind        TEXT NOT NULL CHECK (kind IN ('checkpoint','exit')),
  ref         TEXT NOT NULL,
  digest      BLOB CHECK (digest IS NULL OR length(digest) = 32),
  seq         INTEGER NOT NULL REFERENCES events(seq)
) STRICT;

CREATE TRIGGER events_append_only_update BEFORE UPDATE ON events
  BEGIN SELECT RAISE(ABORT, 'events are append-only'); END;
CREATE TRIGGER events_append_only_delete BEFORE DELETE ON events
  BEGIN SELECT RAISE(ABORT, 'events are append-only'); END;
CREATE TRIGGER evidence_append_only_update BEFORE UPDATE ON evidence
  BEGIN SELECT RAISE(ABORT, 'evidence is append-only'); END;
CREATE TRIGGER evidence_append_only_delete BEFORE DELETE ON evidence
  BEGIN SELECT RAISE(ABORT, 'evidence is append-only'); END;
";

/// Version 2: provider operations, the effects an attempt asks a provider
/// worker for over the bridge (ADR 0021), completed for reconciliation and
/// cleanup by ADR 0022. Version 2 never shipped, so ADR 0022 amended this
/// table in place rather than adding version 3.
///
/// A provider operation shares the key and id space of `operations`
/// (checked on insert) and names the attempt whose generation fenced it,
/// or, for a cleanup, the create it cleans and that create's scope.
/// `status` holds the bridge's journal statuses, `rejected` included,
/// which an accepted command can never be. `profile`, `effect_class`,
/// `purpose`, `target` and `target_key` are written once at dispatch;
/// `locator` and `locator_key` are the last locator the worker reported.
/// Locators are Fabric's canonical JSON text, never parsed here, with a
/// digest of their identity (`*_key`) that the journal compares.
const V2: &str = "
CREATE TABLE provider_operations (
  operation_id   BLOB PRIMARY KEY CHECK (length(operation_id) = 16),
  op_key         TEXT NOT NULL UNIQUE,
  request_digest BLOB NOT NULL CHECK (length(request_digest) = 32),
  job_id         BLOB NOT NULL REFERENCES jobs(job_id),
  task_id        BLOB NOT NULL REFERENCES tasks(task_id),
  attempt_id     BLOB NOT NULL REFERENCES attempts(attempt_id),
  generation     INTEGER NOT NULL CHECK (generation >= 1),
  profile        TEXT NOT NULL,
  action         TEXT NOT NULL,
  effect_class   TEXT NOT NULL CHECK (effect_class IN ('create','mutate','destroy')),
  purpose        TEXT NOT NULL CHECK (purpose IN ('effect','cleanup')),
  cleans         BLOB REFERENCES provider_operations(operation_id),
  target         TEXT,
  target_key     BLOB CHECK (target_key IS NULL OR length(target_key) = 32),
  status         TEXT NOT NULL CHECK (status IN ('dispatched','unknown','attached','observed',
                   'succeeded','failed','cancelled','rejected','abandoned')),
  code           TEXT,
  reason         TEXT,
  effect         TEXT CHECK (effect IS NULL OR effect IN ('none','applied','pending','unknown')),
  locator        TEXT,
  locator_key    BLOB CHECK (locator_key IS NULL OR length(locator_key) = 32),
  searched       TEXT,
  abandon_reason TEXT,
  dispatched_ms  INTEGER NOT NULL,
  updated_ms     INTEGER NOT NULL,
  CHECK ((target IS NULL) = (target_key IS NULL)),
  CHECK ((locator IS NULL) = (locator_key IS NULL)),
  CHECK ((purpose = 'cleanup') = (cleans IS NOT NULL)),
  CHECK (purpose = 'effect' OR effect_class = 'destroy'),
  CHECK ((status = 'abandoned') = (abandon_reason IS NOT NULL)),
  CHECK (status NOT IN ('attached','observed') OR locator IS NOT NULL OR target IS NOT NULL)
) STRICT;
CREATE INDEX provider_operations_by_status ON provider_operations (status, dispatched_ms);
CREATE INDEX provider_operations_by_target ON provider_operations (target_key)
  WHERE target_key IS NOT NULL;
";

/// Version 3 (ADRs 0023 to 0027): the task class, the M5 command kinds,
/// the facade tokens and the projections of placements and continuations.
///
/// `operations.kind` is checked against the command kinds and `SQLite`
/// cannot widen a CHECK in place, so the table is rebuilt with the kinds
/// `cancel_task`, `record_note`, `checkpoint` and `continue` added and
/// every row copied; its rowids are not referenced by anything. The
/// migration runs with foreign keys off (the documented table rebuild),
/// and `open` runs `foreign_key_check` after it, so a dangling reference
/// fails the open instead of hiding in the file. No event's `body` or
/// `digest` changes: format 1 frames stay as they are and are read with
/// their frozen shapes.
const V3: &str = "
ALTER TABLE tasks ADD COLUMN class TEXT NOT NULL DEFAULT 'harness'
  CHECK (class IN ('build','test','harness','opaque'));
ALTER TABLE tasks ADD COLUMN program BLOB;

CREATE TABLE operations_v3 (
  operation_id      BLOB PRIMARY KEY CHECK (length(operation_id) = 16),
  op_key            TEXT NOT NULL UNIQUE,
  request_digest    BLOB NOT NULL CHECK (length(request_digest) = 32),
  job_id            BLOB REFERENCES jobs(job_id),
  kind              TEXT NOT NULL CHECK (kind IN ('create_job','start_attempt','register_task',
                      'finish_task','cancel_job','cancel_task','record_note','checkpoint','continue')),
  expected_revision INTEGER,
  accepted_rev      INTEGER,
  status            TEXT NOT NULL CHECK (status IN ('accepted','dispatched','succeeded','failed','cancelled','rejected','unknown')),
  result            BLOB NOT NULL,
  first_seq         INTEGER,
  accepted_ms       INTEGER NOT NULL,
  updated_ms        INTEGER NOT NULL,
  CHECK ((status = 'rejected') = (accepted_rev IS NULL))
) STRICT;
INSERT INTO operations_v3 SELECT operation_id, op_key, request_digest, job_id, kind,
  expected_revision, accepted_rev, status, result, first_seq, accepted_ms, updated_ms
  FROM operations;
DROP TABLE operations;
ALTER TABLE operations_v3 RENAME TO operations;
CREATE INDEX operations_by_job ON operations (job_id, first_seq);

CREATE TABLE facade_tokens (
  token_id   BLOB PRIMARY KEY CHECK (length(token_id) = 16),
  digest     BLOB NOT NULL UNIQUE CHECK (length(digest) = 32),
  actor      TEXT NOT NULL,
  jobs       BLOB NOT NULL,
  resources  BLOB NOT NULL,
  minted_ms  INTEGER NOT NULL,
  expires_ms INTEGER NOT NULL,
  revoked_ms INTEGER
) STRICT;

CREATE TABLE placements (
  seq        INTEGER PRIMARY KEY REFERENCES events(seq),
  job_id     BLOB NOT NULL REFERENCES jobs(job_id),
  task_id    BLOB NOT NULL REFERENCES tasks(task_id),
  kind       TEXT NOT NULL CHECK (kind IN ('initial','planned_handoff','failover')),
  chosen     BLOB CHECK (chosen IS NULL OR length(chosen) = 32),
  decided_ms INTEGER NOT NULL
) STRICT;
CREATE INDEX placements_by_job ON placements (job_id, seq);

CREATE TABLE continuations (
  attempt_id   BLOB PRIMARY KEY REFERENCES attempts(attempt_id),
  from_attempt BLOB NOT NULL REFERENCES attempts(attempt_id),
  achieved     TEXT NOT NULL CHECK (achieved IN ('native_session','new_native_session_with_package','workspace_only')),
  package      BLOB CHECK (package IS NULL OR length(package) = 32),
  seq          INTEGER NOT NULL REFERENCES events(seq)
) STRICT;

CREATE TABLE request_keys (
  op_key         TEXT PRIMARY KEY,
  request_digest BLOB NOT NULL CHECK (length(request_digest) = 32)
) STRICT;
";

/// Version 4 (ADR 0028): the attempt status `superseded`, the projection
/// columns `last_acknowledged` and `unavailable_since_ms` on `attempts`,
/// the evidence kind `checkpoint_ack`, and the command kinds `supersede`
/// and `recover`. `SQLite` cannot alter a CHECK constraint, so each table
/// is rebuilt with its rows copied, with foreign keys off as for version
/// 3. No event's `body` or `digest` changes.
const V4: &str = "
CREATE TABLE operations_v4 (
  operation_id      BLOB PRIMARY KEY CHECK (length(operation_id) = 16),
  op_key            TEXT NOT NULL UNIQUE,
  request_digest    BLOB NOT NULL CHECK (length(request_digest) = 32),
  job_id            BLOB REFERENCES jobs(job_id),
  kind              TEXT NOT NULL CHECK (kind IN ('create_job','start_attempt','register_task',
                      'finish_task','cancel_job','cancel_task','record_note','checkpoint','continue',
                      'supersede','recover')),
  expected_revision INTEGER,
  accepted_rev      INTEGER,
  status            TEXT NOT NULL CHECK (status IN ('accepted','dispatched','succeeded','failed','cancelled','rejected','unknown')),
  result            BLOB NOT NULL,
  first_seq         INTEGER,
  accepted_ms       INTEGER NOT NULL,
  updated_ms        INTEGER NOT NULL,
  CHECK ((status = 'rejected') = (accepted_rev IS NULL))
) STRICT;
INSERT INTO operations_v4 SELECT operation_id, op_key, request_digest, job_id, kind,
  expected_revision, accepted_rev, status, result, first_seq, accepted_ms, updated_ms
  FROM operations;
DROP TABLE operations;
ALTER TABLE operations_v4 RENAME TO operations;
CREATE INDEX operations_by_job ON operations (job_id, first_seq);

CREATE TABLE attempts_v4 (
  attempt_id           BLOB PRIMARY KEY CHECK (length(attempt_id) = 16),
  task_id              BLOB NOT NULL REFERENCES tasks(task_id),
  job_id               BLOB NOT NULL REFERENCES jobs(job_id),
  generation           INTEGER NOT NULL CHECK (generation >= 1),
  resource             BLOB NOT NULL,
  initial_checkpoint   BLOB CHECK (initial_checkpoint IS NULL OR length(initial_checkpoint) = 32),
  granted_by           BLOB NOT NULL REFERENCES operations(operation_id),
  status               TEXT NOT NULL CHECK (status IN ('granted','running','succeeded','failed','cancelled',
                         'checkpointed','lost','unknown','superseded')),
  status_body          BLOB NOT NULL,
  last_checkpoint      BLOB CHECK (last_checkpoint IS NULL OR length(last_checkpoint) = 32),
  granted_ms           INTEGER NOT NULL,
  ended_ms             INTEGER,
  last_acknowledged    BLOB CHECK (last_acknowledged IS NULL OR length(last_acknowledged) = 32),
  unavailable_since_ms INTEGER,
  UNIQUE (job_id, generation)
) STRICT;
INSERT INTO attempts_v4 (attempt_id, task_id, job_id, generation, resource, initial_checkpoint,
                         granted_by, status, status_body, last_checkpoint, granted_ms, ended_ms)
  SELECT attempt_id, task_id, job_id, generation, resource, initial_checkpoint,
         granted_by, status, status_body, last_checkpoint, granted_ms, ended_ms FROM attempts;
DROP TABLE attempts;
ALTER TABLE attempts_v4 RENAME TO attempts;

CREATE TABLE evidence_v4 (
  evidence_id BLOB PRIMARY KEY CHECK (length(evidence_id) = 16),
  job_id      BLOB NOT NULL REFERENCES jobs(job_id),
  attempt_id  BLOB REFERENCES attempts(attempt_id),
  revision    INTEGER NOT NULL,
  kind        TEXT NOT NULL CHECK (kind IN ('checkpoint','exit','checkpoint_ack')),
  ref         TEXT NOT NULL,
  digest      BLOB CHECK (digest IS NULL OR length(digest) = 32),
  seq         INTEGER NOT NULL REFERENCES events(seq)
) STRICT;
INSERT INTO evidence_v4 SELECT * FROM evidence;
DROP TABLE evidence;
ALTER TABLE evidence_v4 RENAME TO evidence;
CREATE TRIGGER evidence_append_only_update BEFORE UPDATE ON evidence
  BEGIN SELECT RAISE(ABORT, 'evidence is append-only'); END;
CREATE TRIGGER evidence_append_only_delete BEFORE DELETE ON evidence
  BEGIN SELECT RAISE(ABORT, 'evidence is append-only'); END;
";

/// Version 5: reservations and immutable admission bindings for checkpoint consumers.
const V5: &str = "
CREATE TABLE checkpoint_consumer_plans (
  op_key       TEXT PRIMARY KEY,
  child_a      BLOB NOT NULL CHECK (length(child_a) = 16),
  child_b      BLOB NOT NULL CHECK (length(child_b) = 16),
  base         BLOB NOT NULL CHECK (length(base) = 32),
  intent       BLOB NOT NULL CHECK (length(intent) = 32),
  CHECK (child_a < child_b)
) STRICT;

CREATE TABLE checkpoint_consumer_admissions (
  op_key       TEXT PRIMARY KEY REFERENCES checkpoint_consumer_plans(op_key),
  operation_id BLOB NOT NULL UNIQUE REFERENCES operations(operation_id),
  selections   BLOB NOT NULL CHECK (length(selections) = 144),
  snapshot     BLOB NOT NULL CHECK (length(snapshot) = 32)
) STRICT;

CREATE TRIGGER checkpoint_consumer_plans_no_update BEFORE UPDATE ON checkpoint_consumer_plans
  BEGIN SELECT RAISE(ABORT, 'checkpoint consumer plans are immutable'); END;
CREATE TRIGGER checkpoint_consumer_plans_no_delete BEFORE DELETE ON checkpoint_consumer_plans
  BEGIN SELECT RAISE(ABORT, 'checkpoint consumer plans are immutable'); END;
CREATE TRIGGER checkpoint_consumer_admissions_no_update BEFORE UPDATE ON checkpoint_consumer_admissions
  BEGIN SELECT RAISE(ABORT, 'checkpoint consumer admissions are immutable'); END;
CREATE TRIGGER checkpoint_consumer_admissions_no_delete BEFORE DELETE ON checkpoint_consumer_admissions
  BEGIN SELECT RAISE(ABORT, 'checkpoint consumer admissions are immutable'); END;
";

/// Version 6: immutable owner approvals for a verified checkpoint review.
const V6: &str = "
CREATE TABLE checkpoint_review_approvals (
  op_key        TEXT PRIMARY KEY,
  approval_id   BLOB NOT NULL UNIQUE CHECK (length(approval_id) = 16),
  candidate_id  BLOB NOT NULL UNIQUE CHECK (length(candidate_id) = 32),
  child_job     BLOB NOT NULL REFERENCES jobs(job_id),
  attempt_id    BLOB NOT NULL REFERENCES attempts(attempt_id),
  generation    INTEGER NOT NULL CHECK (generation >= 1),
  base          BLOB NOT NULL CHECK (length(base) = 32),
  result        BLOB NOT NULL CHECK (length(result) = 32),
  target        BLOB NOT NULL CHECK (length(target) = 32),
  target_commit TEXT NOT NULL CHECK (length(target_commit) IN (40, 64)),
  staged_tree   TEXT NOT NULL CHECK (length(staged_tree) = length(target_commit)),
  approved_ms   INTEGER NOT NULL CHECK (approved_ms >= 0)
) STRICT;
CREATE TRIGGER checkpoint_review_approvals_no_update BEFORE UPDATE ON checkpoint_review_approvals
  BEGIN SELECT RAISE(ABORT, 'checkpoint review approvals are immutable'); END;
CREATE TRIGGER checkpoint_review_approvals_no_delete BEFORE DELETE ON checkpoint_review_approvals
  BEGIN SELECT RAISE(ABORT, 'checkpoint review approvals are immutable'); END;
";

/// A runner stays out of admission until the owner explicitly resumes it.
const V7: &str = "
CREATE TABLE runner_drains (
  node BLOB PRIMARY KEY CHECK (length(node) = 32)
) STRICT;
";

/// Supersession still fences writes. Only a confirmed provider stop
/// for the exact grant can remove its charge from the admission view.
const V8: &str = "
CREATE TABLE runner_releases (
  attempt_id BLOB PRIMARY KEY REFERENCES attempts(attempt_id),
  job_id BLOB NOT NULL REFERENCES jobs(job_id),
  granted_by BLOB NOT NULL REFERENCES operations(operation_id),
  resource BLOB NOT NULL
) STRICT;
CREATE VIEW runner_claims AS
  SELECT a.* FROM attempts a
  WHERE a.status IN ('granted','running','unknown')
     OR (a.status = 'superseded' AND NOT EXISTS (
         SELECT 1 FROM runner_releases r
         WHERE r.attempt_id = a.attempt_id AND r.job_id = a.job_id
           AND r.granted_by = a.granted_by AND r.resource = a.resource
     ));
";

/// Unsettled model requests survive restart. This gate never releases a VM.
const V9: &str = "
CREATE TABLE runner_model_gates (
  attempt_id BLOB PRIMARY KEY REFERENCES attempts(attempt_id),
  digest     BLOB NOT NULL UNIQUE CHECK (length(digest) = 32),
  fenced_ms  INTEGER
) STRICT;
CREATE TABLE runner_model_requests (
  attempt_id BLOB NOT NULL REFERENCES runner_model_gates(attempt_id),
  request_id BLOB NOT NULL CHECK (length(request_id) = 16),
  settled    INTEGER NOT NULL DEFAULT 0 CHECK (settled IN (0, 1)),
  PRIMARY KEY (attempt_id, request_id)
) STRICT;
CREATE INDEX runner_unsettled_models ON runner_model_requests (attempt_id) WHERE settled = 0;
";

/// What names the list of jobs when its manager changes, and the attempts
/// the last manager left running (ADR 0037).
const V10: &str = "
INSERT INTO meta (key, value) VALUES ('lineage', lower(hex(randomblob(16))));
CREATE TABLE handed_over (
  attempt_id BLOB PRIMARY KEY REFERENCES attempts(attempt_id)
) STRICT;
CREATE TABLE placements_v10 (
  seq        INTEGER PRIMARY KEY REFERENCES events(seq),
  job_id     BLOB NOT NULL REFERENCES jobs(job_id),
  task_id    BLOB NOT NULL REFERENCES tasks(task_id),
  kind       TEXT NOT NULL CHECK (kind IN ('initial','planned_handoff','failover','taken_over')),
  chosen     BLOB CHECK (chosen IS NULL OR length(chosen) = 32),
  decided_ms INTEGER NOT NULL
) STRICT;
INSERT INTO placements_v10 SELECT * FROM placements;
DROP TABLE placements;
ALTER TABLE placements_v10 RENAME TO placements;
CREATE INDEX placements_by_job ON placements (job_id, seq);
";

/// A query that prepares only on the version 2 table ADR 0022 completed:
/// a draft version 2 journal, made by an unreleased build, lacks these.
pub(crate) const V2_COMPLETE: &str = "SELECT profile, effect_class, purpose, cleans, target_key,
  locator_key, searched, abandon_reason FROM provider_operations LIMIT 0";

/// A query that prepares only on the version 3 tables the launch path
/// completed (`tasks.program`): a draft version 3 journal, made by an
/// unreleased build, lacks the column.
pub(crate) const V3_COMPLETE: &str = "SELECT program FROM tasks LIMIT 0";

/// `MIGRATIONS[n - 1]` takes a journal from version `n` to `n + 1`; a new
/// journal is `V1` and then every migration. Each new version adds one
/// here and a fixture under `tests/fixtures/v<n>.sqlite`.
pub(crate) const MIGRATIONS: &[&str] = &[V2, V3, V4, V5, V6, V7, V8, V9, V10];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn there_is_one_migration_per_version_after_the_first() {
        assert_eq!(MIGRATIONS.len() + 1, SCHEMA_VERSION as usize);
    }

    #[test]
    fn the_application_id_spells_fbrj() {
        assert_eq!(&APPLICATION_ID.to_be_bytes(), b"FBRJ");
    }
}
