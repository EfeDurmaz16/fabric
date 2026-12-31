//! When the backup of this machine last said something (ADR 0037).
//!
//! Invariant: after a silence no command changes the list of jobs before
//! the backup was asked whether it took over, or had its time to answer.
//! This machine does not know that it was replaced while it was off or
//! asleep, and a job it took then would never run. The ask goes on until
//! the backup answers, so a network that comes late does not hide it.

use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use fabric_core::id::NodeId;
use fabric_core::managed::Lineage;
use fabric_core::managed::backup::{BackupAnswer, BackupAsk};
use tokio::sync::{Notify, watch};

use crate::authority::AuthorityError;
use crate::backup::{RETRY_MAX, WAIT};
use crate::clock::now_ms;
use crate::node::{Node, lock};

/// A backup that is there asks for the newest copy more often than this.
/// After a large copy it rests for longer. It is then asked once.
const SILENCE: Duration = WAIT.saturating_add(Duration::from_secs(5));
/// How long a command waits for the answer. After a sleep the backup may be
/// reached only then: 4 seconds pass for two dead connections, 1 for an
/// address of another network, and 3 for QUIC where UDP is blocked.
const PATIENCE: Duration = Duration::from_secs(10);
/// How long an open connection may take to answer. One from before a sleep
/// is dead and does not say so.
const OPEN_ANSWERS: Duration = Duration::from_secs(2);
/// What one try to reach the backup may take.
const TRY: Duration = Duration::from_secs(20);
/// The wall clock went on this much longer than the machine: it slept. The
/// clock being set looks the same, and costs one question.
const SLEPT: Duration = Duration::from_secs(2);

#[derive(Debug, Default)]
pub(crate) struct LastWord(Mutex<State>);

#[derive(Debug, Default)]
struct State {
    /// None after a start.
    said: Option<Moment>,
    /// The ask of this silence. It stays when there is no backup to ask.
    asking: Option<Asking>,
}

/// A time on both clocks: the wall clock goes on while the machine sleeps,
/// and the other one does not.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Moment {
    awake: Instant,
    wall_ms: u64,
}

#[derive(Debug, Clone)]
struct Asking {
    began: Moment,
    /// Until when commands wait for it. The first one sets this. Those that
    /// come later go on, so a backup that is off for a day holds up one
    /// command and not each.
    until: Option<tokio::time::Instant>,
    /// Asks for a try at once.
    now: Arc<Notify>,
    heard: watch::Receiver<Outcome>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    /// The first try goes on.
    NotYet,
    /// It is asked again.
    NoAnswer,
    /// It answered, or there is no backup.
    Done,
}

impl Moment {
    pub(crate) fn now() -> Self {
        Self {
            awake: Instant::now(),
            wall_ms: now_ms(),
        }
    }

    /// Whether the machine slept between this and `now`.
    fn slept(self, now: Self) -> bool {
        let wall = u128::from(now.wall_ms.saturating_sub(self.wall_ms));
        wall > (now.awake.saturating_duration_since(self.awake) + SLEPT).as_millis()
    }

    /// The longer of the two, because the wall clock can be set back.
    fn apart(self, now: Self) -> Duration {
        let wall = Duration::from_millis(now.wall_ms.abs_diff(self.wall_ms));
        wall.max(now.awake.saturating_duration_since(self.awake))
    }
}

impl State {
    /// A sleep can be shorter than the silence and still long enough for the
    /// backup to take over.
    fn silent(&self, now: Moment) -> bool {
        self.said
            .is_none_or(|said| said.apart(now) > SILENCE || said.slept(now))
    }
}

impl LastWord {
    /// The backup asked for something, which was read `at`. After a silence
    /// that says nothing: it may have been sent before a sleep.
    pub(crate) fn heard(&self, at: Moment) {
        let mut state = lock(&self.0);
        if !state.silent(at) {
            state.said = Some(at);
        }
    }

    /// The backup answered what this machine asked it at `asked`.
    pub(crate) fn answered(&self, asked: Moment) {
        *lock(&self.0) = State {
            said: Some(asked),
            asking: None,
        };
    }
}

impl Node {
    /// Lets the backup of this machine say that it took over, before a
    /// command changes the list of jobs. While it is not heard from, one
    /// command waits for it, and the ones after that go on.
    pub(crate) async fn hear_backup_first(&self) {
        let Some(mut asking) = self.asking(Some(PATIENCE)) else {
            return;
        };
        if let Some(until) = asking.until {
            let done = asking.heard.wait_for(|heard| *heard == Outcome::Done);
            let _ = tokio::time::timeout_at(until, done).await;
        }
    }

    /// As [`Node::hear_backup_first`], for a start, which waits for one try
    /// before it sends anything out.
    pub(crate) async fn hear_backup_once(&self) {
        if let Some(mut asking) = self.asking(None) {
            let tried = asking.heard.wait_for(|heard| *heard != Outcome::NotYet);
            let _ = tokio::time::timeout(TRY, tried).await;
        }
    }

