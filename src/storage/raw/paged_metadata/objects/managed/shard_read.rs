//! Bounded process-wide shard read workers. Jobs own the backend lease and
//! request metadata, so worker lifetimes never depend on a graph borrow.
use super::super::super::block_tree::ptr::BlockDigestAlg;
use crate::backend::StorageBackend;
use std::sync::{
    mpsc::{self, Receiver, Sender, SyncSender},
    Arc, Mutex, OnceLock,
};

type Completion = (usize, Option<Vec<u8>>);

/// Enough workers to keep a normal 5+5/6+5 stripe fully read-parallel while
/// still bounding process-wide worker count on small hosts.
const READ_WORKERS: usize = 32;

pub(super) fn read_payload(
    backend: &dyn StorageBackend,
    disk: &crate::backend::DeviceId,
    offset: u64,
    size: usize,
    alg: BlockDigestAlg,
    digest: [u8; 32],
    retries: usize,
) -> Option<Vec<u8>> {
    let mut data = vec![0; size];
    // A transient USB/controller error is common enough that retrying the
    // read is cheaper than treating the shard as damaged and rewriting it.
    for attempt in 0..=retries {
        if attempt > 0 {
            data.fill(0);
        }
        if backend.read_shard_at(disk, offset, &mut data).is_ok() && alg.digest(&data) == digest {
            return Some(data);
        }
    }
    None
}

pub(super) struct Job {
    pub backend: Arc<dyn StorageBackend>,
    pub disk: String,
    pub offset: u64,
    pub size: usize,
    pub alg: BlockDigestAlg,
    pub digest: [u8; 32],
    pub retries: usize,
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
            self.alg,
            self.digest,
            self.retries,
        );
        // Release the worker's backend lease before notifying the caller.
        drop(self.backend);
        let _ = self.reply.send((self.index, payload));
    }
}

pub(super) struct BatchItem {
    pub block: usize,
    pub slot: usize,
    pub offset: usize,
    pub size: usize,
    pub alg: BlockDigestAlg,
    pub digest: [u8; 32],
}

pub(super) type BatchCompletion = Vec<(usize, usize, Option<Vec<u8>>)>;

/// One coalesced contiguous span read from a single member.
pub(super) struct BatchJob {
    pub backend: Arc<dyn StorageBackend>,
    pub disk: String,
    pub offset: u64,
    pub length: usize,
    pub retries: usize,
    pub items: Vec<BatchItem>,
    pub reply: Sender<BatchCompletion>,
}

impl BatchJob {
    fn run(self) {
        let mut buffer = vec![0u8; self.length];
        let mut read_ok = false;
        for attempt in 0..=self.retries {
            if attempt > 0 {
                buffer.fill(0);
            }
            if self
                .backend
                .read_shard_at(&self.disk, self.offset, &mut buffer)
                .is_ok()
            {
                read_ok = true;
                break;
            }
        }
        let results = self
            .items
            .into_iter()
            .map(|item| {
                let payload = read_ok
                    .then(|| {
                        let end = item.offset.checked_add(item.size)?;
                        let bytes = buffer.get(item.offset..end)?;
                        (item.alg.digest(bytes) == item.digest).then(|| bytes.to_vec())
                    })
                    .flatten();
                (item.block, item.slot, payload)
            })
            .collect();
        // Release the worker's backend lease before notifying the caller.
        drop(self.backend);
        let _ = self.reply.send(results);
    }
}

enum ReadJob {
    Single(Job),
    Batch(BatchJob),
}

pub(super) struct Pool {
    sender: SyncSender<ReadJob>,
}

fn worker(receiver: Arc<Mutex<Receiver<ReadJob>>>) {
    loop {
        let job = {
            let receiver = receiver.lock().unwrap_or_else(|err| err.into_inner());
            receiver.recv()
        };
        match job {
            Ok(ReadJob::Single(job)) => job.run(),
            Ok(ReadJob::Batch(job)) => job.run(),
            Err(_) => break,
        }
    }
}

impl Pool {
    fn new() -> Self {
        // Bound the process-wide thread count independently of FUSE worker
        // count, object count and storage geometry. The queue is bounded too.
        let (sender, receiver) = mpsc::sync_channel(READ_WORKERS * 2);
        let receiver = Arc::new(Mutex::new(receiver));
        for index in 0..READ_WORKERS {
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
        if let Err(err) = self.sender.send(ReadJob::Single(job)) {
            if let ReadJob::Single(job) = err.0 {
                job.run();
            }
        }
    }

    pub(super) fn submit_batch(&self, job: BatchJob) {
        if let Err(err) = self.sender.send(ReadJob::Batch(job)) {
            if let ReadJob::Batch(job) = err.0 {
                job.run();
            }
        }
    }
}

pub(super) fn pool() -> &'static Pool {
    static POOL: OnceLock<Pool> = OnceLock::new();
    POOL.get_or_init(Pool::new)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{BackendCapabilities, BackendDeviceInfo, DeviceId, FileBlockBackend};
    use crate::types::{BackendKind, DiskStatus};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    struct CountingBackend {
        inner: Arc<dyn StorageBackend>,
        active: AtomicUsize,
        max_active: AtomicUsize,
    }

