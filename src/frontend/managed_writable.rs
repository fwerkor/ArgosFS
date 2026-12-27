//! Writable FUSE frontend for certified disk-resident metadata.
use super::managed_cache::NamespaceCache;
use super::managed_permissions::{access_mask, open_mask, xattr_mask, Identity};
use super::managed_readonly::{attr, errno, kind};
use crate::acl::nfs4::*;
use crate::error::{ArgosError, Result};
use crate::storage::raw::managed_pool::ManagedPool;
use crate::types::DeferredCommitPolicy;
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
mod autopilot;
pub(crate) mod control;
mod create_group;
mod smart;
mod write_group;
use crate::frontend::fuse::*;
use crate::storage::raw::paged_metadata::objects::{
    InodeUpdate, ManagedFilesystem, NamespaceInode, NamespaceKind, ObjectLayout,
};
pub use control::{control_request, ControlRequest};
use parking_lot::RwLock;
use std::{
    collections::BTreeMap,
    ffi::OsStr,
    os::unix::ffi::OsStrExt,
    path::Path,
    sync::mpsc,
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
const TTL: Duration = Duration::ZERO;
const ATTR_TTL: Duration = Duration::from_secs(5);
/// Background metadata GC waits this many 500 ms ticks after the last
/// foreground read/write before it may run. A brief gap between reads must
/// not turn into a multi-second certified metadata commit.
const MAINTENANCE_QUIET_TICKS: u64 = 20;

fn attribute_ttl(kernel_posix_acl: bool, node: &NamespaceInode) -> Duration {
    // The kernel invalidates attributes after setattr/setxattr and writes.
    // Ordered ACL decisions remain daemon-authoritative and uncached.
    if kernel_posix_acl && node.nfs4_acl.is_none() {
        ATTR_TTL
    } else {
        TTL
    }
}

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
    lookups: parking_lot::Mutex<BTreeMap<u64, u64>>,
    namespace_cache: NamespaceCache,
    handles: BTreeMap<u64, Handle>,
    next: u64,
    ops: u64,
    activity: u64,
    /// Incremented by foreground read requests. The deferred maintenance
    /// worker uses it to yield instead of rewriting metadata while a reader
    /// is streaming from the pool.
    read_activity: AtomicU64,
    shutting_down: bool,
    kernel_writeback: bool,
    counters: Arc<parking_lot::Mutex<super::metrics::ManagedMountCounters>>,
}
impl State {
    fn record_write(&mut self, success: bool, requests: usize) {
        if success {
            self.activity = self.activity.wrapping_add(1);
        }
        let mut c = self.counters.lock();
        if success {
            // A single counter per completed write group, no per-block work.
            // Used by the background scheduler to yield to foreground I/O.
            c.write_transactions = c.write_transactions.saturating_add(1);
            if requests > 1 {
                c.grouped_writes = c.grouped_writes.saturating_add(requests as u64);
            }
        } else {
            c.write_errors = c.write_errors.saturating_add(1);
        }
    }
    fn record_create(&self, success: bool, requests: usize) {
        let mut c = self.counters.lock();
        if success {
            c.create_transactions = c.create_transactions.saturating_add(1);
            if requests > 1 {
                c.grouped_creates = c.grouped_creates.saturating_add(requests as u64);
            }
        } else {
            c.create_errors = c.create_errors.saturating_add(1);
        }
    }
    fn flush_handle(&mut self, ino: INodeNo, fh: FileHandle) -> Result<()> {
        let handle = self
            .get(ino, fh, false)
            .ok_or_else(|| ArgosError::Io(std::io::Error::from_raw_os_error(libc::EBADF)))?;
        // FUSE FLUSH also runs on close of an O_RDONLY descriptor. It has
        // no dirty writes to certify; requiring all replicas here makes a
        // successful degraded read fail at close after an unrelated write.
        if handle.flags & libc::O_ACCMODE == libc::O_RDONLY {
            return Ok(());
        }
        // Close is not a durability boundary for deferred writes. Explicit
        // fsync still drains them and reports durability failures.
        if self.fs.deferred_metadata() {
            if self.fs.configuration_fenced() {
                return Err(ArgosError::IndeterminateCommit(
                    "deferred metadata publication failed".into(),
                ));
            }
            Ok(())
        } else {
            self.fs.finish_committed()
        }
    }

