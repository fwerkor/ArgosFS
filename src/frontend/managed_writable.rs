//! Writable FUSE frontend for certified disk-resident metadata.
use super::managed_permissions::{access_mask, open_mask, xattr_mask, Identity};
use super::managed_readonly::{attr, errno, kind};
use crate::acl::nfs4::*;
use crate::error::{ArgosError, Result};
use crate::storage::raw::managed_pool::ManagedPool;
use std::ops::{Deref, DerefMut};
use std::sync::Arc;
pub(crate) mod control;
mod create_group;
mod write_group;
use crate::storage::raw::paged_metadata::objects::{
    InodeUpdate, ManagedFilesystem, NamespaceInode, NamespaceKind, ObjectLayout,
};
pub use control::{control_request, ControlRequest};
use fuser::*;
use parking_lot::RwLock;
use std::{
    collections::BTreeMap,
    ffi::OsStr,
    os::unix::ffi::OsStrExt,
    path::Path,
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
const TTL: Duration = Duration::ZERO;

#[derive(Clone, Copy)]
struct Handle {
    ino: u64,
    flags: i32,
    dir: bool,
}
enum MountedFilesystem {
    Standalone(Box<ManagedFilesystem>),
    Pool(Box<ManagedPool>),
}
impl Deref for MountedFilesystem {
    type Target = ManagedFilesystem;
    fn deref(&self) -> &Self::Target {
        match self {
            Self::Standalone(fs) => fs,
            Self::Pool(pool) => &pool.fs,
        }
    }
}
impl DerefMut for MountedFilesystem {
    fn deref_mut(&mut self) -> &mut Self::Target {
        match self {
            Self::Standalone(fs) => fs,
            Self::Pool(pool) => &mut pool.fs,
        }
    }
}
/// Cached `statfs` figures. Writes refresh them; readers only take this small
/// lock, so a statfs never queues behind a multi-second certified commit.
struct StatfsCache {
    values: Option<(u64, u64, u64)>,
}

struct State {
    fs: MountedFilesystem,
    view: String,
    layout: ObjectLayout,
    /// Shared with the frontend so `statfs` can read it without the state
    /// lock; commits clear it.
    statfs: Arc<parking_lot::Mutex<StatfsCache>>,
    lookups: BTreeMap<u64, u64>,
    handles: BTreeMap<u64, Handle>,
    next: u64,
    ops: u64,
    shutting_down: bool,
    write_transactions: u64,
    grouped_writes: u64,
    create_transactions: u64,
    grouped_creates: u64,
}
impl State {
    fn lookup_ref(&mut self, ino: u64) {
        if ino != 1 {
            let n = self.lookups.entry(ino).or_default();
            *n = n.saturating_add(1);
        }
    }
    fn held(&self, ino: u64) -> bool {
        self.lookups.get(&ino).copied().unwrap_or(0) != 0
            || self.handles.values().any(|h| h.ino == ino)
    }
    fn reap(&mut self, ino: u64) -> Result<()> {
        if !self.held(ino) {
            self.fs.reap_orphan(&self.view, ino)?;
        }
        Ok(())
    }
    fn handle(&mut self, ino: u64, flags: i32, dir: bool) -> Result<FileHandle> {
        let id = self.next;
        self.next = id
            .checked_add(1)
            .ok_or_else(|| ArgosError::FileTooLarge("handle counter exhausted".into()))?;
        self.handles.insert(id, Handle { ino, flags, dir });
        Ok(FileHandle(id))
    }
    fn get(&self, ino: INodeNo, fh: FileHandle, dir: bool) -> Option<Handle> {
        self.handles
            .get(&fh.0)
            .copied()
            .filter(|h| h.ino == ino.0 && h.dir == dir)
    }
    fn stat(&self, id: u64) -> Result<NamespaceInode> {
        self.fs.stat(&self.view, id)
    }
    fn child(&self, parent: u64, name: &OsStr) -> Result<u64> {
        self.fs
            .lookup(&self.view, parent, name.as_bytes())?
            .ok_or_else(|| ArgosError::NotFound("directory entry".into()))
    }
    fn metadata_headroom(&mut self) -> Result<()> {
        if let MountedFilesystem::Pool(pool) = &mut self.fs {
            pool.ensure_metadata_headroom(512)?;
        }
        Ok(())
    }
    fn maintenance(&mut self) {
        // The cached figures are a lower bound that only grows stale when the
        // engine actually frees data, and reporting slightly conservative
        // capacity is harmless. Keeping the cache warm is what makes statfs
        // O(1) instead of one authenticated scan per probe; a genuine size
        // change is picked up by the next mount or an explicit refresh.
        self.ops = self.ops.wrapping_add(1);
        if self.ops.is_multiple_of(8) {
            if let Err(e) = self
                .metadata_headroom()
                .and_then(|_| self.fs.maintenance_step())
            {
                eprintln!("metadata maintenance: {e}");
            }
        }
    }
    fn remove(&mut self, who: &Identity, parent: u64, name: &OsStr, dir: bool) -> Result<()> {
        self.metadata_headroom()?;
        let id = self.child(parent, name)?;
        let node = self.stat(id)?;
        who.delete(&self.stat(parent)?, &node)?;
        if dir && node.kind != NamespaceKind::Directory {
            return Err(ArgosError::NotDirectory(id.to_string()));
        }
        if !dir && node.kind == NamespaceKind::Directory {
            return Err(ArgosError::IsDirectory(id.to_string()));
        }
        if self.held(id) {
            self.fs
                .unlink_preserving(&self.view, parent, name.as_bytes())?;
        } else {
            self.fs.unlink(&self.view, parent, name.as_bytes())?;
        }
        self.maintenance();
        Ok(())
    }
}
pub struct ManagedWritable {
    state: Arc<RwLock<State>>,
    /// `statfs` reads only this, so it stays answerable while a writer holds
    /// the state lock for a certified commit.
    statfs: Arc<parking_lot::Mutex<StatfsCache>>,
    writes: write_group::Queue,
    creates: create_group::Queue,
    /// Certified commits run on this pool, never on the FUSE request threads.
    /// A request thread therefore only enqueues work and waits for its reply,
    /// so a small request pool can still serve concurrent management traffic.
    workers: Arc<WorkerPool>,
}

/// Bounded executor for operations that take the state write lock and run a
/// certified commit. Requests beyond the bound are refused with EAGAIN rather
/// than growing an unbounded queue or blocking a FUSE reader.
struct WorkerPool {
    sender: mpsc::Sender<Box<dyn FnOnce() + Send + 'static>>,
    threads: Vec<thread::JoinHandle<()>>,
    /// Jobs queued and not yet finished. Used to refuse rather than grow the
    /// queue without bound when a single commit is slow.
    in_flight: Arc<AtomicUsize>,
    limit: usize,
}

impl WorkerPool {
    const QUEUE_LIMIT: usize = 256;

    fn start(size: usize) -> Result<Self> {
        let (sender, receiver) = mpsc::channel::<Box<dyn FnOnce() + Send>>();
        let receiver = Arc::new(parking_lot::Mutex::new(receiver));
        let mut threads = Vec::with_capacity(size);
        for index in 0..size {
            let receiver = Arc::clone(&receiver);
            threads.push(
                thread::Builder::new()
                    .name(format!("argosfs-commit-{index}"))
                    .spawn(move || loop {
                        let job = { receiver.lock().recv() };
                        match job {
                            Ok(job) => job(),
                            Err(_) => break,
                        }
                    })?,
            );
        }
        Ok(Self {
            sender,
            threads,
            in_flight: Arc::new(AtomicUsize::new(0)),
            limit: Self::QUEUE_LIMIT,
        })
    }

    /// Whether the pool can accept one more job right now. Callers check this
    /// before moving a reply into the closure, so a saturated pool can answer
    /// EAGAIN instead of losing the reply.
    fn has_capacity(&self) -> bool {
        // Refuse above a bound rather than letting a slow commit grow the
        // backlog without limit; FUSE has its own queue and will retry.
        self.in_flight.load(Ordering::Acquire) < self.limit
    }

    /// Enqueue work without blocking the FUSE reader. The job owns its reply
    /// and sends it once the certified outcome is known, so a reader thread
    /// goes straight back to dispatching further requests.
    fn submit(&self, job: impl FnOnce() + Send + 'static) -> bool {
        let counter = Arc::clone(&self.in_flight);
        counter.fetch_add(1, Ordering::AcqRel);
        self.sender
            .send(Box::new(move || {
                job();
                counter.fetch_sub(1, Ordering::AcqRel);
            }))
            .is_ok()
    }
}

impl Drop for WorkerPool {
    fn drop(&mut self) {
        // `sender` is dropped with the struct, which ends every worker loop.
        let threads = std::mem::take(&mut self.threads);
        let _ = threads;
    }
}
impl ManagedWritable {
    pub fn new(fs: ManagedFilesystem, view: String, layout: ObjectLayout) -> Result<Self> {
        Self::new_inner(MountedFilesystem::Standalone(Box::new(fs)), view, layout)
    }
    fn new_pool(pool: ManagedPool, view: String, layout: ObjectLayout) -> Result<Self> {
        Self::new_inner(MountedFilesystem::Pool(Box::new(pool)), view, layout)
    }
    fn new_inner(mut fs: MountedFilesystem, view: String, layout: ObjectLayout) -> Result<Self> {
        if !fs.has_exclusive_lease() || !fs.view_writable(&view)? {
            return Err(ArgosError::UnsafeMount(
                "writable filesystem requires an exclusive local lease and writable view".into(),
            ));
        }
        // No old mount handles can survive exclusive acquisition.
        while fs.recover_orphans(&view, 128)? != 0 {}
        let state = Arc::new(RwLock::new(State {
            fs,
            view,
            layout,
            statfs: Arc::new(parking_lot::Mutex::new(StatfsCache { values: None })),
            lookups: BTreeMap::new(),
            handles: BTreeMap::new(),
            next: 1,
            ops: 0,
            shutting_down: false,
            write_transactions: 0,
            grouped_writes: 0,
            create_transactions: 0,
            grouped_creates: 0,
        }));
        let writes = write_group::Queue::start(state.clone())?;
        let creates = create_group::Queue::start(state.clone())?;
        let statfs = Arc::clone(&state.read().statfs);
        // A certified commit blocks whichever thread runs it, so commits get
        // their own pool. The request pool stays free to answer statfs,
        // getattr and other short requests during a long write.
        let workers = Arc::new(WorkerPool::start(
            std::env::var("ARGOSFS_FUSE_COMMIT_WORKERS")
                .ok()
                .and_then(|v| v.parse::<usize>().ok())
                .map(|n| n.clamp(1, 16))
                .unwrap_or(4),
        )?);
        Ok(Self {
            state,
            statfs,
            writes,
            creates,
            workers,
        })
    }
}
fn empty(reply: ReplyEmpty, result: Result<()>) {
    match result {
        Ok(()) => reply.ok(),
        Err(e) => reply.error(errno(&e)),
    }
}
fn timestamp(t: TimeOrNow) -> u64 {
    let t = match t {
        TimeOrNow::Now => SystemTime::now(),
        TimeOrNow::SpecificTime(t) => t,
    };
    t.duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
        .min(u64::MAX as u128) as u64
}
impl Filesystem for ManagedWritable {
    fn init(&mut self, _: &Request, cfg: &mut KernelConfig) -> std::io::Result<()> {
        // Writeback caching lets the kernel coalesce page-sized writes and
        // serve reads from its page cache, so `mmap(WRITE)` and
        // `copy_file_range` behave like they do on any other filesystem.
        // `write` still receives unaligned partial pages, and the certified
        // commit keeps every acknowledged write durable on fsync/flush.
        cfg.add_capabilities(
            InitFlags::FUSE_POSIX_ACL | InitFlags::FUSE_DONT_MASK | InitFlags::FUSE_WRITEBACK_CACHE,
        )
        .map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "managed metadata requires kernel POSIX ACL, umask and writeback cache support",
            )
        })?;
        let _ = cfg.set_max_write(1024 * 1024);
        // A small `max_background` makes the kernel throttle submissions as
        // soon as a few writes are in flight, which serializes unrelated
        // readers behind them. The legacy frontend tuned this to 64; do the
        // same so a commit burst does not starve statfs/getattr.
        let background = std::env::var("ARGOSFS_FUSE_MAX_BACKGROUND")
            .ok()
            .and_then(|v| v.parse::<u16>().ok())
            .filter(|n| (8..=256).contains(n))
            .unwrap_or(64);
        let _ = cfg.set_max_background(background);
        let _ = cfg.set_congestion_threshold(background * 3 / 4);
        let _ = cfg.set_max_readahead(1024 * 1024);
        Ok(())
    }
    fn destroy(&mut self) {
        let mut s = self.state.write();
        s.shutting_down = true;
        s.lookups.clear();
        s.handles.clear();
        let State { fs, view, .. } = &mut *s;
        while matches!(fs.recover_orphans(view,128),Ok(n) if n>0) {}
        let _ = s.fs.sync();
    }
    fn lookup(&self, req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let mut s = self.state.write();
        let result = (|| {
            Identity::check_request(req, &s.stat(parent.0)?, EXECUTE)?;
            let id = match name.as_bytes() {
                b"." => parent.0,
                b".." => s.stat(parent.0)?.parent,
                _ => s.child(parent.0, name)?,
            };
            s.stat(id)
        })();
        match result {
            Ok(n) => {
                s.lookup_ref(n.id);
                reply.entry(&TTL, &attr(&n), Generation(0));
            }
            Err(e) => reply.error(errno(&e)),
        }
    }
    fn forget(&self, _: &Request, ino: INodeNo, nlookup: u64) {
        let mut s = self.state.write();
        if let Some(n) = s.lookups.get_mut(&ino.0) {
            *n = n.saturating_sub(nlookup);
            if *n == 0 {
                s.lookups.remove(&ino.0);
            }
        }
        if let Err(e) = s.reap(ino.0) {
            eprintln!("metadata orphan reap: {e}");
        }
    }
    fn getattr(&self, req: &Request, ino: INodeNo, _: Option<FileHandle>, reply: ReplyAttr) {
        match self.state.read().stat(ino.0).and_then(|n| {
            Identity::check_request(req, &n, READ_ATTRIBUTES)?;
            Ok(n)
        }) {
            Ok(n) => reply.attr(&TTL, &attr(&n)),
            Err(e) => reply.error(errno(&e)),
        }
    }
    fn access(&self, req: &Request, ino: INodeNo, mask: AccessFlags, reply: ReplyEmpty) {
        // A FUSE access reply is empty: success means every requested bit is
        // granted, so a partial grant must nevertheless fail.
        let result = self.state.read().stat(ino.0).and_then(|n| {
            let who = Identity::request(req);
            let requested = access_mask(mask.bits());
            // F_OK (an empty mask) only checks existence, which lookup already
            // established, so nothing more is authorized here.
            for bit in [READ_DATA, WRITE_DATA, EXECUTE] {
                if requested & bit != 0 {
                    who.check(&n, bit)?;
                }
            }
            Ok(())
        });
        empty(reply, result);
    }
    #[allow(clippy::too_many_arguments)]
    #[allow(clippy::too_many_arguments)]
    fn setattr(
        &self,
        req: &Request,
        ino: INodeNo,
        mode: Option<u32>,
        uid: Option<u32>,
        gid: Option<u32>,
        size: Option<u64>,
        atime: Option<TimeOrNow>,
        mtime: Option<TimeOrNow>,
        _: Option<SystemTime>,
        fh: Option<FileHandle>,
        _: Option<SystemTime>,
        _: Option<SystemTime>,
        _: Option<SystemTime>,
        _: Option<BsdFileFlags>,
        reply: ReplyAttr,
    ) {
        let who = Identity::request(req);
        if !self.workers.has_capacity() {
            reply.error(Errno::EAGAIN);
            return;
        }
        let state = self.state.clone();
        let statfs_clear = self.statfs.clone();
        let queued = self.workers.submit(move || {
            let mut s = state.write();
            let result = (|| {
                s.metadata_headroom()?;
                let n = s.stat(ino.0)?;
                if mode.is_some() {
                    who.check(&n, WRITE_ACL)?;
                }
                if uid.is_some() || gid.is_some() {
                    who.check(&n, WRITE_OWNER)?;
                }
                if atime.is_some() || mtime.is_some() {
                    who.check(&n, WRITE_ATTRIBUTES)?;
                }
                if size.is_some() {
                    who.check(&n, WRITE_DATA)?;
                }
                // Ownership is the POSIX requirement, not an NFSv4 one: a
                // WRITE_ACL or WRITE_ATTRIBUTES grant is sufficient on its own.
                let acl_authorized = n.nfs4_acl.is_some();
                if who.uid != 0 {
                    if !acl_authorized
                        && (mode.is_some()
                            || uid.is_some()
                            || gid.is_some()
                            || atime.is_some()
                            || mtime.is_some())
                        && who.uid != n.uid
                    {
                        return Err(ArgosError::PermissionDenied(
                            "attribute change requires ownership".into(),
                        ));
                    }
                    if uid.is_some_and(|u| u != n.uid && who.uid != n.uid)
                        || gid.is_some_and(|g| g != n.gid && (g != who.gid || who.uid != n.uid))
                    {
                        return Err(ArgosError::PermissionDenied("owner change denied".into()));
                    }
                }
                if let Some(fh) = fh {
                    let h = s
                        .get(ino, fh, false)
                        .ok_or_else(|| ArgosError::Invalid("unknown file handle".into()))?;
                    if size.is_some() && h.flags & libc::O_ACCMODE == libc::O_RDONLY {
                        return Err(ArgosError::PermissionDenied(
                            "truncate requires writable handle".into(),
                        ));
                    }
                }
                statfs_clear.lock().values = None;
                let State {
                    fs, view, layout, ..
                } = &mut *s;
                fs.update_inode(
                    view,
                    ino.0,
                    InodeUpdate {
                        mode,
                        owner: (uid.is_some() || gid.is_some())
                            .then_some((uid.unwrap_or(n.uid), gid.unwrap_or(n.gid))),
                        atime: atime.map(timestamp),
                        mtime: mtime.map(timestamp),
                        size,
                    },
                    layout,
                )?;
                s.maintenance();
                s.stat(ino.0)
            })();
            match result {
                Ok(n) => reply.attr(&TTL, &attr(&n)),
                Err(e) => reply.error(errno(&e)),
            }
        });
        debug_assert!(queued);
    }
    fn open(&self, req: &Request, ino: INodeNo, flags: OpenFlags, reply: ReplyOpen) {
        let mut s = self.state.write();
        let result = (|| {
            Identity::check_request(req, &s.stat(ino.0)?, open_mask(flags.0))?;
            if s.stat(ino.0)?.kind != NamespaceKind::File {
                return Err(ArgosError::IsDirectory(ino.0.to_string()));
            }
            if flags.0 & libc::O_TRUNC != 0 && flags.0 & libc::O_ACCMODE != libc::O_RDONLY {
                s.metadata_headroom()?;
                let State {
                    fs, view, layout, ..
                } = &mut *s;
                fs.truncate(view, ino.0, 0, layout)?;
            }
            s.handle(ino.0, flags.0, false)
        })();
        match result {
            // Serve from the page cache so shared writable `mmap`, readahead
            // and `copy_file_range` work. The certified commit still runs
            // synchronously on write/fsync/flush; the cache is only a staging
            // view of data that has not yet been handed to `write`.
            Ok(h) => reply.opened(h, FopenFlags::FOPEN_KEEP_CACHE),
            Err(e) => reply.error(errno(&e)),
        }
    }
    fn fallocate(
        &self,
        req: &Request,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        length: u64,
        mode: i32,
        reply: ReplyEmpty,
    ) {
        if mode != libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE {
            reply.error(Errno::EOPNOTSUPP);
            return;
        }
        let mut s = self.state.write();
        if s.get(ino, fh, false)
            .is_none_or(|h| h.flags & libc::O_ACCMODE == libc::O_RDONLY)
        {
            reply.error(Errno::EBADF);
            return;
        }
        if let Err(e) = s
            .stat(ino.0)
            .and_then(|n| Identity::check_request(req, &n, WRITE_DATA))
            .and_then(|_| s.metadata_headroom())
        {
            reply.error(errno(&e));
            return;
        }
        let State {
            fs, view, layout, ..
        } = &mut *s;
        match fs.punch_hole(view, ino.0, offset, length, layout) {
            Ok(()) => {
                s.maintenance();
                reply.ok();
            }
            Err(e) => reply.error(errno(&e)),
        }
    }
    fn lseek(
        &self,
        _: &Request,
        ino: INodeNo,
        fh: FileHandle,
        _offset: i64,
        _whence: i32,
        reply: ReplyLseek,
    ) {
        // Linux FUSE_LSEEK does not flush dirty kernel pages before asking the
        // daemon for extents, so with the writeback cache the daemon's view can
        // classify dirty data as a hole. ENOSYS selects the kernel's generic
        // SEEK_DATA/SEEK_HOLE, which uses its own authoritative size and page
        // state; that is what a filesystem with a writeback cache must do.
        let _ = (ino, fh);
        reply.error(Errno::ENOSYS);
    }

    fn read(
        &self,
        _: &Request,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        size: u32,
        _: OpenFlags,
        _: Option<LockOwner>,
        reply: ReplyData,
    ) {
        let s = self.state.read();
        if s.get(ino, fh, false)
            .is_none_or(|h| h.flags & libc::O_ACCMODE == libc::O_WRONLY)
        {
            reply.error(Errno::EBADF);
            return;
        }
        match s.fs.read_at(&s.view, ino.0, offset, size as usize) {
            Ok(data) => reply.data(&data),
            Err(e) => reply.error(errno(&e)),
        }
    }
    fn copy_file_range(
        &self,
        req: &Request,
        ino_in: INodeNo,
        fh_in: FileHandle,
        offset_in: u64,
        ino_out: INodeNo,
        fh_out: FileHandle,
        offset_out: u64,
        len: u64,
        _: CopyFileRangeFlags,
        reply: ReplyWrite,
    ) {
        let mut s = self.state.write();
        let result = (|| {
            let src = s
                .get(ino_in, fh_in, false)
                .ok_or_else(|| ArgosError::Invalid("unknown source handle".into()))?;
            let dst = s
                .get(ino_out, fh_out, false)
                .ok_or_else(|| ArgosError::Invalid("unknown destination handle".into()))?;
            if src.flags & libc::O_ACCMODE == libc::O_WRONLY
                || dst.flags & libc::O_ACCMODE == libc::O_RDONLY
            {
                return Err(ArgosError::PermissionDenied(
                    "copy_file_range requires a readable source and writable destination".into(),
                ));
            }
            let who = Identity::request(req);
            who.check(&s.stat(ino_in.0)?, READ_DATA)?;
            who.check(&s.stat(ino_out.0)?, WRITE_DATA)?;
            if len == 0 {
                return Ok(0usize);
            }
            // Bounded staged copy: never allocate an unbounded buffer for a
            // whole-file range request. Each chunk is read, then committed
            // through the same certified write path as an ordinary write.
            const CHUNK: u64 = 1024 * 1024;
            let mut copied = 0u64;
            while copied < len {
                let want = (len - copied).min(CHUNK);
                let data =
                    s.fs.read_at(&s.view, ino_in.0, offset_in + copied, want as usize)?;
                if data.is_empty() {
                    break;
                }
                s.metadata_headroom()?;
                let n = data.len();
                let State {
                    fs, view, layout, ..
                } = &mut *s;
                fs.write_at(view, ino_out.0, offset_out + copied, &data, layout)?;
                copied += n as u64;
                if (n as u64) < want {
                    break;
                }
            }
            s.maintenance();
            Ok(copied as usize)
        })();
        match result {
            Ok(n) => reply.written(n as u32),
            Err(e) => reply.error(errno(&e)),
        }
    }
    fn write(
        &self,
        _: &Request,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        data: &[u8],
        _: WriteFlags,
        _: OpenFlags,
        _: Option<LockOwner>,
        reply: ReplyWrite,
    ) {
        match self.writes.submit(ino, fh, offset, data) {
            Ok(n) => reply.written(n as u32),
            Err(err) => reply.error(err),
        }
    }
    fn flush(&self, _: &Request, ino: INodeNo, fh: FileHandle, _: LockOwner, reply: ReplyEmpty) {
        if !self.workers.has_capacity() {
            reply.error(Errno::EAGAIN);
            return;
        }
        let state = self.state.clone();
        let queued = self.workers.submit(move || {
            let mut s = state.write();
            if s.get(ino, fh, false).is_none() {
                reply.error(Errno::EBADF);
                return;
            }
            empty(reply, s.fs.sync());
        });
        debug_assert!(queued);
    }
    fn fsync(&self, _: &Request, ino: INodeNo, fh: FileHandle, _: bool, reply: ReplyEmpty) {
        if !self.workers.has_capacity() {
            reply.error(Errno::EAGAIN);
            return;
        }
        let state = self.state.clone();
        let queued = self.workers.submit(move || {
            let mut s = state.write();
            if s.get(ino, fh, false).is_none() {
                reply.error(Errno::EBADF);
                return;
            }
            empty(reply, s.fs.sync());
        });
        debug_assert!(queued);
    }
    fn release(
        &self,
        _: &Request,
        ino: INodeNo,
        fh: FileHandle,
        _: OpenFlags,
        _: Option<LockOwner>,
        _: bool,
        reply: ReplyEmpty,
    ) {
        let mut s = self.state.write();
        if s.get(ino, fh, false).is_none() {
            reply.error(Errno::EBADF);
            return;
        }
        s.handles.remove(&fh.0);
        empty(reply, s.reap(ino.0));
    }
    fn create(
        &self,
        req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
        flags: i32,
        reply: ReplyCreate,
    ) {
        match self.creates.submit(
            create_group::Spec {
                parent: parent.0,
                mode,
                umask,
                uid: req.uid(),
                gid: req.gid(),
            },
            name.as_bytes(),
            flags,
            Identity::request(req),
        ) {
            Ok((n, h)) => reply.created(
                &TTL,
                &attr(&n),
                Generation(0),
                h,
                FopenFlags::FOPEN_KEEP_CACHE,
            ),
            Err(e) => reply.error(e),
        }
    }
    fn mknod(
        &self,
        req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
        rdev: u32,
        reply: ReplyEntry,
    ) {
        let uid = req.uid();
        let gid = req.gid();
        let who = Identity::request(req);
        let name = name.as_bytes().to_vec();
        if !self.workers.has_capacity() {
            reply.error(Errno::EAGAIN);
            return;
        }
        let state = self.state.clone();
        let statfs = self.statfs.clone();
        let queued = self.workers.submit(move || {
            let mut s = state.write();
            let result = (|| {
                s.metadata_headroom()?;
                let parent_node = s.stat(parent.0)?;
                let kind = if mode & libc::S_IFMT == libc::S_IFDIR {
                    NamespaceKind::Directory
                } else {
                    NamespaceKind::File
                };
                who.create(&parent_node, kind)?;
                if matches!(mode & libc::S_IFMT, libc::S_IFCHR | libc::S_IFBLK) && uid != 0 {
                    return Err(ArgosError::PermissionDenied(
                        "device creation requires root".into(),
                    ));
                }
                statfs.lock().values = None;
                let State { fs, view, .. } = &mut *s;
                let id = if mode & libc::S_IFMT == libc::S_IFREG {
                    fs.create_with_umask(
                        view,
                        parent.0,
                        &name,
                        NamespaceKind::File,
                        mode,
                        umask,
                        uid,
                        gid,
                    )?
                } else {
                    fs.mknod(view, parent.0, &name, mode, umask, rdev, uid, gid)?
                };
                s.stat(id)
            })();
            match result {
                Ok(n) => {
                    s.lookup_ref(n.id);
                    s.maintenance();
                    reply.entry(&TTL, &attr(&n), Generation(0));
                }
                Err(e) => reply.error(errno(&e)),
            }
        });
        debug_assert!(queued);
    }
    fn mkdir(
        &self,
        req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
        reply: ReplyEntry,
    ) {
        let uid = req.uid();
        let gid = req.gid();
        let who = Identity::request(req);
        let name = name.as_bytes().to_vec();
        if !self.workers.has_capacity() {
            reply.error(Errno::EAGAIN);
            return;
        }
        let state = self.state.clone();
        let statfs = self.statfs.clone();
        let queued = self.workers.submit(move || {
            let mut s = state.write();
            let result = (|| {
                s.metadata_headroom()?;
                who.create(&s.stat(parent.0)?, NamespaceKind::Directory)?;
                statfs.lock().values = None;
                let State { fs, view, .. } = &mut *s;
                let id = fs.create_with_umask(
                    view,
                    parent.0,
                    &name,
                    NamespaceKind::Directory,
                    mode,
                    umask,
                    uid,
                    gid,
                )?;
                s.stat(id)
            })();
            match result {
                Ok(n) => {
                    s.lookup_ref(n.id);
                    s.maintenance();
                    reply.entry(&TTL, &attr(&n), Generation(0));
                }
                Err(e) => reply.error(errno(&e)),
            }
        });
        debug_assert!(queued);
    }
    fn unlink(&self, req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let who = Identity::request(req);
        let name = name.to_owned();
        let state = self.state.clone();
        if !self.workers.has_capacity() {
            // The commit pool is saturated. Refusing is better than blocking
            // this reader and stalling unrelated requests behind it.
            reply.error(Errno::EAGAIN);
            return;
        }
        let queued = self.workers.submit(move || {
            empty(reply, state.write().remove(&who, parent.0, &name, false));
        });
        debug_assert!(queued);
    }
    fn rmdir(&self, req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let who = Identity::request(req);
        let name = name.to_owned();
        let state = self.state.clone();
        if !self.workers.has_capacity() {
            reply.error(Errno::EAGAIN);
            return;
        }
        let queued = self.workers.submit(move || {
            empty(reply, state.write().remove(&who, parent.0, &name, true));
        });
        debug_assert!(queued);
    }
    fn rename(
        &self,
        req: &Request,
        parent: INodeNo,
        name: &OsStr,
        newparent: INodeNo,
        newname: &OsStr,
        flags: RenameFlags,
        reply: ReplyEmpty,
    ) {
        let who = Identity::request(req);
        let name = name.as_bytes().to_vec();
        let newname = newname.as_bytes().to_vec();
        if !self.workers.has_capacity() {
            reply.error(Errno::EAGAIN);
            return;
        }
        let state = self.state.clone();
        let statfs = self.statfs.clone();
        let queued = self.workers.submit(move || {
            let mut s = state.write();
            let result = (|| {
                s.metadata_headroom()?;
                if !flags.is_empty() && flags != RenameFlags::RENAME_NOREPLACE {
                    return Err(ArgosError::Unsupported("rename flags".into()));
                }
                let src = s.stat(
                    s.fs.lookup(&s.view, parent.0, &name)?
                        .ok_or_else(|| ArgosError::NotFound("rename source".into()))?,
                )?;
                who.delete(&s.stat(parent.0)?, &src)?;
                let dest = s.stat(newparent.0)?;
                who.check(
                    &dest,
                    EXECUTE
                        | if src.kind == NamespaceKind::Directory {
                            APPEND_DATA
                        } else {
                            WRITE_DATA
                        },
                )?;
                let target = s.fs.lookup(&s.view, newparent.0, &newname)?;
                if target.is_some() && flags == RenameFlags::RENAME_NOREPLACE {
                    return Err(ArgosError::AlreadyExists("rename destination".into()));
                }
                if let Some(id) = target {
                    who.delete(&dest, &s.stat(id)?)?;
                }
                let preserve = target.is_some_and(|id| s.held(id));
                statfs.lock().values = None;
                let State { fs, view, .. } = &mut *s;
                if preserve {
                    fs.rename_preserving_target(view, parent.0, &name, newparent.0, &newname)?;
                } else {
                    fs.rename(view, parent.0, &name, newparent.0, &newname)?;
                }
                s.maintenance();
                Ok(())
            })();
            empty(reply, result);
        });
        debug_assert!(queued);
    }
    fn link(
        &self,
        req: &Request,
        ino: INodeNo,
        newparent: INodeNo,
        newname: &OsStr,
        reply: ReplyEntry,
    ) {
        let who = Identity::request(req);
        let newname = newname.as_bytes().to_vec();
        if !self.workers.has_capacity() {
            reply.error(Errno::EAGAIN);
            return;
        }
        let state = self.state.clone();
        let statfs = self.statfs.clone();
        let queued = self.workers.submit(move || {
            let mut s = state.write();
            let result = (|| {
                s.metadata_headroom()?;
                who.create(&s.stat(newparent.0)?, NamespaceKind::File)?;
                // NFSv4 links need APPEND_DATA on the target itself, not just
                // the destination directory.
                who.check(&s.stat(ino.0)?, APPEND_DATA)?;
                statfs.lock().values = None;
                let State { fs, view, .. } = &mut *s;
                fs.link(view, ino.0, newparent.0, &newname)?;
                s.stat(ino.0)
            })();
            match result {
                Ok(n) => {
                    s.lookup_ref(n.id);
                    s.maintenance();
                    reply.entry(&TTL, &attr(&n), Generation(0));
                }
                Err(e) => reply.error(errno(&e)),
            }
        });
        debug_assert!(queued);
    }
    fn symlink(
        &self,
        req: &Request,
        parent: INodeNo,
        name: &OsStr,
        target: &Path,
        reply: ReplyEntry,
    ) {
        let who = Identity::request(req);
        let name = name.as_bytes().to_vec();
        let target = target.as_os_str().as_bytes().to_vec();
        if !self.workers.has_capacity() {
            reply.error(Errno::EAGAIN);
            return;
        }
        let state = self.state.clone();
        let statfs = self.statfs.clone();
        let queued = self.workers.submit(move || {
            let mut s = state.write();
            let result = (|| {
                s.metadata_headroom()?;
                who.create(&s.stat(parent.0)?, NamespaceKind::Symlink)?;
                statfs.lock().values = None;
                let State { fs, view, .. } = &mut *s;
                let id = fs.symlink(view, parent.0, &name, &target, who.uid, who.gid)?;
                s.stat(id)
            })();
            match result {
                Ok(n) => {
                    s.lookup_ref(n.id);
                    s.maintenance();
                    reply.entry(&TTL, &attr(&n), Generation(0));
                }
                Err(e) => reply.error(errno(&e)),
            }
        });
        debug_assert!(queued);
    }
    fn readlink(&self, req: &Request, ino: INodeNo, reply: ReplyData) {
        let s = self.state.read();
        match s
            .stat(ino.0)
            .and_then(|n| Identity::check_request(req, &n, READ_DATA))
            .and_then(|_| s.fs.readlink(&s.view, ino.0))
        {
            Ok(data) => reply.data(&data),
            Err(e) => reply.error(errno(&e)),
        }
    }
    fn opendir(&self, req: &Request, ino: INodeNo, flags: OpenFlags, reply: ReplyOpen) {
        let mut s = self.state.write();
        let result = (|| {
            Identity::check_request(req, &s.stat(ino.0)?, READ_DATA)?;
            if s.stat(ino.0)?.kind != NamespaceKind::Directory {
                return Err(ArgosError::NotDirectory(ino.0.to_string()));
            }
            s.handle(ino.0, flags.0, true)
        })();
        match result {
            Ok(h) => reply.opened(h, FopenFlags::empty()),
            Err(e) => reply.error(errno(&e)),
        }
    }
    fn releasedir(
        &self,
        _: &Request,
        ino: INodeNo,
        fh: FileHandle,
        _: OpenFlags,
        reply: ReplyEmpty,
    ) {
        let mut s = self.state.write();
        if s.get(ino, fh, true).is_none() {
            reply.error(Errno::EBADF);
            return;
        }
        s.handles.remove(&fh.0);
        empty(reply, s.reap(ino.0));
    }
    fn readdir(
        &self,
        _: &Request,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
        let s = self.state.read();
        if s.get(ino, fh, true).is_none() {
            reply.error(Errno::EBADF);
            return;
        }
        let result = (|| -> Result<()> {
            let node = s.stat(ino.0)?;
            if offset == 0 && reply.add(ino, 1, FileType::Directory, ".") {
                return Ok(());
            }
            if offset <= 1 && reply.add(INodeNo(node.parent), 2, FileType::Directory, "..") {
                return Ok(());
            }
            let mut index = offset.saturating_sub(2);
            loop {
                let (entries, more) = s.fs.readdir_at(&s.view, ino.0, index, 64)?;
                if entries.is_empty() {
                    return Ok(());
                }
                for (name, id) in entries {
                    let n = s.stat(id)?;
                    index = index
                        .checked_add(1)
                        .ok_or_else(|| ArgosError::Invalid("directory cookie overflow".into()))?;
                    if reply.add(INodeNo(id), index + 2, kind(&n), OsStr::from_bytes(&name)) {
                        return Ok(());
                    }
                }
                if !more {
                    return Ok(());
                }
            }
        })();
        match result {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(errno(&e)),
        }
    }
    fn statfs(&self, _: &Request, _: INodeNo, reply: ReplyStatfs) {
        // Serve cached figures without touching the state lock at all. A
        // writer can hold that lock for a whole certified commit, and statfs
        // must stay answerable while it does.
        let cache = self.statfs.clone();
        if let Some((blocks, free_blocks, free_files)) = cache.lock().values {
            reply.statfs(
                blocks,
                free_blocks,
                free_blocks,
                0,
                free_files,
                4096,
                255,
                4096,
            );
            return;
        }
        let s = self.state.read();
        match s.fs.capacity_usage() {
            Ok(usage) => {
                // Conservative fixed-layout capacity: each object must fit
                // on every selected member. Compression gains are excluded.
                let count = s.layout.devices.len();
                let mut capacity = u64::MAX;
                let mut free = u64::MAX;
                for id in &s.layout.devices {
                    let Some(member) = usage.iter().find(|u| &u.disk_id == id) else {
                        reply.error(Errno::EIO);
                        return;
                    };
                    capacity = capacity.min(member.capacity);
                    free = free.min(member.free);
                }
                if count == 0 {
                    reply.error(Errno::EINVAL);
                    return;
                }
                let k = s.layout.data_shards as u64;
                // Dynamic inode space, no fixed inode budget.
                let blocks = capacity.saturating_mul(k) / 4096;
                let free_blocks = free.saturating_mul(k) / 4096;
                cache.lock().values = Some((blocks, free_blocks, 0));
                reply.statfs(blocks, free_blocks, free_blocks, 0, 0, 4096, 255, 4096);
            }
            Err(e) => reply.error(errno(&e)),
        }
    }
    fn getxattr(&self, req: &Request, ino: INodeNo, name: &OsStr, size: u32, reply: ReplyXattr) {
        let s = self.state.read();
        let result = name
            .to_str()
            .ok_or_else(|| ArgosError::NoData("xattr name".into()))
            .and_then(|name| {
                if !matches!(
                    name,
                    crate::acl::POSIX_ACL_ACCESS_XATTR | crate::acl::POSIX_ACL_DEFAULT_XATTR
                ) {
                    Identity::check_request(req, &s.stat(ino.0)?, xattr_mask(name, false))?;
                }
                s.fs.getxattr(&s.view, ino.0, name)
            });
        match result {
            Ok(data) if size == 0 => reply.size(data.len() as u32),
            Ok(data) if data.len() <= size as usize => reply.data(&data),
            Ok(_) => reply.error(Errno::ERANGE),
            Err(ArgosError::NoData(_)) => reply.error(Errno::NO_XATTR),
            Err(e) => reply.error(errno(&e)),
        }
    }
    fn listxattr(&self, req: &Request, ino: INodeNo, size: u32, reply: ReplyXattr) {
        let s = self.state.read();
        match s
            .stat(ino.0)
            .and_then(|n| Identity::check_request(req, &n, READ_NAMED_ATTRS))
            .and_then(|_| s.fs.listxattr(&s.view, ino.0))
        {
            Ok(names) => {
                let data = names
                    .into_iter()
                    .flat_map(|name| name.into_bytes().into_iter().chain([0]))
                    .collect::<Vec<_>>();
                if size == 0 {
                    reply.size(data.len() as u32);
                } else if data.len() <= size as usize {
                    reply.data(&data);
                } else {
                    reply.error(Errno::ERANGE);
                }
            }
            Err(e) => reply.error(errno(&e)),
        }
    }
    fn setxattr(
        &self,
        req: &Request,
        ino: INodeNo,
        name: &OsStr,
        value: &[u8],
        flags: i32,
        position: u32,
        reply: ReplyEmpty,
    ) {
        let who = Identity::request(req);
        let Some(name) = name.to_str() else {
            reply.error(Errno::EINVAL);
            return;
        };
        let name = name.to_owned();
        let value = value.to_vec();
        if !self.workers.has_capacity() {
            reply.error(Errno::EAGAIN);
            return;
        }
        let state = self.state.clone();
        let queued = self.workers.submit(move || {
            let mut s = state.write();
            let result = (|| {
                s.metadata_headroom()?;
                let n = s.stat(ino.0)?;
                if who.uid != 0 && who.uid != n.uid {
                    return Err(ArgosError::PermissionDenied("xattr owner required".into()));
                }
                if name == "security.capability" && who.uid != 0 {
                    return Err(ArgosError::PermissionDenied(
                        "file capability changes require root".into(),
                    ));
                }
                who.check(&n, xattr_mask(&name, true))?;
                if position != 0 || !matches!(flags, 0 | libc::XATTR_CREATE | libc::XATTR_REPLACE) {
                    return Err(ArgosError::Invalid("xattr flags".into()));
                }
                let exists = n.has_xattr(&name);
                if flags == libc::XATTR_CREATE && exists {
                    return Err(ArgosError::AlreadyExists(name.clone()));
                }
                if flags == libc::XATTR_REPLACE && !exists {
                    return Err(ArgosError::NoData(name.clone()));
                }
                let State { fs, view, .. } = &mut *s;
                fs.setxattr(view, ino.0, &name, &value)?;
                s.maintenance();
                Ok(())
            })();
            match result {
                Err(ArgosError::NoData(_)) => reply.error(Errno::NO_XATTR),
                r => empty(reply, r),
            }
        });
        debug_assert!(queued);
    }
    fn removexattr(&self, req: &Request, ino: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let who = Identity::request(req);
        let Some(name) = name.to_str() else {
            reply.error(Errno::EINVAL);
            return;
        };
        let name = name.to_owned();
        if !self.workers.has_capacity() {
            reply.error(Errno::EAGAIN);
            return;
        }
        let state = self.state.clone();
        let queued = self.workers.submit(move || {
            let mut s = state.write();
            let result = (|| {
                s.metadata_headroom()?;
                let n = s.stat(ino.0)?;
                if who.uid != 0 && who.uid != n.uid {
                    return Err(ArgosError::PermissionDenied("xattr owner required".into()));
                }
                who.check(&n, xattr_mask(&name, true))?;
                let State { fs, view, .. } = &mut *s;
                fs.removexattr(view, ino.0, &name)?;
                s.maintenance();
                Ok(())
            })();
            match result {
                Err(ArgosError::NoData(_)) => reply.error(Errno::NO_XATTR),
                r => empty(reply, r),
            }
        });
        debug_assert!(queued);
    }
}
pub fn mount(
    fs: ManagedFilesystem,
    view: String,
    layout: ObjectLayout,
    mountpoint: impl AsRef<Path>,
) -> Result<()> {
    let mut config = Config::default();
    // Certified commits are synchronous on the requesting worker; keep enough
    // workers that management requests stay answerable during a commit.
    config.n_threads = Some(
        std::env::var("ARGOSFS_FUSE_REQUEST_THREADS")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .map(|n| n.clamp(4, 64))
            .unwrap_or(8),
    );
    config.mount_options = vec![
        MountOption::NoSuid,
        MountOption::NoDev,
        MountOption::FSName("argosfs".into()),
    ];
    fuser::mount2(ManagedWritable::new(fs, view, layout)?, mountpoint, &config)
        .map_err(ArgosError::Io)
}

