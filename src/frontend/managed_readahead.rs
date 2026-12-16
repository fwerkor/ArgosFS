//! Bounded best-effort read-ahead for sequential FUSE streams.
use parking_lot::Mutex;
use std::collections::BTreeMap;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Arc,
};
use std::thread;

type Job = Box<dyn FnOnce() + Send>;
const MAX_STREAMS: usize = 4096;
const LOOKAHEAD_BLOCKS: u64 = 4;

#[derive(Default)]
struct Stream {
    end: u64,
    scheduled_end: u64,
}

#[derive(Default)]
struct Streams(BTreeMap<u64, Stream>);

impl Streams {
    fn observe(&mut self, id: u64, offset: u64, len: u64, block: u64) -> Option<(u64, u64)> {
        if len == 0 || block == 0 {
            return None;
        }
        if self.0.len() >= MAX_STREAMS && !self.0.contains_key(&id) {
            self.0.clear();
        }
        let end = offset.checked_add(len)?;
        let previous = self.0.insert(
            id,
            Stream {
                end,
                scheduled_end: end,
            },
        )?;
        if previous.end != offset {
            return None;
        }
        let aligned = end.checked_add(block - 1)? / block * block;
        let start = aligned.max(previous.scheduled_end);
        let limit = aligned.checked_add(block.checked_mul(LOOKAHEAD_BLOCKS)?)?;
        if start >= limit {
            self.0.get_mut(&id)?.scheduled_end = previous.scheduled_end;
            return None;
        }
        self.0.get_mut(&id)?.scheduled_end = limit;
        Some((start, limit - start))
    }
}

pub(super) struct Readahead {
    streams: Mutex<Streams>,
    sender: Mutex<Option<mpsc::SyncSender<Job>>>,
    worker: Mutex<Option<thread::JoinHandle<()>>>,
    stopped: Arc<AtomicBool>,
}

impl Readahead {
    pub(super) fn new() -> Self {
        let (sender, receiver) = mpsc::sync_channel::<Job>(8);
        let stopped = Arc::new(AtomicBool::new(false));
        let stop = stopped.clone();
        let worker = thread::Builder::new()
            .name("argosfs-readahead".into())
            .spawn(move || {
                while let Ok(job) = receiver.recv() {
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    job();
                }
            })
            .ok();
        Self {
            streams: Mutex::new(Streams::default()),
            sender: Mutex::new(worker.as_ref().map(|_| sender)),
            worker: Mutex::new(worker),
            stopped,
        }
    }

    pub(super) fn schedule(
        &self,
        id: u64,
        offset: u64,
        len: usize,
        block: u64,
        job: impl FnOnce(u64, u64) + Send + 'static,
    ) {
        let Some((start, length)) = self.streams.lock().observe(id, offset, len as u64, block)
        else {
            return;
        };
        if let Some(sender) = self.sender.lock().as_ref() {
            let _ = sender.try_send(Box::new(move || job(start, length)));
        }
    }

    pub(super) fn shutdown(&self) {
        self.stopped.store(true, Ordering::Relaxed);
        self.sender.lock().take();
        if let Some(worker) = self.worker.lock().take() {
            let _ = worker.join();
        }
    }
}

impl Drop for Readahead {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sequential_only_and_no_overlapping_readahead() {
        let mut streams = Streams::default();
        assert_eq!(streams.observe(1, 0, 4096, 4096), None);
        assert_eq!(streams.observe(1, 4096, 4096, 4096), Some((8192, 16384)));
        assert_eq!(streams.observe(1, 8192, 4096, 4096), Some((24576, 4096)));
        assert_eq!(streams.observe(1, 0, 4096, 4096), None);
        assert_eq!(streams.observe(2, 4096, 4096, 4096), None);
        assert_eq!(streams.observe(2, 8192, 0, 4096), None);
    }
}
