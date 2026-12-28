//! What dispatch takes next is read from the open jobs alone. The answer
//! is the one the state of every job gives, in the same order, and a job
//! that ended is not read for it.

use std::collections::HashMap;

use fabric_core::id::ChunkId;
use fabric_core::managed::placement::PlacementKind;
use fabric_core::managed::{AllowedFidelity, AttemptId, ExitOutcome, TaskClass, TaskOutcome};

use super::*;
use crate::launch::fixture::{OTHER, OWN, REMOTE, World};

/// The oracle: what dispatch takes next, from the state of every job.
fn from_every_job(journal: &Journal, fair: bool) -> Result<Vec<PendingEffect>, AuthorityError> {
    let mut jobs = job_states(journal, journal.jobs()?)?;
    if fair {
        jobs = in_turns(journal, &jobs)?;
    }
    fair::restricted_first(&mut jobs);
    Ok(pending(&jobs))
}

/// The oracle's round robin. An actor's newest initial grant and the turn
/// a create joined at come from the events of every job, ended or not.
fn in_turns(journal: &Journal, jobs: &[ManagedState]) -> Result<Vec<ManagedState>, AuthorityError> {
    let mut actors = HashMap::<_, (u64, Vec<(u64, usize)>)>::new();
    for (index, job) in jobs.iter().enumerate() {
        let create = &job.operations[0];
        let actor = create
            .key
            .as_str()
            .strip_prefix("facade:")
            .and_then(|rest| rest.split_once(':'))
            .map(|(actor, _)| actor);
        let events = journal.events(job.job.id, None, u32::MAX)?;
        let grant = events.iter().find(|stored| {
            matches!(&stored.frame.event, ManagedEvent::PlacementDecided { decision, .. }
                if decision.kind == PlacementKind::Initial && decision.chosen.is_some())
        });
        let (last, ready) = actors.entry(actor).or_default();
        if let Some(grant) = grant {
            *last = (*last).max(grant.seq.get());
        } else if create.status == OperationStatus::Accepted
            && !matches!(job.job.source, SourceBinding::Repository { .. })
        {
            ready.push((events[0].seq.get(), index));
        }
    }
    let mut turns = Vec::new();
    for (last, mut ready) in actors.into_values() {
        ready.sort_unstable();
        for (round, &(_, index)) in ready.iter().enumerate() {
            turns.push((round, last.max(ready[0].0), index));
        }
    }
    turns.sort_unstable();
    let mut places: Vec<_> = turns.iter().map(|&(_, _, index)| index).collect();
    places.sort_unstable();
    let mut ordered = jobs.to_vec();
    for (to, (_, _, from)) in places.into_iter().zip(turns) {
        ordered[to] = jobs[from].clone();
    }
    Ok(ordered)
}

/// Checks the authority's answer against the oracle, in journal order and
/// with fair dispatch, and returns the jobs of both answers.
async fn agree(world: &World, step: &str) -> [Vec<JobId>; 2] {
    let mut answers = [Vec::new(), Vec::new()];
    for (fair, jobs) in [false, true].into_iter().zip(&mut answers) {
        let expected = world
            .authority
            .read_journal(move |journal| {
                journal.map_or(Ok(Vec::new()), |journal| from_every_job(journal, fair))
            })
            .await
            .unwrap();
        let authority = world.authority.clone().with_fair_dispatch(fair);
        let answer = authority.pending().await.unwrap();
        assert_eq!(answer, expected, "{step}, fair dispatch: {fair}");
        jobs.extend(answer.into_iter().map(|effect| effect.job));
    }
    answers
}

fn before(jobs: &[JobId], first: JobId, second: JobId) -> bool {
    let at = |job| jobs.iter().position(|j| *j == job).unwrap();
    at(first) < at(second)
}

