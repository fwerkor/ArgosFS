use crate::error::Result;
use crate::util::{digest_hex, ensure_dir};
use parking_lot::Mutex;
use serde_json::json;
use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::hash::{Hash, Hasher};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::sync::Arc;
use std::thread::JoinHandle;

/// Default bounded in-memory tier floor (and fallback when host RAM is unknown).
pub(crate) const DEFAULT_MEMORY_LIMIT: usize = 64 * 1024 * 1024;
/// Upper bound for automatic in-memory L1 sizing from host RAM.
pub(crate) const MAX_AUTO_MEMORY_LIMIT: usize = 8 * 1024 * 1024 * 1024;
/// Default disposable on-disk tier. The mount path still honors
/// `ARGOSFS_L2_CACHE_BYTES` and `ARGOSFS_DISABLE_L2_CACHE`.
pub(crate) const DEFAULT_L2_LIMIT: u64 = 8 * 1024 * 1024 * 1024;

/// Choose a mounted pool's default L1 RAM budget from host memory
/// (`MemTotal / 4`, clamped to `64 MiB .. 8 GiB`). Callers still honor
/// `ARGOSFS_MEMORY_CACHE_BYTES` when set explicitly.
pub(crate) fn default_memory_limit() -> usize {
    #[cfg(target_os = "linux")]
    if let Ok(text) = std::fs::read_to_string("/proc/meminfo") {
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("MemTotal:") {
                if let Some(kib) = rest
                    .split_whitespace()
                    .next()
                    .and_then(|v| v.parse::<u64>().ok())
                {
                    let quarter = (kib.saturating_mul(1024) / 4) as usize;
                    return quarter.clamp(DEFAULT_MEMORY_LIMIT, MAX_AUTO_MEMORY_LIMIT);
                }
            }
        }
    }
    DEFAULT_MEMORY_LIMIT
}

/// Base directory for raw-device L2 caches. Root uses `/var/cache/argosfs/blocks`;
/// unprivileged pools use the user's cache directory.
pub(crate) fn default_raw_cache_base() -> PathBuf {
    raw_block_cache_base(
        unsafe { libc::geteuid() },
        std::env::var_os("XDG_CACHE_HOME").as_deref().map(Path::new),
        std::env::var_os("HOME").as_deref().map(Path::new),
    )
}

/// Base directory for loop-image L2 caches, colocated with the images.
pub(crate) fn loop_cache_base(paths: &[PathBuf]) -> PathBuf {
    let mut root = paths
        .first()
        .and_then(|path| path.parent())
        .map(Path::to_path_buf)
        .unwrap_or_else(std::env::temp_dir);
    root.push(".argosfs-block-cache");
    root
}

/// Directory holding one pool's decoded-block cache.
///
/// `ARGOSFS_BLOCK_CACHE_DIR` names the base directory and takes precedence for
/// every backend. Raw and host pools use the system/user cache base; loop
/// images keep a colocated cache next to the images.
pub(crate) fn block_cache_root(
    pool_uuid: &str,
    backend: crate::types::BackendKind,
    paths: &[PathBuf],
) -> PathBuf {
    if let Some(root) = std::env::var_os("ARGOSFS_BLOCK_CACHE_DIR") {
        return PathBuf::from(root).join(pool_uuid);
    }
    match backend {
        crate::types::BackendKind::LoopBlock => loop_cache_base(paths).join(pool_uuid),
        crate::types::BackendKind::RawBlock | crate::types::BackendKind::Host => {
            default_raw_cache_base().join(pool_uuid)
        }
    }
}

pub(crate) fn raw_block_cache_base(uid: u32, xdg: Option<&Path>, home: Option<&Path>) -> PathBuf {
    if uid != 0 {
        if let Some(xdg) = xdg.filter(|path| path.is_absolute()) {
            return xdg.join("argosfs/blocks");
        }
        if let Some(home) = home.filter(|path| path.is_absolute()) {
            return home.join(".cache/argosfs/blocks");
        }
    }
    // No fallback to a device directory or a shared temporary directory.
    // An unwritable cache is optional; callers may override or disable L2.
    PathBuf::from("/var/cache/argosfs/blocks")
}

/// Once admitted, cached block bytes are immutable. Compute their trusted
/// digest *once* on admission rather than re-hashing every FUSE subrange read.
struct MemoryItem {
    data: Arc<[u8]>,
    blake3: String,
    legacy_sha256: Option<String>,
    last_used: u64,
    l1_score: u64,
    reused: bool,
}

impl MemoryItem {
    fn new(data: Arc<[u8]>, last_used: u64, l1_score: u64) -> Self {
        let blake3 = crate::util::content_hash_hex(&data);
        Self {
            data,
            blake3,
            legacy_sha256: None,
            last_used,
            l1_score,
            reused: false,
        }
    }

    /// Admit bytes whose canonical content digest was already verified by the
    /// decoder. This avoids hashing every decoded block a second time on the
    /// read hot path; the cache key/hit check still validates the digest.
    fn from_verified(data: Arc<[u8]>, last_used: u64, l1_score: u64, digest: &str) -> Self {
        let (blake3, legacy_sha256) = match digest.strip_prefix("sha256:") {
            Some(hex) => (String::new(), Some(hex.to_owned())),
            None => (digest.to_owned(), None),
        };
        Self {
            data,
            blake3,
            legacy_sha256,
            last_used,
            l1_score,
            reused: false,
        }
    }

    fn matches(&mut self, expected: Option<&str>) -> bool {
        let Some(expected) = expected else {
            return true;
        };
        if self.blake3 == expected {
            return true;
        }
        // Existing pools may use SHA-256 block hashes. Compute the legacy
        // digest at most once; a mismatched request is still invalidated.
        // v3 tags SHA-256 object digests as `sha256:<hex>`, while legacy
        // v2 callers passed bare hex, so accept both spellings.
        let expected = expected.strip_prefix("sha256:").unwrap_or(expected);
        self.legacy_sha256
            .get_or_insert_with(|| digest_hex(&self.data))
            == expected
    }
}

// Remember only fingerprints of recently rejected admissions. A bounded
// second-touch history keeps large one-pass scans off the L2 device without
// permanently excluding a newly hot working set.
const L2_GHOST_LIMIT: usize = 16_384;

#[derive(Default)]
struct GhostHistory {
    order: VecDeque<u64>,
    entries: BTreeSet<u64>,
}

