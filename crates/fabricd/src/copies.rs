//! Copying a suspended job to the paired peers, and going on with it after
//! the command ended (ADR 0003, Replication).
//!
//! Invariant: a job leaves `Owed` only when the peer acknowledged a push
//! that read the job's ledger after its last suspend here, or when this
//! node may no longer copy it: it does not own the job any more, or the
//! peer is not paired any more. So nothing is reported as copied that a
//! peer did not acknowledge, and what a suspend reports as missing is tried
//! again while this node runs. Whatever the number of suspends, one job at
//! a time is copied to a peer and one task per peer tries again. A copy
//! never changes who may run the job: the peer takes the records under the
//! same rules as any other push.
//!
//! `Owed` is lost with the process. What survives is the last-seen time of
//! the peer book: this node moves it forward only while it owes the peer
//! nothing, so after a restart every job suspended here since then is owed
//! again (`owe_again`). A clock that was set back or forward makes a copy
//! asked for twice or missed; it never changes who owns a job.

use std::collections::BTreeMap;
use std::ops::Bound;
use std::sync::{Arc, Weak};
use std::time::Duration;

use fabric_client::api::Event;
use fabric_core::id::{JobId, NodeId, SnapshotId};
use fabric_core::ledger::{EventKind, Record};
use fabric_core::moves::LeaseView;
use fabric_net::rpc::Session;
use tokio::sync::Mutex;
use tokio::time::{Instant, sleep, timeout, timeout_at};

use crate::clock::now_ms;
use crate::error::NodeError;
use crate::node::{Node, Out, lock};
use crate::ops::SHORT_DEADLINE;

/// How long a suspend waits for a sign of life from a peer. One that
/// answers in time gets its copy before the command ends.
const ANSWER_DEADLINE: Duration = Duration::from_secs(1);

/// How long the background copy to a peer rests after an attempt failed,
/// at the least, and how much longer it then waits for a peer to connect,
/// at the most.
const REST: Duration = if cfg!(test) {
    Duration::from_millis(50)
} else {
    Duration::from_secs(5)
};
const WAIT_MAX: Duration = Duration::from_mins(1);

/// What one peer has not acknowledged.
#[derive(Debug, Default)]
pub(crate) struct Owed {
    /// The snapshot of each job's last suspend here.
    jobs: BTreeMap<JobId, SnapshotId>,
    /// Whether a task tries to copy them.
    trying: bool,
    /// Held while a job is copied.
    turn: Arc<Mutex<()>>,
}

impl Node {
    /// Copies the ledger of `id`, and through it `snapshot`, its latest, to
    /// every paired peer that answers within `ANSWER_DEADLINE`, one after
    /// the other. The others are named, returned, and copied to in the
    /// background.
    pub(crate) async fn replicate(
        self: &Arc<Self>,
        id: JobId,
        snapshot: SnapshotId,
        out: &mut Out,
    ) -> Vec<NodeId> {
        let until = Instant::now() + ANSWER_DEADLINE;
        let one = Arc::new(Mutex::new(()));
        let mut copies = tokio::task::JoinSet::new();
        for entry in self.peers.snapshot().iter() {
            let (peer, node, one) = (entry.node(), Arc::clone(self), Arc::clone(&one));
            let mut owed = lock(&self.owed);
            owed.entry(peer).or_default().jobs.insert(id, snapshot);
            copies.spawn(async move { (peer, node.copy_if_alive(id, peer, until, &one).await) });
        }
        let mut missing = Vec::new();
        while let Some(joined) = copies.join_next().await {
            match joined {
                Ok((peer, Ok(()))) => out.emit(Event::Replicated { peer }),
                Ok((peer, Err(e))) => {
                    out.emit(Event::NotReplicated {
                        peer,
                        error: e.to_refusal(),
                    });
                    self.keep_copying(peer);
                    missing.push(peer);
                }
                Err(e) => tracing::warn!(error = %e, "a copy ended early"),
            }
        }
        missing
    }

