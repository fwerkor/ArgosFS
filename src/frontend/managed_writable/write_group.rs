//! Bounded cross-inode group commit for concurrent FUSE writes. Callers
//! receive their replies only after the certified outcome is known.
use super::*;
use std::{
    collections::{BTreeSet, VecDeque},
    sync::mpsc::{self, Receiver, SyncSender},
    thread::{self, JoinHandle},
};
const MAX_GROUP: usize = 8;
const MAX_BYTES: usize = 4 * 1024 * 1024;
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
        data: &[u8],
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
            data: data.to_vec(),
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
        let deadline = std::time::Instant::now() + Duration::from_micros(500);
        while group.len() < MAX_GROUP {
            let job = match backlog.pop_front() {
                Some(job) => job,
                None => match receiver
                    .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
                {
                    Ok(job) => job,
                    Err(_) => break,
                },
            };
            if bytes + job.data.len() > MAX_BYTES || !inodes.insert(job.ino.0) {
                backlog.push_front(job);
                break;
            }
            bytes += job.data.len();
            group.push(job);
        }
        execute(&mut state.write(), group);
    }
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
fn individual(state: &mut State, job: Job, offset: u64) {
    let result = state
        .fs
        .write_at(&state.view, job.ino.0, offset, &job.data, &state.layout);
    if result.is_ok() {
        state.write_transactions = state.write_transactions.saturating_add(1);
        state.maintenance();
    }
    (job.reply)(result.map_err(|e| errno(&e)));
}
fn execute(state: &mut State, group: Vec<Job>) {
    if let Err(err) = state.metadata_headroom() {
        for job in group {
            (job.reply)(Err(errno(&err)));
        }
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
    let result = state.fs.write_many(&state.view, &writes, &state.layout);
    match result {
        Ok(()) => {
            state.write_transactions = state.write_transactions.saturating_add(1);
            state.grouped_writes = state.grouped_writes.saturating_add(valid.len() as u64);
            state.maintenance();
            for (job, _) in valid {
                (job.reply)(Ok(job.data.len()));
            }
        }
        Err(error)
            if !state.fs.configuration_fenced()
                && state.fs.txid() == before
                && matches!(
                    error,
                    ArgosError::QuotaExceeded { .. }
                        | ArgosError::DiskFull { .. }
                        | ArgosError::Invalid(_)
                        | ArgosError::FileTooLarge(_)
                        | ArgosError::PermissionDenied(_)
                        | ArgosError::NotFound(_)
                        | ArgosError::IsDirectory(_)
                ) =>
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
    fn append_uses_kernel_offset_only_in_writeback_mode() {
        assert!(append_at_eof(false, libc::O_WRONLY | libc::O_APPEND));
        assert!(!append_at_eof(true, libc::O_WRONLY | libc::O_APPEND));
        assert!(!append_at_eof(false, libc::O_RDWR));
        assert!(!append_at_eof(true, libc::O_RDWR));
    }
}
