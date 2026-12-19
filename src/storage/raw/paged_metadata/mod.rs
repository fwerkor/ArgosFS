//! Authenticated copy-on-write metadata tree backed by the unified
//! ZFS-style `BlockTree` shared allocator and erasure-coded `BlockPtr`s.
pub mod block_tree;
mod metrics;
pub(crate) use metrics::{
    BackgroundVerifyKind, CommitPhase, DataPlaneByteKind, MetadataBodyPageKind, PerformanceMetrics,
};
pub mod objects;
mod payload;
pub(crate) mod spill;
pub mod typed;
mod typed_cache;
pub use typed_cache::{CacheInfo, RecordCache};
mod wire;
pub use wire::{MetadataFeatures, TreeKey, TypedKey};

use crate::backend::StorageBackend;
use crate::error::{ArgosError, Result};
use crate::types::{
    DeferredCommitPolicy, DEFAULT_DEFERRED_COMMIT_INTERVAL_MS,
    DEFAULT_DEFERRED_COMMIT_MAX_TRANSACTIONS,
};
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound;
use std::sync::Arc;
use std::time::{Duration, Instant};
use wire::{Hash, PAGE_SIZE};

/// A region exclusively reserved for the replicated root ring on each member.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Arena {
    pub disk_id: String,
    pub offset: u64,
    pub length: u64,
}

// Domain 14 is owned by the physical snapshot index. Generic record writes
// may not fabricate references into the allocator's live graph.
pub(super) const SNAPSHOT_DOMAIN: u16 = 14;
// Private prototype domain: final design reserves 17 for writable View.
pub(super) const SNAPSHOT_PIN_DOMAIN: u16 = 0xff00;

#[derive(Clone, Debug)]
pub(super) enum SnapshotEdit<K> {
    Create(K),
    Delete(K),
}

/// Sorted, unique changes. None deletes a record; Some(empty) is a value.
pub type TreeChanges<K = TypedKey> = BTreeMap<K, Option<Vec<u8>>>;
pub type TypedChanges = TreeChanges<TypedKey>;
pub type TypedMetadata = MetadataTree;

// The generic physical tree never interprets the typed inode workset.
type MappingKey = (String, objects::BlockKey);
type MappingChanges = BTreeMap<MappingKey, Option<objects::DataBlock>>;
type EntryKey = (String, u64, Vec<u8>);
type EntryChanges = BTreeMap<EntryKey, Option<u64>>;
type InodeChanges = BTreeMap<(String, u64), Option<objects::NamespaceInode>>;
type InodeMaterializer = fn(&MetadataTree) -> Result<ForegroundChanges<TypedKey>>;

struct ForegroundChanges<K: TreeKey> {
    // Namespace COW removals can retire nodes without deleting physical keys.
    reclaim: bool,
    changes: TreeChanges<K>,
    discarded: BTreeSet<K>,
    verified: DecodedCache<K>,
    inodes: InodeChanges,
    entries: EntryChanges,
    mappings: MappingChanges,
    materialize_inodes: Option<InodeMaterializer>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ScanOrder {
    #[default]
    Ascending,
    Descending,
}

/// Bounded ordered query. Resume using Excluded(last returned key) as the
/// start bound for ascending queries, or the end bound for descending queries.
/// The byte budget includes encoded keys and expanded (not on-disk) values.
#[derive(Clone, Debug)]
pub struct ScanWindow<K> {
    pub start: Bound<K>,
    pub end: Bound<K>,
    pub max_records: usize,
    pub max_bytes: usize,
    pub order: ScanOrder,
}

impl<K: Ord> ScanWindow<K> {
    fn validate(&self) -> Result<()> {
        if self.max_records == 0 || self.max_bytes == 0 {
            return Err(ArgosError::Invalid(
                "metadata scan budget must be nonzero".into(),
            ));
        }
        Ok(())
    }
}

fn window_empty<K: Ord>(window: &ScanWindow<K>) -> bool {
    match (&window.start, &window.end) {
        (Bound::Included(a), Bound::Included(b)) => a > b,
        (Bound::Included(a) | Bound::Excluded(a), Bound::Included(b) | Bound::Excluded(b)) => {
            a >= b
        }
        _ => false,
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ScanPage<K> {
    pub records: Vec<(K, Vec<u8>)>,
    pub more: bool,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CommitIo {
    pub pages_read: usize,
    pub pages_written: usize,
}

#[derive(Debug)]
pub struct CommitReport {
    pub txid: u64,
    pub root_hash: [u8; 32],
    pub members: BTreeMap<String, CommitIo>,
    pub failures: BTreeMap<String, String>,
}

/// A single-writer handle. The caller must hold exclusive access to every
/// supplied region for its entire lifetime, including recovery.
#[derive(Clone, Debug, serde::Serialize)]
pub(crate) struct ReplicaHealth {
    pub configured: usize,
    pub present: usize,
    pub current: usize,
    pub certified: usize,
    pub quorum: usize,
    pub fenced: bool,
    pub readonly: Option<String>,
    pub stale_members: Vec<String>,
    pub last_failure_stage: Option<&'static str>,
    pub last_member_errors: BTreeMap<String, String>,
}

type DecodedValue = (usize, Arc<dyn std::any::Any + Send + Sync>);
struct DecodedCache<K> {
    entries: BTreeMap<K, DecodedValue>,
    bytes: usize,
}
impl<K> Default for DecodedCache<K> {
    fn default() -> Self {
        Self {
            entries: BTreeMap::new(),
            bytes: 0,
        }
    }
}
impl<K: Ord> DecodedCache<K> {
    fn insert(&mut self, key: K, entry: DecodedValue) {
        const BUDGET: usize = 16 * 1024 * 1024;
        if entry.0 > BUDGET {
            return;
        }
        self.remove(&key);
        if self.bytes > BUDGET - entry.0 {
            self.clear();
        }
        self.bytes += entry.0;
        self.entries.insert(key, entry);
    }

    fn remember<T: Clone + Send + Sync + 'static>(&mut self, key: K, bytes: &[u8], value: T) {
        self.remember_arc(key, bytes, Arc::new(value));
    }

    fn remember_arc<T: Send + Sync + 'static>(&mut self, key: K, bytes: &[u8], value: Arc<T>) {
        let expanded = bytes
            .get(8..12)
            .map(|b| u32::from_le_bytes(b.try_into().unwrap()) as usize)
            .unwrap_or(bytes.len());
        let charge = expanded.saturating_mul(4).saturating_add(256);
        self.insert(key, (charge, value));
    }

    fn get<T: Clone + Send + Sync + 'static>(&self, key: &K) -> Result<Option<T>> {
        Ok(self.get_shared::<T>(key)?.map(|value| (*value).clone()))
    }

    fn get_shared<T: Clone + Send + Sync + 'static>(&self, key: &K) -> Result<Option<Arc<T>>> {
        self.entries
            .get(key)
            .map(|(_, entry)| {
                Arc::clone(entry)
                    .downcast::<T>()
                    .map_err(|_| wire::corrupt("decoded metadata cache type mismatch"))
            })
            .transpose()
    }
    fn clear(&mut self) {
        self.entries.clear();
        self.bytes = 0;
    }
    fn remove(&mut self, key: &K) {
        if let Some((charge, _)) = self.entries.remove(key) {
            self.bytes -= charge;
        }
    }
}

fn entry_charge(key: &EntryKey) -> usize {
    key.0.len().saturating_add(key.2.len()).saturating_add(128)
}

fn inode_charge(inode: &objects::NamespaceInode) -> usize {
    inode.workset_charge()
}