    /// Copies `id` to `peer` unless it gives no sign of life before `until`.
    async fn copy_if_alive(
        self: &Arc<Self>,
        id: JobId,
        peer: NodeId,
        until: Instant,
        one: &Mutex<()>,
    ) -> Result<(), NodeError> {
        let open = self.open_session(peer).is_some();
        let answer = async {
            if !open {
                // A new connection is an answer.
                return self.session(peer).await.map(drop);
            }
            let ping = |session: Arc<Session>| async move { session.ping(SHORT_DEADLINE).await };
            self.call(peer, ping).await
        };
        let alive = async {
            timeout_at(until, answer).await.unwrap_or_else(|_| {
                Err(NodeError::Unreachable {
                    peer,
                    reason: format!("no answer within {} s", ANSWER_DEADLINE.as_secs()),
                })
            })
        };
        let copy = async {
            let _one = one.lock().await;
            self.copy(id, peer).await
        };
        tokio::pin!(alive, copy);
        // Over an open connection the copy does not wait for the answer.
        if open {
            tokio::select! {
                done = &mut copy => return done,
                alive = &mut alive => alive?,
            }
        } else {
            alive.await?;
        }
        copy.await
    }

    /// The paired peers that have not acknowledged the last suspend of `id`,
    /// as far as this node knows.
    pub(crate) fn without_copy(&self, id: JobId) -> Vec<NodeId> {
        let book = self.peers.snapshot();
        lock(&self.owed)
            .iter()
            .filter(|(peer, owed)| owed.jobs.contains_key(&id) && book.is_paired(**peer))
            .map(|(peer, _)| *peer)
            .collect()
    }

    /// Copies `id`, as it is once no other job is being copied to `peer`.
    async fn copy(self: &Arc<Self>, id: JobId, peer: NodeId) -> Result<(), NodeError> {
        let turn = Arc::clone(&lock(&self.owed).entry(peer).or_default().turn);
        let _turn = turn.lock().await;
        let owed = |node: &Self| lock(&node.owed).get(&peer)?.jobs.get(&id).copied();
        let (before, now) = (owed(self), now_ms());
        self.push_records(id, peer).await?;
        // A suspend since then is still owed.
        if owed(self) == before {
            self.forget_owed(id, peer);
            let node = Arc::clone(self);
            tokio::spawn(async move { node.note_seen(peer, now).await });
        }
        Ok(())
    }

    /// Puts each job suspended here since a peer lacked nothing back into
    /// `owed`; at start, before anything is dialed or answered. A peer
    /// this node never reached has no such time and is owed nothing, so a
    /// machine paired today is not sent every job of the past.
    pub(crate) async fn owe_again(&self) {
        let book = self.peers.snapshot();
        let jobs: Vec<_> = self.jobs.lock().await.values().cloned().collect();
        for job in jobs {
            let job = job.lock().await;
            let LeaseView::Owner(token) = job.view(self.id) else {
                continue;
            };
            let here = job.ledger().records().iter().rev().map(Record::event);
            let suspend = here
                .take_while(|event| event.epoch == token.epoch)
                .find_map(|event| match event.kind {
                    EventKind::Suspended { snapshot } => Some((event.at, snapshot)),
                    _ => None,
                });
            let Some((at, snapshot)) = suspend else {
                continue;
            };
            for peer in book.iter() {
                if peer.last_seen_ms().is_some_and(|seen| seen <= at) {
                    let mut owed = lock(&self.owed);
                    let owed = owed.entry(peer.node()).or_default();
                    owed.jobs.insert(job.id(), snapshot);
                }
            }
        }
    }

    /// Starts the background copies of what `owe_again` found.
    pub(crate) fn copy_owed(self: &Arc<Self>) {
        let peers: Vec<_> = lock(&self.owed).keys().copied().collect();
        for peer in peers {
            self.keep_copying(peer);
        }
    }

    /// Records that `peer` was reached at `now`, unless it lacks a copy.
    pub(crate) async fn note_seen(&self, peer: NodeId, now: u64) {
        if lock(&self.owed)
            .get(&peer)
            .is_some_and(|owed| !owed.jobs.is_empty())
        {
            return;
        }
        let peers = Arc::clone(&self.peers);
        let _ =
            tokio::task::spawn_blocking(move || peers.update(|book| book.seen(peer, now))).await;
    }

