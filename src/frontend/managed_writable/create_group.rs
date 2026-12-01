//! Coalesce compatible concurrent regular-file creates into one certified
//! namespace transaction. Never acknowledge an uncommitted inode.
use super::*;
use std::{
    sync::mpsc::{self, Receiver, SyncSender},
    thread::{self, JoinHandle},
};
const MAX_GROUP: usize = 32;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Spec {
    pub parent: u64,
    pub mode: u32,
    pub umask: u32,
    pub uid: u32,
    pub gid: u32,
}
type Outcome = std::result::Result<(NamespaceInode, FileHandle), Errno>;
struct Job {
    spec: Spec,
    name: Vec<u8>,
    flags: i32,
    who: Identity,
    reply: Option<Box<dyn FnOnce(Outcome) + Send>>,
}
pub(super) struct Queue {
    sender: Option<SyncSender<Job>>,
    worker: Option<JoinHandle<()>>,
}
impl Queue {
    pub(super) fn start(state: Arc<RwLock<State>>) -> Result<Self> {
        let (sender, receiver) = mpsc::sync_channel(128);
        let worker = thread::Builder::new()
            .name("argosfs-create-group".into())
            .spawn(move || run(state, receiver))?;
        Ok(Self {
            sender: Some(sender),
            worker: Some(worker),
        })
    }
    pub(super) fn submit(
        &self,
        spec: Spec,
        name: &[u8],
        flags: i32,
        who: Identity,
        reply: impl FnOnce(Outcome) + Send + 'static,
    ) {
        let Some(sender) = &self.sender else {
            reply(Err(Errno::EIO));
            return;
        };
        if let Err(error) = sender.send(Job {
            spec,
            name: name.to_vec(),
            flags,
            who,
            reply: Some(Box::new(reply)),
        }) {
            error.0.complete(Err(Errno::EIO));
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
impl Job {
    fn complete(mut self, result: Outcome) {
        if let Some(reply) = self.reply.take() {
            reply(result);
        }
    }
}
fn run(state: Arc<RwLock<State>>, receiver: Receiver<Job>) {
    let mut pending = None;
    loop {
        let first = match pending.take() {
            Some(job) => job,
            None => match receiver.recv() {
                Ok(job) => job,
                Err(_) => break,
            },
        };
        let mut group = vec![first];
        // Deferred publication already amortizes certification across calls.
        // Only strict mounts need a deliberate rendezvous interval.
        let deferred = state.read().fs.deferred_metadata();
        let deadline = std::time::Instant::now() + Duration::from_micros(500);
        while group.len() < MAX_GROUP {
            let received = if deferred {
                receiver.try_recv().ok()
            } else {
                receiver
                    .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
                    .ok()
            };
            let Some(job) = received else {
                break;
            };
            if group
                .iter()
                .any(|j| j.spec.parent == job.spec.parent && j.name == job.name)
            {
                pending = Some(job);
                break;
            }
            group.push(job);
        }
        execute(&mut state.write(), group);
    }
}
fn finish(state: &mut State, job: Job, n: NamespaceInode) {
    let result = (|| {
        let id = n.id;
        job.who.check(&n, open_mask(job.flags))?;
        let h = state.handle(id, job.flags, false)?;
        state.lookup_ref(id);
        Ok((n, h))
    })();
    job.complete(result.map_err(|e| errno(&e)));
}
fn individual(state: &mut State, job: Job) {
    let spec = job.spec;
    let result = state
        .fs
        .create_file_inodes(
            &state.view,
            &[crate::storage::raw::paged_metadata::objects::FileCreate {
                parent: spec.parent,
                name: &job.name,
                mode: spec.mode,
                umask: spec.umask,
                uid: spec.uid,
                gid: spec.gid,
            }],
        )
        .map(|mut nodes| nodes.pop().expect("one created inode"));
    state.record_create(result.is_ok(), 1);
    match result {
        Ok(id) => {
            finish(state, job, id);
            state.maintenance();
        }
        Err(e) => {
            job.complete(Err(errno(&e)));
        }
    }
}
fn execute(state: &mut State, mut group: Vec<Job>) {
    if state.shutting_down || state.fs.configuration_fenced() {
        for job in group {
            job.complete(Err(Errno::EIO));
        }
        return;
    }
    if let Err(err) = state.metadata_headroom() {
        for job in group {
            job.complete(Err(errno(&err)));
        }
        return;
    }
    group.retain_mut(|job| {
        let result = state
            .stat(job.spec.parent)
            .and_then(|n| job.who.create(&n, NamespaceKind::File));
        if let Err(e) = result {
            if let Some(reply) = job.reply.take() {
                reply(Err(errno(&e)));
            }
            false
        } else {
            true
        }
    });
    if group.is_empty() {
        return;
    }
    if group.len() == 1 {
        individual(state, group.pop().unwrap());
        return;
    }
    let requests = group
        .iter()
        .map(
            |job| crate::storage::raw::paged_metadata::objects::FileCreate {
                parent: job.spec.parent,
                name: &job.name,
                mode: job.spec.mode,
                umask: job.spec.umask,
                uid: job.spec.uid,
                gid: job.spec.gid,
            },
        )
        .collect::<Vec<_>>();
    let before = state.fs.txid();
    let result = state.fs.create_file_inodes(&state.view, &requests);
    state.record_create(result.is_ok(), group.len());
    match result {
        Ok(ids) => {
            for (job, id) in group.into_iter().zip(ids) {
                finish(state, job, id);
            }
            state.maintenance();
        }
        Err(e)
            if !state.fs.configuration_fenced()
                && state.fs.txid() == before
                && matches!(
                    e,
                    ArgosError::AlreadyExists(_)
                        | ArgosError::NotFound(_)
                        | ArgosError::Invalid(_)
                        | ArgosError::NotDirectory(_)
                        | ArgosError::PermissionDenied(_)
                        | ArgosError::DiskFull { .. }
                        | ArgosError::QuotaExceeded { .. }
                ) =>
        {
            // An existing name or other semantic failure must not reject
            // unrelated creates. Never replay ambiguous durability errors.
            for job in group {
                individual(state, job);
            }
        }
        Err(e) => {
            for job in group {
                job.complete(Err(errno(&e)));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::BackendKind;
    #[test]
    fn group_create_semantic_error_does_not_reject_unrelated_create() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pool.img");
        std::fs::File::create(&path)
            .unwrap()
            .set_len(96 * 1024 * 1024)
            .unwrap();
        let mut pool =
            ManagedPool::format(BackendKind::LoopBlock, &[path], 1, 0, "create-group").unwrap();
        pool.fs
            .create("live", 1, b"exists", NamespaceKind::File, 0o600, 0, 0)
            .unwrap();
        // The directory must actually belong to the creating identity: with
        // no ACL on it, authorization now follows plain POSIX DAC instead of
        // being skipped.
        let layout = pool.layout.clone();
        pool.fs
            .update_inode(
                "live",
                1,
                InodeUpdate {
                    mode: Some(0o775),
                    owner: Some((1000, 1001)),
                    ..InodeUpdate::default()
                },
                &layout,
            )
            .unwrap();
        let mount = ManagedWritable::new_pool(pool, "live".into(), layout).unwrap();
        let spec = Spec {
            parent: 1,
            mode: 0o666,
            umask: 0o027,
            uid: 1000,
            gid: 1001,
        };
        let mut jobs = Vec::new();
        let mut results = Vec::new();
        for name in [
            b"exists".as_slice(),
            b"new-a".as_slice(),
            b"new-b".as_slice(),
        ] {
            let (reply, receive) = mpsc::channel();
            jobs.push(Job {
                spec,
                name: name.to_vec(),
                flags: libc::O_RDWR,
                who: Identity {
                    uid: spec.uid,
                    gid: spec.gid,
                    groups: Some(vec![spec.gid]),
                },
                reply: Some(Box::new(move |result| {
                    let _ = reply.send(result);
                })),
            });
            results.push(receive);
        }
        let mut state = mount.state.write();
        execute(&mut state, jobs);
        assert!(matches!(results[0].recv().unwrap(),Err(e) if e==Errno::EEXIST));
        for result in &results[1..] {
            let (node, _) = result.recv().unwrap().unwrap();
            assert_eq!(node.mode, 0o640);
            assert_eq!(node.uid, 1000);
            assert_eq!(node.gid, 1001);
        }
        assert_eq!(state.counters.lock().create_transactions, 2);
        assert!(state.fs.lookup("live", 1, b"new-a").unwrap().is_some());
        assert!(state.fs.lookup("live", 1, b"new-b").unwrap().is_some());
        state.fs.audit().unwrap();
    }
}
