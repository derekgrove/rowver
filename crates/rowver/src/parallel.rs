//! Order-preserving bounded-thread parallel execution helpers.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard};

/// Acquires `mutex`, recovering the inner value if a previous holder panicked.
#[doc(hidden)]
pub fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Resolves the worker count from an optional `RVR_THREADS` override and machine CPU count.
fn cores_from(env: Option<&str>, available: usize) -> usize {
    env.and_then(|value| value.trim().parse::<usize>().ok())
        .filter(|&threads| threads >= 1)
        .unwrap_or_else(|| available.max(1))
}

/// Returns the default worker count (machine CPU count, overridable via `RVR_THREADS`).
pub fn cores() -> usize {
    let available = std::thread::available_parallelism().map_or(1, usize::from);
    let env = std::env::var("RVR_THREADS").ok();
    cores_from(env.as_deref(), available)
}

std::thread_local! {
    /// True on worker threads so nested parallel calls execute inline instead of spawning more threads.
    static WORKER: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Runs `work` over `items` on up to `workers` threads (or inline when nested), preserving order.
/// Stops dispatching new items after an error and returns the first error in input order.
pub fn map<T: Sync, R: Send, E: Send + From<&'static str>>(
    items: &[T],
    workers: usize,
    work: impl Fn(&T) -> Result<R, E> + Sync,
) -> Result<Vec<R>, E> {
    if workers < 2 || items.len() < 2 || WORKER.get() {
        return items.iter().map(work).collect();
    }
    let (next, failed) = (AtomicUsize::new(0), AtomicBool::new(false));
    let done: Mutex<Vec<Option<Result<R, E>>>> = Mutex::new(items.iter().map(|_| None).collect());
    // Join workers explicitly so a worker panic returns an error instead of re-panicking on scope exit.
    let crashed = std::thread::scope(|scope| {
        let run = || {
            scope.spawn(|| loop {
                WORKER.set(true);
                let at = next.fetch_add(1, Ordering::Relaxed);
                let Some(item) = items.get(at).filter(|_| !failed.load(Ordering::Acquire)) else {
                    break;
                };
                let result = work(item);
                if result.is_err() {
                    failed.store(true, Ordering::Release);
                }
                lock(&done)[at] = Some(result);
            })
        };
        let threads: Vec<_> = (0..workers.min(items.len())).map(|_| run()).collect();
        threads
            .into_iter()
            .fold(false, |crashed, thread| thread.join().is_err() || crashed)
    });
    if crashed {
        return Err("Worker thread panicked during parallel execution".into());
    }
    let done = done.into_inner().unwrap_or_else(|error| error.into_inner());
    let mut results = Vec::with_capacity(done.len());
    let mut undone = false;
    for result in done {
        match result {
            Some(Ok(result)) if !undone => results.push(result),
            Some(Err(error)) => return Err(error),
            _ => undone = true,
        }
    }
    if undone {
        return Err("Parallel execution finished with incomplete items".into());
    }
    Ok(results)
}

/// Shared work queue state for `ordered`.
struct Queue<R, E> {
    next: usize,
    taken: usize,
    done: BTreeMap<usize, Result<R, E>>,
    stop: bool,
    lost: bool,
}

/// Synchronized queue and condition variables for `ordered`.
struct Shared<R, E> {
    queue: Mutex<Queue<R, E>>,
    ready: Condvar,
    room: Condvar,
}

impl<R, E> Shared<R, E> {
    fn lock(&self) -> MutexGuard<'_, Queue<R, E>> {
        lock(&self.queue)
    }
}

/// Drop guard that records worker panics (`is_worker = true`) or stops workers on consumer exit.
struct Ending<'a, R, E>(&'a Shared<R, E>, bool);

impl<R, E> Drop for Ending<'_, R, E> {
    fn drop(&mut self) {
        let mut queue = self.0.lock();
        if self.1 {
            queue.lost |= std::thread::panicking();
        } else {
            queue.stop = true;
        }
        drop(queue);
        self.0.ready.notify_all();
        self.0.room.notify_all();
    }
}

