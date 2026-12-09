//! Bounded process-wide workers for EC metadata shard I/O.
//!
//! The EC metadata path used to spawn a short-lived scoped thread for every
//! header scan, payload batch, member write and device flush. On USB cards
//! that is pure overhead and shows up as CPU burn and run-to-run variance.
//! Jobs own the backend lease and every buffer they touch, so a worker never
//! borrows the metadata tree and cannot outlive the caller that submitted it.
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{
    mpsc::{self, Receiver, SyncSender},
    Arc, Mutex, OnceLock,
};

/// Enough workers to keep a normal 5+5/6+5 stripe fully I/O-parallel while
/// still bounding process-wide worker count on small hosts.
const WORKERS: usize = 16;
/// Keep the queue bounded so a burst cannot use unbounded memory. Submitting
/// blocks when the queue is full, which is the desired backpressure.
const QUEUE: usize = WORKERS * 2;

type Task = Box<dyn FnOnce() + Send + 'static>;

pub(super) struct Pool {
    sender: SyncSender<Task>,
}

fn worker(receiver: Arc<Mutex<Receiver<Task>>>) {
    loop {
        let task = {
            let receiver = receiver.lock().unwrap_or_else(|err| err.into_inner());
            receiver.recv()
        };
        match task {
            Ok(task) => task(),
            Err(_) => break,
        }
    }
}

impl Pool {
    fn new() -> Self {
        let (sender, receiver) = mpsc::sync_channel::<Task>(QUEUE);
        let receiver = Arc::new(Mutex::new(receiver));
        for index in 0..WORKERS {
            let receiver = receiver.clone();
            // On thread creation failure, keep the workers that did start. If
            // none did, the disconnected queue makes `submit` run inline.
            let _ = std::thread::Builder::new()
                .name(format!("argosfs-ec-metadata-{index}"))
                .spawn(move || worker(receiver));
        }
        Self { sender }
    }

    fn submit(&self, task: Task) {
        if let Err(err) = self.sender.send(task) {
            err.0();
        }
    }

    /// Run every job, returning results in input order. A panicking job is
    /// reported as an `Err` for that item instead of wedging the pool.
    fn scatter<T, F>(&self, jobs: Vec<F>) -> Vec<std::thread::Result<T>>
    where
        T: Send + 'static,
        F: FnOnce() -> T + Send + 'static,
    {
        if jobs.is_empty() {
            return Vec::new();
        }
        let count = jobs.len();
        let (tx, rx) = mpsc::channel::<(usize, std::thread::Result<T>)>();
        for (index, job) in jobs.into_iter().enumerate() {
            let tx = tx.clone();
            self.submit(Box::new(move || {
                let result = catch_unwind(AssertUnwindSafe(job));
                let _ = tx.send((index, result));
            }));
        }
        drop(tx);
        let mut results: Vec<Option<std::thread::Result<T>>> = (0..count).map(|_| None).collect();
        for (index, result) in rx {
            results[index] = Some(result);
        }
        results
            .into_iter()
            .map(|result| result.expect("EC metadata worker dropped a result"))
            .collect()
    }
}

fn pool() -> &'static Pool {
    static POOL: OnceLock<Pool> = OnceLock::new();
    POOL.get_or_init(Pool::new)
}

pub(super) fn scatter<T, F>(jobs: Vec<F>) -> Vec<std::thread::Result<T>>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    pool().scatter(jobs)
}

/// Keep the first failure in a scatter result. Every job still completes, so
/// no worker is left holding a partially consumed batch.
pub(super) fn first_error<T>(
    results: Vec<std::thread::Result<crate::Result<T>>>,
    panic_message: &str,
) -> crate::Result<Vec<T>> {
    let mut first = None;
    let mut values = Vec::new();
    for result in results {
        match result {
            Ok(Ok(value)) => values.push(value),
            Ok(Err(err)) => {
                if first.is_none() {
                    first = Some(err);
                }
            }
            Err(_) => {
                if first.is_none() {
                    first = Some(crate::error::ArgosError::Invalid(panic_message.to_string()));
                }
            }
        }
    }
    match first {
        Some(err) => Err(err),
        None => Ok(values),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    #[test]
    fn jobs_run_concurrently_within_the_bound() {
        let pool = Pool::new();
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let jobs = (0..WORKERS * 2)
            .map(|_| {
                let active = active.clone();
                let peak = peak.clone();
                move || {
                    let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(now, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(50));
                    active.fetch_sub(1, Ordering::SeqCst);
                }
            })
            .collect::<Vec<_>>();
        let results = pool.scatter(jobs);
        assert!(results.iter().all(|result| result.is_ok()));
        let peak = peak.load(Ordering::SeqCst);
        assert!(peak >= 2, "jobs did not run concurrently: peak {peak}");
        assert!(
            peak <= WORKERS,
            "worker bound exceeded: peak {peak} > {WORKERS}"
        );
    }

    #[test]
    fn a_panicking_job_does_not_wedge_the_pool() {
        let pool = Pool::new();
        let results = pool.scatter(vec![|| 1usize, || panic!("expected test panic"), || 3usize]);
        assert_eq!(results[0].as_ref().unwrap(), &1);
        assert!(results[1].is_err());
        assert_eq!(results[2].as_ref().unwrap(), &3);

        let results = pool.scatter(vec![|| 4usize]);
        assert_eq!(results[0].as_ref().unwrap(), &4);
    }
}