/// Hold the pool envelope and all device claims for the lifetime of a
/// writable mount. Configuration operations pause request dispatch under
/// the existing state lock; open handles and lookup references survive.
pub fn mount_pool(
    pool: ManagedPool,
    view: String,
    layout: ObjectLayout,
    mountpoint: impl AsRef<Path>,
    socket: Option<&Path>,
) -> Result<()> {
    let mut config = Config::default();
    // Certified commits are synchronous on the requesting worker; keep enough
    // workers that management requests stay answerable during a commit.
    config.n_threads = Some(
        std::env::var("ARGOSFS_FUSE_REQUEST_THREADS")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .map(|n| n.clamp(4, 64))
            .unwrap_or(8),
    );
    config.mount_options = vec![
        MountOption::NoSuid,
        MountOption::NoDev,
        MountOption::FSName("argosfs".into()),
    ];
    mount_pool_with_config(
        pool,
        view,
        layout,
        mountpoint,
        socket,
        config,
        (false, None),
    )
}

pub(crate) fn mount_pool_with_config(
    pool: ManagedPool,
    view: String,
    layout: ObjectLayout,
    mountpoint: impl AsRef<Path>,
    socket: Option<&Path>,
    config: Config,
    services: (bool, Option<&str>),
) -> Result<()> {
    let filesystem = ManagedWritable::new_pool(pool, view, layout)?;
    let (monitor_only, metrics) = services;
    let _metrics = metrics
        .map(|listen| {
            let state = filesystem.state.clone();
            super::metrics::MountedMetricsServer::start_managed(listen, move || {
                let state = state.read();
                if state.shutting_down {
                    return Err(ArgosError::Conflict("mount is shutting down".into()));
                }
                super::metrics::render_managed(&state.fs)
            })
        })
        .transpose()?;
    let _control = socket
        .map(|path| {
            if monitor_only {
                let state = filesystem.state.clone();
                control::Server::start_handler(path, move |request| {
                    let state = state.read();
                    if state.shutting_down {
                        return Err(ArgosError::Conflict("mount is shutting down".into()));
                    }
                    control::monitor(&state.fs, &state.view, request)
                })
            } else {
                control::Server::start(path, filesystem.state.clone(), Some(mountpoint.as_ref()))
            }
        })
        .transpose()?;
    fuser::mount2(filesystem, mountpoint, &config).map_err(ArgosError::Io)
}
