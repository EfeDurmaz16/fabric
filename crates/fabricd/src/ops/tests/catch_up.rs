//! A catch-up of many jobs with one peer: how many questions are out at
//! once, and that a lost peer, a refused job and a stolen job end as they
//! did when jobs were asked about one after another.

use std::sync::atomic::{AtomicUsize, Ordering};

use fabric_core::id::EventId;
use fabric_net::rpc::RpcError;

use super::*;
use crate::catchup::{ASKED_AT_ONCE, Asked};

/// Waits until `done`, which another task makes true.
async fn until(what: &str, done: impl Fn() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(tokio::time::Instant::now() < deadline, "{what}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Opens a session from `dialer` to `other` and waits until the
/// catch-ups it began have ended, so a test's own runs alone.
async fn met(dialer: &Arc<Node>, other: &Arc<Node>) {
    dialer.node_ping(other.id).await.unwrap();
    until("the session's own catch-ups did not end", || {
        [dialer, other]
            .iter()
            .all(|node| crate::node::lock(&node.catching_up).is_empty())
    })
    .await;
}

/// `count` jobs of `owner`, in the order a catch-up takes them. Both
/// nodes hold their first record, and `owner` one more.
async fn behind(owner: &Arc<Node>, other: &Arc<Node>, count: usize) -> Vec<JobId> {
    let mut ids = Vec::new();
    for n in (1..=u8::MAX).take(count) {
        let id = JobId::from_bytes([n; 16]);
        let event = EventId::from_bytes([n; 16]);
        let created =
            Ledger::created(id, "goal".into(), HarnessKind::Codex, owner.id, event, 1).unwrap();
        for node in [owner, other] {
            node.accept_record(id, owner.id, created.bytes())
                .await
                .unwrap();
        }
        owner.job_decide(id, Decision::Approve, "").await.unwrap();
        ids.push(id);
    }
    ids
}

async fn head(node: &Arc<Node>, id: JobId) -> RecordHash {
    node.job(id).await.unwrap().lock().await.ledger().head()
}

/// The peer is asked about `ASKED_AT_ONCE` jobs side by side, so a
/// start with many jobs does not cost a round trip each, and never
/// about more, so its other requests keep room at the peer. The next
/// question goes out when a turn ends and not when all of them have, or
/// jobs with new records would each wait for a question as well as for
/// their pull. A request the peer cannot answer yet holds its job there,
/// which counts it.
#[tokio::test(flavor = "multi_thread")]
async fn a_catch_up_asks_about_as_many_jobs_at_once_as_the_limit() {
    let (_dir_a, a) = node();
    let (_dir_b, b) = node();
    paired(&a, &b).await;
    met(&a, &b).await;
    let ids = behind(&b, &a, 2 * ASKED_AT_ONCE + 1).await;
    let mut jobs = Vec::new();
    for id in &ids {
        jobs.push(b.job(*id).await.unwrap());
    }
    let idle = Arc::strong_count(&jobs[0]);
    let asked = || {
        jobs.iter()
            .filter(|job| Arc::strong_count(job) > idle)
            .count()
    };
    let mut locked = Vec::new();
    for job in &jobs {
        locked.push(job.lock().await);
    }
    let pass = tokio::spawn({
        let (a, peer) = (Arc::clone(&a), b.id);
        async move { a.catch_up_peer(peer).await }
    });
    until("too few jobs were asked about at once", || {
        asked() >= ASKED_AT_ONCE
    })
    .await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(asked(), ASKED_AT_ONCE);
    drop(locked.remove(0));
    until("the first turn's end brought no question", || {
        Arc::strong_count(&jobs[ASKED_AT_ONCE]) > idle
    })
    .await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(asked(), ASKED_AT_ONCE);
    drop(locked);
    pass.await.unwrap().unwrap();
    for id in ids {
        assert_eq!(head(&a, id).await, head(&b, id).await, "{id}");
    }
}

/// A peer that goes away while several questions to it are out costs
/// one failed dial, not one for each of them, and ends the pass: a
/// later job would have to dial again.
#[tokio::test(flavor = "multi_thread")]
async fn a_peer_lost_in_the_middle_ends_the_pass_with_one_failed_dial() {
    let (_dir_a, a) = node();
    let (_dir_b, b) = node();
    for node in [&a, &b] {
        tokio::spawn(Arc::clone(node).run());
    }
    // The only address a knows for b hangs up on every dial.
    let gone = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = gone.local_addr().unwrap().to_string();
    let dials = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&dials);
    tokio::spawn(async move {
        while let Ok((stream, _)) = gone.accept().await {
            counted.fetch_add(1, Ordering::SeqCst);
            drop(stream);
        }
    });
    a.node_add(b.id, Some(&addr)).await.unwrap();
    let addr = a.local_addr().unwrap().to_string();
    b.node_add(a.id, Some(&addr)).await.unwrap();
    met(&b, &a).await;

    let ids = behind(&b, &a, 3 * ASKED_AT_ONCE).await;
    let stuck = b.job(ids[ASKED_AT_ONCE]).await.unwrap();
    let idle = Arc::strong_count(&stuck);
    let locked = stuck.lock().await;
    let pass = tokio::spawn({
        let (a, peer) = (Arc::clone(&a), b.id);
        async move { a.catch_up_peer(peer).await }
    });
    until("the stuck job was not asked about", || {
        Arc::strong_count(&stuck) > idle
    })
    .await;
    let before = ids[ASKED_AT_ONCE - 1];
    let learned = async {
        while head(&a, before).await != head(&b, before).await {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(10), learned)
        .await
        .expect("the job before the stuck one was not caught up");
    b.open_session(a.id).unwrap().close();
    let ended = pass.await.unwrap();
    assert!(
        matches!(ended, Err(NodeError::Unreachable { peer, .. }) if peer == b.id),
        "{ended:?}"
    );
    assert_eq!(dials.load(Ordering::SeqCst), 1);
    drop(locked);
    for (n, id) in ids.into_iter().enumerate() {
        let learned = head(&a, id).await == head(&b, id).await;
        assert_eq!(learned, n < ASKED_AT_ONCE, "job {n}");
    }
}

/// The peer refuses one job, which it does not hold. The jobs asked
/// about beside it and after it are caught up all the same.
#[tokio::test(flavor = "multi_thread")]
async fn a_job_the_peer_refuses_does_not_stop_the_others() {
    let (dir_a, a) = node();
    let (_dir_b, b) = node();
    paired(&a, &b).await;
    met(&a, &b).await;
    let unknown = job(dir_a.path(), &a).await;
    let ids = behind(&b, &a, ASKED_AT_ONCE + 1).await;
    assert!(ids[0] < unknown && unknown < ids[ASKED_AT_ONCE - 1]);
    a.catch_up_peer(b.id).await.unwrap();
    for id in ids {
        assert_eq!(head(&a, id).await, head(&b, id).await, "{id}");
    }
}

/// While this node was away the peer stole two jobs it still runs. One
/// chain goes on from this node's, the other forked. With many other
/// jobs in the same pass, the first harness is fenced and the forked
/// job is frozen and its harness stopped before the pass ends.
#[tokio::test(flavor = "multi_thread")]
async fn jobs_taken_over_while_away_are_fenced_beside_many_others() {
    let (dir_a, a) = node();
    let (_dir_b, b) = node();
    for node in [&a, &b] {
        tokio::spawn(Arc::clone(node).run());
        node.recovered().await;
    }
    let addr = b.local_addr().unwrap().to_string();
    a.node_add(b.id, Some(&addr)).await.unwrap();
    b.node_add(a.id, None).await.unwrap();
    met(&a, &b).await;
    let (path, out) = (ToolEnv::current(), &mut Out::default());
    let mut reapers = Vec::new();
    let mut stolen = Vec::new();
    for forks in [false, true] {
        let id = job(&dir_a.path().join(forks.to_string()), &a).await;
        a.suspend(id, &path, out).await.unwrap();
        if forks {
            b.pull_records(id, a.id).await.unwrap();
        }
        a.job_run(id, out).await.unwrap();
        let mut harness = sleeper();
        register(&a, id, pid(&harness)).await.unwrap();
        reapers.push(std::thread::spawn(move || harness.wait()));
        if !forks {
            b.pull_records(id, a.id).await.unwrap();
        }
        b.ensure_latest(id, a.id).await.unwrap();
        stolen.push(id);
    }
    let others = behind(&b, &a, 2 * ASKED_AT_ONCE).await;
    assert!(others[0] < stolen[0] && stolen[1] < others[ASKED_AT_ONCE - 1]);

    // a goes away: b has no address for it, so no push tells it.
    b.open_session(a.id).unwrap().close();
    until("the session did not end", || {
        a.open_session(b.id).is_none() && b.open_session(a.id).is_none()
    })
    .await;
    for id in &stolen {
        b.job_steal(*id, "a sleeps".to_owned(), true, out)
            .await
            .unwrap();
    }
    // As at a start: the session the pass opens begins no other pass.
    a.recovered.send_replace(false);
    a.catch_up_peer(b.id).await.unwrap();

    for (id, forks) in stolen.into_iter().zip([false, true]) {
        let job = a.job(id).await.unwrap();
        let job = job.lock().await;
        assert_eq!(job.forked().unwrap().is_some(), forks);
        assert!(job.harness_record().unwrap().is_none(), "forks: {forks}");
        let owner = if forks { a.id } else { b.id };
        assert_eq!(job.ledger().lease().holder(), owner);
    }
    for reaper in reapers {
        assert!(!reaper.join().unwrap().unwrap().success());
    }
    for id in others {
        assert_eq!(head(&a, id).await, head(&b, id).await, "{id}");
    }
}

/// The connection drops while a question is out, and the peer is still
/// there: the job is pulled in its turn on a new connection.
#[tokio::test(flavor = "multi_thread")]
async fn a_connection_that_drops_in_the_middle_loses_no_job() {
    let (_dir_a, a) = node();
    let (_dir_b, b) = node();
    paired(&a, &b).await;
    met(&a, &b).await;
    let ids = behind(&b, &a, ASKED_AT_ONCE + 1).await;
    let stuck = b.job(ids[1]).await.unwrap();
    let idle = Arc::strong_count(&stuck);
    let locked = stuck.lock().await;
    // The new session must begin no pass of its own, which would hide a
    // job this one lost.
    a.recovered.send_replace(false);
    let pass = tokio::spawn({
        let (a, peer) = (Arc::clone(&a), b.id);
        async move { a.catch_up_peer(peer).await }
    });
    until("the second job was not asked about", || {
        Arc::strong_count(&stuck) > idle
    })
    .await;
    a.open_session(b.id).unwrap().close();
    drop(locked);
    pass.await.unwrap().unwrap();
    for id in ids {
        assert_eq!(head(&a, id).await, head(&b, id).await, "{id}");
    }
}

/// What the peer said of its head decides whether a job costs a round trip
/// in its turn. The peer here is a stranger, so a pull cannot succeed.
#[tokio::test(flavor = "multi_thread")]
async fn a_job_is_pulled_only_when_the_peer_has_another_head() {
    let (dir, a) = node();
    let id = job(dir.path(), &a).await;
    let stranger = NodeId::from_bytes([7; 32]);
    let says = |head| Some(Asked::new(async move { Ok(Some(head)) }));
    let same = says(head(&a, id).await);
    a.learn(id, stranger, same).await.unwrap();
    let other = says(RecordHash::of(b"a record of the peer"));
    let pulled = a.learn(id, stranger, other).await;
    assert!(
        matches!(pulled, Err(NodeError::UnknownPeer(_))),
        "{pulled:?}"
    );
}

/// The peer had the job locked during the turns before this one, so the
/// question ran out of time. It must not count as a peer that is gone.
#[tokio::test(flavor = "multi_thread")]
async fn a_question_that_ran_out_before_its_turn_is_asked_again() {
    let (_dir_a, a) = node();
    let (_dir_b, b) = node();
    paired(&a, &b).await;
    met(&a, &b).await;
    let id = behind(&b, &a, 1).await[0];
    let late = Asked::new(async { Err(RpcError::Deadline(SHORT_DEADLINE)) });
    let told = a.head_at(id, b.id, late, SHORT_DEADLINE).await.unwrap();
    assert_eq!(told, Some(head(&b, id).await));
}

/// A peer that went silent costs a turn its patience once: the question is
/// not given a second full wait, and the failure is the one that ends the
/// pass.
#[tokio::test(flavor = "multi_thread")]
async fn a_peer_that_went_silent_is_waited_for_once() {
    let (_dir_a, a) = node();
    let (_dir_b, b) = node();
    paired(&a, &b).await;
    met(&a, &b).await;
    let id = behind(&b, &a, 1).await[0];
    let silent = b.job(id).await.unwrap();
    let _locked = silent.lock().await;
    let patience = Duration::from_millis(200);
    let late = Asked::new(async move {
        tokio::time::sleep(patience).await;
        Err(RpcError::Deadline(patience))
    });
    let told = tokio::time::timeout(SHORT_DEADLINE / 2, a.head_at(id, b.id, late, patience))
        .await
        .expect("the peer was waited for again");
    assert!(
        matches!(told, Err(NodeError::Unreachable { .. })),
        "{told:?}"
    );
}