impl GhostHistory {
    fn note(&mut self, path: &Path) -> bool {
        let fingerprint = eviction_score(path, 0);
        if !self.entries.insert(fingerprint) {
            return true;
        }
        self.order.push_back(fingerprint);
        if self.order.len() > L2_GHOST_LIMIT {
            self.entries.remove(&self.order.pop_front().unwrap());
        }
        false
    }
}

#[derive(Default)]
struct CacheInner {
    bytes: usize,
    prefetch_bytes: usize,
    prefetch_hits: u64,
    prefetch_inflight: BTreeSet<String>,
    prefetched: BTreeMap<String, MemoryItem>,
    items: BTreeMap<String, MemoryItem>,
    // Two ordered indices provide O(log N) hits, evictions and invalidation.
    // A VecDeque::retain scan on every hit used to become O(cache entries).
    order: BTreeMap<u64, String>,
    lru_clock: u64,
    l1_evict_floor: u64,
    // Track only in-flight L2 keys. Unrelated admissions must not invalidate
    // another key's verified L2 read, and tombstones cannot grow unbounded.
    inflight_l2: BTreeMap<String, InflightL2>,
    l2_loaded: bool,
    l2_bytes: u64,
    l2_hot_bytes: u64,
    l2_index: BTreeMap<PathBuf, L2Entry>,
    l2_clock: u64,
    l2_evict_seed: u64,
    l2_evict_floor: u64,
    l2_window_requests: u64,
    l2_window_hits: u64,
    l2_low_reuse_windows: u8,
    l2_freeze_stream: bool,
    hits: u64,
    misses: u64,
    l2_hits: u64,
    l2_writes: u64,
    l2_errors: u64,
    l2_ghost: GhostHistory,
    l2_ghost_rejected: u64,
    l2_ghost_hits: u64,
    l2_admission_frozen: u64,
    l2_admission_filtered: u64,
    l2_admission_oversize: u64,
    l2_evictions: u64,
    l2_loaded_items: u64,
    l2_loaded_bytes: u64,
    l2_pending_bytes: usize,
    l2_queue_dropped: u64,
}

impl CacheInner {
    fn begin_l2_read(&mut self, key: &str) -> u64 {
        let in_flight = self.inflight_l2.entry(key.to_owned()).or_default();
        in_flight.readers += 1;
        in_flight.generation
    }

    fn l2_generation_current(&self, key: &str, generation: u64) -> bool {
        self.inflight_l2
            .get(key)
            .is_some_and(|entry| entry.generation == generation)
    }

    fn finish_l2_read(&mut self, key: &str, generation: u64) -> bool {
        let in_flight = self
            .inflight_l2
            .get_mut(key)
            .expect("L2 read must be registered");
        let current = in_flight.generation == generation;
        in_flight.readers -= 1;
        if in_flight.readers == 0 {
            self.inflight_l2.remove(key);
        }
        current
    }

    fn note_key_mutation(&mut self, key: &str) {
        if let Some(in_flight) = self.inflight_l2.get_mut(key) {
            in_flight.generation = in_flight.generation.wrapping_add(1);
        }
    }

    fn note_prefix_mutation(&mut self, prefix: &str) {
        for (key, in_flight) in &mut self.inflight_l2 {
            if key.starts_with(prefix) {
                in_flight.generation = in_flight.generation.wrapping_add(1);
            }
        }
    }

    fn remove_prefetched(&mut self, key: &str) -> Option<MemoryItem> {
        let item = self.prefetched.remove(key)?;
        self.prefetch_bytes -= item.data.len();
        Some(item)
    }

    fn remove_memory(&mut self, key: &str) {
        if let Some(item) = self.items.remove(key) {
            self.bytes = self.bytes.saturating_sub(item.data.len());
            self.order.remove(&item.last_used);
        }
    }

    /// Detect a workload with real cache reuse. A one-shot sequential scan
    /// has a very low L2 hit ratio; a re-read pass hits a substantial sample.
    /// Freeze cold admissions only once reuse is demonstrated, then let the
    /// ratio fall again if a different workload arrives.
    fn record_l2_lookup(&mut self, hit: bool) {
        const WINDOW: u64 = 64;
        const FREEZE_RATIO: f64 = 0.03;
        self.l2_window_requests = self.l2_window_requests.saturating_add(1);
        if hit {
            self.l2_window_hits = self.l2_window_hits.saturating_add(1);
        }
        if self.l2_window_requests >= WINDOW {
            let ratio = self.l2_window_hits as f64 / self.l2_window_requests as f64;
            self.l2_freeze_stream = ratio >= FREEZE_RATIO;
            // A working set that has stopped reusing L2 must be able to
            // replace historically hot entries. Otherwise every cold
            // admission can evict itself forever when the cache is all hot.
            if self.l2_freeze_stream {
                self.l2_low_reuse_windows = 0;
            } else {
                self.l2_low_reuse_windows = self.l2_low_reuse_windows.saturating_add(1);
            }
            if self.l2_low_reuse_windows >= 8 {
                // Keep cold priorities stable across pruning batches, rotating
                // only after sustained low reuse so a new workload can adapt.
                // During the initial cold scan there is no hot population
                // to demote. Rotating its priority destroys the stable
                // sample and biases residency towards the tail of the scan.
                if self.l2_hot_bytes > 0 {
                    self.l2_evict_seed = self.l2_evict_seed.wrapping_add(1);
                    self.l2_evict_floor = 0;
                    for entry in self.l2_index.values_mut() {
                        entry.reused = false;
                    }
                    self.l2_hot_bytes = 0;
                }
                self.l2_low_reuse_windows = 0;
            }
            self.l2_window_requests = 0;
            self.l2_window_hits = 0;
        }
    }

    fn l2_second_touch(&mut self, path: &Path) -> bool {
        if self.l2_ghost.note(path) {
            self.l2_ghost_hits += 1;
            true
        } else {
            self.l2_ghost_rejected += 1;
            false
        }
    }

    fn next_tick(&mut self) -> u64 {
        if self.lru_clock == u64::MAX {
            // Extremely long-running mounts must not alias a prior tick.
            // Rebase the ordered indices without changing the LRU order.
            let mut rebased = BTreeMap::new();
            for (index, (_, key)) in std::mem::take(&mut self.order).into_iter().enumerate() {
                let tick = index as u64 + 1;
                if let Some(item) = self.items.get_mut(&key) {
                    item.last_used = tick;
                    rebased.insert(tick, key);
                }
            }
            self.order = rebased;
            self.lru_clock = self.order.len() as u64;
        }
        self.lru_clock += 1;
        self.lru_clock
    }