    fn sync_request(&mut self) -> Result<()> {
        let result = self.fs.sync();
        let mut c = self.counters.lock();
        c.sync_requests = c.sync_requests.saturating_add(1);
        if result.is_err() {
            c.sync_errors = c.sync_errors.saturating_add(1);
        }
        result
    }
    fn lookup_ref(&self, ino: u64) {
        if ino != 1 {
            let mut lookups = self.lookups.lock();
            let n = lookups.entry(ino).or_default();
            *n = n.saturating_add(1);
        }
    }
    fn held(&self, ino: u64) -> bool {
        self.lookups.lock().get(&ino).copied().unwrap_or(0) != 0
            || self.handles.values().any(|h| h.ino == ino)
    }
    fn reap(&mut self, ino: u64) -> Result<()> {
        if !self.held(ino) && self.fs.reap_orphan(&self.view, ino)? {
            self.refresh_statfs()?;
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
        self.namespace_cache.stat(&self.fs, &self.view, id)
    }
    fn child(&self, parent: u64, name: &OsStr) -> Result<u64> {
        self.namespace_cache
            .lookup(&self.fs, &self.view, parent, name.as_bytes())?
            .ok_or_else(|| ArgosError::NotFound("directory entry".into()))
    }
    fn refresh_statfs(&self) -> Result<()> {
        let result = (|| {
            let usage = self.fs.capacity_usage()?;
            let mut capacity = u64::MAX;
            let mut free = u64::MAX;
            if self.layout.devices.is_empty() {
                return Err(ArgosError::Invalid("empty mounted layout".into()));
            }
            for id in &self.layout.devices {
                let member = usage
                    .iter()
                    .find(|u| &u.disk_id == id)
                    .ok_or_else(|| ArgosError::NotFound(format!("capacity for {id}")))?;
                capacity = capacity.min(member.capacity);
                free = free.min(member.free);
            }
            let k = self.layout.data_shards as u64;
            Ok((
                capacity.saturating_mul(k) / 4096,
                free.saturating_mul(k) / 4096,
                0,
            ))
        })();
        let mut cache = self.statfs.lock();
        match result {
            Ok(values) => {
                cache.values = Some(values);
                Ok(())
            }
            Err(e) => {
                cache.values = None;
                Err(e)
            }
        }
    }
    fn maintenance(&mut self) {
        self.activity = self.activity.wrapping_add(1);
        if self.fs.deferred_metadata() {
            return;
        }
        self.ops = self.ops.wrapping_add(1);
        if self.ops.is_multiple_of(8) {
            if let Err(e) = self.fs.maintenance_step() {
                eprintln!("metadata maintenance: {e}");
            }
        }
        if let Err(e) = self.refresh_statfs() {
            eprintln!("refresh committed capacity: {e}");
        }
    }
    fn remove(&mut self, who: &Identity, parent: u64, name: &OsStr, dir: bool) -> Result<()> {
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
    deferred_worker: Option<DeferredWorker>,
    autopilot_worker: Option<autopilot::Worker>,
    autopilot_policy: Option<crate::AutopilotPolicy>,
    strict_durability: bool,
    deferred_commit_policy: DeferredCommitPolicy,
    verify_write: Option<crate::storage::raw::paged_metadata::objects::WriteVerification>,
    creates: create_group::Queue,
    /// State-locking requests run on workers; the receiver returns immediately
    /// after dispatch except when applying bounded-queue backpressure.
    workers: WorkerPool,
    readahead: Arc<super::managed_readahead::Readahead>,
    cache_mode: CacheMode,
    kernel_posix_acl: bool,
}

fn deferred_commit_env_override(policy: &mut DeferredCommitPolicy) -> Result<()> {
    if let Some(value) = std::env::var("ARGOSFS_DEFERRED_COMMIT_INTERVAL_MS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
    {
        policy.interval_ms = value;
    }
    if let Some(value) = std::env::var("ARGOSFS_DEFERRED_COMMIT_MAX_TRANSACTIONS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
    {
        policy.max_transactions = value;
    }
    policy.validate().map_err(ArgosError::Invalid)?;
    Ok(())
}

fn apply_deferred_commit_override(
    policy: &mut DeferredCommitPolicy,
    interval_ms: Option<u64>,
    max_transactions: Option<u64>,
) -> Result<()> {
    if let Some(value) = interval_ms {
        policy.interval_ms = value;
    }
    if let Some(value) = max_transactions {
        policy.max_transactions = value;
    }
    policy.validate().map_err(ArgosError::Invalid)?;
    Ok(())
}

// Own the thread and join it before the final sync/unmount.
struct DeferredWorker {
    stop: Option<mpsc::Sender<()>>,
    worker: Option<thread::JoinHandle<()>>,
}

/// Decide how many bounded maintenance steps the deferred worker may run on
/// this tick.  Read activity gates maintenance for `MAINTENANCE_QUIET_TICKS`
/// (10 s) so a streaming reader does not get its brief think-gaps turned into
/// multi-second certified metadata commits.  Once readers are quiet, deletions
/// and writes still drain promptly after 1 s of inactivity (8 steps per tick),
/// and sustained write/delete load chips away at one step every 16 s.
fn background_maintenance_steps(
    quiet_ticks: u64,
    read_quiet_ticks: u64,
    maintenance_tick: u64,
    has_retired: bool,
) -> usize {
    if !has_retired || read_quiet_ticks < MAINTENANCE_QUIET_TICKS {
        return 0;
    }
    if quiet_ticks >= 2 {
        8
    } else if maintenance_tick.is_multiple_of(32) {
        1
    } else {
        0
    }
}
impl DeferredWorker {
    fn start(state: Arc<RwLock<State>>, commit_interval_ms: u64) -> std::io::Result<Self> {
        let (stop, receiver) = mpsc::channel();
        // Poll frequently enough to honor sub-500 ms commit intervals, while
        // advancing maintenance state on the original 500 ms cadence.
        let tick_ms = commit_interval_ms.clamp(50, 500);
        let worker = thread::Builder::new()
            .name("argosfs-deferred-commit".into())
            .spawn(move || {
                let mut maintenance_tick = 0u64;
                let mut maintenance_elapsed_ms = 0u64;
                let mut quiet_ticks = 0u64;
                let mut read_quiet_ticks = 0u64;
                let mut last_activity = 0u64;
                let mut last_read_activity = 0u64;
                let mut period_write_busy = false;
                let mut period_read_busy = false;
                while matches!(
                    receiver.recv_timeout(Duration::from_millis(tick_ms)),
                    Err(mpsc::RecvTimeoutError::Timeout)
                ) {
                    let mut s = state.write();
                    if s.shutting_down || s.fs.configuration_fenced() {
                        continue;
                    }
                    let activity = s.activity;
                    let read_activity = s.read_activity.load(Ordering::Relaxed);
                    if activity != last_activity {
                        period_write_busy = true;
                        last_activity = activity;
                    }
                    if read_activity != last_read_activity {
                        period_read_busy = true;
                        last_read_activity = read_activity;
                    }
                    let dirty = s.fs.has_pending_metadata();
                    if dirty {
                        if let Err(e) = s.fs.background_metadata_sync() {
                            eprintln!("deferred metadata publication failed: {e}");
                            continue;
                        }
                    }
                    maintenance_elapsed_ms = maintenance_elapsed_ms.saturating_add(tick_ms);
                    if maintenance_elapsed_ms < 500 {
                        continue;
                    }
                    maintenance_elapsed_ms %= 500;
                    let write_busy = period_write_busy || s.fs.has_pending_metadata();
                    let read_busy = period_read_busy;
                    period_write_busy = false;
                    period_read_busy = false;
                    if write_busy {
                        quiet_ticks = 0;
                    } else {
                        quiet_ticks = quiet_ticks.saturating_add(1);
                    }
                    if read_busy {
                        read_quiet_ticks = 0;
                    } else {
                        read_quiet_ticks = read_quiet_ticks.saturating_add(1);
                    }
                    maintenance_tick = maintenance_tick.wrapping_add(1);
                    if s.fs.has_pending_metadata() {
                        // A syncing TXG is running in the background or a
                        // fresh open TXG is accumulating. Never block this
                        // worker (or the mount lock) on the sync I/O.
                        if maintenance_tick.is_multiple_of(4) {
                            if let Err(e) = s.refresh_statfs() {
                                eprintln!("refresh committed capacity: {e}");
                            }
                        }
                        continue;
                    }
                    let has_retired = s.fs.has_retired_work().unwrap_or(false);
                    let mut drained = false;
                    let steps = background_maintenance_steps(
                        quiet_ticks,
                        read_quiet_ticks,
                        maintenance_tick,
                        has_retired,
                    );
                    for _ in 0..steps {
                        match s.fs.maintenance_step() {
                            Ok(0) => break,
                            Ok(_) => drained = true,
                            Err(e) => {
                                eprintln!("background metadata maintenance: {e}");
                                break;
                            }
                        }
                    }
                    if dirty || drained || maintenance_tick.is_multiple_of(4) {
                        if let Err(e) = s.refresh_statfs() {
                            eprintln!("refresh committed capacity: {e}");
                        }
                    }
                }
            })?;
        Ok(Self {
            stop: Some(stop),
            worker: Some(worker),
        })
    }
    fn shutdown(&mut self) {
        self.stop.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}
impl Drop for DeferredWorker {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl ManagedWritable {
    pub(crate) fn performance_metrics(
        &self,
    ) -> std::sync::Arc<crate::storage::raw::paged_metadata::PerformanceMetrics> {
        self.state.read().fs.performance_metrics()
    }
}

/// The kernel bounds background writeback; this queue also bounds synchronous
/// work. Apply backpressure at saturation rather than reporting a spurious
/// error for a dirty page. Replies are owned by the queued operation.
struct WorkerPool {
    sender: Option<mpsc::SyncSender<Box<dyn FnOnce() + Send>>>,
    threads: Vec<thread::JoinHandle<()>>,
}

impl WorkerPool {
    fn start(size: usize) -> Result<Self> {
        let (sender, receiver) = mpsc::sync_channel::<Box<dyn FnOnce() + Send>>(256);
        let receiver = Arc::new(parking_lot::Mutex::new(receiver));
        let mut pool = Self {
            sender: Some(sender),
            threads: Vec::with_capacity(size),
        };
        for index in 0..size {
            let receiver = Arc::clone(&receiver);
            pool.threads.push(
                thread::Builder::new()
                    .name(format!("argosfs-request-{index}"))
                    .spawn(move || loop {
                        let job = { receiver.lock().recv() };
                        match job {
                            Ok(job) => job(),
                            Err(_) => break,
                        }
                    })?,
            );
        }
        Ok(pool)
    }

    fn submit(&self, job: impl FnOnce() + Send + 'static) {
        if let Some(sender) = &self.sender {
            // A disconnected receiver drops the owned FUSE reply, which
            // the native reply guard completes with EIO.
            let _ = sender.send(Box::new(job));
        }
    }

    fn shutdown(&mut self) {
        self.sender.take();
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

impl Drop for WorkerPool {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum CacheMode {
    Auto,
    #[default]
    Buffered,
    Direct,
    Writeback,
}

impl CacheMode {
    fn open_flags(self, flags: i32) -> FopenFlags {
        if self == Self::Direct {
            FopenFlags::FOPEN_DIRECT_IO
        } else if flags & libc::O_ACCMODE == libc::O_RDONLY {
            // Exclusive mount ownership prevents out-of-band content changes.
            // Preserve the page cache on a read-only reopen, just as the old
            // frontend did; writable opens still negotiate normal coherence.
            FopenFlags::FOPEN_KEEP_CACHE
        } else {
            FopenFlags::empty()
        }
    }
}

impl ManagedWritable {
    pub fn new(fs: ManagedFilesystem, view: String, layout: ObjectLayout) -> Result<Self> {
        Self::new_inner(MountedFilesystem::Standalone(Box::new(fs)), view, layout)
    }
    fn new_pool(pool: ManagedPool, view: String, layout: ObjectLayout) -> Result<Self> {
        let policy = if view == "live" {
            match autopilot::load_policy() {
                Ok(policy) => Some(policy),
                Err(e) => {
                    // Invalid policy must not prevent the root filesystem
                    // from booting. Disable discretionary maintenance.
                    eprintln!("argosfs autopilot disabled: {e}");
                    None
                }
            }
        } else {
            None
        };
        let mut fs = Self::new_inner(MountedFilesystem::Pool(Box::new(pool)), view, layout)?;
        fs.autopilot_policy = policy;
        Ok(fs)
    }
    fn new_inner(mut fs: MountedFilesystem, view: String, layout: ObjectLayout) -> Result<Self> {
        if !fs.has_exclusive_lease() || !fs.view_writable(&view)? {
            return Err(ArgosError::UnsafeMount(
                "writable filesystem requires an exclusive local lease and writable view".into(),
            ));
        }
        // No old mount handles can survive exclusive acquisition.
        while fs.recover_orphans(&view, 128)? != 0 {}
        let strict_durability = fs.strict_durability()?;
        let mut deferred_commit_policy = fs.deferred_commit_policy()?;
        deferred_commit_env_override(&mut deferred_commit_policy)?;
        let layout = fs.evacuation_progress()?.map_or(layout, |p| p.layout);
        let state = Arc::new(RwLock::new(State {
            fs,
            view,
            layout,
            statfs: Arc::new(parking_lot::Mutex::new(StatfsCache { values: None })),
            lookups: parking_lot::Mutex::new(BTreeMap::new()),
            namespace_cache: NamespaceCache::default(),
            handles: BTreeMap::new(),
            next: 1,
            ops: 0,
            activity: 0,
            read_activity: AtomicU64::new(0),
            shutting_down: false,
            kernel_writeback: false,
            counters: Arc::new(parking_lot::Mutex::new(Default::default())),
        }));
        state.read().refresh_statfs()?;
        let writes = write_group::Queue::start(state.clone())?;
        let creates = create_group::Queue::start(state.clone())?;
        let statfs = Arc::clone(&state.read().statfs);
        // A certified commit blocks whichever thread runs it, so commits get
        // their own pool. The request pool stays free to answer statfs,
        // getattr and other short requests during a long write.
        let workers = WorkerPool::start(
            std::env::var("ARGOSFS_FUSE_COMMIT_WORKERS")
                .ok()
                .and_then(|v| v.parse::<usize>().ok())
                .map(|n| n.clamp(1, 16))
                .unwrap_or(4),
        )?;
        Ok(Self {
            state,
            statfs,
            writes,
            creates,
            workers,
            readahead: Arc::new(super::managed_readahead::Readahead::new()),
            deferred_worker: None,
            autopilot_worker: None,
            autopilot_policy: None,
            strict_durability,
            deferred_commit_policy,
            verify_write: None,
            cache_mode: CacheMode::Auto,
            kernel_posix_acl: true,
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
        super::credentials::pin_procfs()?;
        // Kernel POSIX ACL negotiation implicitly enables default_permissions.
        // In ordered-ACL mode the daemon is the only authorization authority.
        let mut capabilities = InitFlags::FUSE_DONT_MASK;
        if self.kernel_posix_acl {
            capabilities |= InitFlags::FUSE_POSIX_ACL;
        }
        cfg.add_capabilities(capabilities).map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "managed metadata requires negotiated ACL/umask capabilities",
            )
        })?;
        if self.kernel_posix_acl {
            let _ = cfg.add_capabilities(
                InitFlags::FUSE_DO_READDIRPLUS | InitFlags::FUSE_READDIRPLUS_AUTO,
            );
        }
        if !self.kernel_posix_acl && self.cache_mode == CacheMode::Writeback {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "kernel writeback requires kernel permission checks",
            ));
        }
        let enabled = self.kernel_posix_acl
            && matches!(self.cache_mode, CacheMode::Auto | CacheMode::Writeback)
            && cfg
                .add_capabilities(InitFlags::FUSE_WRITEBACK_CACHE)
                .is_ok();
        if self.cache_mode == CacheMode::Writeback && !enabled {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "kernel writeback is unavailable",
            ));
        }
        // Match the default bounded group-commit policy of raw/loop pools.
        // SYNCFS negotiation reports a durability boundary, not a policy switch.
        let syncfs_supported =
            !cfg!(target_os = "macos") && cfg.add_capabilities(InitFlags::FUSE_HAS_SYNCFS).is_ok();
        let defer = !self.strict_durability;
        use crate::storage::raw::paged_metadata::objects::WriteVerification;
        let verification = if self.strict_durability {
            WriteVerification::Full
        } else {
            self.verify_write.unwrap_or(WriteVerification::Background)
        };
        let mut state = self.state.write();
        state.kernel_writeback = enabled;
        state.fs.set_write_verification(verification);
        let counters = state.counters.clone();
        {
            let mut c = counters.lock();
            c.kernel_writeback = enabled;
            c.deferred_metadata = defer;
            c.filesystem_wide_sync = syncfs_supported;
        }
        state
            .fs
            .configure_deferred_commit_policy(self.deferred_commit_policy)
            .map_err(std::io::Error::other)?;
        state
            .fs
            .set_deferred_metadata(defer)
            .map_err(std::io::Error::other)?;
        state.fs.set_runtime_metadata_cache(true);
        drop(state);
        if defer {
            self.deferred_worker = Some(DeferredWorker::start(
                self.state.clone(),
                self.deferred_commit_policy.interval_ms,
            )?);
            if syncfs_supported {
                eprintln!("argosfs: deferred metadata enabled (filesystem-wide sync negotiated)");
            } else {
                eprintln!(
                    "argosfs: deferred metadata enabled (no filesystem-wide sync; \
                     fsync, snapshot, control or clean unmount are the durability \
                     boundaries)"
                );
            }
        } else {
            eprintln!("argosfs: strict durability: every request certifies synchronously");
        }
        if let Some(policy) = self.autopilot_policy.take() {
            if !matches!(
                policy.mode,
                crate::control::autopilot::AutopilotMode::Observe
            ) {
                self.autopilot_worker = Some(autopilot::Worker::start(self.state.clone(), policy)?);
            }
        }
        if enabled {
            eprintln!("argosfs: kernel writeback enabled");
        }
        let _ = cfg.set_max_write(2 * 1024 * 1024);
        // How many requests the kernel may keep in flight. This bounds the
        // writeback burst a streaming writer can hand over: with a small value
        // the kernel releases dirty pages a few at a time, so a later fsync
        // still has most of the file to submit and the write phase looks fast
        // while the barrier does the work. The ceiling is the u16 maximum the
        // INIT reply can express. A burst does not starve statfs/getattr: those
        // requests come from unrelated senders and are answered by pool threads
        // that never wait for a commit.
        let background = std::env::var("ARGOSFS_FUSE_MAX_BACKGROUND")
            .ok()
            .and_then(|v| v.parse::<u16>().ok())
            .filter(|n| (8..=256).contains(n))
            .unwrap_or(256);
        let _ = cfg.set_max_background(background);
        let _ = cfg.set_congestion_threshold(background * 3 / 4);
        let _ = cfg.set_max_readahead(1024 * 1024);
        Ok(())
    }
    fn destroy(&mut self) {
        if let Some(mut worker) = self.autopilot_worker.take() {
            worker.shutdown();
        }
        self.writes.shutdown();
        self.creates.shutdown();
        self.workers.shutdown();
        self.readahead.shutdown();
        if let Some(mut worker) = self.deferred_worker.take() {
            worker.shutdown();
        }
        let mut s = self.state.write();
        s.shutting_down = true;
        s.lookups.get_mut().clear();
        s.handles.clear();
        if let Err(e) = s.fs.set_deferred_metadata(false) {
            eprintln!("unmount deferred metadata: {e}");
        }
        let State { fs, view, .. } = &mut *s;
        while matches!(fs.recover_orphans(view,128),Ok(n) if n>0) {}
        if let Err(e) = s.fs.sync() {
            eprintln!("unmount sync: {e}");
        }
    }
    fn lookup(&self, req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let who = Identity::request(req);
        let name = name.to_owned();
        let state = self.state.clone();
        let kernel_posix_acl = self.kernel_posix_acl;
        self.workers.submit(move || {
            // Hold a shared namespace guard until the lookup reference is
            // recorded. Unlink/rename still exclude this operation.
            let s = state.read();
            let result = (|| {
                let directory = s.stat(parent.0)?;
                who.check(&directory, EXECUTE)?;
                let entry_ttl = attribute_ttl(kernel_posix_acl, &directory);
                let id = match name.as_bytes() {
                    b"." => return Ok((Some(directory), entry_ttl)),
                    b".." => Some(directory.parent),
                    _ => s
                        .namespace_cache
                        .lookup(&s.fs, &s.view, parent.0, name.as_bytes())?,
                };
                Ok((id.map(|id| s.stat(id)).transpose()?, entry_ttl))
            })();
            match result {
                Ok((Some(n), entry_ttl)) => {
                    s.lookup_ref(n.id);
                    let attr_ttl = attribute_ttl(kernel_posix_acl, &n);
                    reply.entry_with_ttls(
                        &attr_ttl,
                        &entry_ttl.min(attr_ttl),
                        &attr(&n),
                        Generation(0),
                    );
                }
                // The exclusive lease prevents out-of-band namespace changes.
                // Linux VFS invalidates dentries on create/link/rename/unlink.
                // Never cache a denial or an ordered-ACL lookup.
                Ok((None, entry_ttl)) if !entry_ttl.is_zero() => reply.negative(&entry_ttl),
                Ok((None, _)) => reply.error(Errno::from_i32(libc::ENOENT)),
                Err(e) => reply.error(errno(&e)),
            }
        });
    }
    fn forget(&self, req: &Request, ino: INodeNo, nlookup: u64) {
        self.batch_forget(req, &[(ino, nlookup)]);
    }
    fn batch_forget(&self, _: &Request, entries: &[(INodeNo, u64)]) {
        let state = self.state.clone();
        let entries = entries.to_vec();
        self.workers.submit(move || {
            let mut s = state.write();
            for (ino, nlookup) in entries {
                {
                    let lookups = s.lookups.get_mut();
                    if let Some(n) = lookups.get_mut(&ino.0) {
                        *n = n.saturating_sub(nlookup);
                        if *n == 0 {
                            lookups.remove(&ino.0);
                        }
                    }
                }
                if let Err(e) = s.reap(ino.0) {
                    eprintln!("metadata orphan reap: {e}");
                }
            }
        });
    }
    fn getattr(&self, req: &Request, ino: INodeNo, _: Option<FileHandle>, reply: ReplyAttr) {
        let who = Identity::request(req);
        let state = self.state.clone();
        let kernel_posix_acl = self.kernel_posix_acl;
        self.workers.submit(move || {
            match state.read().stat(ino.0).and_then(|n| {
                who.check(&n, READ_ATTRIBUTES)?;
                Ok(n)
            }) {
                Ok(n) => reply.attr(&attribute_ttl(kernel_posix_acl, &n), &attr(&n)),
                Err(e) => reply.error(errno(&e)),
            }
        });
    }
    fn access(&self, req: &Request, ino: INodeNo, mask: AccessFlags, reply: ReplyEmpty) {
        let who = Identity::request(req);
        let state = self.state.clone();
        self.workers.submit(move || {
            // A FUSE access reply is empty: success means every requested bit is
            // granted, so a partial grant must nevertheless fail.
            let result = state.read().stat(ino.0).and_then(|n| {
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
        });
    }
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
        let kernel_posix_acl = self.kernel_posix_acl;
        let state = self.state.clone();
        self.workers.submit(move || {
            let mut s = state.write();
            let result = (|| {
                let n = s.stat(ino.0)?;
                let acl_authorized = n.nfs4_acl.is_some();
                let owner_or_root = who.uid == 0 || who.uid == n.uid;
                if let Some(mode) = mode {
                    // Without HANDLE_KILLPRIV, Linux performs privilege-bit
                    // removal before an unprivileged write via SETATTR(MODE).
                    // POSIX ACL negotiation enables default_permissions:
                    // explicit chmod has already passed setattr_prepare.
                    // Permit only a write-authorized removal of existing
                    // set-id bits, never a grant or an ordered-ACL bypass.
                    let requested = mode & 0o7777;
                    let removed = n.mode & !requested;
                    let kill_setid = kernel_posix_acl
                        && !acl_authorized
                        && n.kind == NamespaceKind::File
                        && uid.is_none()
                        && gid.is_none()
                        && size.is_none()
                        && atime.is_none()
                        && mtime.is_none()
                        && requested & !n.mode == 0
                        && removed != 0
                        && removed & !0o6000 == 0;
                    if kill_setid && !owner_or_root {
                        who.check(&n, WRITE_DATA)?;
                    } else {
                        who.check(&n, WRITE_ACL)?;
                    }
                }
                if uid.is_some() || gid.is_some() {
                    who.check(&n, WRITE_OWNER)?;
                    // A non-root owner cannot give the inode away. A group
                    // change must retain the group or select one of the
                    // caller's authenticated groups.
                    if who.uid != 0
                        && (!owner_or_root
                            || uid.is_some_and(|u| u != n.uid)
                            || gid.is_some_and(|g| {
                                g != n.gid
                                    && g != who.gid
                                    && !who.groups().is_some_and(|groups| groups.contains(&g))
                            }))
                    {
                        return Err(ArgosError::PermissionDenied("owner change denied".into()));
                    }
                }
                if atime.is_some() || mtime.is_some() {
                    if acl_authorized {
                        who.check(&n, WRITE_ATTRIBUTES)?;
                    } else if !owner_or_root && !s.kernel_writeback {
                        // POSIX permits a writable non-owner to set both
                        // times to now, but never arbitrary explicit times.
                        let now = matches!(atime, Some(TimeOrNow::Now))
                            && matches!(mtime, Some(TimeOrNow::Now));
                        if !now {
                            return Err(ArgosError::PermissionDenied(
                                "explicit times require ownership".into(),
                            ));
                        }
                        who.check(&n, WRITE_DATA)?;
                    } else if !owner_or_root {
                        // FUSE_POSIX_ACL negotiation enables kernel
                        // default_permissions, including setattr_prepare.
                        // Linux writeback can supply concrete timestamps
                        // for authorized UTIME_NOW and internal writeback.
                        // Without that negotiation this exception is unsafe.
                        who.check(&n, WRITE_DATA)?;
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
                } else if size.is_some() {
                    who.check(&n, WRITE_DATA)?;
                }
                let State {
                    fs, view, layout, ..
                } = &mut *s;
                let updated = fs.update_inode_from_stat(
                    view,
                    n.clone(),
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
                Ok(updated)
            })();
            match result {
                Ok(n) => reply.attr(&TTL, &attr(&n)),
                Err(e) => reply.error(errno(&e)),
            }
        });
    }
    fn open(&self, req: &Request, ino: INodeNo, flags: OpenFlags, reply: ReplyOpen) {
        let who = Identity::request(req);
        let open_flags = self.cache_mode.open_flags(flags.0);
        let state = self.state.clone();
        self.workers.submit(move || {
            let mut s = state.write();
            let result = (|| {
                let node = s.stat(ino.0)?;
                who.check(&node, open_mask(flags.0))?;
                if node.kind != NamespaceKind::File {
                    return Err(ArgosError::IsDirectory(ino.0.to_string()));
                }
                if flags.0 & libc::O_TRUNC != 0 && flags.0 & libc::O_ACCMODE != libc::O_RDONLY {
                    let State {
                        fs, view, layout, ..
                    } = &mut *s;
                    fs.truncate(view, ino.0, 0, layout)?;
                    s.maintenance();
                }
                s.handle(ino.0, flags.0, false)
            })();
            match result {
                // Serve from the page cache so shared writable `mmap`, readahead
                // and `copy_file_range` work. The certified commit still runs
                // synchronously on write/fsync/flush; the cache is only a staging
                // view of data that has not yet been handed to `write`.
                Ok(h) => reply.opened(h, open_flags),
                Err(e) => reply.error(errno(&e)),
            }
        });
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
        let who = Identity::request(req);
        let state = self.state.clone();
        self.workers.submit(move || {
            if mode != libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE {
                reply.error(Errno::EOPNOTSUPP);
                return;
            }
            let mut s = state.write();
            if s.get(ino, fh, false)
                .is_none_or(|h| h.flags & libc::O_ACCMODE == libc::O_RDONLY)
            {
                reply.error(Errno::EBADF);
                return;
            }
            if let Err(e) = s.stat(ino.0).and_then(|n| who.check(&n, WRITE_DATA)) {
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
        });
    }
    fn lseek(
        &self,
        _: &Request,
        ino: INodeNo,
        fh: FileHandle,
        offset: i64,
        whence: i32,
        reply: ReplyLseek,
    ) {
        let state = self.state.clone();
        self.workers.submit(move || {
            let s = state.read();
            if s.kernel_writeback {
                reply.error(Errno::ENOSYS);
                return;
            }
            if s.get(ino, fh, false).is_none() {
                reply.error(Errno::EBADF);
                return;
            }
            if offset < 0 {
                reply.error(Errno::EINVAL);
                return;
            }
            match s
                .fs
                .seek_data_or_hole(&s.view, ino.0, offset as u64, whence)
            {
                Ok(n) => match i64::try_from(n) {
                    Ok(n) => reply.offset(n),
                    Err(_) => reply.error(Errno::EOVERFLOW),
                },
                Err(e) => reply.error(errno(&e)),
            }
        });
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
        let state = self.state.clone();
        let readahead = self.readahead.clone();
        self.workers.submit(move || {
            let s = state.read();
            s.read_activity.fetch_add(1, Ordering::Relaxed);
            if s.get(ino, fh, false)
                .is_none_or(|h| h.flags & libc::O_ACCMODE == libc::O_WRONLY && !s.kernel_writeback)
            {
                reply.error(Errno::EBADF);
                return;
            }
            match s.fs.read_at_demand(&s.view, ino.0, offset, size as usize) {
                Ok(data) => {
                    let len = data.len();
                    let block = s.fs.block_size();
                    reply.data(&data);
                    drop(s);
                    readahead.schedule(fh.0, offset, len, block, move |start, length| {
                        // Do not queue behind a writer or a maintenance transaction.
                        if let Some(s) = state.try_read() {
                            if !s.shutting_down && s.get(ino, fh, false).is_some() {
                                let _ = s.fs.prefetch_at(&s.view, ino.0, start, length);
                            }
                        }
                    });
                }
                Err(e) => reply.error(errno(&e)),
            }
        });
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
        let who = Identity::request(req);
        let state = self.state.clone();
        self.workers.submit(move || {
            let mut s = state.write();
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
                        "copy_file_range requires a readable source and writable destination"
                            .into(),
                    ));
                }
                who.check(&s.stat(ino_in.0)?, READ_DATA)?;
                who.check(&s.stat(ino_out.0)?, WRITE_DATA)?;
                let len = len.min(u32::MAX as u64);
                let in_end = offset_in
                    .checked_add(len)
                    .ok_or_else(|| ArgosError::Invalid("source range overflow".into()))?;
                let out_end = offset_out
                    .checked_add(len)
                    .ok_or_else(|| ArgosError::Invalid("destination range overflow".into()))?;
                if ino_in == ino_out && offset_in < out_end && offset_out < in_end {
                    return Err(ArgosError::Invalid("overlapping copy ranges".into()));
                }
                if len == 0 {
                    return Ok(0usize);
                }
                // Share complete immutable blocks; only unaligned edges or
                // incompatible placement classes need actual payload copies.
                const CHUNK: u64 = 2 * 1024 * 1024;
                let mut copied = 0u64;
                while copied < len {
                    let State {
                        fs, view, layout, ..
                    } = &mut *s;
                    match fs.clone_aligned_range(
                        view,
                        (ino_in.0, offset_in + copied),
                        (ino_out.0, offset_out + copied),
                        len - copied,
                        layout,
                    ) {
                        Ok(Some(0)) => break,
                        Ok(Some(n)) => {
                            copied += n as u64;
                            continue;
                        }
                        Ok(None) => {}
                        Err(e) if copied == 0 || fs.configuration_fenced() => return Err(e),
                        Err(_) => break,
                    }
                    let block = fs.block_size();
                    let mut want = (len - copied).min(CHUNK);
                    let from = (offset_in + copied) % block;
                    if from != 0 && from == (offset_out + copied) % block {
                        want = want.min(block - from);
                    }
                    let data =
                        match s
                            .fs
                            .read_at(&s.view, ino_in.0, offset_in + copied, want as usize)
                        {
                            Ok(data) => data,
                            Err(_) if copied > 0 => break,
                            Err(e) => return Err(e),
                        };
                    if data.is_empty() {
                        break;
                    }
                    let n = data.len();
                    let State {
                        fs, view, layout, ..
                    } = &mut *s;
                    match fs.write_at(view, ino_out.0, offset_out + copied, &data, layout) {
                        Ok(written) => copied += written as u64,
                        Err(e) if copied == 0 || fs.configuration_fenced() => return Err(e),
                        Err(_) => break,
                    }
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
        });
    }
    fn write(
        &self,
        _: &Request,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        data: Vec<u8>,
        _: WriteFlags,
        _: OpenFlags,
        _: Option<LockOwner>,
        reply: ReplyWrite,
    ) {
        self.writes
            .submit(ino, fh, offset, data, move |result| match result {
                Ok(n) => reply.written(n as u32),
                Err(err) => reply.error(err),
            });
    }
    fn flush(&self, _: &Request, ino: INodeNo, fh: FileHandle, _: LockOwner, reply: ReplyEmpty) {
        let state = self.state.clone();
        self.workers.submit(move || {
            let mut s = state.write();
            empty(reply, s.flush_handle(ino, fh));
        });
    }
    fn fsyncdir(&self, _: &Request, ino: INodeNo, fh: FileHandle, _: bool, reply: ReplyEmpty) {
        let state = self.state.clone();
        self.workers.submit(move || {
            let mut s = state.write();
            if s.get(ino, fh, true).is_none() {
                reply.error(Errno::EBADF);
                return;
            }
            empty(reply, s.sync_request());
        });
    }
    fn syncfs(&self, _: &Request, _: INodeNo, reply: ReplyEmpty) {
        let state = self.state.clone();
        self.workers
            .submit(move || empty(reply, state.write().sync_request()));
    }
    fn fsync(&self, _: &Request, ino: INodeNo, fh: FileHandle, _: bool, reply: ReplyEmpty) {
        let state = self.state.clone();
        self.workers.submit(move || {
            let mut s = state.write();
            if s.get(ino, fh, false).is_none() {
                reply.error(Errno::EBADF);
                return;
            }
            empty(reply, s.sync_request());
        });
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
        let state = self.state.clone();
        self.workers.submit(move || {
            let mut s = state.write();
            if s.get(ino, fh, false).is_none() {
                reply.error(Errno::EBADF);
                return;
            }
            s.handles.remove(&fh.0);
            empty(reply, s.reap(ino.0));
        });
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
        let open_flags = self.cache_mode.open_flags(flags);
        let kernel_posix_acl = self.kernel_posix_acl;
        self.creates.submit(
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
            move |result| match result {
                Ok((n, h)) => reply.created(
                    &attribute_ttl(kernel_posix_acl, &n),
                    &attr(&n),
                    Generation(0),
                    h,
                    open_flags,
                ),
                Err(e) => reply.error(e),
            },
        );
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
        let state = self.state.clone();
        self.workers.submit(move || {
            let mut s = state.write();
            let result = (|| {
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
        let state = self.state.clone();
        self.workers.submit(move || {
            let mut s = state.write();
            let result = (|| {
                who.create(&s.stat(parent.0)?, NamespaceKind::Directory)?;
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
    }
    fn unlink(&self, req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let who = Identity::request(req);
        let name = name.to_owned();
        let state = self.state.clone();
        self.workers.submit(move || {
            empty(reply, state.write().remove(&who, parent.0, &name, false));
        });
    }
    fn rmdir(&self, req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let who = Identity::request(req);
        let name = name.to_owned();
        let state = self.state.clone();
        self.workers.submit(move || {
            empty(reply, state.write().remove(&who, parent.0, &name, true));
        });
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
        let state = self.state.clone();
        self.workers.submit(move || {
            let mut s = state.write();
            let result = (|| {
                if !flags.is_empty()
                    && flags != RenameFlags::RENAME_NOREPLACE
                    && flags != RenameFlags::RENAME_EXCHANGE
                {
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
                if flags == RenameFlags::RENAME_EXCHANGE {
                    let target = s
                        .stat(target.ok_or_else(|| {
                            ArgosError::NotFound("exchange destination".into())
                        })?)?;
                    who.create(&s.stat(parent.0)?, target.kind)?;
                    let State { fs, view, .. } = &mut *s;
                    fs.exchange(view, parent.0, &name, newparent.0, &newname)?;
                    s.maintenance();
                    return Ok(());
                }
                let preserve = target.is_some_and(|id| s.held(id));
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
        let state = self.state.clone();
        self.workers.submit(move || {
            let mut s = state.write();
            let result = (|| {
                who.create(&s.stat(newparent.0)?, NamespaceKind::File)?;
                // NFSv4 links need APPEND_DATA on the target itself, not just
                // the destination directory.
                who.check(&s.stat(ino.0)?, APPEND_DATA)?;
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
        let state = self.state.clone();
        self.workers.submit(move || {
            let mut s = state.write();
            let result = (|| {
                who.create(&s.stat(parent.0)?, NamespaceKind::Symlink)?;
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
    }
    fn readlink(&self, req: &Request, ino: INodeNo, reply: ReplyData) {
        let who = Identity::request(req);
        let state = self.state.clone();
        self.workers.submit(move || {
            let s = state.read();
            match s
                .stat(ino.0)
                .and_then(|n| who.check(&n, READ_DATA))
                .and_then(|_| s.fs.readlink(&s.view, ino.0))
            {
                Ok(data) => reply.data(&data),
                Err(e) => reply.error(errno(&e)),
            }
        });
    }
    fn opendir(&self, req: &Request, ino: INodeNo, flags: OpenFlags, reply: ReplyOpen) {
        let who = Identity::request(req);
        let state = self.state.clone();
        self.workers.submit(move || {
            let mut s = state.write();
            let result = (|| {
                let node = s.stat(ino.0)?;
                who.check(&node, READ_DATA)?;
                if node.kind != NamespaceKind::Directory {
                    return Err(ArgosError::NotDirectory(ino.0.to_string()));
                }
                s.handle(ino.0, flags.0, true)
            })();
            match result {
                Ok(h) => reply.opened(h, FopenFlags::empty()),
                Err(e) => reply.error(errno(&e)),
            }
        });
    }
    fn releasedir(
        &self,
        _: &Request,
        ino: INodeNo,
        fh: FileHandle,
        _: OpenFlags,
        reply: ReplyEmpty,
    ) {
        let state = self.state.clone();
        self.workers.submit(move || {
            let mut s = state.write();
            if s.get(ino, fh, true).is_none() {
                reply.error(Errno::EBADF);
                return;
            }
            s.handles.remove(&fh.0);
            empty(reply, s.reap(ino.0));
        });
    }
    fn readdir(
        &self,
        _: &Request,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
        let state = self.state.clone();
        self.workers.submit(move || {
            let s = state.read();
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
                    let (start, page) = s
                        .namespace_cache
                        .directory_page(&s.fs, &s.view, ino.0, index)?;
                    let (entries, more) = page.as_ref();
                    let skip = (index - start) as usize;
                    if skip >= entries.len() {
                        return Ok(());
                    }
                    for (name, id) in &entries[skip..] {
                        let n = s.stat(*id)?;
                        index = index.checked_add(1).ok_or_else(|| {
                            ArgosError::Invalid("directory cookie overflow".into())
                        })?;
                        if reply.add(INodeNo(*id), index + 2, kind(&n), OsStr::from_bytes(name)) {
                            return Ok(());
                        }
                    }
                    if !*more {
                        return Ok(());
                    }
                }
            })();
            match result {
                Ok(()) => reply.ok(),
                Err(e) => reply.error(errno(&e)),
            }
        });
    }
    fn readdirplus(
        &self,
        req: &Request,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        mut reply: ReplyDirectoryPlus,
    ) {
        if !self.kernel_posix_acl {
            reply.error(Errno::ENOSYS);
            return;
        }
        let who = Identity::request(req);
        let state = self.state.clone();
        self.workers.submit(move || {
            let s = state.read();
            if s.get(ino, fh, true).is_none() {
                reply.error(Errno::EBADF);
                return;
            }
            let mut accepted = Vec::new();
            let result = (|| -> Result<()> {
                let node = s.stat(ino.0)?;
                who.check(&node, READ_DATA)?;
                // Search permission is needed to prime name/attribute entries.
                // With kernel permissions active, fallback to ordinary
                // READDIR is preferable to leaking cached inaccessible attrs.
                let search = who.check(&node, EXECUTE).is_ok();
                let ttl = if search {
                    attribute_ttl(true, &node)
                } else {
                    TTL
                };
                if offset == 0 && reply.add(ino, 1, ".", &ttl, &attr(&node), Generation(0)) {
                    return Ok(());
                }
                if offset <= 1 {
                    let parent = s.stat(node.parent)?;
                    if reply.add(
                        INodeNo(node.parent),
                        2,
                        "..",
                        &ttl,
                        &attr(&parent),
                        Generation(0),
                    ) {
                        return Ok(());
                    }
                }
                let mut index = offset.saturating_sub(2);
                loop {
                    let (start, page) = s
                        .namespace_cache
                        .directory_page(&s.fs, &s.view, ino.0, index)?;
                    let (entries, more) = page.as_ref();
                    let skip = (index - start) as usize;
                    if skip >= entries.len() {
                        return Ok(());
                    }
                    for (name, id) in &entries[skip..] {
                        let n = s.stat(*id)?;
                        index = index.checked_add(1).ok_or_else(|| {
                            ArgosError::Invalid("directory cookie overflow".into())
                        })?;
                        let ttl = ttl.min(attribute_ttl(true, &n));
                        if reply.add(
                            INodeNo(*id),
                            index + 2,
                            OsStr::from_bytes(name),
                            &ttl,
                            &attr(&n),
                            Generation(0),
                        ) {
                            return Ok(());
                        }
                        accepted.push(*id);
                    }
                    if !*more {
                        return Ok(());
                    }
                }
            })();
            match result {
                Ok(()) => {
                    for id in accepted {
                        s.lookup_ref(id);
                    }
                    reply.ok();
                }
                Err(e) => reply.error(errno(&e)),
            }
        });
    }
    fn statfs(&self, _: &Request, _: INodeNo, reply: ReplyStatfs) {
        match self.statfs.lock().values {
            Some((blocks, free_blocks, free_files)) => reply.statfs(
                blocks,
                free_blocks,
                free_blocks,
                0,
                free_files,
                4096,
                255,
                4096,
            ),
            None => reply.error(Errno::EIO),
        }
    }
    fn getxattr(&self, req: &Request, ino: INodeNo, name: &OsStr, size: u32, reply: ReplyXattr) {
        let who = Identity::request(req);
        let name = name.to_owned();
        let state = self.state.clone();
        self.workers.submit(move || {
            let s = state.read();
            let result = name
                .to_str()
                .ok_or_else(|| ArgosError::NoData("xattr name".into()))
                .and_then(|name| {
                    if !matches!(
                        name,
                        crate::acl::POSIX_ACL_ACCESS_XATTR | crate::acl::POSIX_ACL_DEFAULT_XATTR
                    ) {
                        who.check(&s.stat(ino.0)?, xattr_mask(name, false))?;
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
        });
    }
    fn listxattr(&self, req: &Request, ino: INodeNo, size: u32, reply: ReplyXattr) {
        let who = Identity::request(req);
        let state = self.state.clone();
        self.workers.submit(move || {
            let s = state.read();
            match s
                .stat(ino.0)
                .and_then(|n| who.check(&n, READ_NAMED_ATTRS))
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
        });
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
        let state = self.state.clone();
        self.workers.submit(move || {
            let mut s = state.write();
            let result = (|| {
                let n = s.stat(ino.0)?;
                if who.uid != 0 && (name.starts_with("trusted.") || name.starts_with("security.")) {
                    return Err(ArgosError::PermissionDenied(
                        "privileged xattr requires root".into(),
                    ));
                }
                if n.nfs4_acl.is_none() && who.uid != 0 && who.uid != n.uid {
                    return Err(ArgosError::PermissionDenied("xattr owner required".into()));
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
    }
    fn removexattr(&self, req: &Request, ino: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let who = Identity::request(req);
        let Some(name) = name.to_str() else {
            reply.error(Errno::EINVAL);
            return;
        };
        let name = name.to_owned();
        let state = self.state.clone();
        self.workers.submit(move || {
            let mut s = state.write();
            let result = (|| {
                let n = s.stat(ino.0)?;
                if who.uid != 0 && (name.starts_with("trusted.") || name.starts_with("security.")) {
                    return Err(ArgosError::PermissionDenied(
                        "privileged xattr requires root".into(),
                    ));
                }
                if n.nfs4_acl.is_none() && who.uid != 0 && who.uid != n.uid {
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
    }
}
pub fn mount(
    fs: ManagedFilesystem,
    view: String,
    layout: ObjectLayout,
    mountpoint: impl AsRef<Path>,
) -> Result<()> {
    let config = Config {
        n_threads: Some(
            std::env::var("ARGOSFS_FUSE_REQUEST_THREADS")
                .ok()
                .and_then(|v| v.parse::<usize>().ok())
                .map(|n| n.clamp(1, 64))
                .unwrap_or(8),
        ),
        mount_options: vec![
            MountOption::NoSuid,
            MountOption::NoDev,
            MountOption::FSName("argosfs".into()),
        ],
        ..Default::default()
    };
    crate::frontend::fuse::mount(ManagedWritable::new(fs, view, layout)?, mountpoint, &config)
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
    kernel_posix_acl: bool,
    metrics: Option<&str>,
) -> Result<()> {
    mount_pool_with_commit_options(
        pool,
        view,
        layout,
        mountpoint,
        socket,
        kernel_posix_acl,
        metrics,
        None,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn mount_pool_with_commit_options(
    pool: ManagedPool,
    view: String,
    layout: ObjectLayout,
    mountpoint: impl AsRef<Path>,
    socket: Option<&Path>,
    kernel_posix_acl: bool,
    metrics: Option<&str>,
    deferred_commit_interval_ms: Option<u64>,
    deferred_commit_max_transactions: Option<u64>,
) -> Result<()> {
    let config = Config {
        n_threads: Some(
            std::env::var("ARGOSFS_FUSE_REQUEST_THREADS")
                .ok()
                .and_then(|v| v.parse::<usize>().ok())
                .map(|n| n.clamp(1, 64))
                .unwrap_or(8),
        ),
        mount_options: vec![
            MountOption::NoSuid,
            MountOption::NoDev,
            MountOption::FSName("argosfs".into()),
        ],
        ..Default::default()
    };
    mount_pool_with_config(
        pool,
        view,
        layout,
        mountpoint,
        socket,
        config,
        MountServices {
            monitor_only: false,
            metrics,
            cache_mode: if kernel_posix_acl {
                CacheMode::Auto
            } else {
                CacheMode::Buffered
            },
            kernel_posix_acl,
            deferred_commit_interval_ms,
            deferred_commit_max_transactions,
            verify_write: Default::default(),
        },
    )
}

pub(crate) struct MountServices<'a> {
    pub monitor_only: bool,
    pub metrics: Option<&'a str>,
    pub cache_mode: CacheMode,
    pub kernel_posix_acl: bool,
    /// Mount-time deferred commit overrides. `None` inherits the pool's
    /// persisted default (or the built-in default on older pools).
    pub deferred_commit_interval_ms: Option<u64>,
    pub deferred_commit_max_transactions: Option<u64>,
    /// How much of each fresh payload write is read back before the
    /// referencing metadata is published. Non-strict mounts default to
    /// background verification by Autopilot; `-o verify_write` restores
    /// foreground sampling and `-o verify_write=full` a complete re-read for
    /// qualification runs.
    pub verify_write: Option<crate::storage::raw::paged_metadata::objects::WriteVerification>,
}

pub(crate) fn mount_pool_with_config(
    pool: ManagedPool,
    view: String,
    layout: ObjectLayout,
    mountpoint: impl AsRef<Path>,
    socket: Option<&Path>,
    config: Config,
    services: MountServices<'_>,
) -> Result<()> {
    let mut filesystem = ManagedWritable::new_pool(pool, view, layout)?;
    let performance_metrics = filesystem.performance_metrics();
    apply_deferred_commit_override(
        &mut filesystem.deferred_commit_policy,
        services.deferred_commit_interval_ms,
        services.deferred_commit_max_transactions,
    )?;
    filesystem.verify_write = services.verify_write;
    filesystem.cache_mode = services.cache_mode;
    filesystem.kernel_posix_acl = services.kernel_posix_acl;
    filesystem.strict_durability |= config
        .mount_options
        .iter()
        .any(|o| matches!(o, MountOption::Sync | MountOption::DirSync));
    let MountServices {
        monitor_only,
        metrics,
        ..
    } = services;
    let _metrics = metrics
        .map(|listen| {
            let state = filesystem.state.clone();
            let counters = state.read().counters.clone();
            super::metrics::MountedMetricsServer::start_managed(listen, move |scope| {
                let mut result = super::metrics::render_managed_counters(*counters.lock());
                if scope == super::metrics::MetricsScope::Commit {
                    result.push_str(&super::metrics::render_performance_metrics(
                        &performance_metrics,
                    ));
                } else {
                    let state = state.read();
                    if state.shutting_down {
                        return Err(ArgosError::Conflict("mount is shutting down".into()));
                    }
                    // Only the explicit /metrics/full endpoint may run the
                    // exhaustive namespace/tier audit. A normal scrape stays
                    // bounded and never holds the mount lock for an audit.
                    let full = scope == super::metrics::MetricsScope::Full;
                    let rendered = match &state.fs {
                        MountedFilesystem::Pool(pool) => super::metrics::render_pool(pool, full)?,
                        _ => super::metrics::render_managed(&state.fs, full)?,
                    };
                    result.push_str(&rendered);
                }
                Ok(result)
            })
        })
        .transpose()?;
    let _control = socket
        .map(|path| {
            if monitor_only {
                let state = filesystem.state.clone();
                control::Server::start_handler(path, move |request| {
                    let mut state = state.write();
                    if state.shutting_down {
                        return Err(ArgosError::Conflict("mount is shutting down".into()));
                    }
                    if matches!(request, ControlRequest::Audit) {
                        state.fs.flush_pending_metadata()?;
                    }
                    control::monitor_mounted(&state.fs, &state.view, request)
                })
            } else {
                control::Server::start(path, filesystem.state.clone(), Some(mountpoint.as_ref()))
            }
        })
        .transpose()?;
    crate::frontend::fuse::mount(filesystem, mountpoint, &config).map_err(ArgosError::Io)
}

#[cfg(test)]
mod tests {
    use super::{background_maintenance_steps, MAINTENANCE_QUIET_TICKS};

    #[test]
    fn deferred_maintenance_waits_for_quiet_readers() {
        assert_eq!(background_maintenance_steps(100, 19, 32, true), 0);
        assert_eq!(
            background_maintenance_steps(
                MAINTENANCE_QUIET_TICKS,
                MAINTENANCE_QUIET_TICKS,
                32,
                false
            ),
            0
        );
        assert_eq!(
            background_maintenance_steps(2, MAINTENANCE_QUIET_TICKS, 1, true),
            8
        );
        assert_eq!(
            background_maintenance_steps(0, MAINTENANCE_QUIET_TICKS, 31, true),
            0
        );
        assert_eq!(
            background_maintenance_steps(0, MAINTENANCE_QUIET_TICKS, 32, true),
            1
        );
    }
}
