//! Bounded group commit for independent inodes and adjacent writes. Callers
//! receive their replies only after the certified outcome is known.
use super::*;
use std::{
    collections::{BTreeSet, VecDeque},
    sync::mpsc::{self, Receiver, SyncSender},
    thread::{self, JoinHandle},
};
// One group shares one allocation and publication pass, so it should cover a
// useful slice of a streaming write rather than a few FUSE requests. The byte
// ceiling keeps a single group bounded for a memory-constrained device.
const MAX_GROUP: usize = ManagedFilesystem::MAX_COMPOUND_WRITES;
const MAX_BYTES: usize = ManagedFilesystem::MAX_COMPOUND_WRITE_BYTES;
/// Group at least this much before waiting for more requests. Only a writer
/// already streaming large blocks benefits from sharing an allocation pass.
const RENDEZVOUS_MIN_BYTES: usize = 1024 * 1024;
/// Gap tolerated between two requests in one group. Bounds the latency a
/// single small write can inherit from a neighbouring heavier stream.
const GROUP_WINDOW: Duration = Duration::from_micros(500);
type Outcome = std::result::Result<usize, Errno>;
struct Job {
    ino: INodeNo,
    fh: FileHandle,
    offset: u64,
    data: Vec<u8>,
    reply: Box<dyn FnOnce(Outcome) + Send>,
}
pub(super) struct Queue {
    sender: Option<SyncSender<Job>>,
    worker: Option<JoinHandle<()>>,
}
impl Queue {
    pub(super) fn start(state: Arc<RwLock<State>>) -> Result<Self> {
        let (sender, receiver) = mpsc::sync_channel::<Job>(256);
        let worker = thread::Builder::new()
            .name("argosfs-write-group".into())
            .spawn(move || run(state, receiver))?;
        Ok(Self {
            sender: Some(sender),
            worker: Some(worker),
        })
    }
    pub(super) fn submit(
        &self,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        data: Vec<u8>,
        reply: impl FnOnce(Outcome) + Send + 'static,
    ) {
        if data.len() > 1024 * 1024 {
            reply(Err(Errno::EFBIG));
            return;
        }
        let Some(sender) = &self.sender else {
            reply(Err(Errno::EIO));
            return;
        };
        if let Err(error) = sender.send(Job {
            ino,
            fh,
            offset,
            data,
            reply: Box::new(reply),
        }) {
            (error.0.reply)(Err(Errno::EIO));
        }
    }