async fn running(world: &World, key: &str, node: NodeId) -> (JobId, AttemptId) {
    let job = world.created(key).await;
    let attempt = world.granted(job, node).await;
    world.started(job, attempt).await;
    (job, attempt)
}

async fn exited(world: &World, job: JobId, attempt: AttemptId, outcome: ExitOutcome) {
    let generation = world.state(job).await.attempt(attempt).unwrap().generation;
    let ended = Observation::Exited {
        attempt,
        generation,
        outcome,
    };
    world.authority.observe_authority(job, ended).await.unwrap();
}

async fn finished(world: &World, job: JobId, attempt: AttemptId) {
    exited(world, job, attempt, ExitOutcome::Succeeded).await;
    let finish = Command::FinishTask {
        task: world.state(job).await.job.primary,
        outcome: TaskOutcome::Succeeded,
    };
    let key = format!("finish-{job}");
    world.submit(job, &key, finish).await.unwrap();
}

async fn dispatched(world: &World, job: JobId, operation: OperationId) {
    world
        .authority
        .mark_authority(job, operation, OperationMark::Dispatched)
        .await
        .unwrap();
}

async fn cancel(world: &World, job: JobId) -> OperationId {
    let reason = "enough".into();
    let key = format!("cancel-{job}");
    world
        .submit(job, &key, Command::CancelJob { reason })
        .await
        .unwrap()
}

/// `source` yields its runner to `urgent`: the continue is accepted.
async fn yields(world: &World, source: JobId, attempt: AttemptId, urgent: JobId) -> OperationId {
    let key = format!("{}{source}:{attempt}:{urgent}", preemption::PREFIX);
    let body = Command::Continue {
        task: world.state(source).await.job.primary,
        fidelity: AllowedFidelity::DEFAULT,
        pin: None,
    };
    world.submit(source, &key, body).await.unwrap()
}

/// Jobs that ended in every way, among jobs that wait.
async fn history(world: &World) {
    // Actor a waits longer than b, but its newest grant is newer than both
    // creates and stays with a job that finishes.
    let done = world.created("facade:a:done").await;
    let a = world.created("facade:a:next").await;
    let b = world.created("facade:b:next").await;
    world.created("owner").await;
    agree(world, "all wait").await;
    let attempt = world.granted(done, OWN).await;
    agree(world, "one is granted").await;
    world.started(done, attempt).await;
    finished(world, done, attempt).await;
    let [_, fair] = agree(world, "the granted one finished").await;
    assert!(before(&fair, b, a) && !fair.contains(&done));

    let (failed, attempt) = running(world, "failed", OWN).await;
    exited(world, failed, attempt, ExitOutcome::Failed { code: None }).await;
    agree(world, "one failed").await;

    let dropped = world.created("facade:c:dropped").await;
    cancel(world, dropped).await;
    agree(world, "one was cancelled while it waited").await;

    // Commands of a running job, some still accepted when it ends.
    let (stopped, attempt) = running(world, "stopped", OWN).await;
    world
        .register(stopped, "build", TaskClass::Build, &["cargo", "build"])
        .await;
    let checkpoint = Command::Checkpoint { attempt };
    world
        .submit(stopped, "checkpoint", checkpoint)
        .await
        .unwrap();
    let stop = cancel(world, stopped).await;
    agree(world, "a spawn, a checkpoint and a cancel are accepted").await;
    dispatched(world, stopped, stop).await;
    agree(world, "the cancel is dispatched").await;
    exited(world, stopped, attempt, ExitOutcome::Cancelled).await;
    agree(world, "one was cancelled while it ran").await;
}

