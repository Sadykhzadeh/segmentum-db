//! Running a few jobs at once, where a job the system will give no thread for
//! runs on the calling thread.
//!
//! `Scope::spawn` panics when the system refuses a thread, which a container's
//! pids limit, `TasksMax` or `ulimit -u` can make it do at any time. Opening a
//! database then ended the process ("failed to spawn thread"), where it only
//! had to take as long as one thread needs.

use std::sync::{Mutex, PoisonError};
use std::thread::{Builder, Scope};

/// A job before it has run, or what it returned.
enum Slot<J, R> {
    Todo(J),
    Done(R),
}

/// Runs each of `jobs`, on a thread of its own where the system gives one and
/// on this thread where it does not, and returns what they returned in their
/// order. A job that panics ends this call with its panic, as a joined thread
/// that panicked did.
pub(crate) fn map<J, R>(jobs: Vec<J>) -> Vec<R>
where
    J: FnOnce() -> R + Send,
    R: Send,
{
    let slots: Vec<Mutex<Option<Slot<J, R>>>> = jobs
        .into_iter()
        .map(|job| Mutex::new(Some(Slot::Todo(job))))
        .collect();
    std::thread::scope(|scope: &Scope<'_, '_>| {
        for slot in &slots {
            if builder().spawn_scoped(scope, move || run(slot)).is_err() {
                run(slot);
            }
        }
    });
    slots
        .into_iter()
        .map(|slot| match held(&slot).take() {
            Some(Slot::Done(result)) => result,
            _ => unreachable!("every job has run"),
        })
        .collect()
}

/// Runs the job in `slot` and puts what it returned there. Called once for
/// each slot, from its thread or from the caller's.
fn run<J, R>(slot: &Mutex<Option<Slot<J, R>>>)
where
    J: FnOnce() -> R,
{
    let job = match held(slot).take() {
        Some(Slot::Todo(job)) => job,
        other => {
            *held(slot) = other;
            return;
        }
    };
    let done = job();
    *held(slot) = Some(Slot::Done(done));
}

/// How a thread is asked for.
#[cfg(not(test))]
fn builder() -> Builder {
    Builder::new()
}

/// The tests ask for a stack no system can give, so that the spawn really
/// fails and they take the path a system that refuses a thread takes.
#[cfg(test)]
fn builder() -> Builder {
    match NO_THREADS.with(std::cell::Cell::get) {
        // Half of the address space can be free in a 32-bit process.
        true => Builder::new().stack_size(usize::MAX / 4 * 3),
        false => Builder::new(),
    }
}

#[cfg(test)]
thread_local! {
    static NO_THREADS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// A slot is reached by one thread at a time, so the lock is never contended
/// and a poisoned one holds what a panic left.
fn held<J, R>(slot: &Mutex<Option<Slot<J, R>>>) -> std::sync::MutexGuard<'_, Option<Slot<J, R>>> {
    slot.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_job_runs_once_and_in_order() {
        let counts: Vec<Mutex<usize>> = (0..8).map(|_| Mutex::new(0)).collect();
        let jobs: Vec<_> = counts
            .iter()
            .enumerate()
            .map(|(i, count)| {
                move || {
                    *count.lock().unwrap() += 1;
                    i * 2
                }
            })
            .collect();
        assert_eq!(map(jobs), [0, 2, 4, 6, 8, 10, 12, 14]);
        assert!(counts.iter().all(|c| *c.lock().unwrap() == 1));
    }

    /// Every job runs, and on the calling thread, where the system gives no
    /// thread at all: `Scope::spawn` ended the process there.
    #[test]
    fn a_system_that_gives_no_thread_leaves_the_jobs_to_this_one() {
        NO_THREADS.with(|refuse| refuse.set(true));
        let here = std::thread::current().id();
        let jobs: Vec<_> = (0..4u8)
            .map(|i| move || (i, std::thread::current().id()))
            .collect();
        let done = map(jobs);
        NO_THREADS.with(|refuse| refuse.set(false));
        assert_eq!(done, [(0, here), (1, here), (2, here), (3, here)]);
    }

    #[test]
    fn no_job_and_one_job() {
        let none: Vec<fn() -> u8> = Vec::new();
        assert!(map(none).is_empty());
        assert_eq!(map(vec![|| "one"]), ["one"]);
    }
}