    fn forget_owed(&self, id: JobId, peer: NodeId) {
        if let Some(owed) = lock(&self.owed).get_mut(&peer) {
            owed.jobs.remove(&id);
        }
    }

    /// Copies what `peer` lacks until it lacks nothing, on one task.
    fn keep_copying(self: &Arc<Self>, peer: NodeId) {
        let mut owed = lock(&self.owed);
        if std::mem::replace(&mut owed.entry(peer).or_default().trying, true) {
            return;
        }
        drop(owed);
        let node = Arc::clone(self);
        tokio::spawn(async move {
            let mut wait = REST;
            let mut last = None;
            let mut over = Weak::new();
            loop {
                // Taken before the attempt, so a peer that connects during
                // it is not missed. The attempt's own dial counts too,
                // which is why it always rests first.
                let arrival = node.arrivals.notified();
                let Some(id) = node.next_owed(peer, last) else {
                    return;
                };
                last = Some(id);
                match node.ask_and_copy(id, peer, &mut over).await {
                    Ok(()) => {
                        tracing::info!(job = %id, %peer, "copied the job in the background");
                        wait = REST;
                    }
                    Err(e) if node.may_copy(id, peer).await => {
                        tracing::debug!(job = %id, %peer, error = %e, "no copy yet");
                        sleep(REST).await;
                        let _ = timeout(wait, arrival).await;
                        wait = (wait * 2).min(WAIT_MAX);
                    }
                    Err(e) => {
                        tracing::info!(job = %id, %peer, error = %e, "the job is not copied");
                        node.forget_owed(id, peer);
                    }
                }
            }
        });
    }

    /// One attempt of the background. The peer is asked first what it holds
    /// and whether another node took the job over. A call that needs the
    /// same peer does not wait for the dial of that: held up, the check
    /// before a launch (`check_peers`) could give up on a peer that is back.
    ///
    /// A peer that knows the job fetches what it lacks by itself when a
    /// session begins (`catch_up_peer`). So the first attempt `over` a new
    /// session leaves it to that: the data would cross the network twice.
    async fn ask_and_copy(
        self: &Arc<Self>,
        id: JobId,
        peer: NodeId,
        over: &mut Weak<Session>,
    ) -> Result<(), NodeError> {
        let asked = tokio::select! {
            asked = self.pull_records(id, peer) => asked,
            () = self.wanted.notified() => Err(NodeError::Unreachable {
                peer,
                reason: "a command dials it now".to_owned(),
            }),
        };
        let session = self.open_session(peer).map(|open| Arc::downgrade(&open));
        let before = std::mem::replace(over, session.unwrap_or_default());
        match asked {
            Err(e @ NodeError::Unreachable { .. }) => Err(e),
            Ok(()) if !before.ptr_eq(over) => Err(NodeError::Unreachable {
                peer,
                reason: "it fetches the job by itself first".to_owned(),
            }),
            _ => self.copy(id, peer).await,
        }
    }

    /// The job owed to `peer` after `last`, round and round, so one that the
    /// peer refuses does not hold up the others. None ends the task that asks.
    fn next_owed(&self, peer: NodeId, last: Option<JobId>) -> Option<JobId> {
        let mut all = lock(&self.owed);
        let owed = all.get_mut(&peer)?;
        let after = last.map_or(Bound::Unbounded, Bound::Excluded);
        let next = owed.jobs.range((after, Bound::Unbounded)).next();
        let next = next
            .or_else(|| owed.jobs.first_key_value())
            .map(|(id, _)| *id);
        owed.trying = next.is_some();
        next
    }

    /// Whether `id` is still this node's to copy, and `peer` still paired.
    async fn may_copy(&self, id: JobId, peer: NodeId) -> bool {
        let Ok(job) = self.job(id).await else {
            return false;
        };
        let view = job.lock().await.view(self.id);
        matches!(view, LeaseView::Owner(_) | LeaseView::Departing { .. })
            && self.peers.snapshot().is_paired(peer)
    }
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;
    use std::sync::{Arc, Weak};
    use std::time::{Duration, Instant};

    use fabric_client::api::Event;
    use fabric_core::id::{JobId, NodeId};