    impl CountingBackend {
        fn new(inner: Arc<dyn StorageBackend>) -> Self {
            Self {
                inner,
                active: AtomicUsize::new(0),
                max_active: AtomicUsize::new(0),
            }
        }
    }

    impl StorageBackend for CountingBackend {
        fn backend_kind(&self) -> BackendKind {
            self.inner.backend_kind()
        }
        fn list_devices(&self) -> crate::Result<Vec<BackendDeviceInfo>> {
            self.inner.list_devices()
        }
        fn read_at(&self, id: &DeviceId, offset: u64, buf: &mut [u8]) -> crate::Result<()> {
            self.inner.read_at(id, offset, buf)
        }
        fn read_shard_at(&self, id: &DeviceId, offset: u64, buf: &mut [u8]) -> crate::Result<()> {
            let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_active.fetch_max(active, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(50));
            let result = self.inner.read_shard_at(id, offset, buf);
            self.active.fetch_sub(1, Ordering::SeqCst);
            result
        }
        fn write_at(&self, id: &DeviceId, offset: u64, data: &[u8]) -> crate::Result<()> {
            self.inner.write_at(id, offset, data)
        }
        fn flush_device(&self, id: &DeviceId) -> crate::Result<()> {
            self.inner.flush_device(id)
        }
        fn flush_all(&self) -> crate::Result<()> {
            self.inner.flush_all()
        }
        fn drop_cache(&self, id: &DeviceId, offset: u64, length: u64) -> crate::Result<()> {
            self.inner.drop_cache(id, offset, length)
        }
        fn capacity(&self, id: &DeviceId) -> crate::Result<u64> {
            self.inner.capacity(id)
        }
        fn device_status(&self, id: &DeviceId) -> crate::Result<DiskStatus> {
            self.inner.device_status(id)
        }
        fn capabilities(&self) -> BackendCapabilities {
            self.inner.capabilities()
        }
    }

    #[test]
    fn batch_job_reads_coalesced_span_and_verifies_items() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("member.img");
        std::fs::File::create(&path)
            .unwrap()
            .set_len(1024 * 1024)
            .unwrap();
        let inner = Arc::new(FileBlockBackend::open_loop(&[path], true).unwrap());
        let data = vec![0x5a_u8; 8192];
        let disk = "disk-0000".to_string();
        inner.write_at(&disk, 4096, &data).unwrap();
        let digest_a = crate::util::digest(&data[..4096]);
        let digest_b = crate::util::digest(&data[4096..]);
        let pool = Pool::new();
        let (tx, rx) = mpsc::channel();
        pool.submit_batch(BatchJob {
            backend: inner.clone(),
            disk,
            offset: 4096,
            length: 8192,
            retries: 0,
            items: vec![
                BatchItem {
                    block: 0,
                    slot: 0,
                    offset: 0,
                    size: 4096,
                    alg: BlockDigestAlg::Blake3,
                    digest: digest_a,
                },
                BatchItem {
                    block: 1,
                    slot: 0,
                    offset: 4096,
                    size: 4096,
                    alg: BlockDigestAlg::Blake3,
                    digest: digest_b,
                },
                BatchItem {
                    block: 2,
                    slot: 0,
                    offset: 0,
                    size: 4096,
                    alg: BlockDigestAlg::Blake3,
                    digest: [0xff; 32],
                },
            ],
            reply: tx,
        });
        let mut results = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        results.sort_by_key(|(block, slot, _)| (*block, *slot));
        assert_eq!(results.len(), 3);
        assert_eq!(results[0].2.as_deref(), Some(&data[..4096]));
        assert_eq!(results[1].2.as_deref(), Some(&data[4096..]));
        assert!(results[2].2.is_none());
    }

    #[test]
    fn one_stripe_is_read_concurrently() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("member.img");
        std::fs::File::create(&path)
            .unwrap()
            .set_len(1024 * 1024)
            .unwrap();
        let inner = Arc::new(FileBlockBackend::open_loop(&[path], true).unwrap());
        let data = vec![0xabu8; 4096];
        let digest = crate::util::digest(&data);
        let disk = "disk-0000".to_string();
        for index in 0..11usize {
            inner.write_at(&disk, (index * 4096) as u64, &data).unwrap();
        }
        let backend = Arc::new(CountingBackend::new(inner));
        let pool = Pool::new();
        let (tx, rx) = mpsc::channel();
        for index in 0..11usize {
            pool.submit(Job {
                backend: backend.clone(),
                disk: disk.clone(),
                offset: (index * 4096) as u64,
                size: data.len(),
                alg: BlockDigestAlg::Blake3,
                digest,
                retries: 0,
                index,
                reply: tx.clone(),
            });
        }
        drop(tx);
        let mut results = Vec::new();
        for _ in 0..11 {
            results.push(rx.recv_timeout(Duration::from_secs(5)).unwrap());
        }
        assert!(results.iter().all(|(_, payload)| payload.is_some()));
        assert!(
            backend.max_active.load(Ordering::SeqCst) >= 11,
            "stripe reads were serialized: max concurrency {}",
            backend.max_active.load(Ordering::SeqCst)
        );
    }
}