#[tokio::test]
async fn the_answer_is_the_one_every_job_gives() {
    let world = World::new();
    agree(&world, "no thread").await;
    let none = JobId::from_bytes([1; 16]);
    let reason = "no such job".into();
    world
        .submit(none, "early", Command::CancelJob { reason })
        .await
        .unwrap_err();
    agree(&world, "a thread and no journal").await;
    history(&world).await;

    // The M2 form: the create waits for its explicit grant.
    let explicit = job_of(&world.authority.submit(create("repository")).await.unwrap());
    agree(&world, "a create with a repository waits").await;
    let start = Command::StartAttempt {
        task: world.state(explicit).await.job.primary,
        resource: ResourceRef::Node { node: OWN },
        initial_checkpoint: None,
    };
    let start = world.submit(explicit, "start", start).await.unwrap();
    agree(&world, "an explicit grant may be dispatched").await;
    dispatched(&world, explicit, start).await;
    agree(&world, "the explicit grant is dispatched").await;

    // Siblings of a direct batch, one of them finished.
    let batch = ChunkId::of(b"batch");
    let sibling = |ordinal| format!("direct-fleet-v1:{batch}:{ordinal}");
    let flexible = world.created(&sibling(0)).await;
    let (ended, attempt) = running(&world, &sibling(1), OWN).await;
    let pinned = world.created_on(&sibling(2), Some(OTHER)).await;
    world.created_on(&sibling(8), Some(OTHER)).await;
    for jobs in agree(&world, "siblings wait").await {
        assert!(before(&jobs, pinned, flexible));
    }
    finished(&world, ended, attempt).await;
    agree(&world, "one sibling finished").await;
}

/// The urgent create goes first and the other creates pinned to the
/// runner are held for as long as another job yields that runner.
#[tokio::test]
async fn a_yield_holds_its_runner() {
    let world = World::new();
    history(&world).await;
    let (source, attempt) = running(&world, "source", REMOTE).await;
    let held = world.created_on("facade:b:held", Some(REMOTE)).await;
    let urgent = world.created_on("urgent", Some(REMOTE)).await;
    agree(&world, "two creates are pinned to a busy runner").await;
    let yielded = yields(&world, source, attempt, urgent).await;
    for jobs in agree(&world, "the yield is accepted").await {
        assert!(jobs[0] == urgent && !jobs.contains(&held));
    }
    dispatched(&world, source, yielded).await;
    for jobs in agree(&world, "the yield is dispatched").await {
        assert!(jobs[0] == urgent && !jobs.contains(&held));
    }
    world.cut(source, attempt, REMOTE).await;
    agree(&world, "the yield was cut").await;
    world.granted(urgent, REMOTE).await;
    agree(&world, "the urgent job has the runner").await;
    cancel(&world, source).await;
    for jobs in agree(&world, "the source was cancelled").await {
        assert!(jobs.contains(&held));
    }
}

/// The cost of what dispatch takes next must not grow with the history.
#[tokio::test]
async fn a_job_that_ended_is_not_loaded_for_what_dispatch_takes_next() {
    let world = World::new();
    let (job, attempt) = running(&world, "finished", OWN).await;
    finished(&world, job, attempt).await;
    let (job, attempt) = running(&world, "failed", OWN).await;
    exited(&world, job, attempt, ExitOutcome::Failed { code: None }).await;
    let (job, attempt) = running(&world, "cancelled", OWN).await;
    let stop = cancel(&world, job).await;
    dispatched(&world, job, stop).await;
    exited(&world, job, attempt, ExitOutcome::Cancelled).await;
    running(&world, "running", OWN).await;
    let (source, attempt) = running(&world, "source", REMOTE).await;
    let urgent = world.created_on("urgent", Some(REMOTE)).await;
    let yielded = yields(&world, source, attempt, urgent).await;
    dispatched(&world, source, yielded).await;

    let (every, mut chosen) = world
        .authority
        .read_journal(|journal| {
            let journal = journal.unwrap();
            Ok((journal.jobs()?.len(), journal.jobs_to_dispatch()?))
        })
        .await
        .unwrap();
    chosen.sort_unstable();
    let mut open = [source, urgent];
    open.sort_unstable();
    assert_eq!((every, chosen.as_slice()), (6, open.as_slice()));
}