// Undo only the foreground edit's touched entries, not the entire dirty
// workset. Used when a batch publishes before the new operation is acknowledged.
struct PendingUndo {
    records: Vec<(TypedKey, Option<Option<Vec<u8>>>)>,
    inodes: Vec<((String, u64), Option<objects::NamespaceInode>)>,
    entries: EntryChanges,
    mappings: MappingChanges,
    entry_bytes: usize,
    materialize_inodes: Option<InodeMaterializer>,
    bytes: usize,
    inode_bytes: usize,
    ops: usize,
    reclaim: bool,
    payload_len: usize,
    payload_bytes: usize,
    pending_since: Option<Instant>,
    pending_publish_due: bool,
}

// Open/syncing TXG pipeline. Foreground writes stage into the open TXG
// (`pending`); quiescing prepares the planned commit synchronously and hands
// payload verification + metadata body/root/certificate I/O to a background
// thread. While the syncing TXG is in flight its planned changes are overlaid
// on the old durable tree so reads, allocator seeks and a fresh open TXG see
// the post-sync state without waiting for the commit. The overlay is swapped
// for the committed tree only after the certified transaction succeeds.
enum SyncState {
    Running(std::thread::JoinHandle<SyncOutcome>),
    Retry(Box<RetrySync>),
}

struct RetrySync {
    tree: block_tree::BlockTree,
    prepared: block_tree::PreparedCommit,
    payloads: Vec<payload::PendingPayload>,
}

struct SyncingTxg {
    overlay: TreeChanges<TypedKey>,
    planned_txid: u64,
    total_start: Instant,
    state: Option<SyncState>,
}

impl Drop for SyncingTxg {
    fn drop(&mut self) {
        if let Some(SyncState::Running(handle)) = self.state.take() {
            let _ = handle.join();
        }
    }
}

struct SyncCommitted {
    tree: block_tree::BlockTree,
    report: CommitReport,
}

struct SyncRetryable {
    tree: block_tree::BlockTree,
    prepared: block_tree::PreparedCommit,
    payloads: Vec<payload::PendingPayload>,
    error: ArgosError,
}

enum SyncOutcome {
    Committed(Box<SyncCommitted>),
    Retryable(Box<SyncRetryable>),
    Failed(ArgosError),
}

struct PendingBatch {
    changes: TreeChanges<TypedKey>,
    payloads: Vec<payload::PendingPayload>,
    payload_bytes: usize,
    pending_bytes: usize,
    pending_ops: usize,
    pending_since: Option<Instant>,
    pending_publish_due: bool,
    reclaim: bool,
}

struct SyncRequest {
    tree: block_tree::BlockTree,
    prepared: block_tree::PreparedCommit,
    payloads: Vec<payload::PendingPayload>,
    backend: Arc<dyn StorageBackend>,
    metrics: Arc<PerformanceMetrics>,
    verify_every: usize,
    replay: bool,
    total_start: Instant,
}

fn spawn_sync_thread(
    request: SyncRequest,
) -> std::io::Result<std::thread::JoinHandle<SyncOutcome>> {
    let SyncRequest {
        mut tree,
        prepared,
        payloads,
        backend,
        metrics,
        verify_every,
        replay,
        total_start,
    } = request;
    std::thread::Builder::new()
        .name("argosfs-txg-sync".into())
        .spawn(move || {
            let verify_start = Instant::now();
            let verified = payload::verify_pending(&*backend, &payloads, verify_every, replay);
            metrics.observe(CommitPhase::PayloadVerify, verify_start.elapsed());
            match verified {
                Ok(()) => match tree.finish_prepared(prepared, Some(&metrics)) {
                    Ok(report) => {
                        metrics.observe(CommitPhase::Total, total_start.elapsed());
                        SyncOutcome::Committed(Box::new(SyncCommitted { tree, report }))
                    }
                    Err(error) => SyncOutcome::Failed(error),
                },
                Err(error) if payload::member_unavailable(&error) => {
                    SyncOutcome::Retryable(Box::new(SyncRetryable {
                        tree,
                        prepared,
                        payloads,
                        error,
                    }))
                }
                Err(error) => SyncOutcome::Failed(error),
            }
        })
}

pub struct MetadataTree {
    backend: Arc<dyn StorageBackend>,
    pool: [u8; 16],
    configured_members: usize,
    block_tree: block_tree::BlockTree,
    current: (u64, Hash),
    fenced: bool,
    readonly: Option<String>,
    pending: TreeChanges<TypedKey>,
    pending_bytes: usize,
    pending_ops: usize,
    pending_since: Option<Instant>,
    /// A foreground pressure/max-transaction threshold requested publication
    /// while an earlier sync was in flight. The queued open TXG must publish
    /// on the next background sync tick without blocking the foreground.
    pending_publish_due: bool,
    pending_reclaim_only: bool,
    pending_inodes: BTreeMap<(String, u64), objects::NamespaceInode>,
    pending_inode_bytes: usize,
    pending_entries: BTreeMap<EntryKey, u64>,
    pending_mappings: BTreeMap<MappingKey, objects::DataBlock>,
    pending_entry_bytes: usize,
    materialize_inodes: Option<InodeMaterializer>,
    pending_payloads: Vec<payload::PendingPayload>,
    pending_payload_bytes: usize,
    syncing: Option<SyncingTxg>,
    deferred: bool,
    deferred_commit_interval: Duration,
    deferred_commit_max_transactions: usize,
    /// Readback stride for a drained deferred payload group. Set by the
    /// caller that owns the write-verification policy.
    drain_verify_every: usize,
    runtime_cache: bool,
    visible_revision: u64,
    metrics: Arc<PerformanceMetrics>,
    decoded_cache: parking_lot::Mutex<DecodedCache<TypedKey>>,
    point_budget: usize,
    point_cache: parking_lot::Mutex<typed_cache::State<TypedKey>>,
}

/// A named, immutable metadata generation. The digest contains no local
/// page addresses and is identical on every voting member.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SnapshotInfo {
    pub txid: u64,
    pub root_hash: [u8; 32],
}

fn snapshot_key(name: &str) -> Result<TypedKey> {
    if name.is_empty()
        || name.len() > 255
        || name == "."
        || name == ".."
        || name.contains(['/', '\0'])
    {
        return Err(ArgosError::Invalid("invalid snapshot name".into()));
    }
    TypedKey::new(SNAPSHOT_DOMAIN, name.as_bytes())
}

impl MetadataTree {
    /// Format a `BlockTree` metadata engine using shared per-member block
    /// allocation and self-describing erasure-coded `BlockPtr`s.
    pub fn format(
        backend: Arc<dyn StorageBackend>,
        pool: [u8; 16],
        arenas: Vec<Arena>,
        write_layout: block_tree::ptr::BlockWriteLayout,
    ) -> Result<Self> {
        let bt = block_tree::BlockTree::format(backend.clone(), pool, arenas, write_layout)?;
        Ok(Self::from_block_tree(backend, pool, bt))
    }

    /// Open a `BlockTree` metadata engine from its replicated root ring.
    pub fn open(
        backend: Arc<dyn StorageBackend>,
        pool: [u8; 16],
        arenas: Vec<Arena>,
        max_epoch: u64,
        write_layout: block_tree::ptr::BlockWriteLayout,
    ) -> Result<Self> {
        let bt =
            block_tree::BlockTree::open(backend.clone(), pool, arenas, max_epoch, write_layout)?;
        Ok(Self::from_block_tree(backend, pool, bt))
    }