    pub(super) fn shutdown(&mut self) {
        self.sender.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}
impl Drop for Queue {
    fn drop(&mut self) {
        self.shutdown();
    }
}
fn run(state: Arc<RwLock<State>>, receiver: Receiver<Job>) {
    let mut backlog = VecDeque::new();
    loop {
        let first = match backlog.pop_front() {
            Some(job) => job,
            None => match receiver.recv() {
                Ok(job) => job,
                Err(_) => break,
            },
        };
        let mut group = vec![first];
        let mut bytes = group[0].data.len();
        let mut inodes = BTreeSet::from([group[0].ino.0]);
        // A group that keeps receiving work keeps its window. A fixed deadline
        // from the first request caps every group at whatever the queue held in
        // half a millisecond, which for a sequential writer is a few blocks no
        // matter how fast it is. The window is the gap tolerance between two
        // arrivals, and MAX_GROUP/MAX_BYTES bound the group itself.
        let mut deadline = std::time::Instant::now() + GROUP_WINDOW;
        while group.len() < MAX_GROUP {
            let job = match backlog.pop_front() {
                Some(job) => job,
                None => {
                    // Wait for the next request only while the current group
                    // is worth growing. Streaming writers issue large blocks
                    // back to back, and `try_recv` misses the next one often
                    // enough to leave every group at a handful of blocks,
                    // which multiplies the per-group allocation and hashing
                    // passes. Small writes gain nothing from waiting, so a
                    // create followed by a short write does not pay a
                    // rendezvous delay for a group it cannot use.
                    let worth_waiting = bytes >= RENDEZVOUS_MIN_BYTES;
                    let received = if worth_waiting {
                        receiver
                            .recv_timeout(
                                deadline.saturating_duration_since(std::time::Instant::now()),
                            )
                            .ok()
                    } else {
                        receiver.try_recv().ok()
                    };
                    let Some(job) = received else {
                        break;
                    };
                    job
                }
            };
            if bytes + job.data.len() > MAX_BYTES || !compatible(&group, &inodes, &job) {
                backlog.push_front(job);
                break;
            }
            inodes.insert(job.ino.0);
            bytes += job.data.len();
            group.push(job);
            deadline = std::time::Instant::now() + GROUP_WINDOW;
        }
        execute(&mut state.write(), group);
    }
}
fn compatible(group: &[Job], inodes: &BTreeSet<u64>, next: &Job) -> bool {
    // A group is either independent inodes or one contiguous run on one
    // handle. Never cross an intervening request or reorder overlapping writes.
    if inodes.len() == 1 && next.ino == group[0].ino {
        let last = group.last().unwrap();
        return next.fh == last.fh
            && !next.data.is_empty()
            && !last.data.is_empty()
            && last.offset.checked_add(last.data.len() as u64) == Some(next.offset);
    }
    inodes.len() == group.len() && !inodes.contains(&next.ino.0)
}

// The kernel has already chosen the offset of every buffered write in
// writeback mode, including page fills through an O_APPEND descriptor.
fn append_at_eof(kernel_writeback: bool, flags: i32) -> bool {
    !kernel_writeback && flags & libc::O_APPEND != 0
}

fn offset(state: &State, job: &Job) -> std::result::Result<u64, Errno> {
    if state.shutting_down {
        return Err(Errno::EIO);
    }
    let handle = state
        .get(job.ino, job.fh, false)
        .filter(|h| h.flags & libc::O_ACCMODE != libc::O_RDONLY)
        .ok_or(Errno::EBADF)?;
    if append_at_eof(state.kernel_writeback, handle.flags) {
        Ok(state.stat(job.ino.0).map_err(|e| errno(&e))?.size)
    } else {
        Ok(job.offset)
    }
}
fn sync_if_requested(state: &mut State, ino: INodeNo, fh: FileHandle) -> Result<()> {
    if state
        .get(ino, fh, false)
        .is_some_and(|h| h.flags & libc::O_DSYNC != 0 || h.flags & libc::O_SYNC != 0)
    {
        state.sync_request()?;
    }
    Ok(())
}
fn individual(state: &mut State, job: Job, offset: u64) {
    let result = state
        .fs
        .write_at(&state.view, job.ino.0, offset, &job.data, &state.layout)
        .and_then(|n| {
            sync_if_requested(state, job.ino, job.fh)?;
            Ok(n)
        });
    state.record_write(result.is_ok(), 1);
    if result.is_ok() {
        state.maintenance();
    }
    (job.reply)(result.map_err(|e| errno(&e)));
}
fn retryable(error: &ArgosError) -> bool {
    matches!(
        error,
        ArgosError::QuotaExceeded { .. }
            | ArgosError::DiskFull { .. }
            | ArgosError::Invalid(_)
            | ArgosError::FileTooLarge(_)
            | ArgosError::PermissionDenied(_)
            | ArgosError::NotFound(_)
            | ArgosError::IsDirectory(_)
    )
}

fn execute_contiguous(state: &mut State, group: Vec<Job>) {
    // O_APPEND in write-through mode resolves EOF separately for every job.
    // The kernel's writeback offsets are authoritative and can be combined.
    if state
        .get(group[0].ino, group[0].fh, false)
        .is_some_and(|h| append_at_eof(state.kernel_writeback, h.flags))
    {
        for job in group {
            match offset(state, &job) {
                Ok(at) => individual(state, job, at),
                Err(err) => (job.reply)(Err(err)),
            }
        }
        return;
    }
    let start = match offset(state, &group[0]) {
        Ok(at) => at,
        Err(err) => {
            for job in group {
                (job.reply)(Err(err));
            }
            return;
        }
    };
    let lengths = group.iter().map(|job| job.data.len()).collect::<Vec<_>>();
    let mut group = group;
    let extra = lengths.iter().skip(1).sum::<usize>();
    let mut data = std::mem::take(&mut group[0].data);
    data.reserve(extra);
    for job in &mut group[1..] {
        data.append(&mut job.data);
    }
    let before = state.fs.txid();
    let result = state
        .fs
        .write_at(&state.view, group[0].ino.0, start, &data, &state.layout)
        .and_then(|n| {
            sync_if_requested(state, group[0].ino, group[0].fh)?;
            Ok(n)
        });
    state.record_write(result.is_ok(), group.len());
    match result {
        Ok(_) => {
            state.maintenance();
            for (job, len) in group.into_iter().zip(lengths) {
                (job.reply)(Ok(len));
            }
        }
        Err(error)
            if !state.fs.configuration_fenced()
                && state.fs.txid() == before
                && retryable(&error) =>
        {
            // Preserve partial success at a quota or capacity boundary. The
            // failed combined edit did not publish any of its data. The
            // merged buffer owns the bytes, so split them back per request.
            let mut cursor = 0;
            for (job, len) in group.iter_mut().zip(&lengths) {
                job.data = data[cursor..cursor + len].to_vec();
                cursor += len;
            }
            drop(data);
            for job in group {
                match offset(state, &job) {
                    Ok(at) => individual(state, job, at),
                    Err(err) => (job.reply)(Err(err)),
                }
            }
        }
        Err(error) => {
            for job in group {
                (job.reply)(Err(errno(&error)));
            }
        }
    }
}

fn execute(state: &mut State, group: Vec<Job>) {
    if let Err(err) = state.metadata_headroom() {
        for job in group {
            (job.reply)(Err(errno(&err)));
        }
        return;
    }
    if group.len() > 1 && group[0].ino == group[1].ino {
        execute_contiguous(state, group);
        return;
    }
    let mut valid = Vec::new();
    for job in group {
        match offset(state, &job) {
            Ok(offset) => valid.push((job, offset)),
            Err(err) => {
                (job.reply)(Err(err));
            }
        }
    }
    if valid.is_empty() {
        return;
    }
    if valid.len() == 1 {
        let (job, offset) = valid.pop().unwrap();
        individual(state, job, offset);
        return;
    }
    let writes = valid
        .iter()
        .map(|(job, offset)| (job.ino.0, *offset, job.data.as_slice()))
        .collect::<Vec<_>>();
    let before = state.fs.txid();
    let result = state
        .fs
        .write_many(&state.view, &writes, &state.layout)
        .and_then(|()| {
            for (job, _) in &valid {
                sync_if_requested(state, job.ino, job.fh)?;
            }
            Ok(())
        });
    state.record_write(result.is_ok(), valid.len());
    match result {
        Ok(()) => {
            state.maintenance();
            for (job, _) in valid {
                (job.reply)(Ok(job.data.len()));
            }
        }
        Err(error)
            if !state.fs.configuration_fenced()
                && state.fs.txid() == before
                && retryable(&error) =>
        {
            // Pre-publication semantic errors must not reject unrelated
            // writes. Never replay a failed/ambiguous durability barrier.
            for (job, offset) in valid {
                individual(state, job, offset);
            }
        }
        Err(error) => {
            for (job, _) in valid {
                (job.reply)(Err(errno(&error)));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contiguous_write_group_publishes_once_and_preserves_bytes() {
        use crate::types::BackendKind;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("group.img");
        std::fs::File::create(&path)
            .unwrap()
            .set_len(96 * 1024 * 1024)
            .unwrap();
        let mut pool =
            ManagedPool::format(BackendKind::LoopBlock, &[path], 1, 0, "write-group").unwrap();
        let ino = pool
            .fs
            .create("live", 1, b"file", NamespaceKind::File, 0o600, 0, 0)
            .unwrap();
        let layout = pool.layout.clone();
        let mount = ManagedWritable::new_pool(pool, "live".into(), layout).unwrap();
        let mut state = mount.state.write();
        let fh = state.handle(ino, libc::O_RDWR, false).unwrap();
        let (send, recv) = mpsc::channel();
        let (send2, recv2) = mpsc::channel();
        let jobs = vec![
            Job {
                ino: INodeNo(ino),
                fh,
                offset: 4093,
                data: vec![0x31; 513],
                reply: Box::new(move |r| send.send(r).unwrap()),
            },
            Job {
                ino: INodeNo(ino),
                fh,
                offset: 4606,
                data: vec![0x72; 4097],
                reply: Box::new(move |r| send2.send(r).unwrap()),
            },
        ];
        assert!(compatible(&jobs[..1], &BTreeSet::from([ino]), &jobs[1]));
        let txid = state.fs.txid();
        execute(&mut state, jobs);
        assert_eq!(recv.recv().unwrap().unwrap(), 513);
        assert_eq!(recv2.recv().unwrap().unwrap(), 4097);
        assert_eq!(state.fs.txid(), txid + 1);
        assert_eq!(state.counters.lock().grouped_writes, 2);
        let expected = [vec![0; 4093], vec![0x31; 513], vec![0x72; 4097]].concat();
        assert_eq!(
            state.fs.read_at("live", ino, 0, expected.len()).unwrap(),
            expected
        );
        state.fs.audit().unwrap();
    }

    #[test]
    fn readonly_close_survives_partial_metadata_commit_and_member_eio() {
        use crate::storage::raw::paged_metadata::tests::FaultBackend;
        use crate::types::BackendKind;
        let dir = tempfile::tempdir().unwrap();
        let paths = (0..3)
            .map(|i| {
                let path = dir.path().join(format!("disk-{i}.img"));
                std::fs::File::create(&path)
                    .unwrap()
                    .set_len(96 * 1024 * 1024)
                    .unwrap();
                path
            })
            .collect::<Vec<_>>();
        let mut pool =
            ManagedPool::format(BackendKind::LoopBlock, &paths, 2, 1, "flush-eio").unwrap();
        let ino = pool
            .fs
            .create("live", 1, b"existing", NamespaceKind::File, 0o600, 0, 0)
            .unwrap();
        pool.fs
            .write_at("live", ino, 0, b"original", &pool.layout)
            .unwrap();
        drop(pool);
        let injected = Arc::new(std::sync::OnceLock::new());
        let slot = injected.clone();
        let pool =
            ManagedPool::open_with_backend(BackendKind::LoopBlock, &paths, false, move |inner| {
                let faults = Arc::new(FaultBackend::new(inner));
                assert!(slot.set(faults.clone()).is_ok());
                faults
            })
            .unwrap();
        let layout = pool.layout.clone();
        let mount = ManagedWritable::new_pool(pool, "live".into(), layout).unwrap();
        let mut state = mount.state.write();
        state.fs.set_deferred_metadata(false).unwrap();
        let root_base = match &state.fs {
            MountedFilesystem::Pool(pool) => pool.metadata_arenas()[0].offset,
            _ => 0,
        };
        let faults = injected.get().unwrap();
        // Make a partial metadata commit (root write fails on disk-0002) so
        // disk-0002 is stale, then put disk-0002 into EIO.
        faults.set_root_failure_at("disk-0002", root_base, true);
        let failed = state
            .fs
            .create("live", 1, b"failed-write", NamespaceKind::File, 0o600, 0, 0)
            .unwrap();
        faults.set_root_failure_at("disk-0002", root_base, false);
        faults.set_errno_offline("disk-0002", true);
        let writer = state.handle(failed, libc::O_RDWR, false).unwrap();
        let reader = state.handle(ino, libc::O_RDONLY, false).unwrap();
        let layout = state.layout.clone();
        assert!(state
            .fs
            .write_at("live", failed, 0, b"rejected", &layout)
            .is_err());
        assert!(state.flush_handle(INodeNo(failed), writer).is_err());
        assert_eq!(state.fs.read_at("live", ino, 0, 8).unwrap(), b"original");
        state.flush_handle(INodeNo(ino), reader).unwrap();
        faults.set_errno_offline("disk-0002", false);
        drop(state);
        drop(mount);
        drop(injected);
        let pool = ManagedPool::open(BackendKind::LoopBlock, &paths, false).unwrap();
        pool.fs.audit().unwrap();
    }

    #[test]
    fn append_uses_kernel_offset_only_in_writeback_mode() {
        assert!(append_at_eof(false, libc::O_WRONLY | libc::O_APPEND));
        assert!(!append_at_eof(true, libc::O_WRONLY | libc::O_APPEND));
        assert!(!append_at_eof(false, libc::O_RDWR));
        assert!(!append_at_eof(true, libc::O_RDWR));
    }
}
