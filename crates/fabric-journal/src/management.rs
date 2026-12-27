//! Which machine manages the jobs of this journal (ADR 0037).
//!
//! Invariant: a journal is written only on the machine its succession names
//! as the manager. `retire` ends that on this machine and `take_over` begins
//! it on another, each in one transaction, and neither accepts a succession
//! that stands below the one already here. The terms `appoint` gives out
//! only rise, so two backups chosen one after the other never hold the same
//! term.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use fabric_core::id::{JobId, NodeId, SnapshotId};
use fabric_core::managed::succession::{Appointment, Signature, Succession};
use fabric_core::managed::{AttemptId, ManagedState, SourceBinding, Term};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

use crate::{
    CommitError, Journal, OpenError, beside, clear, crashpoint, fsync_dir, io_error,
    remove_if_present,
};

const SUCCESSION: &str = "succession";
const BACKUP: &str = "backup";
/// How this machine managed the jobs before `retire`.
const MANAGED: &str = "managed_before";
const APPOINTED: &str = "appointed_term";
const OWNER: &str = "authority_node";

fn corrupt(reason: impl Into<String>) -> CommitError {
    CommitError::Corrupt {
        job: None,
        reason: reason.into(),
    }
}

fn get(conn: &Connection, key: &str) -> Result<Option<String>, CommitError> {
    Ok(conn
        .prepare_cached("SELECT value FROM meta WHERE key = ?1")?
        .query_row([key], |row| row.get(0))
        .optional()?)
}

fn set(conn: &Connection, key: &str, value: &str) -> Result<(), CommitError> {
    conn.execute(
        "INSERT INTO meta (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )?;
    Ok(())
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::new(), |mut out, byte| {
        let _ = write!(out, "{byte:02x}");
        out
    })
}

fn unhex(text: &str) -> Option<Vec<u8>> {
    let digits = text
        .chars()
        .map(|c| c.to_digit(16))
        .collect::<Option<Vec<_>>>()?;
    if digits.len() % 2 != 0 {
        return None;
    }
    digits
        .chunks(2)
        .map(|pair| u8::try_from(pair[0] * 16 + pair[1]).ok())
        .collect()
}

fn stored(conn: &Connection, key: &str) -> Result<Option<Succession>, CommitError> {
    get(conn, key)?
        .map(|text| {
            unhex(&text)
                .and_then(|bytes| Succession::decode(&bytes))
                .ok_or_else(|| corrupt(format!("{key} does not read")))
        })
        .transpose()
}

pub(crate) fn succession(conn: &Connection) -> Result<Succession, CommitError> {
    if let Some(found) = stored(conn, SUCCESSION)? {
        return Ok(found);
    }
    // What names the list is in every journal since the first schema. Were
    // it made by a migration, an old copy put back and migrated again would
    // be another list, and the terms the other machines know would not
    // stop its machine from managing the jobs a second time.
    let made = get(conn, "created_at_ms")?
        .and_then(|text| text.parse::<u64>().ok())
        .ok_or_else(|| corrupt("the journal does not say when it was made"))?;
    let mut nonce = [0; 16];
    nonce[..8].copy_from_slice(&made.to_le_bytes());
    Ok(Succession::founded(Journal::read_owner(conn)?, nonce))
}

/// Whether another machine manages these jobs now. A journal of an earlier
/// schema has no word of it.
pub(crate) fn handed_over(conn: &Connection) -> Result<bool, CommitError> {
    Ok(match stored(conn, SUCCESSION)? {
        Some(now) => now.manager() != Journal::read_owner(conn)?,
        None => false,
    })
}

/// The snapshots of each job at the revision they were read at.
#[derive(Debug, Default)]
pub struct JobFiles(HashMap<JobId, (i64, Vec<SnapshotId>)>);