    fn touch(&mut self, key: &str) {
        let old_tick = self.items[key].last_used;
        self.order.remove(&old_tick);
        let tick = self.next_tick();
        self.items.get_mut(key).unwrap().last_used = tick;
        self.order.insert(tick, key.to_owned());
    }

    fn insert_memory(&mut self, key: &str, mut item: MemoryItem, limit: usize) {
        if limit == 0 || item.data.len() > limit {
            return;
        }
        let scan_resistant = limit >= DEFAULT_MEMORY_LIMIT;
        let target = limit.saturating_sub(limit / 16).max(1);
        if scan_resistant
            && !self.items.contains_key(key)
            && self.l1_evict_floor > 0
            && self.bytes.saturating_add(item.data.len()) > target
            && item.l1_score <= self.l1_evict_floor
        {
            return;
        }
        let was_reused = self.items.get(key).is_some_and(|old| old.reused);
        self.remove_memory(key);
        item.last_used = self.next_tick();
        item.reused |= was_reused;
        let tick = item.last_used;
        self.bytes = self.bytes.saturating_add(item.data.len());
        self.items.insert(key.to_owned(), item);
        self.order.insert(tick, key.to_owned());
        if self.bytes <= limit {
            return;
        }
        if !scan_resistant {
            while self.bytes > limit {
                let Some((_, oldest)) = self.order.pop_first() else {
                    break;
                };
                self.remove_memory(&oldest);
            }
            return;
        }
        // Scan-resistant batch eviction for large mounted L1 caches: evict
        // lowest-priority cold items first (raising l1_evict_floor so L1 keeps
        // a stable RAM sample disjoint from L2 across multi-pass scans), then
        // fall back to LRU among reused items.
        let mut cold = Vec::new();
        let mut hot = Vec::new();
        for (k, entry) in &self.items {
            if entry.reused {
                hot.push((entry.last_used, k.clone()));
            } else {
                cold.push((entry.l1_score, k.clone()));
            }
        }
        cold.sort_unstable();
        hot.sort_unstable();
        for (score, victim) in cold {
            if self.bytes <= target {
                break;
            }
            self.remove_memory(&victim);
            self.l1_evict_floor = self.l1_evict_floor.max(score);
        }
        for (_, victim) in hot {
            if self.bytes <= target {
                break;
            }
            self.remove_memory(&victim);
        }
    }
}

#[derive(Default)]
struct InflightL2 {
    readers: usize,
    generation: u64,
}

#[derive(Clone, Copy, Default)]
struct L2Entry {
    size: u64,
    touched: u64,
    /// Set when the entry was served from L2 at least once. Reused entries are
    /// protected from the random cold-entry eviction used for streaming scans.
    reused: bool,
}

fn eviction_score(path: &Path, seed: u64) -> u64 {
    let mut hasher = DefaultHasher::new();
    // The filename is the digest of the cache key; installation paths must
    // not influence which logical blocks survive a scan.
    path.file_name().hash(&mut hasher);
    seed.hash(&mut hasher);
    hasher.finish()
}

/// Bitwise complement of L2's seed-0 `eviction_score` for `key`, so a large
/// scan-resistant L1 RAM cache and the on-disk L2 cache retain **disjoint**
/// samples of a working set larger than either tier alone.
fn l1_eviction_score(key: &str) -> u64 {
    let digest = digest_hex(key.as_bytes());
    let name = format!("{digest}.blk");
    let mut hasher = DefaultHasher::new();
    Some(std::ffi::OsStr::new(&name)).hash(&mut hasher);
    0u64.hash(&mut hasher);
    !hasher.finish()
}

// Bound both queued jobs and their total retained payload.
const L2_QUEUE_ITEMS: usize = 32;
const L2_QUEUE_BYTES: usize = 32 * 1024 * 1024;

struct L2Admission {
    reused: bool,
    key: String,
    generation: u64,
    data: Arc<[u8]>,
}