    fn from_block_tree(
        backend: Arc<dyn StorageBackend>,
        pool: [u8; 16],
        bt: block_tree::BlockTree,
    ) -> Self {
        let configured_members = bt.configured_members();
        let current = bt.current_identity();
        let readonly = bt.readonly().map(ToOwned::to_owned);
        Self {
            backend,
            pool,
            configured_members,
            block_tree: bt,
            current,
            fenced: false,
            readonly,
            pending: BTreeMap::new(),
            pending_bytes: 0,
            pending_ops: 0,
            pending_since: None,
            pending_publish_due: false,
            pending_reclaim_only: false,
            pending_inodes: BTreeMap::new(),
            pending_inode_bytes: 0,
            pending_entries: BTreeMap::new(),
            pending_mappings: BTreeMap::new(),
            pending_entry_bytes: 0,
            materialize_inodes: None,
            pending_payloads: Vec::new(),
            pending_payload_bytes: 0,
            syncing: None,
            deferred: false,
            deferred_commit_interval: Duration::from_millis(DEFAULT_DEFERRED_COMMIT_INTERVAL_MS),
            deferred_commit_max_transactions: usize::try_from(
                DEFAULT_DEFERRED_COMMIT_MAX_TRANSACTIONS,
            )
            .unwrap_or(usize::MAX),
            drain_verify_every: 1,
            runtime_cache: false,
            visible_revision: 0,
            metrics: Arc::new(PerformanceMetrics::default()),
            decoded_cache: parking_lot::Mutex::new(DecodedCache::default()),
            point_budget: 0,
            point_cache: parking_lot::Mutex::new(typed_cache::State::default()),
        }
    }

    pub fn block_tree(&self) -> &block_tree::BlockTree {
        &self.block_tree
    }

    pub fn block_tree_mut(&mut self) -> &mut block_tree::BlockTree {
        &mut self.block_tree
    }

    /// Change the digest used for newly written tree blocks and objects.
    /// The BLAKE3 bootstrap, existing blocks and immutable objects are not rewritten.
    pub fn set_digest_algorithm(&mut self, algorithm: &str) -> Result<()> {
        let sha256 = match algorithm {
            "blake3" => false,
            "sha256" if cfg!(feature = "sha256-checksums") => true,
            _ => {
                return Err(ArgosError::IncompatibleFormat(format!(
                    "unsupported digest algorithm {algorithm}"
                )))
            }
        };
        if self.has_pending() || self.fenced {
            return Err(ArgosError::Conflict(
                "feature activation requires a healthy drained writer".into(),
            ));
        }
        let report = self.block_tree.enable_sha256_preference(sha256)?;
        self.current = (report.txid, report.root_hash);
        self.visible_revision = self.visible_revision.wrapping_add(1);
        Ok(())
    }

    pub fn features(&self) -> Result<MetadataFeatures> {
        Ok(self.block_tree.features())
    }

    pub(crate) fn oldest_retained_root_txid(&self) -> Result<u64> {
        self.block_tree.oldest_retained_txid()
    }

    pub(crate) fn sync_block_tree_state(&mut self) {
        self.backend = self.block_tree.backend().clone();
        self.configured_members = self.block_tree.configured_members();
        self.current = self.block_tree.current_identity();
        self.fenced = self.block_tree.fenced();
        self.readonly = self.block_tree.readonly().map(ToOwned::to_owned);
        self.point_cache.get_mut().clear();
        self.decoded_cache.get_mut().clear();
        self.visible_revision = self.visible_revision.wrapping_add(1);
    }

    pub fn txid(&self) -> u64 {
        self.current.0
    }
    pub fn root_hash(&self) -> [u8; 32] {
        self.current.1
    }

    pub(crate) fn visible_revision(&self) -> u64 {
        self.visible_revision
    }
    pub(crate) fn set_metrics(&mut self, metrics: Arc<PerformanceMetrics>) {
        self.metrics = metrics;
    }
    pub(crate) fn has_open_pending(&self) -> bool {
        !self.pending.is_empty()
            || !self.pending_payloads.is_empty()
            || !self.pending_inodes.is_empty()
            || !self.pending_entries.is_empty()
            || !self.pending_mappings.is_empty()
    }
    pub(crate) fn has_pending(&self) -> bool {
        self.has_open_pending() || self.syncing.is_some()
    }
    pub(crate) fn staging_txid(&self) -> u64 {
        self.syncing
            .as_ref()
            .map_or(self.current.0, |sync| sync.planned_txid)
    }
    pub(crate) fn set_drain_verify_every(&mut self, every: usize) {
        self.drain_verify_every = every;
    }

    pub(crate) fn set_deferred(&mut self, enabled: bool) -> Result<()> {
        if !enabled {
            self.flush_pending()?;
        }
        self.deferred = enabled;
        self.set_runtime_cache(enabled);
        Ok(())
    }
    pub(crate) fn set_runtime_cache(&mut self, enabled: bool) {
        self.runtime_cache = enabled;
        self.decoded_cache.get_mut().clear();
    }
    pub(crate) fn deferred(&self) -> bool {
        self.deferred
    }

    /// Configure the runtime deferred-commit policy. This does not persist a
    /// pool default; callers mounting a pool pass an explicit override here.
    pub(crate) fn set_deferred_commit_policy(
        &mut self,
        policy: DeferredCommitPolicy,
    ) -> Result<()> {
        policy.validate().map_err(ArgosError::Invalid)?;
        let max = usize::try_from(policy.max_transactions).map_err(|_| {
            ArgosError::Invalid("deferred_commit_max_transactions too large".into())
        })?;
        if max == 0 {
            return Err(ArgosError::Invalid(
                "deferred_commit_max_transactions must be at least 1".into(),
            ));
        }
        self.deferred_commit_interval = Duration::from_millis(policy.interval_ms);
        self.deferred_commit_max_transactions = max;
        Ok(())
    }

    fn deferred_commit_due(&self) -> bool {
        self.has_open_pending()
            && self
                .pending_since
                .is_none_or(|since| since.elapsed() >= self.deferred_commit_interval)
    }

    #[cfg(test)]
    pub(crate) fn commit_foreground(&mut self, changes: TreeChanges<TypedKey>) -> Result<()> {
        self.commit_foreground_edit(ForegroundChanges {
            reclaim: false,
            changes,
            discarded: BTreeSet::new(),
            verified: DecodedCache::default(),
            inodes: BTreeMap::new(),
            entries: BTreeMap::new(),
            mappings: BTreeMap::new(),
            materialize_inodes: None,
        })
    }

    fn commit_foreground_edit(&mut self, edit: ForegroundChanges<TypedKey>) -> Result<()> {
        self.commit_foreground_with_payloads(edit, Vec::new())
    }