/// The manager of `now` signs that `to` manages the jobs under the term
/// after `given`.
fn step<E: From<CommitError>>(
    now: &Succession,
    given: Term,
    to: NodeId,
    sign: &impl Fn(&[u8]) -> Result<Signature, E>,
) -> Result<Appointment, E> {
    let term = given.next().ok_or(CommitError::Overflow)?;
    let from = now.manager();
    Ok(Appointment {
        term,
        from,
        to,
        signature: sign(&Succession::message(now.lineage(), term, from, to))?,
    })
}

/// Refuses a succession of another list, or one that stands below `now`.
fn not_below(now: &Succession, next: &Succession) -> Result<(), CommitError> {
    if next.lineage() != now.lineage() {
        return Err(CommitError::Succession("it is of another list of jobs"));
    }
    if next.standing() < now.standing() {
        return Err(CommitError::Succession("a later hand-over is known here"));
    }
    Ok(())
}

impl Journal {
    /// Who manages these jobs, as this machine knows it.
    pub fn succession(&self) -> Result<Succession, CommitError> {
        succession(&self.conn)
    }

    /// The succession that would hold if the chosen backup took over;
    /// `None` when no backup is chosen.
    pub fn backup(&self) -> Result<Option<Succession>, CommitError> {
        stored(&self.conn, BACKUP)
    }

    /// The highest term given out: the manager's own, or that of a machine
    /// it signed for.
    fn given(&self) -> Result<Term, CommitError> {
        let now = self.succession()?.term();
        let given = get(&self.conn, APPOINTED)?
            .map(|text| {
                text.parse::<Term>()
                    .map_err(|e| corrupt(format!("{APPOINTED}: {e}")))
            })
            .transpose()?;
        Ok(given.map_or(now, |given| given.max(now)))
    }

    /// Whether a machine may hold this manager's word that it can take over.
    pub fn has_appointed(&self) -> Result<bool, CommitError> {
        Ok(self.given()? > self.succession()?.term())
    }

    /// The succession under which `to` would manage these jobs, with a term
    /// above every one given out before. `to` is the backup only once
    /// `set_backup` says so. `sign` signs with the key of this journal's
    /// machine.
    ///
    /// When another machine was chosen before, the manager goes on under a
    /// new term of its own first. That machine may be away and still hold
    /// its appointment, which then stands below this manager.
    pub fn appoint<E: From<CommitError>>(
        &mut self,
        to: NodeId,
        sign: impl Fn(&[u8]) -> Result<Signature, E>,
    ) -> Result<Succession, E> {
        let mut now = self.succession()?;
        let mut given = self.given()?;
        if given > now.term() {
            now = now.renewed(step(&now, given, now.manager(), &sign)?);
            given = now.term();
        }
        let next = now.then(step(&now, given, to, &sign)?);
        self.keep(|tx| set(tx, APPOINTED, &next.term().to_string()))?;
        Ok(next)
    }

    /// Makes the machine `by` names the backup, in place of the one before.
    /// Returns how this machine manages the jobs now, when that changed.
    pub fn set_backup(&mut self, by: &Succession) -> Result<Option<Succession>, CommitError> {
        let (now, own) = (self.succession()?, by.before());
        not_below(&now, &own)?;
        let changed = (own != now).then_some(own);
        self.keep(|tx| {
            if let Some(own) = &changed {
                set(tx, SUCCESSION, &hex(&own.encode()))?;
            }
            set(tx, BACKUP, &hex(&by.encode()))
        })?;
        Ok(changed)
    }

    /// Ends the choice of a backup: this machine goes on under a term above
    /// the one it gave out. Returns how it manages the jobs now, or `None`
    /// when no machine holds its word.
    pub fn no_backup<E: From<CommitError>>(
        &mut self,
        sign: impl Fn(&[u8]) -> Result<Signature, E>,
    ) -> Result<Option<Succession>, E> {
        if !self.has_appointed()? {
            return Ok(None);
        }
        let now = self.succession()?;
        let own = now.renewed(step(&now, self.given()?, now.manager(), &sign)?);
        self.keep(|tx| {
            set(tx, SUCCESSION, &hex(&own.encode()))?;
            tx.execute("DELETE FROM meta WHERE key = ?1", [BACKUP])?;
            Ok(())
        })?;
        Ok(Some(own))
    }