    /// The ask of the silence there is now. It begins with the first call.
    /// `wait` is how long a command has for it.
    fn asking(&self, wait: Option<Duration>) -> Option<Asking> {
        // Without a list there is no backup.
        if self.authority.idle() {
            return None;
        }
        let moment = Moment::now();
        let until = wait.map(|wait| tokio::time::Instant::now() + wait);
        let mut state = lock(&self.backup.last_word.0);
        if !state.silent(moment) {
            return None;
        }
        if let Some(asking) = state.asking.as_mut().filter(|one| !one.began.slept(moment)) {
            if asking.until.is_none() && until.is_some() {
                asking.until = until;
                asking.now.notify_one();
            }
            return Some(asking.clone());
        }
        let now = Arc::new(Notify::new());
        let (says, heard) = watch::channel(Outcome::NotYet);
        tokio::spawn(ask_on(self.backup.node()?, Arc::clone(&now), says));
        let asking = Asking {
            began: moment,
            until,
            now,
            heard,
        };
        state.asking = Some(asking.clone());
        Some(asking)
    }

    /// The list this machine manages, and the machine that goes on with it
    /// if this one is gone. One that is no longer paired cannot say anything.
    async fn own_backup(&self) -> Result<Option<(Lineage, NodeId)>, AuthorityError> {
        let own = self.id;
        self.authority
            .read_journal(move |journal| {
                let Some(journal) = journal else {
                    return Ok(None);
                };
                let now = journal.succession()?;
                let backup = journal.backup()?.filter(|_| now.manager() == own);
                Ok(backup.map(|by| (now.lineage(), by.manager())))
            })
            .await
            .map(|own| own.filter(|(_, backup)| self.peers.snapshot().is_paired(*backup)))
    }

    /// Asks `backup` who manages `list`, and takes in what it says. `false`
    /// when it did not answer.
    async fn ask_who_manages(self: &Arc<Self>, list: Lineage, backup: NodeId) -> bool {
        self.open_answers(backup, OPEN_ANSWERS).await;
        let asked = Moment::now();
        let ask = self.ask(backup, BackupAsk::Manager(list), TRY);
        let Ok(Ok(answer)) = tokio::time::timeout(TRY, ask).await else {
            return false;
        };
        // The session began with the same word, which may be on its way to the
        // journal. A command goes on only once the journal has it.
        if let BackupAnswer::Manager(Some(now)) = answer {
            self.hear_managers(backup, vec![now]).await;
        }
        // An answer from before a sleep says nothing about the time after it.
        if asked.slept(Moment::now()) {
            return false;
        }
        self.backup.last_word.answered(asked);
        true
    }

    /// Whether `machine` answers over a connection that is open. One that
    /// does not is given up.
    pub(crate) async fn open_answers(&self, machine: NodeId, limit: Duration) -> bool {
        // There may be one from each side.
        for _ in 0..2 {
            let Some(session) = self.open_session(machine) else {
                break;
            };
            if session.ping(limit).await.is_ok() {
                return true;
            }
            self.forget(machine, &session);
        }
        false
    }
}

/// Asks the backup until it answers, or until there is none, or until
/// nobody holds the other end of `says`.
async fn ask_on(node: Weak<Node>, now: Arc<Notify>, says: watch::Sender<Outcome>) {
    let mut retry = Duration::from_secs(1);
    // Somebody waits for this try, so a tunnel that is down is opened for it.
    // The tries after it leave that to the tunnel: a login that is refused
    // again and again gets this machine locked out.
    let mut wanted = true;
    loop {
        let Some(node) = node.upgrade() else { return };
        // A journal that does not read fails the command as well.
        let Ok(Some((list, backup))) = node.own_backup().await else {
            says.send_replace(Outcome::Done);
            return;
        };
        if wanted {
            let _ = tokio::time::timeout(TRY, node.await_tunnel(backup)).await;
        }
        if node.ask_who_manages(list, backup).await {
            says.send_replace(Outcome::Done);
            return;
        }
        if says.send_replace(Outcome::NoAnswer) == Outcome::NotYet {
            tracing::info!(%backup, "the backup does not answer; this machine goes on with its jobs and asks again");
        }
        let arrived = node.arrivals.notified();
        wanted = tokio::select! {
            () = says.closed() => return,
            () = now.notified() => true,
            () = arrived => false,
            () = tokio::time::sleep(retry) => {
                retry = (retry * 2).min(RETRY_MAX);
                false
            }
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `awake` and `asleep` seconds after `from`.
    fn after(from: Moment, awake: u64, asleep: u64) -> Moment {
        Moment {
            awake: from.awake + Duration::from_secs(awake),
            wall_ms: from.wall_ms + (awake + asleep) * 1_000,
        }
    }

    #[test]
    fn only_an_answer_ends_a_silence() {
        let word = LastWord::default();
        let silent = |at| lock(&word.0).silent(at);
        let start = Moment::now();
        word.heard(start);
        assert!(silent(start), "nothing was asked since the start");

        let said = start;
        word.answered(said);
        assert!(!silent(after(said, 20, 0)));
        assert!(silent(after(said, 26, 0)));
        assert!(silent(after(said, 1, 5)), "a short sleep");
        let set_back = Moment {
            wall_ms: said.wall_ms - 60_000,
            ..said
        };
        assert!(silent(set_back), "how long it was cannot be told");
        let set_back = Moment {
            wall_ms: said.wall_ms + 6_000,
            ..after(said, 26, 0)
        };
        assert!(silent(set_back), "26 seconds, and the clock set back by 20");

        word.heard(after(said, 20, 0));
        assert!(!silent(after(said, 40, 0)));
        // Sent before a sleep, and read after it.
        word.heard(after(said, 21, 5));
        assert!(silent(after(said, 21, 5)));
    }
}