    fn commit_foreground_with_payloads(
        &mut self,
        edit: ForegroundChanges<TypedKey>,
        payloads: Vec<payload::PendingPayload>,
    ) -> Result<()> {
        self.check_writable()?;
        if !self.deferred {
            return self.stage_foreground(edit, payloads);
        }
        let incoming_bytes = edit.changes.iter().fold(0usize, |sum, (key, value)| {
            sum.saturating_add(key.encoded_len() + value.as_ref().map_or(0, Vec::len) + 64)
        });
        let incoming_inode_bytes = edit
            .inodes
            .values()
            .filter_map(Option::as_ref)
            .fold(0usize, |sum, inode| sum.saturating_add(inode_charge(inode)));
        let incoming_entry_bytes = edit
            .entries
            .iter()
            .filter(|(_, value)| value.is_some())
            .fold(0usize, |sum, (key, _)| {
                sum.saturating_add(entry_charge(key))
            });
        let entries = self
            .pending_entries
            .len()
            .saturating_add(edit.entries.len());
        let entry_bytes = self
            .pending_entry_bytes
            .saturating_add(incoming_entry_bytes);
        let mappings = self
            .pending_mappings
            .len()
            .saturating_add(edit.mappings.len());
        let records = self.pending.len().saturating_add(edit.changes.len());
        let inodes = self.pending_inodes.len().saturating_add(edit.inodes.len());
        let bytes = self.pending_bytes.saturating_add(incoming_bytes);
        let inode_bytes = self
            .pending_inode_bytes
            .saturating_add(incoming_inode_bytes);
        let payload_bytes = payloads.iter().fold(self.pending_payload_bytes, |sum, p| {
            sum.saturating_add(p.bytes.len())
        });
        let pressure_pages = 64u64
            .saturating_add((records as u64).saturating_mul(4))
            .saturating_add((inodes as u64).saturating_mul(16))
            .saturating_add((entries as u64).saturating_mul(16))
            .saturating_add((mappings as u64).saturating_mul(8))
            .saturating_add(
                (bytes
                    .saturating_add(inode_bytes)
                    .saturating_add(entry_bytes)
                    .div_ceil(PAGE_SIZE) as u64)
                    .saturating_mul(4),
            );
        // Shared-allocation block trees allocate from the whole pool's shared
        // free space rather than a fixed per-member metadata arena.
        let headroom_pages = 1_048_576u64;
        let pages_per_mapping = 2u64;
        let capacity_ops = headroom_pages
            .saturating_sub(pressure_pages)
            .checked_div(pages_per_mapping)
            .unwrap_or(0);
        let op_limit = capacity_ops.clamp(31, 4096) as usize;
        let bytes_per_op = 256 * 1024usize;
        let record_limit = capacity_ops.saturating_mul(16).clamp(8192, 1 << 20) as usize;
        let payload_limit = headroom_pages
            .saturating_sub(pressure_pages)
            .saturating_mul(128 * 1024)
            .clamp(32 * 1024 * 1024u64, 1024 * 1024 * 1024u64) as usize;
        let pressure = self.pending_ops >= op_limit
            || bytes >= op_limit.saturating_mul(bytes_per_op)
            || records >= record_limit
            || payload_bytes >= payload_limit
            || inode_bytes >= 8 * 1024 * 1024
            || inodes >= 8192
            || mappings >= record_limit
            || entries >= 8192
            || entry_bytes >= 4 * 1024 * 1024;
        // A second TXG can reach the requested publish threshold without
        // waiting. Do not let a stalled sync turn it into an unbounded queue.
        // Retire only the older TXG here: this edit was prepared against the
        // open workset, including possible unpublished record discards.
        let queued = self.pending_ops >= self.deferred_commit_max_transactions;
        if self.syncing.is_some() && (pressure || queued) {
            self.complete_sync_blocking()?;
            self.check_writable()?;
        }
        if !pressure && self.pending_ops.saturating_add(1) < self.deferred_commit_max_transactions {
            return self.stage_foreground(edit, payloads);
        }
        let undo = self.pending_undo(&edit);
        self.stage_foreground(edit, payloads)?;
        self.pending_publish_due = true;
        let result = self.flush_pending_async();
        if !self.fenced
            && (matches!(
                result,
                Err(ArgosError::DiskFull { .. } | ArgosError::ReadonlyRequired(_))
            ) || result.as_ref().is_err_and(|error| {
                !self.fenced && self.syncing.is_some() && payload::member_unavailable(error)
            }))
        {
            self.restore_pending(undo);
        }
        result
    }

    fn pending_undo(&self, edit: &ForegroundChanges<TypedKey>) -> PendingUndo {
        PendingUndo {
            records: edit
                .changes
                .keys()
                .map(|key| (key.clone(), self.pending.get(key).cloned()))
                .collect(),
            inodes: edit
                .inodes
                .keys()
                .map(|key| (key.clone(), self.pending_inodes.get(key).cloned()))
                .collect(),
            entries: edit
                .entries
                .keys()
                .map(|key| (key.clone(), self.pending_entries.get(key).copied()))
                .collect(),
            mappings: edit
                .mappings
                .keys()
                .map(|key| (key.clone(), self.pending_mappings.get(key).cloned()))
                .collect(),
            entry_bytes: self.pending_entry_bytes,
            materialize_inodes: self.materialize_inodes,
            bytes: self.pending_bytes,
            inode_bytes: self.pending_inode_bytes,
            ops: self.pending_ops,
            reclaim: self.pending_reclaim_only,
            payload_len: self.pending_payloads.len(),
            payload_bytes: self.pending_payload_bytes,
            pending_since: self.pending_since,
            pending_publish_due: self.pending_publish_due,
        }
    }

    fn restore_pending(&mut self, undo: PendingUndo) {
        for (key, old) in undo.records {
            match old {
                Some(value) => {
                    self.pending.insert(key, value);
                }
                None => {
                    self.pending.remove(&key);
                }
            }
        }
        for (key, old) in undo.inodes {
            match old {
                Some(value) => {
                    self.pending_inodes.insert(key, value);
                }
                None => {
                    self.pending_inodes.remove(&key);
                }
            }
        }
        for (key, old) in undo.entries {
            if let Some(id) = old {
                self.pending_entries.insert(key, id);
            } else {
                self.pending_entries.remove(&key);
            }
        }
        for (key, value) in undo.mappings {
            if let Some(mapping) = value {
                self.pending_mappings.insert(key, mapping);
            } else {
                self.pending_mappings.remove(&key);
            }
        }
        self.pending_entry_bytes = undo.entry_bytes;
        self.materialize_inodes = undo.materialize_inodes;
        self.pending_bytes = undo.bytes;
        self.pending_inode_bytes = undo.inode_bytes;
        self.pending_ops = undo.ops;
        self.pending_reclaim_only = undo.reclaim;
        self.pending_payloads.truncate(undo.payload_len);
        self.pending_payload_bytes = undo.payload_bytes;
        self.pending_since = undo.pending_since;
        self.pending_publish_due = undo.pending_publish_due;
        self.visible_revision = self.visible_revision.wrapping_add(1);
        self.point_cache.get_mut().clear();
        self.decoded_cache.get_mut().clear();
    }

    fn stage_foreground(
        &mut self,
        edit: ForegroundChanges<TypedKey>,
        payloads: Vec<payload::PendingPayload>,
    ) -> Result<()> {
        let ForegroundChanges {
            reclaim,
            changes,
            discarded,
            verified,
            inodes,
            entries,
            mappings,
            materialize_inodes,
        } = edit;
        if changes.is_empty()
            && inodes.is_empty()
            && entries.is_empty()
            && mappings.is_empty()
            && !payloads.is_empty()
        {
            return Err(ArgosError::Invalid(
                "deferred payload without metadata ownership edit".into(),
            ));
        }
        if !self.deferred {
            if !payloads.is_empty()
                || !discarded.is_empty()
                || !inodes.is_empty()
                || !entries.is_empty()
                || !mappings.is_empty()
            {
                return Err(ArgosError::Invalid(
                    "unexpected deferred payloads in strict mode".into(),
                ));
            }
            self.commit_with_snapshot_mode(&changes, None, reclaim)?;
            self.admit_verified(verified);
            return Ok(());
        }
        if self.fenced {
            return Err(ArgosError::IndeterminateCommit(
                "metadata writer must reopen".into(),
            ));
        }
        if self.current.0 == u64::MAX {
            return Err(ArgosError::Invalid(
                "metadata transaction ID exhausted".into(),
            ));
        }
        for key in &discarded {
            if !matches!(changes.get(key), Some(None))
                || !matches!(self.pending.get(key), Some(Some(_)))
            {
                return Err(wire::corrupt("invalid unpublished record discard"));
            }
        }
        let changes = changes
            .into_iter()
            .map(|(key, value)| {
                let absent = value.is_none()
                    && (discarded.contains(&key) || self.get_durable(key.clone())?.is_none());
                Ok((key, value, absent))
            })
            .collect::<Result<Vec<_>>>()?;
        for (key, value, absent) in changes {
            self.decoded_cache.get_mut().remove(&key);
            let charge =
                |v: &Option<Vec<u8>>| key.encoded_len() + v.as_ref().map_or(0, Vec::len) + 64;
            if let Some(old) = self.pending.remove(&key) {
                self.pending_bytes -= charge(&old);
            }
            if absent {
                continue;
            }
            self.pending_bytes = self.pending_bytes.saturating_add(charge(&value));
            self.pending.insert(key, value);
        }
        if let Some(materializer) = materialize_inodes {
            self.materialize_inodes = Some(materializer);
        }
        for (key, value) in inodes {
            if let Some(old) = self.pending_inodes.remove(&key) {
                self.pending_inode_bytes =
                    self.pending_inode_bytes.saturating_sub(inode_charge(&old));
            }
            if let Some(inode) = value {
                self.pending_inode_bytes = self
                    .pending_inode_bytes
                    .saturating_add(inode_charge(&inode));
                self.pending_inodes.insert(key, inode);
            }
        }
        for (key, value) in entries {
            let charge = entry_charge(&key);
            if self.pending_entries.remove(&key).is_some() {
                self.pending_entry_bytes = self.pending_entry_bytes.saturating_sub(charge);
            }
            if let Some(id) = value {
                self.pending_entry_bytes = self.pending_entry_bytes.saturating_add(charge);
                self.pending_entries.insert(key, id);
            }
        }
        for (key, value) in mappings {
            if let Some(old) = self.pending_mappings.remove(&key) {
                self.pending_entry_bytes = self
                    .pending_entry_bytes
                    .saturating_sub(old.workset_charge());
            }
            if let Some(mapping) = value {
                self.pending_entry_bytes = self
                    .pending_entry_bytes
                    .saturating_add(mapping.workset_charge());
                self.pending_mappings.insert(key, mapping);
            }
        }
        self.admit_verified(verified);
        for payload in payloads {
            self.pending_payload_bytes = self
                .pending_payload_bytes
                .saturating_add(payload.bytes.len());
            self.pending_payloads.push(payload);
        }
        self.pending_reclaim_only = reclaim && (self.pending_ops == 0 || self.pending_reclaim_only);
        if self.pending_ops == 0 {
            self.pending_since = Some(Instant::now());
        }
        self.pending_ops += 1;
        self.visible_revision = self.visible_revision.wrapping_add(1);
        Ok(())
    }

