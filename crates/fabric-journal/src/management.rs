//! Which machine manages the jobs of this journal (ADR 0037).
//!
//! Invariant: a journal is written only on the machine its succession names
//! as the manager. `retire` ends that on this machine and `take_over` begins
//! it on another, each in one transaction, and neither accepts a succession
//! that stands below the one already here. The terms `appoint` gives out
//! only rise, so two backups chosen one after the other never hold the same
//! term.

use fabric_core::id::NodeId;
use fabric_core::managed::succession::{Appointment, Signature, Succession};
use fabric_core::managed::{AttemptId, Term};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

use crate::{CommitError, Journal};

const SUCCESSION: &str = "succession";
const BACKUP: &str = "backup";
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

    /// Chooses `to` as the backup, under a term above every one given out
    /// before. The choice made before it ends. `sign` signs with the key of
    /// this journal's machine.
    pub fn appoint<E: From<CommitError>>(
        &mut self,
        to: NodeId,
        sign: impl FnOnce(&[u8]) -> Result<Signature, E>,
    ) -> Result<Succession, E> {
        let now = self.succession()?;
        let given = get(&self.conn, APPOINTED)?
            .map(|text| {
                text.parse::<Term>()
                    .map_err(|e| corrupt(format!("{APPOINTED}: {e}")))
            })
            .transpose()?;
        let term = given
            .map_or(now.term(), |given| given.max(now.term()))
            .next()
            .ok_or(CommitError::Overflow)?;
        let from = now.manager();
        let signature = sign(&Succession::message(now.lineage(), term, from, to))?;
        let next = now.then(Appointment {
            term,
            from,
            to,
            signature,
        });
        self.keep(|tx| {
            set(tx, APPOINTED, &term.to_string())?;
            set(tx, BACKUP, &hex(&next.encode()))
        })?;
        Ok(next)
    }

    /// Ends the choice of a backup.
    pub fn no_backup(&mut self) -> Result<(), CommitError> {
        self.keep(|tx| {
            tx.execute("DELETE FROM meta WHERE key = ?1", [BACKUP])?;
            Ok(())
        })
    }

    /// Records that another machine manages these jobs now.
    pub fn retire(&mut self, by: &Succession) -> Result<(), CommitError> {
        not_below(&self.succession()?, by)?;
        if by.manager() == self.authority()? {
            return Err(CommitError::Succession("it names this machine"));
        }
        self.keep(|tx| set(tx, SUCCESSION, &hex(&by.encode())))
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
            tx.execute("DELETE FROM meta WHERE key = ?1", [BACKUP])?;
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

    /// Whether `attempt` was live when the jobs changed hands, so that its
    /// end says nothing about the machine that ran it.
    pub fn handed_over(&self, attempt: AttemptId) -> Result<bool, CommitError> {
        Ok(self
            .conn
            .prepare_cached("SELECT EXISTS(SELECT 1 FROM handed_over WHERE attempt_id = ?1)")?
            .query_row([attempt.to_bytes()], |row| row.get(0))?)
    }

    /// The whole journal as the bytes of its file, with what is still in
    /// the write-ahead log.
    pub fn copy(&mut self) -> Result<Vec<u8>, CommitError> {
        Ok(self.conn.serialize(rusqlite::MAIN_DB)?.to_vec())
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
        let v9 = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/v9.sqlite");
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

    #[test]
    fn each_backup_gets_a_term_of_its_own() {
        let mut f = Fixture::new();
        assert_eq!(
            f.journal.succession().unwrap().standing(),
            (Term::FIRST, NODE)
        );
        assert_eq!(f.journal.backup().unwrap(), None);
        let desk = f.journal.appoint(DESK, unsigned).unwrap();
        assert_eq!(desk.standing(), (term(2), DESK));
        f.journal.no_backup().unwrap();
        assert_eq!(f.journal.backup().unwrap(), None);
        let shelf = f.journal.appoint(SHELF, unsigned).unwrap();
        assert_eq!(shelf.standing(), (term(3), SHELF));
        f.reopen();
        assert_eq!(f.journal.backup().unwrap(), Some(shelf));
        assert_eq!(
            f.journal.succession().unwrap().manager(),
            NODE,
            "a choice hands nothing over"
        );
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
        let path = f.dir.path().join("copy.sqlite");
        std::fs::write(&path, f.journal.copy().unwrap()).unwrap();

        let mut copy = Journal::open(&path).unwrap();
        copy.take_over(DESK, &next).unwrap();
        copy.verify().unwrap();
        assert_eq!(copy.authority().unwrap(), DESK);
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