    /// Whether `on` is this machine going on with these jobs under a later
    /// term that it gave itself and that this journal, put back since, does
    /// not have. A word from in between may have retired it already.
    pub fn may_go_on(&self, on: &Succession) -> Result<bool, CommitError> {
        let now = self.succession()?;
        let own = stored(&self.conn, MANAGED)?.unwrap_or_else(|| now.clone());
        Ok(on.manager() == self.authority()?
            && on.standing() > now.standing()
            && on.goes_on_from(&own))
    }

    /// Records that this machine goes on managing these jobs under `on`. The
    /// backup this journal names was ended or replaced by it.
    pub fn go_on(&mut self, on: &Succession) -> Result<(), CommitError> {
        if !self.may_go_on(on)? {
            return Err(CommitError::Succession("another machine managed the jobs"));
        }
        // Whom it chose under that term is not known here, so the next
        // choice goes above it.
        let given = on.term().next().ok_or(CommitError::Overflow)?;
        self.keep(|tx| {
            set(tx, SUCCESSION, &hex(&on.encode()))?;
            set(tx, APPOINTED, &given.to_string())?;
            tx.execute("DELETE FROM meta WHERE key IN (?1, ?2)", [BACKUP, MANAGED])?;
            Ok(())
        })
    }

    /// Records that another machine manages these jobs now.
    pub fn retire(&mut self, by: &Succession) -> Result<(), CommitError> {
        let (now, own) = (self.succession()?, self.authority()?);
        not_below(&now, by)?;
        if by.manager() == own {
            return Err(CommitError::Succession("it names this machine"));
        }
        self.keep(|tx| {
            if now.manager() == own {
                set(tx, MANAGED, &hex(&now.encode()))?;
            }
            set(tx, SUCCESSION, &hex(&by.encode()))
        })
    }

    /// Makes `node` the manager of this copy of the journal, under `next`.
    /// The attempts the last manager started are kept as handed over: no
    /// machine that ran one is at fault for its end.
    pub fn take_over(&mut self, node: NodeId, next: &Succession) -> Result<(), CommitError> {
        not_below(&self.succession()?, next)?;
        if next.manager() != node {
            return Err(CommitError::Succession("it names another machine"));
        }
        self.keep(|tx| {
            set(tx, OWNER, &node.to_string())?;
            set(tx, SUCCESSION, &hex(&next.encode()))?;
            tx.execute("DELETE FROM meta WHERE key IN (?1, ?2)", [BACKUP, MANAGED])?;
            tx.execute(
                "INSERT INTO handed_over (attempt_id)
                 SELECT attempt_id FROM attempts
                 WHERE status IN ('granted', 'running', 'unknown')
                 ON CONFLICT(attempt_id) DO NOTHING",
                [],
            )?;
            Ok(())
        })
    }

    /// Makes `copy`, the bytes of the last manager's journal, the journal at
    /// `path`, which `node` manages under `next`. Nothing has the journal
    /// at `path` open. One that is there is kept beside it, under the name
    /// returned. The change is one rename: after a crash the journal is
    /// the old one or the new one, whole.
    pub fn adopt(
        path: &Path,
        copy: &[u8],
        node: NodeId,
        next: &Succession,
        at_ms: u64,
    ) -> Result<Option<PathBuf>, OpenError> {
        let tmp = beside(path, ".tmp");
        let refused = |e: &dyn std::fmt::Display| io_error(&tmp)(io::Error::other(e.to_string()));
        clear(&tmp)?;
        File::create_new(&tmp)
            .and_then(|mut file| file.write_all(copy).and_then(|()| file.sync_all()))
            .map_err(io_error(&tmp))?;
        let mut journal = Journal::open(&tmp)?;
        journal
            .verify()
            .map_err(|e| refused(&e))
            .and_then(|_| journal.take_over(node, next).map_err(|e| refused(&e)))?;
        journal.conn.close().map_err(|(_, e)| e)?;
        settled(&tmp)?;
        let before = if path.exists() {
            settled(path)?;
            let before = beside(path, &format!(".{at_ms}"));
            fs::hard_link(path, &before).map_err(io_error(&before))?;
            Some(before)
        } else {
            None
        };
        crashpoint::reached("adopt.before_rename");
        fs::rename(&tmp, path).map_err(io_error(path))?;
        if let Some(parent) = path.parent() {
            fsync_dir(parent).map_err(io_error(parent))?;
        }
        Ok(before)
    }