    use super::{ANSWER_DEADLINE, Owed};
    use crate::catchup::CHECK_DEADLINE;
    use crate::clock::now_ms;
    use crate::node::{Node, Out, lock};
    use crate::ops::tests::{job, node, paired};
    use crate::tool_env::ToolEnv;
    use crate::transfer::is_complete;

    /// A machine that is on the network and never says a word.
    fn silent() -> (TcpListener, String) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        (listener, addr)
    }

    /// The address of a machine that is off: it refuses at once.
    fn off() -> String {
        silent().1
    }

    fn pair(node: &Node, peer: NodeId, addr: Option<&str>) {
        let addr = addr.map(|addr| addr.parse().unwrap());
        node.peers.update(|book| book.pair(peer, addr)).unwrap();
    }

    async fn suspend(node: &Arc<Node>, id: JobId, out: &mut Out) -> Vec<NodeId> {
        let snapshot = node.suspend(id, &ToolEnv::current(), out).await.unwrap();
        node.replicate(id, snapshot, out).await
    }

    async fn holds_copy(node: &Arc<Node>, id: JobId, of: &Arc<Node>) -> bool {
        let latest = of.job(id).await.unwrap().lock().await.latest();
        let Ok(copy) = node.job(id).await else {
            return false;
        };
        let copied = copy.lock().await.latest();
        copied == latest && is_complete(&node.store, copied.unwrap()).await.unwrap()
    }

    async fn soon(what: &str, mut done: impl AsyncFnMut() -> bool) {
        let end = Instant::now() + Duration::from_secs(20);
        while !done().await {
            assert!(Instant::now() < end, "never: {what}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// The command ends about a second after a machine stayed silent, and
    /// says of each machine whether the copy is there: one that answers has
    /// it, one that is silent and one this node has no way to call do not.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_suspend_names_the_machines_without_a_copy_after_a_second() {
        let (dir, a) = node();
        let (_dir_b, b) = node();
        let (_dir_c, c) = node();
        let (_dir_d, d) = node();
        paired(&a, &b).await;
        let (_listener, addr) = silent();
        pair(&a, c.id, Some(&addr));
        pair(&a, d.id, None);
        let id = job(dir.path(), &a).await;
        let mut out = Out::default();
        let snapshot = a.suspend(id, &ToolEnv::current(), &mut out).await.unwrap();

        let started = Instant::now();
        let missing = a.replicate(id, snapshot, &mut out).await;
        let took = started.elapsed();
        assert!(took < Duration::from_secs(5), "{took:?}");
        assert!(holds_copy(&b, id, &a).await);
        let copied: Vec<_> = out
            .events
            .iter()
            .filter_map(|event| match event {
                Event::Replicated { peer } => Some((*peer, true)),
                Event::NotReplicated { peer, .. } => Some((*peer, false)),
                _ => None,
            })
            .collect();
        assert_eq!(copied.len(), 3, "{copied:?}");
        for told in [(b.id, true), (c.id, false), (d.id, false)] {
            assert!(copied.contains(&told), "{told:?} in {copied:?}");
        }
        for named in [missing, a.job_status(id).await.unwrap().no_copy_on] {
            assert_eq!(named.len(), 2);
            assert!(named.contains(&c.id) && named.contains(&d.id), "{named:?}");
        }
    }

    /// A machine that answers has its copy when the command ends, although
    /// the copy takes longer than the wait for an answer.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_slow_copy_to_a_machine_that_answers_is_waited_for() {
        let (dir, a) = node();
        let (_dir_b, b) = node();
        paired(&a, &b).await;
        let id = job(dir.path(), &a).await;
        assert!(suspend(&a, id, &mut Out::default()).await.is_empty());
        let root = crate::paths::job_root(&a.cfg.home, id);
        std::fs::write(root.join("README.md"), "later\n").unwrap();

        // The peer takes no record of the job until the lock is free.
        let theirs = b.job(id).await.unwrap();
        let held = Arc::clone(&theirs).lock_owned().await;
        tokio::spawn(async move {
            tokio::time::sleep(ANSWER_DEADLINE * 2).await;
            drop(held);
        });
        assert!(suspend(&a, id, &mut Out::default()).await.is_empty());
        assert!(holds_copy(&b, id, &a).await);
    }

    /// A machine that was off during a job's first suspend gets the job once
    /// it is back, without a command, and is not named any more.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_machine_that_was_off_gets_the_copy_when_it_is_back() {
        let (dir, a) = node();
        let (_dir_b, b) = node();
        for node in [&a, &b] {
            tokio::spawn(Arc::clone(node).run());
        }
        pair(&a, b.id, Some(&off()));
        let to_a = a.local_addr().unwrap().to_string();
        pair(&b, a.id, Some(&to_a));
        let id = job(dir.path(), &a).await;
        assert_eq!(suspend(&a, id, &mut Out::default()).await, [b.id]);
        assert!(b.job(id).await.is_err());

        b.session(a.id).await.unwrap();
        soon("the copy", async || holds_copy(&b, id, &a).await).await;
        soon("nothing is owed", async || a.without_copy(id).is_empty()).await;
    }

    /// A push that read the ledger before a later suspend does not count as
    /// a copy of it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_suspend_during_a_copy_is_still_owed() {
        let (dir, a) = node();
        let (_dir_b, b) = node();
        paired(&a, &b).await;
        let id = job(dir.path(), &a).await;
        assert!(suspend(&a, id, &mut Out::default()).await.is_empty());

        // The peer holds its answer back until the job is suspended again.
        let theirs = b.job(id).await.unwrap();
        let held = theirs.lock().await;
        let (node, peer) = (Arc::clone(&a), b.id);
        let first = tokio::spawn(async move { node.copy(id, peer).await });
        tokio::time::sleep(Duration::from_millis(300)).await;
        let root = crate::paths::job_root(&a.cfg.home, id);
        std::fs::write(root.join("README.md"), "later\n").unwrap();
        let env = ToolEnv::current();
        let later = a.suspend(id, &env, &mut Out::default()).await.unwrap();
        lock(&a.owed).get_mut(&peer).unwrap().jobs.insert(id, later);
        drop(held);

        first.await.unwrap().unwrap();
        assert!(!holds_copy(&b, id, &a).await);
        assert_eq!(a.without_copy(id), [b.id]);
        a.keep_copying(b.id);
        soon("the later copy", async || holds_copy(&b, id, &a).await).await;
    }

    /// The dial of a background copy to a machine that does not answer makes
    /// way for a call that needs the machine: held up, the check before a
    /// launch would give up on a machine that is back and holds a steal.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_background_dial_does_not_hold_up_a_command() {
        let (dir, a) = node();
        let (_dir_b, b) = node();
        tokio::spawn(Arc::clone(&b).run());
        pair(&b, a.id, None);
        let (_listener, addr) = silent();
        pair(&a, b.id, Some(&addr));
        let id = job(dir.path(), &a).await;
        assert_eq!(suspend(&a, id, &mut Out::default()).await, [b.id]);
        tokio::time::sleep(ANSWER_DEADLINE).await;

        let addr = b.local_addr().unwrap().to_string();
        pair(&a, b.id, Some(&addr));
        let asked = tokio::time::timeout(CHECK_DEADLINE, a.session(b.id)).await;
        asked.expect("it waited for the background dial").unwrap();
    }

    /// A machine this node has no way to call is named without a wait, so
    /// an old laptop left in the list does not slow every suspend.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_machine_without_an_address_is_named_at_once() {
        let (dir, a) = node();
        let (_dir_b, b) = node();
        pair(&a, b.id, None);
        let id = job(dir.path(), &a).await;
        let mut out = Out::default();
        let snapshot = a.suspend(id, &ToolEnv::current(), &mut out).await.unwrap();
        let started = Instant::now();
        assert_eq!(a.replicate(id, snapshot, &mut out).await, [b.id]);
        assert!(started.elapsed() < ANSWER_DEADLINE);
    }

    /// However many suspends run while three machines are off, also at the
    /// same time, one task for each machine tries again.
    #[tokio::test(flavor = "multi_thread")]
    async fn twenty_suspends_leave_one_task_for_each_machine_that_is_off() {
        let (dir, a) = node();
        let off: Vec<_> = (0..3).map(|_| (node(), off())).collect();
        for ((_, peer), addr) in &off {
            pair(&a, peer.id, Some(addr));
        }
        let id = job(dir.path(), &a).await;
        let env = ToolEnv::current();
        let snapshot = a.suspend(id, &env, &mut Out::default()).await.unwrap();
        let tasks = || {
            tokio::runtime::Handle::current()
                .metrics()
                .num_alive_tasks()
        };
        let before = tasks();
        let mut suspends = tokio::task::JoinSet::new();
        for _ in 0..20 {
            let a = Arc::clone(&a);
            suspends.spawn(async move { a.replicate(id, snapshot, &mut Out::default()).await });
        }
        for missing in suspends.join_all().await {
            assert_eq!(missing.len(), 3);
        }
        soon("three tasks", async || tasks() == before + 3).await;
        assert_eq!(a.without_copy(id).len(), 3);
    }

    /// A machine is sent one job at a time.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_copy_waits_for_the_one_under_way_to_the_same_machine() {
        let (dir, a) = node();
        let (_dir_b, b) = node();
        paired(&a, &b).await;
        let first = job(dir.path(), &a).await;
        assert!(suspend(&a, first, &mut Out::default()).await.is_empty());
        let second = job(&dir.path().join("second"), &a).await;
        let env = ToolEnv::current();
        a.suspend(second, &env, &mut Out::default()).await.unwrap();

        let theirs = b.job(first).await.unwrap();
        let held = theirs.lock().await;
        let copies: Vec<_> = [first, second]
            .into_iter()
            .map(|id| {
                let (node, peer) = (Arc::clone(&a), b.id);
                let copy = tokio::spawn(async move { node.copy(id, peer).await });
                std::thread::sleep(Duration::from_millis(200));
                copy
            })
            .collect();
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            b.job(second).await.is_err(),
            "it was copied beside the first"
        );
        drop(held);
        for copy in copies {
            copy.await.unwrap().unwrap();
        }
        assert!(holds_copy(&b, second, &a).await);
    }

    /// The node stops trying a job that another node took over, and a
    /// machine that is not paired any more; the last one ends the task.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_job_taken_over_and_an_unpaired_machine_are_not_tried_again() {
        let (dir, a) = node();
        let (_dir_b, b) = node();
        let (_dir_c, c) = node();
        paired(&a, &b).await;
        pair(&a, c.id, Some(&off()));
        let taken = job(dir.path(), &a).await;
        let kept = job(&dir.path().join("kept"), &a).await;
        for id in [taken, kept] {
            assert_eq!(suspend(&a, id, &mut Out::default()).await, [c.id]);
        }
        let owed = || {
            let owed = lock(&a.owed);
            let owed = &owed[&c.id];
            (owed.jobs.keys().copied().collect::<Vec<_>>(), owed.trying)
        };

        b.job_steal(taken, "test".to_owned(), true, &mut Out::default())
            .await
            .unwrap();
        soon("the job taken over is dropped", async || {
            owed() == (vec![kept], true)
        })
        .await;

        a.peers.update(|book| _ = book.unpair(c.id)).unwrap();
        assert!(a.without_copy(kept).is_empty());
        soon("the task ends", async || owed() == (Vec::new(), false)).await;
    }

    /// A machine that knows the job fetches it by itself when a session
    /// begins, so the background sends it nothing at that moment, and only
    /// asks for the acknowledgement at the next attempt.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_machine_that_knows_the_job_is_left_to_fetch_it_first() {
        let (dir, a) = node();
        let (_dir_b, b) = node();
        paired(&a, &b).await;
        let known = job(dir.path(), &a).await;
        assert!(suspend(&a, known, &mut Out::default()).await.is_empty());
        let new = job(&dir.path().join("new"), &a).await;
        let env = ToolEnv::current();
        a.suspend(new, &env, &mut Out::default()).await.unwrap();

        let mut over = Weak::new();
        let first = a.ask_and_copy(known, b.id, &mut over).await;
        assert!(first.is_err(), "it was sent although the session is new");
        a.ask_and_copy(known, b.id, &mut over).await.unwrap();
        a.ask_and_copy(new, b.id, &mut Weak::new()).await.unwrap();
        assert!(holds_copy(&b, new, &a).await);
    }

    /// After a restart a machine is owed the jobs suspended here since it
    /// lacked nothing, and no others: none from before, none to a machine
    /// that was never reached or was paired again, and none this node does
    /// not own. A clock that was a day ahead costs a copy as it did before
    /// there was a list, and one that was a day behind asks once more.
    #[tokio::test]
    async fn a_restart_owes_what_was_suspended_since_the_peer_lacked_nothing() {
        const DAY: u64 = 24 * 60 * 60 * 1000;
        let (dir, a) = node();
        let id = job(dir.path(), &a).await;
        let env = ToolEnv::current();
        let before = now_ms();
        a.suspend(id, &env, &mut Out::default()).await.unwrap();
        let after = now_ms() + 1;
        let peer = |name: u8| NodeId::from_bytes([name; 32]);
        let seen = [
            (1, Some(before)),
            (2, Some(after)),
            (3, None),
            (4, Some(before - DAY)),
            (5, Some(after + DAY)),
            (6, Some(before)),
        ];
        a.peers
            .update(|book| {
                for (name, at) in seen {
                    book.pair(peer(name), None);
                    if let Some(at) = at {
                        book.seen(peer(name), at);
                    }
                }
                book.unpair(peer(6));
                book.pair(peer(6), None);
            })
            .unwrap();
        a.owe_again().await;
        assert_eq!(a.without_copy(id), [peer(1), peer(4)]);

        lock(&a.owed).clear();
        let (_dir_b, b) = node();
        paired(&a, &b).await;
        a.push_records(id, b.id).await.unwrap();
        b.peers.update(|book| book.seen(peer(1), before)).unwrap();
        b.owe_again().await;
        assert!(b.without_copy(id).is_empty());
    }

    /// A peer that says it holds the ledger is sent the head alone, so a
    /// restarted node does not send again what is not missing.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_peer_that_holds_the_ledger_is_not_sent_it_again() {
        let (dir, a) = node();
        let (_dir_b, b) = node();
        paired(&a, &b).await;
        let id = job(dir.path(), &a).await;
        assert!(suspend(&a, id, &mut Out::default()).await.is_empty());
        let mine = a.job(id).await.unwrap();
        mine.lock().await.forget_acked(b.id);
        assert!(mine.lock().await.unsent(b.id).len() > 1);
        a.pull_records(id, b.id).await.unwrap();
        assert_eq!(mine.lock().await.unsent(b.id).len(), 1);
    }

    /// The time a peer lacked nothing stands still while it lacks a copy, or
    /// a stop of the node in between would lose the copy for good.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_last_seen_time_waits_for_the_missing_copy() {
        let (dir, a) = node();
        let (_dir_b, b) = node();
        paired(&a, &b).await;
        a.recovered().await;
        let seen = || a.peers.snapshot().get(b.id).unwrap().last_seen_ms();
        let id = job(dir.path(), &a).await;
        let env = ToolEnv::current();
        let snapshot = a.suspend(id, &env, &mut Out::default()).await.unwrap();
        let mut owed = Owed::default();
        owed.jobs.insert(id, snapshot);
        lock(&a.owed).insert(b.id, owed);

        let before = seen();
        a.dial(b.id).await.unwrap();
        assert_eq!(seen(), before);
        a.keep_copying(b.id);
        soon("the time moves", async || seen() > before).await;
        assert!(holds_copy(&b, id, &a).await);
    }

    /// Every job owed to a machine gets its turn, whatever became of the
    /// one before it.
    #[tokio::test]
    async fn the_owed_jobs_take_turns() {
        let (dir, a) = node();
        let (_dir_b, b) = node();
        pair(&a, b.id, None);
        let mut ids = Vec::new();
        for name in ["one", "two", "three"] {
            let id = job(&dir.path().join(name), &a).await;
            suspend(&a, id, &mut Out::default()).await;
            ids.push(id);
        }
        ids.sort_unstable();
        let mut last = None;
        for id in ids.iter().chain(&ids) {
            last = a.next_owed(b.id, last);
            assert_eq!(last, Some(*id));
        }
    }
}