struct L2Writer {
    sender: Option<SyncSender<L2Admission>>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for L2Writer {
    fn drop(&mut self) {
        // Drain accepted admissions on orderly shutdown. The worker owns
        // only a view of the cache state, never this sender.
        self.sender.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

pub struct BlockCache {
    root: PathBuf,
    memory_limit: usize,
    l2_limit: u64,
    inner: Arc<Mutex<CacheInner>>,
    // These byte counters must not take a second global cache lock on the
    // very hot direct-copy path. They reset on each volume open.
    direct_copy_bytes: Arc<AtomicU64>,
    l2_read_bytes: Arc<AtomicU64>,
    writer: Option<L2Writer>,
    // Serialize staged writes with administrative purge, including temporary files.
    l2_publication: Arc<Mutex<()>>,
}

impl BlockCache {
    pub fn new(root: impl AsRef<Path>, memory_limit: usize, l2_limit: u64) -> Self {
        let root = root.as_ref().to_path_buf();
        let _ = ensure_dir(&root);
        let l2_limit = configured_l2_limit(l2_limit);
        Self {
            root,
            memory_limit,
            l2_limit,
            inner: Arc::new(Mutex::new(CacheInner::default())),
            direct_copy_bytes: Arc::new(AtomicU64::new(0)),
            l2_read_bytes: Arc::new(AtomicU64::new(0)),
            writer: None,
            l2_publication: Arc::new(Mutex::new(())),
        }
    }

    /// Production volumes use bounded, non-blocking L2 admission. If a
    /// worker cannot be started, keep the verified synchronous fallback.
    pub fn new_async(root: impl AsRef<Path>, memory_limit: usize, l2_limit: u64) -> Self {
        let mut cache = Self::new(root, memory_limit, l2_limit);
        if cache.l2_limit == 0 {
            return cache;
        }
        let worker = Self {
            root: cache.root.clone(),
            memory_limit: cache.memory_limit,
            l2_limit: cache.l2_limit,
            inner: Arc::clone(&cache.inner),
            direct_copy_bytes: Arc::clone(&cache.direct_copy_bytes),
            l2_read_bytes: Arc::clone(&cache.l2_read_bytes),
            writer: None,
            l2_publication: Arc::clone(&cache.l2_publication),
        };
        let (sender, receiver) = mpsc::sync_channel::<L2Admission>(L2_QUEUE_ITEMS);
        match std::thread::Builder::new()
            .name("argosfs-l2-admission".into())
            .spawn(move || {
                for job in receiver {
                    let result =
                        worker.put_l2(&job.key, job.data, job.generation, Some(job.reused));
                    let mut inner = worker.inner.lock();
                    inner.finish_l2_read(&job.key, job.generation);
                    if result.is_err() {
                        inner.l2_errors += 1;
                    }
                }
            }) {
            Ok(thread) => {
                cache.writer = Some(L2Writer {
                    sender: Some(sender),
                    thread: Some(thread),
                })
            }
            Err(_) => cache.inner.lock().l2_errors += 1,
        }
        cache
    }

    /// Legacy full-block caller. Most FUSE reads should call `get_range`,
    /// which avoids allocating/copying a whole decoded stripe on cache hits.
    pub fn get(&self, key: &str, expected_sha: Option<&str>) -> Option<Vec<u8>> {
        self.get_shared(key, expected_sha).map(|data| data.to_vec())
    }

    /// Return only a validated contiguous section of an immutable cached
    /// decoded block. The expected total length prevents returning a truncated
    /// or outdated block. Bounds are checked even on L2 promotions.
    pub fn get_range(
        &self,
        key: &str,
        expected_sha: Option<&str>,
        expected_len: usize,
        start: usize,
        end: usize,
    ) -> Option<Vec<u8>> {
        if end < start || end > expected_len {
            return None;
        }
        let data = self.get_shared(key, expected_sha)?;
        if data.len() != expected_len {
            self.remove(key);
            return None;
        }
        Some(data[start..end].to_vec())
    }

    /// Copy directly into the caller's output. The cache mutex protects the
    /// lookup and LRU update only; the immutable Arc keeps the bytes alive
    /// after eviction or concurrent invalidation, without a temporary Vec.
    pub fn copy_range(
        &self,
        key: &str,
        expected_sha: Option<&str>,
        expected_len: usize,
        start: usize,
        destination: &mut [u8],
    ) -> bool {
        let Some(end) = start.checked_add(destination.len()) else {
            return false;
        };
        if end > expected_len {
            return false;
        }
        let Some(data) = self.get_shared(key, expected_sha) else {
            return false;
        };
        if data.len() != expected_len {
            self.remove(key);
            return false;
        }
        destination.copy_from_slice(&data[start..end]);
        self.direct_copy_bytes
            .fetch_add(destination.len() as u64, Ordering::Relaxed);
        true
    }

    fn get_shared(&self, key: &str, expected_sha: Option<&str>) -> Option<Arc<[u8]>> {
        let mut inner = self.inner.lock();
        if let Some(item) = inner.items.get_mut(key) {
            if item.matches(expected_sha) {
                item.reused = true;
                let data = Arc::clone(&item.data);
                inner.hits = inner.hits.saturating_add(1);
                inner.touch(key);
                return Some(data);
            }
            inner.note_key_mutation(key);
            inner.remove_memory(key);
        }
        if let Some(mut item) = inner.remove_prefetched(key) {
            if item.matches(expected_sha) {
                let data = Arc::clone(&item.data);
                inner.prefetch_hits += 1;
                inner.hits += 1;
                // Promote only a demanded, verified block into regular L1.
                inner.insert_memory(key, item, self.memory_limit);
                return Some(data);
            }
        }
        if self.l2_limit == 0 {
            inner.misses = inner.misses.saturating_add(1);
            return None;
        }
        // Mounted async caches own their L2 directory exclusively; once the
        // index is loaded, avoid a host filesystem open() + double lock on
        // every cold cache miss.
        if self.writer.is_some() && inner.l2_loaded {
            let path = self.l2_path(key);
            if !inner.l2_index.contains_key(&path) {
                inner.misses = inner.misses.saturating_add(1);
                inner.record_l2_lookup(false);
                return None;
            }
        }
        let generation = inner.begin_l2_read(key);
        drop(inner);

        let _ = self.load_l2_index();
        let path = self.l2_path(key);
        if self.writer.is_some() {
            let mut inner = self.inner.lock();
            if inner.l2_loaded && !inner.l2_index.contains_key(&path) {
                inner.finish_l2_read(key, generation);
                inner.misses = inner.misses.saturating_add(1);
                inner.record_l2_lookup(false);
                return None;
            }
        }
        // Disk I/O and all cryptographic work are done outside the global
        // cache lock. Immutable bytes cannot be mutated after admission.
        let candidate = std::fs::read(&path).ok().map(|data| {
            self.l2_read_bytes
                .fetch_add(data.len() as u64, Ordering::Relaxed);
            let score = if self.memory_limit >= DEFAULT_MEMORY_LIMIT {
                l1_eviction_score(key)
            } else {
                0
            };
            let mut item = MemoryItem::new(Arc::from(data), 0, score);
            let valid = item.matches(expected_sha);
            (item, valid)
        });

        let mut inner = self.inner.lock();
        if !inner.finish_l2_read(key, generation) {
            // This exact key was removed, replaced or prefix-invalidated
            // while its L2 file was read. Other keys do not affect this read.
            inner.misses = inner.misses.saturating_add(1);
            inner.record_l2_lookup(false);
            return None;
        }
        if let Some((item, valid)) = candidate {
            if valid {
                if let Some(latest) = inner.items.get_mut(key) {
                    if latest.matches(expected_sha) {
                        let data = Arc::clone(&latest.data);
                        inner.hits = inner.hits.saturating_add(1);
                        inner.touch(key);
                        return Some(data);
                    }
                    inner.remove_memory(key);
                }
                inner.l2_hits = inner.l2_hits.saturating_add(1);
                inner.l2_clock = inner.l2_clock.saturating_add(1);
                let touched = inner.l2_clock;
                let promoted = inner.l2_index.get_mut(&path).map(|entry| {
                    entry.touched = touched;
                    if entry.reused {
                        None
                    } else {
                        entry.reused = true;
                        Some(entry.size)
                    }
                });
                if let Some(Some(size)) = promoted {
                    inner.l2_hot_bytes = inner.l2_hot_bytes.saturating_add(size);
                }
                inner.record_l2_lookup(true);
                let data = Arc::clone(&item.data);
                inner.insert_memory(key, item, self.memory_limit);
                return Some(data);
            }
            // A corrupted on-disk L2 entry is never promoted. Keep the
            // key's mutation lock across deletion, so a concurrent put()
            // cannot have replaced it with a new key version meanwhile.
            let _ = std::fs::remove_file(&path);
            if let Some(entry) = inner.l2_index.remove(&path) {
                inner.l2_bytes = inner.l2_bytes.saturating_sub(entry.size);
                if entry.reused {
                    inner.l2_hot_bytes = inner.l2_hot_bytes.saturating_sub(entry.size);
                }
            }
        }
        inner.misses = inner.misses.saturating_add(1);
        inner.record_l2_lookup(false);
        None
    }

    // A volatile staging tier, separate from L1's hot population and L2's
    // persistent admissions. Speculation cannot evict demanded blocks or
    // write to the host cache device. It is bounded independently so deeper
    // multi-chunk read-ahead stays resident until the demanded read consumes
    // it, while small caches keep the historical 1/16 share.
    fn prefetch_limit(&self) -> usize {
        (self.memory_limit / 16).min(64 * 1024 * 1024)
    }

    /// Deduplicate speculative work without making demand reads depend on it.
    /// Returns true when this caller owns the prefetch claim.
    pub(crate) fn claim_prefetch(&self, key: &str, size: usize) -> bool {
        if size == 0 || size > self.prefetch_limit() {
            return false;
        }
        let mut inner = self.inner.lock();
        if inner.items.contains_key(key)
            || inner.prefetched.contains_key(key)
            || inner.prefetch_inflight.contains(key)
            || (self.l2_limit > 0 && inner.l2_index.contains_key(&self.l2_path(key)))
        {
            return false;
        }
        inner.prefetch_inflight.insert(key.to_owned());
        true
    }

    pub(crate) fn finish_prefetch(&self, key: &str) {
        let mut inner = self.inner.lock();
        inner.prefetch_inflight.remove(key);
    }

    #[allow(dead_code)]
    pub(crate) fn put_prefetched(&self, key: &str, data: &[u8]) {
        self.put_prefetched_inner(key, data, None);
    }

    pub(crate) fn put_prefetched_verified(&self, key: &str, data: &[u8], digest: &str) {
        self.put_prefetched_inner(key, data, Some(digest));
    }

    fn put_prefetched_inner(&self, key: &str, data: &[u8], digest: Option<&str>) {
        let limit = self.prefetch_limit();
        if data.is_empty() || data.len() > limit {
            return;
        }
        let score = if self.memory_limit >= DEFAULT_MEMORY_LIMIT {
            l1_eviction_score(key)
        } else {
            0
        };
        let arc: Arc<[u8]> = Arc::from(data);
        let mut item = match digest {
            Some(digest) => MemoryItem::from_verified(arc, 0, score, digest),
            None => MemoryItem::new(arc, 0, score),
        };
        let mut inner = self.inner.lock();
        if inner.items.contains_key(key) || inner.prefetched.contains_key(key) {
            return;
        }
        while inner.prefetch_bytes.saturating_add(data.len()) > limit {
            let Some(victim) = inner
                .prefetched
                .iter()
                .min_by_key(|(_, item)| item.last_used)
                .map(|(key, _)| key.clone())
            else {
                break;
            };
            inner.remove_prefetched(&victim);
        }
        item.last_used = inner.next_tick();
        inner.prefetch_bytes += data.len();
        inner.prefetched.insert(key.to_owned(), item);
    }

    pub fn put(&self, key: &str, data: &[u8]) -> Result<()> {
        self.put_inner(key, data, None)
    }

    pub(crate) fn put_verified(&self, key: &str, data: &[u8], digest: &str) -> Result<()> {
        self.put_inner(key, data, Some(digest))
    }

    fn put_inner(&self, key: &str, data: &[u8], digest: Option<&str>) -> Result<()> {
        if self.memory_limit == 0 && self.l2_limit == 0 {
            return Ok(());
        }
        let data: Arc<[u8]> = Arc::from(data);
        let l1_score = if self.memory_limit >= DEFAULT_MEMORY_LIMIT {
            l1_eviction_score(key)
        } else {
            0
        };
        let want_l1 = if self.memory_limit == 0 || data.len() > self.memory_limit {
            false
        } else if self.memory_limit >= DEFAULT_MEMORY_LIMIT {
            let inner = self.inner.lock();
            let target = self
                .memory_limit
                .saturating_sub(self.memory_limit / 16)
                .max(1);
            inner.items.contains_key(key)
                || inner.l1_evict_floor == 0
                || inner.bytes.saturating_add(data.len()) <= target
                || l1_score > inner.l1_evict_floor
        } else {
            true
        };
        let admission = want_l1.then(|| match digest {
            Some(digest) => MemoryItem::from_verified(Arc::clone(&data), 0, l1_score, digest),
            None => MemoryItem::new(Arc::clone(&data), 0, l1_score),
        });
        let mut inner = self.inner.lock();
        inner.note_key_mutation(key);
        inner.remove_prefetched(key);
        if let Some(item) = admission {
            inner.insert_memory(key, item, self.memory_limit);
        }
        if self.l2_limit == 0 {
            return Ok(());
        }
        if data.len() as u64 > self.l2_limit {
            inner.l2_admission_oversize += 1;
            return Ok(());
        }
        // Fill an empty L2 normally. Under pressure, admit only keys seen
        // again after rejection. Count queued bytes so a fast scanner cannot
        // overshoot the budget while the asynchronous writer catches up.
        let mut reused = false;
        if self.writer.is_some() && inner.l2_loaded {
            let path = self.l2_path(key);
            if !inner.l2_index.contains_key(&path) {
                let target = self.l2_limit.saturating_sub(self.l2_limit / 16).max(1);
                let projected = inner
                    .l2_bytes
                    .saturating_add(inner.l2_pending_bytes as u64)
                    .saturating_add(data.len() as u64);
                if projected > target {
                    if !inner.l2_second_touch(&path) {
                        return Ok(());
                    }
                    reused = true;
                }
            }
        }
        let generation = inner.begin_l2_read(key);
        if let Some(writer) = &self.writer {
            let len = data.len();
            if inner.l2_pending_bytes.saturating_add(len) <= L2_QUEUE_BYTES {
                let job = L2Admission {
                    reused,
                    key: key.to_owned(),
                    generation,
                    data,
                };
                // Hold accounting lock through try_send: the worker cannot
                // complete before its retained bytes are charged.
                if writer
                    .sender
                    .as_ref()
                    .expect("live writer")
                    .try_send(job)
                    .is_ok()
                {
                    inner.l2_pending_bytes += len;
                    return Ok(());
                }
            }
            inner.finish_l2_read(key, generation);
            inner.l2_queue_dropped += 1;
            return Ok(());
        }
        drop(inner);
        let result = self.put_l2(key, data, generation, None);
        let mut inner = self.inner.lock();
        inner.finish_l2_read(key, generation);
        if result.is_err() {
            inner.l2_errors += 1;
        }
        Ok(())
    }

    pub fn invalidate_prefix(&self, prefix: &str) {
        let mut inner = self.inner.lock();
        inner.note_prefix_mutation(prefix);
        let prefetched = inner
            .prefetched
            .keys()
            .filter(|key| key.starts_with(prefix))
            .cloned()
            .collect::<Vec<_>>();
        for key in prefetched {
            inner.remove_prefetched(&key);
        }
        let keys = inner
            .items
            .keys()
            .filter(|key| key.starts_with(prefix))
            .cloned()
            .collect::<Vec<_>>();
        for key in keys {
            inner.remove_memory(&key);
        }
    }

    pub fn remove(&self, key: &str) {
        let mut inner = self.inner.lock();
        inner.note_key_mutation(key);
        inner.remove_memory(key);
        inner.remove_prefetched(key);
        if self.l2_limit > 0 {
            let path = self.l2_path(key);
            // Serialize deletion with publication and index update so a
            // queued stale block cannot resurrect this entry.
            let _ = std::fs::remove_file(&path);
            if let Some(entry) = inner.l2_index.remove(&path) {
                inner.l2_bytes = inner.l2_bytes.saturating_sub(entry.size);
                if entry.reused {
                    inner.l2_hot_bytes = inner.l2_hot_bytes.saturating_sub(entry.size);
                }
            }
        }
    }

    pub fn stats(&self) -> BTreeMap<String, serde_json::Value> {
        let inner = self.inner.lock();
        let total = inner.hits + inner.misses + inner.l2_hits;
        BTreeMap::from([
            ("memory_limit".to_string(), json!(self.memory_limit)),
            ("l2_limit".to_string(), json!(self.l2_limit)),
            ("memory_items".to_string(), json!(inner.items.len())),
            ("memory_bytes".to_string(), json!(inner.bytes)),
            ("prefetch_bytes".to_string(), json!(inner.prefetch_bytes)),
            ("prefetch_hits".to_string(), json!(inner.prefetch_hits)),
            ("hits".to_string(), json!(inner.hits)),
            ("misses".to_string(), json!(inner.misses)),
            ("l2_hits".to_string(), json!(inner.l2_hits)),
            ("l2_writes".to_string(), json!(inner.l2_writes)),
            ("l2_errors".to_string(), json!(inner.l2_errors)),
            (
                "l2_pending_bytes".to_string(),
                json!(inner.l2_pending_bytes),
            ),
            (
                "l2_queue_dropped".to_string(),
                json!(inner.l2_queue_dropped),
            ),
            (
                "l2_admission_frozen".to_string(),
                json!(inner.l2_admission_frozen),
            ),
            (
                "l2_admission_filtered".to_string(),
                json!(inner.l2_admission_filtered),
            ),
            (
                "l2_admission_oversize".to_string(),
                json!(inner.l2_admission_oversize),
            ),
            (
                "l2_ghost_entries".to_string(),
                json!(inner.l2_ghost.entries.len()),
            ),
            (
                "l2_ghost_rejected".to_string(),
                json!(inner.l2_ghost_rejected),
            ),
            ("l2_ghost_hits".to_string(), json!(inner.l2_ghost_hits)),
            ("l2_evictions".to_string(), json!(inner.l2_evictions)),
            ("l2_loaded_items".to_string(), json!(inner.l2_loaded_items)),
            ("l2_loaded_bytes".to_string(), json!(inner.l2_loaded_bytes)),
            ("l2_bytes".to_string(), json!(inner.l2_bytes)),
            ("l2_items".to_string(), json!(inner.l2_index.len())),
            ("l2_hot_bytes".to_string(), json!(inner.l2_hot_bytes)),
            (
                "l2_hot_items".to_string(),
                json!(inner.l2_index.values().filter(|entry| entry.reused).count()),
            ),
            (
                "l2_stream_frozen".to_string(),
                json!(u8::from(inner.l2_freeze_stream)),
            ),
            (
                "direct_copy_bytes".to_string(),
                json!(self.direct_copy_bytes.load(Ordering::Relaxed)),
            ),
            (
                "l2_read_bytes".to_string(),
                json!(self.l2_read_bytes.load(Ordering::Relaxed)),
            ),
            (
                "hit_ratio".to_string(),
                json!(if total == 0 {
                    0.0
                } else {
                    (inner.hits + inner.l2_hits) as f64 / total as f64
                }),
            ),
        ])
    }

    fn l2_path(&self, key: &str) -> PathBuf {
        let digest = digest_hex(key.as_bytes());
        self.root.join(&digest[..2]).join(format!("{digest}.blk"))
    }

    /// The pool's L2 cache directory.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Current on-disk L2 footprint. This walks the cache directory and is
    /// meant for on-demand inspection, not the metrics hot path.
    pub fn disk_footprint(&self) -> Result<(u64, u64)> {
        Ok(cache_footprint(&self.root))
    }

    /// Drop every decoded block from L1 and L2.
    ///
    /// The caller must quiesce reads (for example by holding the metadata
    /// write lock) so a concurrent miss cannot re-admit plaintext after the
    /// clear. In-flight L2 reads keep their mutation tickets; they finish as
    /// misses against the removed files.
    pub fn clear(&self) -> Result<()> {
        let _publication = self.l2_publication.lock();
        let mut inner = self.inner.lock();
        inner.note_prefix_mutation("");
        {
            inner.items.clear();
            inner.prefetched.clear();
            inner.prefetch_bytes = 0;
            inner.order.clear();
            inner.bytes = 0;
            inner.l1_evict_floor = 0;
            inner.l2_index.clear();
            inner.l2_bytes = 0;
            inner.l2_hot_bytes = 0;
            inner.l2_evict_floor = 0;
            inner.l2_freeze_stream = false;
            inner.l2_ghost = GhostHistory::default();
            inner.l2_window_requests = 0;
            inner.l2_window_hits = 0;
            // The directory is about to be removed; do not rescan it.
            inner.l2_loaded = true;
            inner.l2_loaded_items = 0;
            inner.l2_loaded_bytes = 0;
        }
        match std::fs::remove_dir_all(&self.root) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
        ensure_dir(&self.root)?;
        Ok(())
    }

    fn stage_l2_admission(
        &self,
        key: &str,
        path: &Path,
        data: &[u8],
        generation: u64,
        async_reuse: Option<bool>,
    ) -> Result<Option<(PathBuf, bool)>> {
        self.load_l2_index()?;
        let mut promote = async_reuse.unwrap_or(false);
        {
            let mut inner = self.inner.lock();
            if !inner.l2_generation_current(key, generation) {
                return Ok(None);
            }
            // Once the recent hit ratio shows real reuse, a new streaming
            // admission would start evicting the reusable sample before the
            // rest of the second pass can read it. Freeze cold admissions at
            // that point; existing keys can always be refreshed. A different
            // workload with a low hit ratio eventually unfreezes the cache.
            if !inner.l2_index.contains_key(path) {
                if data.len() as u64 > self.l2_limit {
                    inner.l2_admission_oversize += 1;
                    return Ok(None);
                }
                let target = self.l2_limit.saturating_sub(self.l2_limit / 16).max(1);
                if async_reuse.is_some() {
                    if !promote && inner.l2_bytes.saturating_add(data.len() as u64) > target {
                        if !inner.l2_second_touch(path) {
                            return Ok(None);
                        }
                        promote = true;
                    }
                } else {
                    if inner.l2_freeze_stream
                        && inner.l2_bytes.saturating_add(data.len() as u64) > target
                    {
                        inner.l2_admission_frozen += 1;
                        return Ok(None);
                    }
                    if inner.l2_evict_floor > 0
                        && inner.l2_bytes.saturating_add(data.len() as u64) > target
                        && eviction_score(path, inner.l2_evict_seed) <= inner.l2_evict_floor
                    {
                        inner.l2_admission_filtered += 1;
                        return Ok(None);
                    }
                }
            }
        }
        Ok(Some((stage_cache_block(path, data)?, promote)))
    }

    fn put_l2(
        &self,
        key: &str,
        data: Arc<[u8]>,
        generation: u64,
        async_reuse: Option<bool>,
    ) -> Result<()> {
        let _publication = self.l2_publication.lock();
        let path = self.l2_path(key);
        let len = data.len();
        let staged = self.stage_l2_admission(key, &path, &data, generation, async_reuse);
        drop(data);
        let mut inner = self.inner.lock();
        // Transfer the worker's reservation to the index under one lock. A
        // producer must never count a published block as still pending.
        // Release the reservation on rejection and staging errors too.
        if async_reuse.is_some() {
            inner.l2_pending_bytes -= len;
        }
        let Some((temporary, promote)) = staged? else {
            return Ok(());
        };
        if !inner.l2_generation_current(key, generation) {
            let _ = std::fs::remove_file(temporary);
            return Ok(());
        }
        if let Err(err) = std::fs::rename(&temporary, &path) {
            let _ = std::fs::remove_file(temporary);
            return Err(err.into());
        }
        // Readers that raced publication must recheck the current content.
        inner.note_key_mutation(key);
        inner.l2_clock = inner.l2_clock.saturating_add(1);
        let touched = inner.l2_clock;
        let reused = promote || inner.l2_index.get(&path).is_some_and(|entry| entry.reused);
        let old = inner.l2_index.insert(
            path,
            L2Entry {
                size: len as u64,
                touched,
                reused,
            },
        );
        if let Some(old) = old {
            inner.l2_bytes = inner.l2_bytes.saturating_sub(old.size);
            if old.reused {
                inner.l2_hot_bytes = inner.l2_hot_bytes.saturating_sub(old.size);
            }
        }
        inner.l2_bytes = inner.l2_bytes.saturating_add(len as u64);
        if reused {
            inner.l2_hot_bytes = inner.l2_hot_bytes.saturating_add(len as u64);
        }
        inner.l2_writes += 1;
        drop(inner);
        self.prune_l2_locked()
    }

    fn load_l2_index(&self) -> Result<()> {
        let mut inner = self.inner.lock();
        if inner.l2_loaded {
            return Ok(());
        }

        let mut files = Vec::new();
        for entry in walkdir::WalkDir::new(&self.root)
            .min_depth(1)
            .into_iter()
            .filter_map(|entry| entry.ok())
        {
            if !entry.file_type().is_file()
                || !entry
                    .path()
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| {
                        name.strip_suffix(".blk").is_some_and(|digest| {
                            digest.len() == 64
                                && digest.bytes().all(|byte| byte.is_ascii_hexdigit())
                        })
                    })
            {
                continue;
            }
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            let modified_secs = metadata
                .modified()
                .ok()
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|duration| duration.as_secs())
                .unwrap_or(0);
            files.push((modified_secs, entry.path().to_path_buf(), metadata.len()));
        }

        files.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(&right.1)));