    /// Whether `attempt` was live when the jobs changed hands, so that its
    /// end says nothing about the machine that ran it.
    pub fn handed_over(&self, attempt: AttemptId) -> Result<bool, CommitError> {
        Ok(self
            .conn
            .prepare_cached("SELECT EXISTS(SELECT 1 FROM handed_over WHERE attempt_id = ?1)")?
            .query_row([attempt.to_bytes()], |row| row.get(0))?)
    }

    /// The whole journal as the bytes of its file, with what is still in
    /// the write-ahead log. Past `max` bytes it is not read, and the error
    /// is its length.
    pub fn copy(&mut self, max: u64) -> Result<Result<Vec<u8>, u64>, CommitError> {
        let pragma = |name| {
            self.conn
                .pragma_query_value(None, name, |row| row.get::<_, i64>(0))
                .map(i64::unsigned_abs)
        };
        let len = pragma("page_count")?.saturating_mul(pragma("page_size")?);
        if len > max {
            return Ok(Err(len));
        }
        Ok(Ok(self.conn.serialize(rusqlite::MAIN_DB)?.to_vec()))
    }

    /// The snapshots a machine needs before it can go on with these jobs or
    /// show their results: what each was given and the newest checkpoint
    /// its authority holds, the job that changed last first, at most `max`.
    /// `seen` keeps what does not change between two calls.
    pub fn files(&self, seen: &mut JobFiles, max: usize) -> Result<Vec<SnapshotId>, CommitError> {
        let jobs = self
            .conn
            .prepare_cached(
                "SELECT job_id, revision FROM jobs WHERE state <> 'cancelled'
                 ORDER BY state = 'active' DESC, updated_ms DESC, job_id",
            )?
            .query_map([], |row| Ok((row.get::<_, [u8; 16]>(0)?, row.get(1)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        let mut found = Vec::new();
        let mut named = HashSet::new();
        for (job, revision) in jobs {
            if found.len() >= max {
                break;
            }
            let job = JobId::from_bytes(job);
            if seen.0.get(&job).is_none_or(|(at, _)| *at != revision) {
                let files = self
                    .job(job)?
                    .map_or_else(Vec::new, |state| restarts_from(&state));
                seen.0.insert(job, (revision, files));
            }
            if let Some((_, files)) = seen.0.get(&job) {
                found.extend(files.iter().copied().filter(|file| named.insert(*file)));
            }
        }
        found.truncate(max);
        Ok(found)
    }

    fn keep(
        &mut self,
        change: impl FnOnce(&Connection) -> Result<(), CommitError>,
    ) -> Result<(), CommitError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        change(&tx)?;
        tx.commit()?;
        Ok(())
    }
}

/// Refuses a database whose last changes are still in its write-ahead log:
/// after a rename the log would belong to another database.
fn settled(path: &Path) -> Result<(), OpenError> {
    let log = beside(path, "-wal");
    match fs::metadata(&log) {
        Ok(meta) if meta.len() > 0 => Err(io_error(&log)(io::Error::other(
            "the journal beside it is still in use",
        ))),
        _ => remove_if_present(&log),
    }
}

fn restarts_from(state: &ManagedState) -> Vec<SnapshotId> {
    let source = match state.job.source {
        SourceBinding::Snapshot { snapshot } => Some(snapshot),
        _ => None,
    };
    state
        .acknowledged()
        .first()
        .map(|ack| ack.snapshot)
        .into_iter()
        .chain(source)
        .chain(state.live_attempt().and_then(|a| a.initial_checkpoint))
        .collect()
}

#[cfg(test)]
mod tests {
    use fabric_core::managed::{AttemptId, Term};

    use super::*;
    use crate::tests::{Fixture, NODE, accepted, create, start};
    use crate::{FILE_NAME, Journal};

    const DESK: NodeId = NodeId::from_bytes([5; 32]);
    const SHELF: NodeId = NodeId::from_bytes([6; 32]);

    #[allow(clippy::unnecessary_wraps, reason = "the shape `appoint` asks for")]
    fn unsigned(_: &[u8]) -> Result<Signature, CommitError> {
        Ok(Signature::from_bytes([0; 64]))
    }

    fn term(n: u64) -> Term {
        Term::new(n).unwrap()
    }

    /// A copy from before the hand-over, put back on the machine that was
    /// replaced, is still the same list, so what the other machines know of
    /// it holds.
    #[test]
    fn a_copy_of_an_earlier_schema_put_back_is_the_same_list() {
        let dir = tempfile::tempdir().unwrap();
        let v9 = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/v9.sqlite");
        let open = |name: &str| {
            let path = dir.path().join(name);
            std::fs::copy(&v9, &path).unwrap();
            Journal::open(&path).unwrap()
        };
        let mut first = open("first.sqlite");
        let desk = first.appoint(DESK, unsigned).unwrap();
        first.retire(&desk).unwrap();

        let again = open("again.sqlite").succession().unwrap();
        assert_eq!(again.lineage(), desk.lineage());
        assert!(again.standing() < desk.standing());
    }

    /// The manager's own journal, put back from before it ended a backup,
    /// goes on where the other machines know it to be. One from before
    /// another machine managed the jobs does not.
    #[test]
    fn a_journal_put_back_goes_on_under_the_later_term() {
        let mut f = Fixture::new();
        let founded = f.journal.succession().unwrap();
        let desk = f.journal.appoint(DESK, unsigned).unwrap();
        f.journal.set_backup(&desk).unwrap();
        let on = f.journal.no_backup(unsigned).unwrap().unwrap();

        let mut old = Fixture::new();
        assert_eq!(old.journal.succession().unwrap(), founded);
        // It may hear first from desk, which took over and did not know.
        old.journal.retire(&desk).unwrap();
        old.journal.go_on(&on).unwrap();
        assert_eq!(old.journal.succession().unwrap(), on);
        assert_eq!(old.journal.backup().unwrap(), None);
        let shelf = old.journal.appoint(SHELF, unsigned).unwrap();
        assert!(shelf.before().term() > on.term().next().unwrap());

        let mut old = Fixture::new();
        let back = desk.then(step(&desk, term(2), NODE, &unsigned).unwrap());
        assert!(old.journal.go_on(&back).is_err());
        assert_eq!(old.journal.succession().unwrap(), founded);
    }

    #[test]
    fn a_backup_that_was_replaced_or_ended_stands_below_the_manager() {
        let mut f = Fixture::new();
        assert_eq!(
            f.journal.succession().unwrap().standing(),
            (Term::FIRST, NODE)
        );
        assert_eq!(f.journal.no_backup(unsigned).unwrap(), None);
        assert_eq!(f.journal.backup().unwrap(), None);
        let desk = f.journal.appoint(DESK, unsigned).unwrap();
        assert_eq!(desk.standing(), (term(2), DESK));
        assert_eq!(f.journal.backup().unwrap(), None, "it has not agreed yet");
        assert_eq!(f.journal.set_backup(&desk).unwrap(), None);
        assert_eq!(f.journal.backup().unwrap().as_ref(), Some(&desk));

        // desk is away and does not hear that shelf is the backup now.
        let shelf = f.journal.appoint(SHELF, unsigned).unwrap();
        assert_eq!(shelf.standing(), (term(4), SHELF));
        assert_eq!(
            f.journal.succession().unwrap().term(),
            Term::FIRST,
            "until shelf agrees, desk still is"
        );
        let own = f.journal.set_backup(&shelf).unwrap().unwrap();
        assert_eq!(own.standing(), (term(3), NODE));
        assert!(own.standing() > desk.standing());
        assert!(f.journal.set_backup(&desk).is_err(), "desk agreed too late");
        f.reopen();
        assert_eq!(f.journal.backup().unwrap().as_ref(), Some(&shelf));
        assert_eq!(f.journal.succession().unwrap(), own);

        let own = f.journal.no_backup(unsigned).unwrap().unwrap();
        assert_eq!(own.standing(), (term(5), NODE));
        assert_eq!(f.journal.backup().unwrap(), None);
        assert_eq!(f.journal.no_backup(unsigned).unwrap(), None);
        assert!(f.journal.retire(&shelf).is_err());
        f.reopen();
        assert_eq!(f.journal.succession().unwrap(), own);
    }

    #[test]
    fn a_copy_taken_over_names_its_new_manager_and_what_ran() {
        let mut f = Fixture::new();
        let made = f.submit("create", None, create());
        let made = accepted(&made).clone();
        let task = f.journal.job(made.job).unwrap().unwrap().job.primary;
        f.submit("start", Some(made.job), start(task));
        let live = f.journal.job(made.job).unwrap().unwrap().attempts[0].id;
        let next = f.journal.appoint(DESK, unsigned).unwrap();
        // What the write-ahead log still holds is in the copy as well.
        let bytes = f.journal.copy(u64::MAX).unwrap().unwrap();
        assert!(f.journal.copy(1).unwrap().is_err(), "it is longer");

        let desk = f.dir.path().join("desk.sqlite");
        let own = Journal::create(&desk, DESK, 3).unwrap();
        own.conn.close().unwrap();
        let before = Journal::adopt(&desk, &bytes, DESK, &next, 7).unwrap();
        let before = Journal::open(&before.unwrap()).unwrap();
        assert!(before.jobs().unwrap().is_empty(), "its own list is kept");
        let mut copy = Journal::open(&desk).unwrap();
        copy.verify().unwrap();
        assert_eq!(copy.authority().unwrap(), DESK);
        assert_eq!(copy.unfinished().unwrap(), 1);
        assert_eq!(copy.succession().unwrap(), next);
        assert_eq!(copy.backup().unwrap(), None);
        assert!(copy.handed_over(live).unwrap());
        assert!(!copy.handed_over(AttemptId::from_bytes([9; 16])).unwrap());
        assert!(copy.job(made.job).unwrap().is_some());

        // The machine that made the list learns of it and keeps its rows.
        f.journal.retire(&next).unwrap();
        f.reopen();
        assert_eq!(f.journal.succession().unwrap().manager(), DESK);
        assert_eq!(f.journal.authority().unwrap(), NODE);
        assert_eq!(
            f.journal.unfinished().unwrap(),
            0,
            "they are not its jobs now"
        );
        assert!(f.journal.job(made.job).unwrap().is_some());

        // The jobs can come back, under a later term still.
        let back = copy.appoint(NODE, unsigned).unwrap();
        assert_eq!(back.standing(), (term(3), NODE));
        assert!(f.journal.retire(&back).is_err(), "it names this machine");
    }

    #[test]
    fn a_hand_over_never_goes_back_or_to_another_list() {
        let mut f = Fixture::new();
        let desk = f.journal.appoint(DESK, unsigned).unwrap();
        let shelf = f.journal.appoint(SHELF, unsigned).unwrap();
        f.journal.retire(&shelf).unwrap();
        f.journal.retire(&shelf).unwrap();
        assert!(f.journal.retire(&desk).is_err());

        let other = f.dir.path().join("other").join(FILE_NAME);
        std::fs::create_dir(other.parent().unwrap()).unwrap();
        let mut other = Journal::create(&other, NODE, 2).unwrap();
        assert!(other.retire(&shelf).is_err());
        assert!(other.take_over(SHELF, &shelf).is_err());
    }
}