/// Runs `work` over `0..items` on up to `workers` threads and passes results to `each` in order.
/// Bounds in-flight buffering to `2 * workers`, stops scheduling after an error, and returns the first error.
pub fn ordered<R: Send, E: Send + From<&'static str>>(
    items: usize,
    workers: usize,
    work: impl Fn(usize) -> Result<R, E> + Sync,
    mut each: impl FnMut(R) -> Result<(), E>,
) -> Result<(), E> {
    if workers < 2 || items < 2 || WORKER.get() {
        return (0..items).try_for_each(|item| each(work(item)?));
    }
    let ahead = 2 * workers;
    let shared = Shared {
        queue: Mutex::new(Queue {
            next: 0,
            taken: 0,
            done: BTreeMap::new(),
            stop: false,
            lost: false,
        }),
        ready: Condvar::new(),
        room: Condvar::new(),
    };
    std::thread::scope(|scope| {
        let threads: Vec<_> = (0..workers.min(items))
            .map(|_| {
                scope.spawn(|| {
                    WORKER.set(true);
                    let _ending = Ending(&shared, true);
                    loop {
                        let mut queue = shared.lock();
                        while !queue.stop && queue.next < items && queue.next >= queue.taken + ahead
                        {
                            queue = shared.room.wait(queue).unwrap_or_else(|e| e.into_inner());
                        }
                        if queue.stop || queue.next >= items {
                            break;
                        }
                        let at = queue.next;
                        queue.next += 1;
                        drop(queue);
                        let result = work(at);
                        let mut queue = shared.lock();
                        queue.stop |= result.is_err();
                        queue.done.insert(at, result);
                        drop(queue);
                        shared.ready.notify_all();
                    }
                })
            })
            .collect();
        let handed = (|| {
            let _ending = Ending(&shared, false);
            for at in 0..items {
                let mut queue = shared.lock();
                let result = loop {
                    if let Some(result) = queue.done.remove(&at) {
                        break result;
                    }
                    if queue.lost {
                        return Err(
                            "Worker thread panicked during ordered parallel execution".into()
                        );
                    }
                    queue = shared.ready.wait(queue).unwrap_or_else(|e| e.into_inner());
                };
                queue.taken = at + 1;
                drop(queue);
                shared.room.notify_all();
                each(result?)?;
            }
            Ok(())
        })();
        // Join workers explicitly so a worker panic returns an error instead of re-panicking on scope exit.
        let crashed = threads
            .into_iter()
            .fold(false, |crashed, thread| thread.join().is_err() || crashed);
        if crashed {
            Err("Worker thread panicked during ordered parallel execution".into())
        } else {
            handed
        }
    })
}

/// A single boxed closure executed by a `Pool` worker thread.
type Job<'env> = Box<dyn FnOnce() + Send + 'env>;

/// Scoped worker pool that runs submitted jobs asynchronously and returns `Pending` handles.
pub(crate) struct Pool<'env> {
    jobs: Option<std::sync::mpsc::Sender<Job<'env>>>,
    workers: usize,
}

/// Result of a pool job, either computed inline or awaited from a worker thread.
pub(crate) enum Pending<T> {
    Done(T),
    Coming(std::sync::mpsc::Receiver<T>),
}

impl<'env> Pool<'env> {
    /// Creates a scoped pool with `workers` threads, or an inline pool when `workers < 2` or nested.
    pub(crate) fn new<'scope>(
        scope: &'scope std::thread::Scope<'scope, 'env>,
        workers: usize,
    ) -> Self {
        if workers < 2 || WORKER.get() {
            return Self {
                jobs: None,
                workers: 1,
            };
        }
        let (jobs, taken) = std::sync::mpsc::channel::<Job<'env>>();
        let taken = std::sync::Arc::new(Mutex::new(taken));
        for _ in 0..workers {
            let taken = taken.clone();
            scope.spawn(move || {
                WORKER.set(true);
                loop {
                    let job = lock(&taken).recv();
                    // Catch panics per job so the worker stays alive while the receiver sees disconnect.
                    match job {
                        Ok(job) => {
                            drop(std::panic::catch_unwind(std::panic::AssertUnwindSafe(job)))
                        }
                        Err(_) => break,
                    }
                }
            });
        }
        Self {
            jobs: Some(jobs),
            workers,
        }
    }

    /// Returns the number of worker threads (1 when jobs execute inline).
    pub(crate) fn workers(&self) -> usize {
        self.workers
    }

    /// Submits `job` to the pool and returns a handle for its result.
    pub(crate) fn run<T: Send + 'env>(&self, job: impl FnOnce() -> T + Send + 'env) -> Pending<T> {
        let Some(jobs) = &self.jobs else {
            return Pending::Done(job());
        };
        let (done, coming) = std::sync::mpsc::sync_channel(1);
        let sent = jobs.send(Box::new(move || {
            let _ = done.send(job());
        }));
        match sent {
            Ok(()) => Pending::Coming(coming),
            Err(std::sync::mpsc::SendError(job)) => {
                job();
                Pending::Coming(coming)
            }
        }
    }

    /// Prefetches `read(0..count)` up to `workers` items ahead and passes each result to `each` in order.
    pub(crate) fn read_ahead<T: Send + 'env>(
        &self,
        count: usize,
        read: impl Fn(usize) -> crate::Result<T> + Clone + Send + 'env,
        mut each: impl FnMut(usize, T) -> crate::Result<()>,
    ) -> crate::Result<()> {
        let mut coming = std::collections::VecDeque::new();
        for at in 0..count {
            while coming.len() < self.workers && at + coming.len() < count {
                let (next, read) = (at + coming.len(), read.clone());
                coming.push_back(self.run(move || read(next)));
            }
            let read = coming.pop_front().and_then(Pending::wait).ok_or_else(|| {
                crate::invalid(
                    "a bug in rowver: a thread reading a column stopped; please report it",
                )
            })?;
            each(at, read?)?;
        }
        Ok(())
    }
}