    fn admit_verified(&mut self, verified: DecodedCache<TypedKey>) {
        if self.runtime_cache && !self.fenced {
            let cache = self.decoded_cache.get_mut();
            for (key, entry) in verified.entries {
                cache.insert(key, entry);
            }
        }
    }

    pub(super) fn check_writable(&self) -> Result<()> {
        if self.fenced {
            return Err(ArgosError::IndeterminateCommit(
                "paged metadata writer must reopen".into(),
            ));
        }
        if let Some(reason) = &self.readonly {
            return Err(ArgosError::ReadonlyRequired(reason.clone()));
        }
        Ok(())
    }

    fn restore_pending_batch(
        &mut self,
        batch: PendingBatch,
        materialized_undo: Option<PendingUndo>,
    ) {
        self.pending = batch.changes;
        self.pending_payloads = batch.payloads;
        self.pending_payload_bytes = batch.payload_bytes;
        self.pending_bytes = batch.pending_bytes;
        self.pending_ops = batch.pending_ops;
        self.pending_since = batch.pending_since;
        self.pending_publish_due = batch.pending_publish_due;
        self.pending_reclaim_only = batch.reclaim;
        if let Some(undo) = materialized_undo {
            self.restore_pending(undo);
        }
        self.point_cache.get_mut().clear();
        self.decoded_cache.get_mut().clear();
    }

    fn discard_open_pending(&mut self) {
        self.pending.clear();
        self.pending_bytes = 0;
        self.pending_ops = 0;
        self.pending_since = None;
        self.pending_publish_due = false;
        self.pending_reclaim_only = false;
        self.pending_inodes.clear();
        self.pending_inode_bytes = 0;
        self.pending_entries.clear();
        self.pending_entry_bytes = 0;
        self.pending_mappings.clear();
        self.pending_payloads.clear();
        self.pending_payload_bytes = 0;
        self.materialize_inodes = None;
    }

    fn apply_sync_outcome(&mut self, mut sync: SyncingTxg, outcome: SyncOutcome) -> Result<()> {
        match outcome {
            SyncOutcome::Committed(payload) => {
                let SyncCommitted { tree, report } = *payload;
                self.block_tree = tree;
                self.current = (report.txid, report.root_hash);
                self.fenced = self.block_tree.fenced();
                if self.point_budget > 0 {
                    self.point_cache.get_mut().clear();
                }
                self.visible_revision = self.visible_revision.wrapping_add(1);
                let _ = sync;
                Ok(())
            }
            SyncOutcome::Retryable(payload) => {
                let SyncRetryable {
                    tree,
                    prepared,
                    payloads,
                    error,
                } = *payload;
                sync.state = Some(SyncState::Retry(Box::new(RetrySync {
                    tree,
                    prepared,
                    payloads,
                })));
                self.syncing = Some(sync);
                Err(error)
            }
            SyncOutcome::Failed(error) => {
                self.fenced = true;
                self.block_tree.set_fenced(true);
                self.point_cache.get_mut().clear();
                self.decoded_cache.get_mut().clear();
                self.visible_revision = self.visible_revision.wrapping_add(1);
                self.discard_open_pending();
                let _ = sync;
                Err(error)
            }
        }
    }

    fn start_sync_internal(&mut self) -> Result<()> {
        if self.fenced {
            return Err(ArgosError::IndeterminateCommit(
                "metadata writer must reopen".into(),
            ));
        }
        self.check_writable()?;
        if self.syncing.is_some() {
            return Err(ArgosError::Conflict(
                "metadata transaction sync already active".into(),
            ));
        }
        if !self.has_open_pending() {
            self.pending_publish_due = false;
            return Ok(());
        }
        let mut materialized_undo = None;
        if !self.pending_inodes.is_empty()
            || !self.pending_entries.is_empty()
            || !self.pending_mappings.is_empty()
        {
            let materialize_start = Instant::now();
            let result = self
                .materialize_inodes
                .ok_or_else(|| wire::corrupt("missing inode materializer"))
                .and_then(|materialize| materialize(self))
                .and_then(|mut edit| {
                    edit.reclaim = self.pending_reclaim_only;
                    materialized_undo = Some(self.pending_undo(&edit));
                    self.stage_foreground(edit, Vec::new())
                });
            self.metrics
                .observe(CommitPhase::Materialize, materialize_start.elapsed());
            if let Err(error) = result {
                self.fenced = true;
                self.point_cache.get_mut().clear();
                self.decoded_cache.get_mut().clear();
                return Err(error);
            }
            if !self.pending_inodes.is_empty()
                || !self.pending_entries.is_empty()
                || !self.pending_mappings.is_empty()
            {
                self.fenced = true;
                return Err(wire::corrupt("inode workset was not drained"));
            }
        }
        let batch = PendingBatch {
            changes: std::mem::take(&mut self.pending),
            payloads: std::mem::take(&mut self.pending_payloads),
            payload_bytes: std::mem::take(&mut self.pending_payload_bytes),
            pending_bytes: std::mem::take(&mut self.pending_bytes),
            pending_ops: std::mem::take(&mut self.pending_ops),
            pending_since: self.pending_since.take(),
            pending_publish_due: std::mem::take(&mut self.pending_publish_due),
            reclaim: std::mem::take(&mut self.pending_reclaim_only),
        };
        let reclaim_budget = if batch.changes.is_empty() {
            0
        } else {
            block_tree::AUTO_RECLAIM_BATCH
        };
        let allow_meta_reserve = batch.reclaim
            || self.current.0 == 0
            || batch.changes.values().any(Option::is_none)
            || batch.changes.keys().any(|k| k.domain_id() == Some(21));
        let total_start = Instant::now();
        let prepared = self.block_tree.prepare_commit(
            &batch.changes,
            None,
            reclaim_budget,
            allow_meta_reserve,
            &self.metrics,
        );
        self.fenced = self.block_tree.fenced();
        let (prepared, overlay) = match prepared {
            Ok(value) => value,
            Err(error) => {
                if !self.fenced
                    && matches!(
                        error,
                        ArgosError::DiskFull { .. } | ArgosError::ReadonlyRequired(_)
                    )
                {
                    self.restore_pending_batch(batch, materialized_undo);
                    return Err(error);
                }
                self.fenced = true;
                self.point_cache.get_mut().clear();
                self.decoded_cache.get_mut().clear();
                return Err(error);
            }
        };
        let planned_txid = prepared.txid();
        {
            let cache = self.decoded_cache.get_mut();
            for key in overlay.keys() {
                if !batch.changes.contains_key(key) {
                    cache.remove(key);
                }
            }
        }
        let sync_tree = self.block_tree.clone();
        let handle = spawn_sync_thread(SyncRequest {
            tree: sync_tree,
            prepared,
            payloads: batch.payloads,
            backend: self.backend.clone(),
            metrics: self.metrics.clone(),
            verify_every: self.drain_verify_every,
            replay: false,
            total_start,
        });
        let handle = match handle {
            Ok(handle) => handle,
            Err(error) => {
                self.fenced = true;
                self.point_cache.get_mut().clear();
                self.decoded_cache.get_mut().clear();
                return Err(error.into());
            }
        };
        self.visible_revision = self.visible_revision.wrapping_add(1);
        self.syncing = Some(SyncingTxg {
            overlay,
            planned_txid,
            total_start,
            state: Some(SyncState::Running(handle)),
        });
        Ok(())
    }