        let mut index = BTreeMap::new();
        let mut total = 0u64;
        let mut clock = 0u64;
        for (_, path, size) in files {
            clock = clock.saturating_add(1);
            total = total.saturating_add(size);
            index.insert(
                path,
                L2Entry {
                    size,
                    touched: clock,
                    reused: false,
                },
            );
        }

        inner.l2_loaded = true;
        inner.l2_loaded_items = index.len() as u64;
        inner.l2_loaded_bytes = total;
        inner.l2_index = index;
        inner.l2_bytes = total;
        inner.l2_hot_bytes = 0;
        inner.l2_clock = clock.max(inner.l2_clock);
        Ok(())
    }

    #[cfg(test)]
    fn prune_l2(&self) -> Result<()> {
        let _publication = self.l2_publication.lock();
        self.prune_l2_locked()
    }

    fn prune_l2_locked(&self) -> Result<()> {
        self.load_l2_index()?;
        let victims = {
            let mut inner = self.inner.lock();
            if inner.l2_bytes <= self.l2_limit {
                return Ok(());
            }
            // Prune with hysteresis so a scan does not sort and evict on every
            // admission. Cold entries are evicted in a deterministic hash order
            // (a stable priority sample within each reuse epoch), while
            // entries that have already been reused are kept until no cold entry
            // remains. This lets a second sequential pass hit a useful sample of
            // the first pass instead of finding only an already-evicted LRU tail.
            let target = self.l2_limit.saturating_sub(self.l2_limit / 16).max(1);
            let seed = inner.l2_evict_seed;
            let mut cold = Vec::new();
            let mut hot = Vec::new();
            for (path, entry) in &inner.l2_index {
                if entry.reused {
                    hot.push((entry.touched, path.clone()));
                } else {
                    cold.push((eviction_score(path, seed), path.clone()));
                }
            }
            cold.sort_unstable();
            hot.sort_unstable();
            let mut victims = Vec::new();
            for (score, path) in cold {
                if inner.l2_bytes <= target {
                    break;
                }
                if let Some(entry) = inner.l2_index.remove(&path) {
                    inner.l2_evictions += 1;
                    inner.l2_bytes = inner.l2_bytes.saturating_sub(entry.size);
                    inner.l2_evict_floor = inner.l2_evict_floor.max(score);
                    victims.push(path);
                }
            }
            for (_, path) in hot {
                if inner.l2_bytes <= target {
                    break;
                }
                if let Some(entry) = inner.l2_index.remove(&path) {
                    inner.l2_evictions += 1;
                    inner.l2_bytes = inner.l2_bytes.saturating_sub(entry.size);
                    inner.l2_hot_bytes = inner.l2_hot_bytes.saturating_sub(entry.size);
                    victims.push(path);
                }
            }
            victims
        };
        // Unlink evicted cache blocks outside `self.inner` so foreground reads
        // and puts never stall behind thousands of host filesystem unlinks.
        // `self.l2_publication` remains held, serializing against put_l2/clear.
        for path in victims {
            match std::fs::remove_file(&path) {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(err.into()),
            }
        }
        Ok(())
    }
}

