//! Bounded process-wide shard read workers. Jobs own the backend lease and
//! request metadata, so worker lifetimes never depend on a graph borrow.
use super::ContentDigest;
use crate::backend::StorageBackend;
use std::sync::{
    mpsc::{self, Receiver, Sender, SyncSender},
    Arc, Mutex, OnceLock,
};

type Completion = (usize, Option<Vec<u8>>);

pub(super) fn read_payload(
    backend: &dyn StorageBackend,
    disk: &crate::backend::DeviceId,
    offset: u64,
    size: usize,
    digest: &str,
) -> Option<Vec<u8>> {
    let mut data = vec![0; size];
    backend.read_shard_at(disk, offset, &mut data).ok()?;
    ContentDigest::matches(&data, digest).then_some(data)
}

pub(super) struct Job {
    pub backend: Arc<dyn StorageBackend>,
    pub disk: String,
    pub offset: u64,
    pub size: usize,
    pub digest: String,
    pub index: usize,
    pub reply: Sender<Completion>,
}

impl Job {
    fn run(self) {
        let payload = read_payload(
            &*self.backend,
            &self.disk,
            self.offset,
            self.size,
            &self.digest,
        );
        // Release the worker's backend lease before notifying the caller.
        drop(self.backend);
        let _ = self.reply.send((self.index, payload));
    }
}

pub(super) struct Pool {
    sender: SyncSender<Job>,
}

fn worker(receiver: Arc<Mutex<Receiver<Job>>>) {
    loop {
        let job = {
            let receiver = receiver.lock().unwrap_or_else(|err| err.into_inner());
            receiver.recv()
        };
        match job {
            Ok(job) => job.run(),
            Err(_) => break,
        }
    }
}

impl Pool {
    fn new() -> Self {
        // Bound the process-wide thread count independently of FUSE worker
        // count, object count and storage geometry. The queue is bounded too.
        let (sender, receiver) = mpsc::sync_channel(32);
        let receiver = Arc::new(Mutex::new(receiver));
        for index in 0..8 {
            let receiver = receiver.clone();
            // On thread creation failure, use the workers that did start.
            // If none did, the disconnected queue falls back to inline I/O.
            let _ = std::thread::Builder::new()
                .name(format!("argosfs-shard-read-{index}"))
                .spawn(move || worker(receiver));
        }
        Self { sender }
    }

    pub(super) fn submit(&self, job: Job) {
        if let Err(err) = self.sender.send(job) {
            err.0.run();
        }
    }
}

pub(super) fn pool() -> &'static Pool {
    static POOL: OnceLock<Pool> = OnceLock::new();
    POOL.get_or_init(Pool::new)
}