    fn complete_sync_blocking(&mut self) -> Result<()> {
        loop {
            let Some(mut sync) = self.syncing.take() else {
                return Ok(());
            };
            let outcome = match sync.state.take().unwrap() {
                SyncState::Running(handle) => match handle.join() {
                    Ok(outcome) => outcome,
                    Err(_) => SyncOutcome::Failed(ArgosError::Message(
                        "metadata sync worker panicked".into(),
                    )),
                },
                SyncState::Retry(retry) => {
                    let RetrySync {
                        tree,
                        prepared,
                        payloads,
                    } = *retry;
                    let handle = spawn_sync_thread(SyncRequest {
                        tree,
                        prepared,
                        payloads,
                        backend: self.backend.clone(),
                        metrics: self.metrics.clone(),
                        verify_every: self.drain_verify_every,
                        replay: true,
                        total_start: sync.total_start,
                    });
                    match handle {
                        Ok(handle) => {
                            sync.state = Some(SyncState::Running(handle));
                            self.syncing = Some(sync);
                            continue;
                        }
                        Err(error) => SyncOutcome::Failed(error.into()),
                    }
                }
            };
            return self.apply_sync_outcome(sync, outcome);
        }
    }

    pub(crate) fn flush_pending_async(&mut self) -> Result<()> {
        if self.fenced {
            return Err(ArgosError::IndeterminateCommit(
                "metadata writer must reopen".into(),
            ));
        }
        // A foreground burst can reach a pressure/max-transaction threshold
        // while an earlier certified commit is still in flight. After the
        // admission check, keep the new TXG queued and let background_sync
        // start it as soon as the active sync finishes.
        if self.syncing.is_some() {
            if self.has_open_pending() {
                self.pending_publish_due = true;
            }
            return Ok(());
        }
        if !self.has_open_pending() {
            self.pending_publish_due = false;
            return Ok(());
        }
        self.check_writable()?;
        self.start_sync_internal()?;
        Ok(())
    }

    pub(crate) fn background_sync(&mut self) -> Result<()> {
        if self.fenced {
            return Err(ArgosError::IndeterminateCommit(
                "metadata writer must reopen".into(),
            ));
        }
        if let Some(mut sync) = self.syncing.take() {
            match sync.state.take().unwrap() {
                SyncState::Running(handle) => {
                    if !handle.is_finished() {
                        sync.state = Some(SyncState::Running(handle));
                        self.syncing = Some(sync);
                        return Ok(());
                    }
                    let outcome = match handle.join() {
                        Ok(outcome) => outcome,
                        Err(_) => SyncOutcome::Failed(ArgosError::Message(
                            "metadata sync worker panicked".into(),
                        )),
                    };
                    self.apply_sync_outcome(sync, outcome)?;
                }
                SyncState::Retry(retry) => {
                    let RetrySync {
                        tree,
                        prepared,
                        payloads,
                    } = *retry;
                    let handle = spawn_sync_thread(SyncRequest {
                        tree,
                        prepared,
                        payloads,
                        backend: self.backend.clone(),
                        metrics: self.metrics.clone(),
                        verify_every: self.drain_verify_every,
                        replay: true,
                        total_start: sync.total_start,
                    });
                    match handle {
                        Ok(handle) => {
                            sync.state = Some(SyncState::Running(handle));
                            self.syncing = Some(sync);
                            return Ok(());
                        }
                        Err(error) => {
                            self.apply_sync_outcome(sync, SyncOutcome::Failed(error.into()))?;
                        }
                    }
                }
            }
        }
        if self.has_open_pending() && (self.pending_publish_due || self.deferred_commit_due()) {
            self.check_writable()?;
            self.start_sync_internal()?;
        }
        Ok(())
    }

    pub(crate) fn flush_pending(&mut self) -> Result<()> {
        if self.fenced {
            return Err(ArgosError::IndeterminateCommit(
                "metadata writer must reopen".into(),
            ));
        }
        self.complete_sync_blocking()?;
        if !self.has_open_pending() {
            return Ok(());
        }
        self.check_writable()?;
        self.start_sync_internal()?;
        self.complete_sync_blocking()?;
        Ok(())
    }

    pub fn commit(&mut self, changes: &TreeChanges<TypedKey>) -> Result<CommitReport> {
        self.commit_with_snapshot_mode(changes, None, false)
    }

    pub(super) fn commit_with_snapshot_mode(
        &mut self,
        changes: &TreeChanges<TypedKey>,
        snapshot: Option<&SnapshotEdit<TypedKey>>,
        allow_reserve: bool,
    ) -> Result<CommitReport> {
        if changes
            .keys()
            .any(|key| key.domain_id() == Some(SNAPSHOT_DOMAIN))
        {
            return Err(ArgosError::Invalid(
                "snapshot domain requires the snapshot transaction API".into(),
            ));
        }
        if self.syncing.is_some() {
            self.complete_sync_blocking()?;
        }
        if self.has_pending() {
            return Err(ArgosError::Conflict(
                "drain pending metadata before certified control transaction".into(),
            ));
        }
        self.check_writable()?;
        let commit_start = Instant::now();
        let reclaim_budget = if changes.is_empty() && snapshot.is_none() {
            0
        } else {
            block_tree::AUTO_RECLAIM_BATCH
        };
        // Deletions, unlinks, rmdirs, truncates, and view removals either
        // delete a key (None) or enqueue into the RETIRE domain (21); allow
        // them to consume the reclamation reserve so a full pool can always
        // free space.
        let allow_meta_reserve = allow_reserve
            || self.current.0 == 0
            || changes.values().any(Option::is_none)
            || changes.keys().any(|k| k.domain_id() == Some(21))
            || matches!(snapshot, Some(SnapshotEdit::Delete(_)));
        let result = self.block_tree.commit(
            changes,
            snapshot,
            reclaim_budget,
            allow_meta_reserve,
            &self.metrics,
        );
        self.fenced = self.block_tree.fenced();
        let report = result?;
        self.current = (report.txid, report.root_hash);
        if self.point_budget > 0 {
            let cache = self.point_cache.get_mut();
            cache.clear();
        }
        self.decoded_cache.get_mut().clear();
        self.visible_revision = self.visible_revision.wrapping_add(1);
        self.metrics
            .observe(CommitPhase::Total, commit_start.elapsed());
        Ok(report)
    }

    pub(crate) fn replica_health(&self) -> ReplicaHealth {
        let mut health = self.block_tree.replica_health();
        health.fenced |= self.fenced;
        if health.readonly.is_none() {
            health.readonly = self.readonly.clone();
        }
        health
    }

