//! What a follower waits on: which managed jobs changed, and when.
//!
//! The authority's thread writes one mark per call that changed the
//! journal, after the change and before that call is answered. A follower
//! reads the marks here, on its own task: it asks the authority's thread
//! nothing and reads no journal while it waits. Marks live in memory only;
//! what changed is read from the journal by whoever was woken.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use fabric_core::id::JobId;
use tokio::sync::{Semaphore, watch};
use tokio::time::Instant;

/// The longest one request waits, whatever the client asks.
pub(crate) const MAX_WAIT: Duration = Duration::from_secs(10);

/// How many requests wait at once. Each holds one connection of the control
/// socket; one more is answered at once and its client polls as before.
pub(crate) const MAX_WAITERS: usize = 64;

/// The most jobs with a mark of their own. Past it the marks start anew,
/// and every follower is told once that its jobs may have changed.
const MAX_MARKS: usize = 4096;

#[derive(Debug)]
struct Marks {
    /// The last mark given.
    at: u64,
    /// The last mark of a change that names no single job.
    every: u64,
    jobs: HashMap<JobId, u64>,
}

/// The marks, and the places of those who wait on them.
#[derive(Debug, Clone)]
pub(crate) struct Changes {
    marks: watch::Sender<Marks>,
    places: Arc<Semaphore>,
}

impl Changes {
    /// Marks begin at the clock in microseconds, so a mark from before a
    /// restart is older than any mark after it.
    pub(crate) fn new(now_ms: u64) -> Self {
        let at = now_ms.saturating_mul(1000);
        Changes {
            marks: watch::Sender::new(Marks {
                at,
                every: at,
                jobs: HashMap::new(),
            }),
            places: Arc::new(Semaphore::new(MAX_WAITERS)),
        }
    }

    /// Records that `job` changed, or with `None` that any job may have.
    pub(crate) fn mark(&self, job: Option<JobId>) {
        self.marks.send_modify(|marks| {
            marks.at += 1;
            match job {
                Some(job) if marks.jobs.len() < MAX_MARKS || marks.jobs.contains_key(&job) => {
                    marks.jobs.insert(job, marks.at);
                }
                _ => {
                    marks.jobs.clear();
                    marks.every = marks.at;
                }
            }
        });
    }

    /// Waits until one of `jobs` changed after the mark `seen`, for `limit`
    /// and [`MAX_WAIT`] at most. With no jobs it waits for any of them.
    /// Returns the mark now, and whether something changed. Without `seen`,
    /// or with no place left, it returns at once with `false`.
    pub(crate) async fn wait(
        &self,
        jobs: &[JobId],
        seen: Option<u64>,
        limit: Duration,
    ) -> (u64, bool) {
        let mut marks = self.marks.subscribe();
        let look = |marks: &Marks| {
            let changed = seen.is_some_and(|seen| {
                // A mark this node never gave is from another clock.
                seen > marks.at
                    || marks.every > seen
                    || if jobs.is_empty() {
                        marks.at > seen
                    } else {
                        jobs.iter()
                            .any(|job| marks.jobs.get(job).is_some_and(|at| *at > seen))
                    }
            });
            (marks.at, changed)
        };
        let now = look(&marks.borrow_and_update());
        if now.1 || seen.is_none() {
            return now;
        }
        let Ok(_place) = self.places.try_acquire() else {
            return now;
        };
        let until = Instant::now() + limit.min(MAX_WAIT);
        loop {
            let moved = tokio::time::timeout_at(until, marks.changed()).await;
            let now = look(&marks.borrow_and_update());
            if now.1 || !matches!(moved, Ok(Ok(()))) {
                return now;
            }
        }
    }

