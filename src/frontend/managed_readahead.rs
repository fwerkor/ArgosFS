//! Bounded, asynchronous read-ahead for sequential FUSE streams.
//!
//! A small worker pool reads several chunks ahead of the current FUSE read
//! into the volatile prefetched cache. Out-of-order FUSE completions advance
//! the same stream instead of resetting it, and disjoint chunks are scheduled
//! only once.
use parking_lot::Mutex;
use std::collections::BTreeMap;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Arc,
};
use std::thread;

type Job = Box<dyn Fn() + Send + Sync + 'static>;
const MAX_STREAMS: usize = 4096;
const WORKERS: usize = 8;
const CHUNK_BLOCKS: u64 = 64;
const LOOKAHEAD_CHUNKS: u64 = 8;
const MAX_QUEUE: usize = 64;

#[derive(Default)]
struct Stream {
    max_end: u64,
    scheduled_end: u64,
    forward_streak: u32,
}

#[derive(Default)]
struct Streams(BTreeMap<u64, Stream>);

impl Streams {
    fn observe(
        &mut self,
        id: u64,
        offset: u64,
        len: u64,
        block: u64,
        chunk_blocks: u64,
        lookahead_chunks: u64,
    ) -> Vec<(u64, u64)> {
        if len == 0 || block == 0 {
            return Vec::new();
        }
        let Some(end) = offset.checked_add(len) else {
            return Vec::new();
        };
        let Some(chunk) = block.checked_mul(chunk_blocks.max(1)) else {
            return Vec::new();
        };
        if chunk == 0 {
            return Vec::new();
        }
        let Some(lookahead) = chunk.checked_mul(lookahead_chunks.max(1)) else {
            return Vec::new();
        };
        if self.0.len() >= MAX_STREAMS && !self.0.contains_key(&id) {
            self.0.clear();
        }
        let Some(previous) = self.0.get_mut(&id) else {
            self.0.insert(
                id,
                Stream {
                    max_end: end,
                    scheduled_end: end,
                    forward_streak: 1,
                },
            );
            return Vec::new();
        };
        // FUSE read-ahead requests can complete a request or two out of order.
        // Ignore ranges already covered by the high-water mark instead of
        // treating every short reorder as a new random stream.
        let backtrack = block
            .saturating_mul(chunk_blocks)
            .saturating_mul(lookahead_chunks.max(1));
        if offset > previous.max_end.saturating_add(backtrack)
            || (end <= previous.max_end && offset.saturating_add(backtrack) < previous.max_end)
        {
            previous.max_end = end;
            previous.scheduled_end = end;
            previous.forward_streak = 0;
            return Vec::new();
        }
        if end <= previous.max_end {
            return Vec::new();
        }
        if offset > previous.max_end {
            // A forward jump over unseen bytes advances the high-water mark
            // but is not yet evidence of a contiguous sequential stream.
            previous.max_end = end;
            previous.forward_streak = 0;
            return Vec::new();
        }
        previous.max_end = end;
        previous.forward_streak = previous.forward_streak.saturating_add(1);
        if previous.forward_streak < 2 {
            return Vec::new();
        }
        let Some(aligned) = end
            .checked_add(block - 1)
            .map(|value| value / block * block)
        else {
            return Vec::new();
        };
        if previous.scheduled_end < aligned {
            previous.scheduled_end = aligned;
        }
        let Some(target) = aligned.checked_add(lookahead) else {
            return Vec::new();
        };
        let mut jobs = Vec::new();
        while previous.scheduled_end < target && jobs.len() < MAX_QUEUE {
            let start = previous.scheduled_end;
            let Some(stop) = start.checked_add(chunk) else {
                break;
            };
            if stop <= start {
                break;
            }
            jobs.push((start, chunk));
            previous.scheduled_end = stop;
        }
        jobs
    }
}

pub(super) struct Readahead {
    streams: Mutex<Streams>,
    sender: Mutex<Option<mpsc::SyncSender<Job>>>,
    workers: Mutex<Vec<thread::JoinHandle<()>>>,
    stopped: Arc<AtomicBool>,
    chunk_blocks: u64,
    lookahead_chunks: u64,
}

impl Readahead {
    pub(super) fn new() -> Self {
        let stopped = Arc::new(AtomicBool::new(false));
        let (sender, receiver) = mpsc::sync_channel::<Job>(MAX_QUEUE);
        let receiver = Arc::new(Mutex::new(receiver));
        let mut handles = Vec::new();
        for index in 0..WORKERS {
            let receiver = Arc::clone(&receiver);
            let stop = Arc::clone(&stopped);
            if let Ok(handle) = thread::Builder::new()
                .name(format!("argosfs-readahead-{index}"))
                .spawn(move || loop {
                    let job = {
                        let receiver = receiver.lock();
                        receiver.recv()
                    };
                    match job {
                        Ok(job) if !stop.load(Ordering::Relaxed) => job(),
                        Ok(_) | Err(_) => break,
                    }
                })
            {
                handles.push(handle);
            }
        }
        Self {
            streams: Mutex::new(Streams::default()),
            sender: Mutex::new((!handles.is_empty()).then_some(sender)),
            workers: Mutex::new(handles),
            stopped,
            chunk_blocks: CHUNK_BLOCKS,
            lookahead_chunks: LOOKAHEAD_CHUNKS,
        }
    }

    pub(super) fn schedule(
        &self,
        id: u64,
        offset: u64,
        len: usize,
        block: u64,
        job: impl Fn(u64, u64) + Send + Sync + 'static,
    ) {
        let ranges = self.streams.lock().observe(
            id,
            offset,
            len as u64,
            block,
            self.chunk_blocks,
            self.lookahead_chunks,
        );
        if ranges.is_empty() {
            return;
        }
        let job: Arc<dyn Fn(u64, u64) + Send + Sync> = Arc::new(job);
        let Some(sender) = self.sender.lock().as_ref().cloned() else {
            return;
        };
        for (start, length) in ranges {
            if self.stopped.load(Ordering::Relaxed) {
                break;
            }
            let job = Arc::clone(&job);
            let _ = sender.try_send(Box::new(move || job(start, length)));
        }
    }

    pub(super) fn shutdown(&self) {
        self.stopped.store(true, Ordering::Relaxed);
        self.sender.lock().take();
        let handles = std::mem::take(&mut *self.workers.lock());
        for worker in handles {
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
        // First read establishes the stream and schedules nothing.
        assert!(streams.observe(1, 0, 4096, 4096, 4, 2).is_empty());
        // The next contiguous read schedules bounded chunks.
        assert_eq!(
            streams.observe(1, 4096, 4096, 4096, 4, 2),
            vec![(8192, 16384), (24576, 16384)]
        );
        // Out-of-order completions inside the stream do not reschedule or reset it.
        assert!(streams.observe(1, 0, 4096, 4096, 4, 2).is_empty());
        // Consuming one read advances the far end of the look-ahead by one chunk.
        assert_eq!(
            streams.observe(1, 8192, 4096, 4096, 4, 2),
            vec![(40960, 16384)]
        );
        // A far backward jump restarts the stream without scheduling.
        assert!(streams.observe(1, 100_000_000, 4096, 4096, 4, 2).is_empty());
        assert!(streams.observe(1, 100_004_096, 4096, 4096, 4, 2).is_empty());
        assert!(streams.observe(1, 100_008_192, 4096, 4096, 4, 2).len() == 2);
        assert!(streams.observe(2, 4096, 4096, 4096, 4, 2).is_empty());
        assert!(streams.observe(2, 8192, 0, 4096, 4, 2).is_empty());
    }
}