    pub(super) fn confirm_all(&mut self, count: usize) -> Result<()> {
        if self.syncing.is_some() {
            return self.check_writable();
        }
        self.block_tree.confirm_all(count)
    }

    pub(super) fn ensure_certified_base(&mut self) -> Result<()> {
        if self.syncing.is_some() {
            return self.check_writable();
        }
        self.block_tree.ensure_certified_base()
    }
    pub(crate) fn finish_background_sync(&mut self) -> Result<()> {
        self.complete_sync_blocking()
    }

    pub fn repair_stale(
        &mut self,
    ) -> Result<BTreeMap<String, std::result::Result<CommitIo, String>>> {
        if self.fenced {
            return Err(ArgosError::IndeterminateCommit(
                "paged metadata writer must reopen".into(),
            ));
        }
        self.block_tree.repair_stale()
    }

    pub(super) fn cached_verified<T: Clone + Send + Sync + 'static>(
        &self,
        key: TypedKey,
        decode: impl FnOnce(&[u8]) -> Result<T>,
    ) -> Result<T> {
        let value = self.cached_verified_shared(key, decode)?;
        Ok((*value).clone())
    }

    pub(super) fn cached_verified_shared<T: Clone + Send + Sync + 'static>(
        &self,
        key: TypedKey,
        decode: impl FnOnce(&[u8]) -> Result<T>,
    ) -> Result<Arc<T>> {
        self.cached_record_shared(key, decode)?
            .ok_or_else(|| wire::corrupt("missing decoded metadata record"))
    }

    pub(super) fn cached_record<T: Clone + Send + Sync + 'static>(
        &self,
        key: TypedKey,
        decode: impl FnOnce(&[u8]) -> Result<T>,
    ) -> Result<Option<T>> {
        Ok(self
            .cached_record_shared(key, decode)?
            .map(|value| (*value).clone()))
    }

    pub(super) fn cached_record_shared<T: Clone + Send + Sync + 'static>(
        &self,
        key: TypedKey,
        decode: impl FnOnce(&[u8]) -> Result<T>,
    ) -> Result<Option<Arc<T>>> {
        if self.runtime_cache && !self.fenced {
            if let Some(value) = self.decoded_cache.lock().get_shared(&key)? {
                return Ok(Some(value));
            }
        }
        let Some(bytes) = self.get(key.clone())? else {
            return Ok(None);
        };
        let value = Arc::new(decode(&bytes)?);
        if self.runtime_cache && !self.fenced {
            self.decoded_cache
                .lock()
                .remember_arc(key, &bytes, Arc::clone(&value));
        }
        Ok(Some(value))
    }

    pub fn set_point_cache_budget(&mut self, budget: usize) {
        self.point_cache.get_mut().clear();
        self.decoded_cache.get_mut().clear();
        self.point_budget = budget;
    }

    pub fn point_cache_info(&self) -> CacheInfo {
        self.point_cache.lock().info(self.point_budget)
    }

    pub fn get(&self, key: TypedKey) -> Result<Option<Vec<u8>>> {
        if !self.fenced {
            if let Some(value) = self.pending.get(&key) {
                return Ok(value.clone());
            }
        }
        self.get_durable(key)
    }

    pub(super) fn get_durable(&self, key: TypedKey) -> Result<Option<Vec<u8>>> {
        if self.fenced {
            return self.get_uncached(key);
        }
        if let Some(sync) = &self.syncing {
            if let Some(value) = sync.overlay.get(&key) {
                return Ok(value.clone());
            }
        }
        if self.point_budget == 0 {
            return self.get_uncached(key);
        }
        if let Some(value) = self.point_cache.lock().lookup(&key) {
            return Ok(value);
        }
        let value = self.get_uncached(key.clone())?;
        self.point_cache
            .lock()
            .insert(self.point_budget, key, value.clone());
        Ok(value)
    }

    fn get_uncached(&self, key: TypedKey) -> Result<Option<Vec<u8>>> {
        if self.fenced {
            return Err(ArgosError::IndeterminateCommit(
                "paged metadata reader must reopen".into(),
            ));
        }
        self.block_tree.get(&key)
    }

    fn scan_durable(&self, window: &ScanWindow<TypedKey>) -> Result<ScanPage<TypedKey>> {
        if self.fenced {
            return Err(ArgosError::IndeterminateCommit(
                "paged metadata reader must reopen".into(),
            ));
        }
        let Some(sync) = &self.syncing else {
            return self.block_tree.scan(window);
        };
        let overlay = &sync.overlay;
        let descending = window.order == ScanOrder::Descending;
        let overlay_range = overlay.range((window.start.clone(), window.end.clone()));
        let overlay_iter: Box<dyn Iterator<Item = (&TypedKey, &Option<Vec<u8>>)> + '_> =
            if descending {
                Box::new(overlay_range.rev())
            } else {
                Box::new(overlay_range)
            };
        let mut overlay_iter = overlay_iter.peekable();
        let mut base_window = window.clone();
        base_window.max_records = window.max_records.min(128);
        base_window.max_bytes = wire::MAX_VALUE + 4096;
        let mut base = std::collections::VecDeque::new();
        let mut base_more = true;
        let mut result = ScanPage {
            records: Vec::new(),
            more: false,
        };
        let mut bytes = 0usize;
        loop {
            if base.is_empty() && base_more {
                let page = self.block_tree.scan(&base_window)?;
                base_more = page.more;
                if let Some((last, _)) = page.records.last() {
                    if window.order == ScanOrder::Descending {
                        base_window.end = Bound::Excluded(last.clone());
                    } else {
                        base_window.start = Bound::Excluded(last.clone());
                    }
                } else {
                    base_more = false;
                }
                base = page.records.into();
            }
            let descending = window.order == ScanOrder::Descending;
            let overlay_front = overlay_iter.peek().copied();
            let base_front = base.front();
            let next_key = match (overlay_front, base_front) {
                (Some((okey, _)), Some((bkey, _))) => {
                    if descending {
                        if okey >= bkey {
                            Some(okey.clone())
                        } else {
                            Some(bkey.clone())
                        }
                    } else if okey <= bkey {
                        Some(okey.clone())
                    } else {
                        Some(bkey.clone())
                    }
                }
                (Some((okey, _)), None) => Some(okey.clone()),
                (None, Some((bkey, _))) => Some(bkey.clone()),
                (None, None) => None,
            };
            let Some(next_key) = next_key else {
                break;
            };
            let use_overlay = match (overlay_front, base_front) {
                (Some((okey, _)), Some((bkey, _))) => {
                    if descending {
                        okey >= bkey
                    } else {
                        okey <= bkey
                    }
                }
                (Some(_), None) => true,
                _ => false,
            };
            let (value, from_overlay) = if use_overlay {
                let (_, value) = overlay_iter.next().unwrap();
                if base.front().is_some_and(|(bkey, _)| *bkey == next_key) {
                    base.pop_front();
                }
                (value.clone(), true)
            } else {
                let (_, value) = base.pop_front().unwrap();
                (Some(value), false)
            };
            if from_overlay && value.is_none() {
                continue;
            }
            let value = value.unwrap();
            let cost = next_key.encoded_len().saturating_add(value.len());
            if result.records.len() >= window.max_records
                || cost > window.max_bytes.saturating_sub(bytes)
            {
                if result.records.is_empty() {
                    return Err(ArgosError::Invalid(
                        "metadata scan byte budget smaller than next record".into(),
                    ));
                }
                result.more = true;
                break;
            }
            bytes = bytes.saturating_add(cost);
            result.records.push((next_key, value));
        }
        Ok(result)
    }

    pub(super) fn seek_with_overlay(
        &self,
        window: &ScanWindow<TypedKey>,
        local: &TreeChanges<TypedKey>,
    ) -> Result<Option<(TypedKey, Vec<u8>)>> {
        window.validate()?;
        if self.fenced {
            return Err(ArgosError::IndeterminateCommit(
                "paged metadata reader must reopen".into(),
            ));
        }
        if window_empty(window) {
            return Ok(None);
        }
        let descending = window.order == ScanOrder::Descending;
        let nearest = |map: &TreeChanges<TypedKey>, skip_local: bool| {
            let mut range = map
                .range((window.start.clone(), window.end.clone()))
                .filter(|(key, value)| {
                    value.is_some() && (!skip_local || !local.contains_key(*key))
                });
            let found = if descending {
                range.next_back()
            } else {
                range.next()
            };
            found.map(|(key, value)| (key.clone(), value.as_ref().unwrap().clone()))
        };
        let candidate = match (nearest(local, false), nearest(&self.pending, true)) {
            (Some(a), Some(b)) => Some(
                if (descending && a.0 >= b.0) || (!descending && a.0 <= b.0) {
                    a
                } else {
                    b
                },
            ),
            (a, b) => a.or(b),
        };
        let mut bound = window.clone();
        if let Some((key, _)) = &candidate {
            if descending {
                bound.start = Bound::Excluded(key.clone());
            } else {
                bound.end = Bound::Excluded(key.clone());
            }
        }
        while !window_empty(&bound) {
            let mut single = bound.clone();
            single.max_records = 1;
            let next = self.scan_durable(&single)?.records.into_iter().next();
            let Some((key, value)) = next else {
                break;
            };
            if !local.contains_key(&key) && !self.pending.contains_key(&key) {
                return Ok(Some((key, value)));
            }
            if descending {
                bound.end = Bound::Excluded(key);
            } else {
                bound.start = Bound::Excluded(key);
            }
        }
        if let Some((key, value)) = &candidate {
            if key.encoded_len().saturating_add(value.len()) > window.max_bytes {
                return Err(ArgosError::Invalid(
                    "metadata scan byte budget smaller than next record".into(),
                ));
            }
        }
        Ok(candidate)
    }

    pub fn scan(&self, window: &ScanWindow<TypedKey>) -> Result<ScanPage<TypedKey>> {
        window.validate()?;
        if self.pending.is_empty() || self.fenced {
            return self.scan_durable(window);
        }
        match (&window.start, &window.end) {
            (Bound::Included(a) | Bound::Excluded(a), Bound::Included(b) | Bound::Excluded(b))
                if a > b =>
            {
                return Ok(ScanPage {
                    records: Vec::new(),
                    more: false,
                })
            }
            (Bound::Excluded(a), Bound::Excluded(b)) if a == b => {
                return Ok(ScanPage {
                    records: Vec::new(),
                    more: false,
                })
            }
            _ => {}
        }
        let descending = window.order == ScanOrder::Descending;
        let mut overlay = self
            .pending
            .range((window.start.clone(), window.end.clone()));
        let mut next_overlay = if descending {
            overlay.next_back()
        } else {
            overlay.next()
        };
        let mut base_window = window.clone();
        base_window.max_records = window.max_records.min(128);
        base_window.max_bytes = window.max_bytes.max(wire::MAX_VALUE + 4096);
        let mut base = std::collections::VecDeque::new();
        let mut base_more = true;
        let mut result = ScanPage {
            records: Vec::new(),
            more: false,
        };
        let mut bytes = 0usize;
        loop {
            if base.is_empty() && base_more {
                let page = self.scan_durable(&base_window)?;
                base_more = page.more;
                if let Some((last, _)) = page.records.last() {
                    if descending {
                        base_window.end = Bound::Excluded(last.clone());
                    } else {
                        base_window.start = Bound::Excluded(last.clone());
                    }
                } else {
                    base_more = false;
                }
                base = page.records.into();
            }
            let take_overlay = match (next_overlay, base.front()) {
                (Some((key, _)), Some((other, _))) => {
                    if descending {
                        key >= other
                    } else {
                        key <= other
                    }
                }
                (Some(_), None) => true,
                _ => false,
            };
            let next = if take_overlay {
                let (key, value) = next_overlay.take().unwrap();
                if base.front().is_some_and(|(other, _)| other == key) {
                    base.pop_front();
                }
                next_overlay = if descending {
                    overlay.next_back()
                } else {
                    overlay.next()
                };
                value.as_ref().map(|v| (key.clone(), v.clone()))
            } else if let Some(item) = base.pop_front() {
                Some(item)
            } else {
                break;
            };
            let Some((key, value)) = next else {
                continue;
            };
            let cost = key.encoded_len().saturating_add(value.len());
            if result.records.len() == window.max_records
                || cost > window.max_bytes.saturating_sub(bytes)
            {
                if result.records.is_empty() {
                    return Err(ArgosError::Invalid(
                        "metadata scan byte budget smaller than next record".into(),
                    ));
                }
                result.more = true;
                break;
            }
            bytes += cost;
            result.records.push((key, value));
        }
        Ok(result)
    }

    /// Full traversal for recovery and offline verification only.
    pub fn records(&self) -> Result<BTreeMap<TypedKey, Vec<u8>>> {
        if self.has_pending() {
            return Err(ArgosError::Conflict(
                "drain pending metadata before full traversal".into(),
            ));
        }
        if self.fenced {
            return Err(ArgosError::IndeterminateCommit(
                "paged metadata reader must reopen".into(),
            ));
        }
        self.block_tree.records()
    }

    pub const fn page_size() -> usize {
        PAGE_SIZE
    }

    pub fn create_snapshot(&mut self, name: &str) -> Result<SnapshotInfo> {
        let key = snapshot_key(name)?;
        if self.snapshot_info(name)?.is_some() {
            return Err(ArgosError::AlreadyExists(name.into()));
        }
        self.commit_with_snapshot_mode(
            &TypedChanges::new(),
            Some(&SnapshotEdit::Create(key)),
            false,
        )?;
        match self.snapshot_info(name) {
            Ok(Some(info)) => Ok(info),
            Ok(None) => {
                self.fenced = true;
                Err(ArgosError::CommittedDurabilityLoss(
                    "snapshot committed but descriptor readback missing".into(),
                ))
            }
            Err(err) => {
                self.fenced = true;
                Err(ArgosError::CommittedDurabilityLoss(format!(
                    "snapshot committed but descriptor readback failed: {err}"
                )))
            }
        }
    }

    pub fn delete_snapshot(&mut self, name: &str) -> Result<CommitReport> {
        let key = snapshot_key(name)?;
        if self.snapshot_info(name)?.is_none() {
            return Err(ArgosError::NotFound(name.into()));
        }
        self.commit_with_snapshot_mode(&TypedChanges::new(), Some(&SnapshotEdit::Delete(key)), true)
    }

    pub fn snapshot_info(&self, name: &str) -> Result<Option<SnapshotInfo>> {
        snapshot_key(name)?;
        self.block_tree.snapshot_info(name)
    }

    pub fn scan_snapshot(
        &self,
        name: &str,
        window: &ScanWindow<TypedKey>,
    ) -> Result<ScanPage<TypedKey>> {
        window.validate()?;
        snapshot_key(name)?;
        self.block_tree.scan_snapshot(name, window)
    }

    pub fn snapshot_page(
        &self,
        after: Option<&str>,
        max_records: usize,
        max_bytes: usize,
    ) -> Result<(Vec<(String, SnapshotInfo)>, bool)> {
        if let Some(name) = after {
            snapshot_key(name)?;
        }
        self.block_tree.snapshot_page(after, max_records, max_bytes)
    }

    /// Full physical/semantic allocator audit; does not run on fast mount.
    pub fn audit_allocators(&self) -> BTreeMap<String, Result<()>> {
        let check = self.block_tree.visit_owned_blocks(|_| Ok(()));
        BTreeMap::from([("shared-block-tree".to_owned(), check)])
    }
}

#[cfg(test)]
pub(crate) mod tests;