impl<T> Pending<T> {
    /// Waits for the job result, returning `None` if the worker panicked or disconnected.
    pub(crate) fn wait(self) -> Option<T> {
        match self {
            Pending::Done(done) => Some(done),
            Pending::Coming(coming) => coming.recv().ok(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // FORMAT 7; SPEC 7.6.1
    #[test]
    fn a_pool_runs_jobs_on_its_threads_and_each_result_is_had_where_it_is_wanted() {
        let held: Vec<u64> = (0..100).collect();
        let sums = std::thread::scope(|scope| {
            let pool = Pool::new(scope, 4);
            let pending: Vec<Pending<u64>> = (0..20)
                .map(|n| {
                    let held = &held;
                    pool.run(move || held.iter().map(|v| v * n).sum())
                })
                .collect();
            pending
                .into_iter()
                .map(|p| p.wait().unwrap())
                .collect::<Vec<u64>>()
        });
        assert_eq!(sums, (0..20).map(|n| 4950 * n).collect::<Vec<u64>>());
        let panicked = std::thread::scope(|scope| {
            Pool::new(scope, 2)
                .run(|| -> u64 { panic!("a bug") })
                .wait()
        });
        assert_eq!(panicked, None);
    }

    // FORMAT 7; SPEC 7.2.2
    #[test]
    fn ordered_hands_every_result_on_in_order_and_stops_at_the_first_failure() {
        let items: Vec<usize> = (0..500).collect();
        let mut seen = Vec::new();
        let slow = |n: usize| -> Result<usize, String> {
            std::thread::sleep(std::time::Duration::from_micros(
                (n * 7919 % 13) as u64 * 50,
            ));
            Ok(n * 2)
        };
        ordered(500, 4, slow, |n| {
            seen.push(n);
            Ok::<_, String>(())
        })
        .unwrap();
        assert_eq!(seen, items.iter().map(|n| n * 2).collect::<Vec<_>>());
        let (mut seen, failing) = (Vec::new(), |n: usize| {
            if n == 300 {
                Err(format!("item {n}"))
            } else {
                Ok(n)
            }
        });
        let handed = ordered(500, 4, failing, |n| {
            seen.push(n);
            Ok(())
        });
        assert_eq!(handed, Err("item 300".into()));
        assert_eq!(seen, (0..300).collect::<Vec<_>>());
        let mut handed = 0;
        assert_eq!(
            ordered(500, 4, Ok::<_, String>, |_| {
                handed += 1;
                if handed == 10 {
                    Err("enough".into())
                } else {
                    Ok(())
                }
            }),
            Err("enough".into())
        );
        let panicked = std::panic::catch_unwind(|| {
            ordered(
                500,
                4,
                |n| {
                    if n == 50 {
                        panic!("a bug")
                    } else {
                        Ok::<_, String>(n)
                    }
                },
                |_| Ok(()),
            )
        });
        assert_eq!(
            panicked.ok(),
            Some(Err(
                "Worker thread panicked during ordered parallel execution".into()
            ))
        );
    }

    #[test]
    fn cores_from_respects_valid_override() {
        assert_eq!(cores_from(None, 8), 8);
        assert_eq!(cores_from(None, 0), 1);
        assert_eq!(cores_from(Some("1"), 8), 1);
        assert_eq!(cores_from(Some("8"), 16), 8);
        assert_eq!(cores_from(Some(" 4 "), 8), 4);
        assert_eq!(cores_from(Some("0"), 8), 8);
        assert_eq!(cores_from(Some("-2"), 8), 8);
        assert_eq!(cores_from(Some("abc"), 8), 8);
    }
}