/// Summary of one pool's on-disk L2 cache directory.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CacheDirInfo {
    pub pool_uuid: String,
    pub path: PathBuf,
    pub files: u64,
    pub bytes: u64,
}

fn cache_footprint(path: &Path) -> (u64, u64) {
    let mut files = 0u64;
    let mut bytes = 0u64;
    for entry in walkdir::WalkDir::new(path)
        .min_depth(1)
        .into_iter()
        .filter_map(|entry| entry.ok())
    {
        if !entry.file_type().is_file() {
            continue;
        }
        let is_block = entry
            .path()
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.ends_with(".blk"));
        if !is_block {
            continue;
        }
        files = files.saturating_add(1);
        bytes = bytes.saturating_add(entry.metadata().map(|meta| meta.len()).unwrap_or(0));
    }
    (files, bytes)
}

/// List the pool cache directories under `base`.
///
/// Only direct children whose name is a pool UUID are considered, so a
/// mistyped base cannot make the caller summarize unrelated directories.
pub fn list_cache_dirs(base: &Path) -> Result<Vec<CacheDirInfo>> {
    let mut out = Vec::new();
    let entries = match std::fs::read_dir(base) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(out),
        Err(err) => return Err(err.into()),
    };
    for entry in entries.filter_map(|entry| entry.ok()) {
        let path = entry.path();
        if !entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false) {
            continue;
        }
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if uuid::Uuid::parse_str(name).is_err() {
            continue;
        }
        let (files, bytes) = cache_footprint(&path);
        out.push(CacheDirInfo {
            pool_uuid: name.to_string(),
            path,
            files,
            bytes,
        });
    }
    out.sort_by(|left, right| left.pool_uuid.cmp(&right.pool_uuid));
    Ok(out)
}