    /// How many wait now.
    #[cfg(test)]
    pub(crate) fn waiting(&self) -> usize {
        MAX_WAITERS - self.places.available_permits()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: JobId = JobId::from_bytes([1; 16]);
    const B: JobId = JobId::from_bytes([2; 16]);
    const LONG: Duration = Duration::from_secs(5);

    #[tokio::test(start_paused = true)]
    async fn a_change_between_the_last_read_and_the_wait_is_not_missed() {
        let changes = Changes::new(1);
        let (seen, ended) = changes.wait(&[A], None, LONG).await;
        assert!(!ended, "the first look only gives the mark");
        changes.mark(Some(A));
        let before = Instant::now();
        let (next, ended) = changes.wait(&[A], Some(seen), LONG).await;
        assert!(ended && next > seen);
        assert_eq!(before.elapsed(), Duration::ZERO);
        assert!(!changes.wait(&[A], Some(next), LONG).await.1);
        assert_eq!(before.elapsed(), LONG, "nothing new: the whole wait");
    }

    #[tokio::test(start_paused = true)]
    async fn only_a_change_of_its_own_job_ends_a_wait() {
        let changes = Changes::new(1);
        let seen = changes.wait(&[], None, LONG).await.0;
        changes.mark(Some(B));
        let (at, ended) = changes.wait(&[A], Some(seen), LONG).await;
        assert!(!ended, "another job changed");
        assert!(changes.wait(&[], Some(seen), LONG).await.1, "any job");
        // The mark it got back covers what it skipped, not what comes next.
        changes.mark(None);
        assert!(changes.wait(&[A], Some(at), LONG).await.1);
    }

    #[tokio::test(start_paused = true)]
    async fn no_wait_is_longer_than_the_limit_of_the_node() {
        let changes = Changes::new(1);
        let seen = changes.wait(&[], None, LONG).await.0;
        let before = Instant::now();
        assert!(!changes.wait(&[A], Some(seen), Duration::MAX).await.1);
        assert_eq!(before.elapsed(), MAX_WAIT);
    }

    #[tokio::test(start_paused = true)]
    async fn a_mark_from_before_a_restart_ends_the_wait_at_once() {
        let old = Changes::new(5_000);
        for _ in 0..100 {
            old.mark(Some(A));
        }
        let seen = old.wait(&[], None, LONG).await.0;
        let before = Instant::now();
        // Started later, and on a clock that was set back.
        for now_ms in [5_001, 4_000] {
            let new = Changes::new(now_ms);
            // The new node may have given more marks than the old one.
            for _ in 0..200 {
                new.mark(Some(B));
            }
            assert!(new.wait(&[A], Some(seen), LONG).await.1);
        }
        assert_eq!(before.elapsed(), Duration::ZERO);
    }

    #[tokio::test]
    async fn one_more_than_the_places_is_answered_at_once_and_a_place_comes_back() {
        let changes = Changes::new(1);
        let seen = changes.wait(&[], None, LONG).await.0;
        let waiters: Vec<_> = (0..MAX_WAITERS)
            .map(|_| {
                let changes = changes.clone();
                tokio::spawn(async move { changes.wait(&[A], Some(seen), LONG).await })
            })
            .collect();
        while changes.waiting() < MAX_WAITERS {
            tokio::task::yield_now().await;
        }
        let before = Instant::now();
        assert!(!changes.wait(&[A], Some(seen), LONG).await.1);
        assert!(before.elapsed() < Duration::from_secs(1));
        changes.mark(Some(A));
        for waiter in waiters {
            assert!(waiter.await.unwrap().1);
        }
        assert_eq!(changes.waiting(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn the_marks_stay_bounded_and_lose_no_change() {
        let changes = Changes::new(1);
        changes.mark(Some(A));
        let seen = changes.wait(&[], None, LONG).await.0;
        for n in 0..=u64::try_from(MAX_MARKS).unwrap() {
            let mut id = [9; 16];
            id[..8].copy_from_slice(&n.to_be_bytes());
            changes.mark(Some(JobId::from_bytes(id)));
        }
        assert!(changes.marks.borrow().jobs.len() <= MAX_MARKS);
        assert!(changes.wait(&[A], Some(seen), LONG).await.1);
    }
}
