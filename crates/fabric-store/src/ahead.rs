//! A head start for writes that each wait for the device.
//!
//! An object is flushed before it gets its name (`durable`). On macOS that
//! plain `fsync` does not wait for the drive. On Linux it does, so objects
//! written one after another cost one wait each. A filesystem commits the
//! flushes that wait at the same time together, so a few threads share one.
//!
//! Invariant: this is only a head start. Each object is written by the same
//! call as before, with its own flush before its name. What a thread did not
//! finish is `None`, and the caller does it in order as if nothing had run,
//! so an error is the one of the first item that fails.

use std::panic::resume_unwind;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;

/// How many threads one call writes with; 1 where a flush does not wait for the device.
pub(crate) const WRITERS: usize = if cfg!(target_os = "linux") { 16 } else { 1 };

/// The largest content a thread takes, in bytes. Every thread holds one at a
/// time, and a larger one spends its time on bytes, not on the wait.
pub(crate) const SMALL: u64 = 256 << 10;

/// The helpers that no call uses now. The calls that name the same ones share them.
#[derive(Debug)]
pub(crate) struct Helpers(AtomicUsize);

/// Calls `work` for the items on up to `WRITERS` threads and returns what each gave.
///
/// The first `None` ends the head start. With one writer nothing runs. A call
/// never waits for a helper: without a free one it works on its own thread.
pub(crate) fn ahead<I: Sync, T: Send>(
    helpers: &Helpers,
    items: &[I],
    work: impl Fn(&I) -> Option<T> + Sync,
) -> Vec<Option<T>> {
    on_threads(helpers, WRITERS, items, work)
}

/// Helpers one call has, given back when dropped.
pub(crate) struct Taken<'a> {
    from: &'a Helpers,
    count: usize,
}

impl Helpers {
    /// All the helpers one call can use.
    pub(crate) fn new() -> Helpers {
        Helpers(AtomicUsize::new(WRITERS - 1))
    }

    /// Takes as many as are free, up to `wanted`.
    pub(crate) fn take(&self, wanted: usize) -> Taken<'_> {
        let mut count = 0;
        // The closure never returns `None`, so the update always happens.
        let _ = (self.0).fetch_update(Ordering::Relaxed, Ordering::Relaxed, |free| {
            count = wanted.min(free);
            Some(free - count)
        });
        Taken { from: self, count }
    }
}

impl Drop for Taken<'_> {
    fn drop(&mut self) {
        self.from.0.fetch_add(self.count, Ordering::Relaxed);
    }
}

fn on_threads<I: Sync, T: Send>(
    helpers: &Helpers,
    writers: usize,
    items: &[I],
    work: impl Fn(&I) -> Option<T> + Sync,
) -> Vec<Option<T>> {
    let mut done = Vec::new();
    done.resize_with(items.len(), || None);
    if writers < 2 || items.is_empty() {
        return done;
    }
    let taken = helpers.take(writers.min(items.len()) - 1);
    let next = AtomicUsize::new(0);
    let failed = AtomicBool::new(false);
    let run = || {
        let mut mine = Vec::new();
        while !failed.load(Ordering::Relaxed) {
            let index = next.fetch_add(1, Ordering::Relaxed);
            let Some(item) = items.get(index) else { break };
            match work(item) {
                Some(value) => mine.push((index, value)),
                None => failed.store(true, Ordering::Relaxed),
            }
        }
        mine
    };
    thread::scope(|scope| {
        // Where no more threads start, those that did and this one go on.
        let started: Vec<_> = (0..taken.count)
            .map_while(|_| thread::Builder::new().spawn_scoped(scope, run).ok())
            .collect();
        let mut finished = run();
        for helper in started {
            finished.extend(helper.join().unwrap_or_else(|panic| resume_unwind(panic)));
        }
        for (index, value) in finished {
            done[index] = Some(value);
        }
    });
    done
}

#[cfg(test)]
mod tests {
    use std::sync::{Condvar, Mutex};
    use std::time::Duration;

    use super::*;

    #[test]
    fn the_threads_wait_at_the_same_time_and_the_results_keep_their_order() {
        let (waiting, all_here) = (Mutex::new(0), Condvar::new());
        let done = on_threads(
            &Helpers(AtomicUsize::new(3)),
            4,
            &[10, 11, 12, 13],
            |item| {
                let mut count = waiting.lock().unwrap();
                *count += 1;
                all_here.notify_all();
                let limit = Duration::from_secs(20);
                let (_count, timeout) =
                    (all_here.wait_timeout_while(count, limit, |count| *count < 4)).unwrap();
                (!timeout.timed_out()).then_some(item * 2)
            },
        );
        assert_eq!(done, [Some(20), Some(22), Some(24), Some(26)]);
    }

    /// A call inside another one stands for a second job that ends meanwhile.
    #[test]
    fn calls_share_the_helpers_and_none_waits_for_one() {
        let helpers = Helpers(AtomicUsize::new(3));
        let items: Vec<usize> = (0..200).collect();
        let (now, most) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let count = |item: &usize| {
            most.fetch_max(now.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
            thread::sleep(Duration::from_micros(50));
            now.fetch_sub(1, Ordering::SeqCst);
            Some(*item)
        };
        let all: Vec<_> = items.iter().copied().map(Some).collect();
        let done = on_threads(&helpers, 4, &[0, 1, 2, 3], |_| {
            Some(on_threads(&helpers, 4, &items, count) == all)
        });
        assert_eq!(done, [Some(true); 4]);
        // The outer call holds all three helpers, so each inner one has its own thread only.
        assert!(most.into_inner() <= 4);
        assert_eq!(helpers.0.into_inner(), 3);
    }

    #[test]
    fn a_failure_ends_the_head_start_and_keeps_what_came_before_it() {
        let items: Vec<usize> = (0..10_000).collect();
        let helpers = Helpers(AtomicUsize::new(3));
        // The items after the failure take 1 ms each, over 3 s for all of them,
        // so the other threads are not done before they can see it.
        let done = on_threads(&helpers, 4, &items, |item| {
            if *item > 50 {
                thread::sleep(Duration::from_millis(1));
            }
            (*item != 50).then_some(*item)
        });
        assert!((0..50).all(|i| done[i] == Some(i)));
        assert_eq!(done[50], None);
        assert_eq!(done[9_999], None);
    }

    #[test]
    fn one_writer_leaves_everything_to_the_caller() {
        let done = on_threads(&Helpers(AtomicUsize::new(0)), 1, &[1, 2], |item| {
            Some(*item)
        });
        assert_eq!(done, [None, None]);
    }
}