/// Remove one pool's L2 cache directory. Returns its footprint if it existed.
pub fn clear_cache_dir(base: &Path, pool_uuid: &str) -> Result<Option<CacheDirInfo>> {
    if uuid::Uuid::parse_str(pool_uuid).is_err() {
        return Err(crate::error::ArgosError::Invalid(format!(
            "not a pool UUID: {pool_uuid}"
        )));
    }
    let path = base.join(pool_uuid);
    if !path.is_dir() {
        return Ok(None);
    }
    let (files, bytes) = cache_footprint(&path);
    std::fs::remove_dir_all(&path)?;
    Ok(Some(CacheDirInfo {
        pool_uuid: pool_uuid.to_string(),
        path,
        files,
        bytes,
    }))
}

/// Remove every pool cache directory under `base` whose UUID is not in `keep`.
pub fn gc_cache_dirs(base: &Path, keep: &BTreeSet<String>) -> Result<Vec<CacheDirInfo>> {
    let keep: BTreeSet<_> = keep
        .iter()
        .map(|id| {
            uuid::Uuid::parse_str(id)
                .map_err(|_| crate::error::ArgosError::Invalid(format!("not a pool UUID: {id}")))
        })
        .collect::<Result<_>>()?;
    if keep.is_empty() {
        return Err(crate::error::ArgosError::Invalid(
            "refusing cache GC without a pool UUID to retain".into(),
        ));
    }
    let mut removed = Vec::new();
    for info in list_cache_dirs(base)? {
        if uuid::Uuid::parse_str(&info.pool_uuid).is_ok_and(|id| keep.contains(&id)) {
            continue;
        }
        std::fs::remove_dir_all(&info.path)?;
        removed.push(info);
    }
    Ok(removed)
}

/// L2 is a disposable, content-verified acceleration tier. Atomic publication
/// prevents readers seeing a partial write; unlike metadata, cache blocks need
/// not survive power loss. Never fsync a cache block or its parent directory.
fn stage_cache_block(path: &Path, data: &[u8]) -> Result<PathBuf> {
    if let Some(parent) = path.parent() {
        ensure_dir(parent)?;
    }
    let temporary = path.with_extension(format!("cache-tmp-{}", uuid::Uuid::new_v4()));
    let result = (|| -> Result<()> {
        let mut file = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&temporary)?;
        file.write_all(data)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result.map(|()| temporary)
}

#[cfg(test)]
fn write_cache_block(path: &Path, data: &[u8]) -> Result<()> {
    let temporary = stage_cache_block(path, data)?;
    if let Err(err) = std::fs::rename(&temporary, path) {
        let _ = std::fs::remove_file(temporary);
        return Err(err.into());
    }
    Ok(())
}

fn configured_l2_limit(default_limit: u64) -> u64 {
    resolve_l2_limit(
        default_limit,
        std::env::var_os("ARGOSFS_DISABLE_L2_CACHE"),
        std::env::var_os("ARGOSFS_L2_CACHE_BYTES"),
    )
}

fn resolve_l2_limit(
    default_limit: u64,
    disable_override: Option<std::ffi::OsString>,
    size_override: Option<std::ffi::OsString>,
) -> u64 {
    if disable_override.is_some() {
        return 0;
    }
    size_override
        .and_then(|value| value.to_string_lossy().parse::<u64>().ok())
        .unwrap_or(default_limit)
}

#[cfg(test)]
#[path = "cache_tests.rs"]
mod tests;
