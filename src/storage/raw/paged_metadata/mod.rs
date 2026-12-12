//! Authenticated copy-on-write metadata tree used by every pool.
//! The ordered compound-key codec, quorum certificates and per-member
//! persistent allocator are the sole production format. Publication
//! flushes unreachable pages before certifying a new logical root.
pub mod block_tree;
mod member;
mod metrics;
pub(in crate::storage::raw) use member::reclaim_reserve_bytes;
pub(crate) use metrics::{
    BackgroundVerifyKind, CommitPhase, DataPlaneByteKind, MetadataBodyPageKind, PerformanceMetrics,
};
pub mod objects;
mod payload;
pub mod physical;
mod reader;
pub mod typed;
mod typed_cache;
pub use reader::CertifiedReader;
pub use typed_cache::{CacheInfo, RecordCache};
mod wire;
pub use wire::{MetadataFeatures, TreeKey, TypedKey};

use crate::backend::StorageBackend;
use crate::error::{ArgosError, Result};
use member::{Member, Prepared};
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound;
use std::sync::Arc;
use std::time::Instant;
use wire::{Hash, Root, PAGE_SIZE, RESERVED_PAGES};

/// Synthetic device ID for the pool-wide logical arena used when bulk
/// metadata is stored as erasure-coded blocks rather than full replicas.
pub(super) const EC_METADATA_ARENA_ID: &str = "metadata";

/// A region exclusively reserved for this metadata format. The first two
/// 4 KiB pages are root slots; the next two are quorum certificates. Never point this at a live legacy checkpoint,
/// data extent, or allocator region.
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
pub type TreeChanges<K> = BTreeMap<K, Option<Vec<u8>>>;

/// Foreground graph edits can prove that a deleted node was allocated after
/// the durable lifecycle cursor. Such keys exist only in the pending overlay.
// The generic physical tree never interprets the typed inode workset.
type MappingKey = (String, objects::BlockKey);
type MappingChanges = BTreeMap<MappingKey, Option<objects::DataBlock>>;
type EntryKey = (String, u64, Vec<u8>);
type EntryChanges = BTreeMap<EntryKey, Option<u64>>;
type InodeChanges = BTreeMap<(String, u64), Option<objects::NamespaceInode>>;
type InodeMaterializer<K> = fn(&MetadataTree<K>) -> Result<ForegroundChanges<K>>;

struct ForegroundChanges<K: TreeKey> {
    // Namespace COW removals can retire nodes without deleting physical keys.
    reclaim: bool,
    changes: TreeChanges<K>,
    discarded: BTreeSet<K>,
    verified: DecodedCache<K>,
    inodes: InodeChanges,
    entries: EntryChanges,
    mappings: MappingChanges,
    materialize_inodes: Option<InodeMaterializer<K>>,
}

#[cfg(test)]
pub type Changes = TreeChanges<u64>;
pub type TypedChanges = TreeChanges<TypedKey>;
#[cfg(test)]
pub type PagedMetadata = MetadataTree<u64>;
pub type TypedMetadata = MetadataTree<TypedKey>;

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

type DecodedValue = (usize, Box<dyn std::any::Any + Send + Sync>);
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
        let expanded = bytes
            .get(8..12)
            .map(|b| u32::from_le_bytes(b.try_into().unwrap()) as usize)
            .unwrap_or(bytes.len());
        let charge = expanded.saturating_mul(4).saturating_add(256);
        self.insert(key, (charge, Box::new(value)));
    }

    fn get<T: Clone + Send + Sync + 'static>(&self, key: &K) -> Result<Option<T>> {
        self.entries
            .get(key)
            .map(|(_, entry)| {
                entry
                    .downcast_ref::<T>()
                    .cloned()
                    .ok_or_else(|| wire::corrupt("decoded metadata cache type mismatch"))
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
    // Use the typed value's owned capacity accounting, never serialize solely
    // to determine a workset budget.
    inode.workset_charge()
}

// Undo only the foreground edit's touched entries, not the entire dirty
// workset. Used when a batch publishes before the new operation is acknowledged.
struct PendingUndo<K: TreeKey> {
    records: Vec<(K, Option<Option<Vec<u8>>>)>,
    inodes: Vec<((String, u64), Option<objects::NamespaceInode>)>,
    entries: EntryChanges,
    mappings: MappingChanges,
    entry_bytes: usize,
    materialize_inodes: Option<InodeMaterializer<K>>,
    bytes: usize,
    inode_bytes: usize,
    ops: usize,
    reclaim: bool,
    payload_len: usize,
    payload_bytes: usize,
}

pub struct MetadataTree<K: TreeKey> {
    backend: Arc<dyn StorageBackend>,
    namespace: Hash,
    pool: [u8; 16],
    configured_members: usize,
    quorum: usize,
    members: Vec<Member<K>>,
    block_tree: Option<block_tree::BlockTree>,
    current: (u64, Hash),
    fenced: bool,
    /// A certified root can still be elected and read while no writable
    /// replica quorum can be rebuilt. The handle remains usable for reads;
    /// mutations fail with `ReadonlyRequired` until a fresh open retries
    /// recovery.
    readonly: Option<String>,
    pending: TreeChanges<K>,
    pending_bytes: usize,
    pending_ops: usize,
    pending_reclaim_only: bool,
    pending_inodes: BTreeMap<(String, u64), objects::NamespaceInode>,
    pending_inode_bytes: usize,
    pending_entries: BTreeMap<EntryKey, u64>,
    pending_mappings: BTreeMap<MappingKey, objects::DataBlock>,
    pending_entry_bytes: usize,
    materialize_inodes: Option<InodeMaterializer<K>>,
    pending_payloads: Vec<payload::PendingPayload>,
    pending_payload_bytes: usize,
    // A pre-publication device outage requires replay, not just another flush.
    pending_payload_replay: bool,
    deferred: bool,
    /// Readback stride for a drained deferred payload group. Set by the
    /// caller that owns the write-verification policy.
    drain_verify_every: usize,
    runtime_cache: bool,
    visible_revision: u64,
    metrics: Arc<PerformanceMetrics>,
    decoded_cache: parking_lot::Mutex<DecodedCache<K>>,
    point_budget: usize,
    point_cache: parking_lot::Mutex<typed_cache::State<K>>,
    capacity_alerted: bool,
    last_failure_stage: Option<&'static str>,
    last_member_errors: BTreeMap<String, String>,
}

fn validate_members(arenas: &[Arena]) -> Result<usize> {
    let unique = arenas
        .iter()
        .map(|arena| &arena.disk_id)
        .collect::<BTreeSet<_>>();
    if arenas.is_empty() || unique.len() != arenas.len() {
        return Err(ArgosError::Invalid(
            "paged metadata needs distinct voting members".into(),
        ));
    }
    Ok(arenas.len() / 2 + 1)
}

// Bind the full configured membership and region geometry into every root.
// A caller cannot accidentally lower the quorum by omitting missing devices.
fn namespace_identity(pool: [u8; 16], arenas: &[Arena]) -> Hash {
    let mut members = arenas.iter().collect::<Vec<_>>();
    members.sort_unstable_by(|a, b| a.disk_id.cmp(&b.disk_id));
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"ArgosFS/paged-metadata/membership/v1\0");
    hasher.update(&pool);
    hasher.update(&(members.len() as u64).to_le_bytes());
    for member in members {
        hasher.update(&(member.disk_id.len() as u64).to_le_bytes());
        hasher.update(member.disk_id.as_bytes());
        hasher.update(&member.offset.to_le_bytes());
        hasher.update(&member.length.to_le_bytes());
    }
    *hasher.finalize().as_bytes()
}

fn member_identity(namespace: Hash, disk_id: &str) -> Hash {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"ArgosFS/paged-metadata/member/v1\0");
    hasher.update(&namespace);
    hasher.update(disk_id.as_bytes());
    *hasher.finalize().as_bytes()
}

fn unavailable(need: usize, have: usize) -> ArgosError {
    ArgosError::QuorumUnavailable {
        operation: "paged metadata".into(),
        need,
        have,
    }
}

type Selection<K> = (Hash, usize, Vec<Member<K>>, (u64, Hash));

fn select_members<K: TreeKey>(
    backend: &dyn StorageBackend,
    pool: [u8; 16],
    arenas: Vec<Arena>,
) -> Result<Selection<K>> {
    select_members_inner::<K>(backend, pool, arenas, !K::PERSISTENT_ALLOCATOR)
}

fn select_members_inner<K: TreeKey>(
    backend: &dyn StorageBackend,
    pool: [u8; 16],
    arenas: Vec<Arena>,
    full: bool,
) -> Result<Selection<K>> {
    let quorum = validate_members(&arenas)?;
    let namespace = namespace_identity(pool, &arenas);
    let opened = std::thread::scope(|scope| {
        let jobs = arenas
            .iter()
            .map(|arena| {
                scope.spawn(move || Member::<K>::open(backend, arena.clone(), namespace, full))
            })
            .collect::<Vec<_>>();
        jobs.into_iter()
            .map(|job| job.join().expect("metadata member recovery panicked"))
            .collect::<Vec<_>>()
    });
    let mut members = Vec::new();
    for result in opened {
        match result {
            Ok(member) => members.push(member),
            Err(err @ ArgosError::IncompatibleFormat(_)) => return Err(err),
            Err(_) => {}
        }
    }
    let valid_members = members
        .iter()
        .filter(|member| member.headers_complete && member.roots.iter().any(Option::is_some))
        .count();
    // A damaged logical body does not erase the identity of a present
    // member. Certified recovery can rebuild such a member, but only when
    // a configured majority has readable, member-bound header evidence.
    let evidence_members = members
        .iter()
        .filter(|member| member.has_member_evidence())
        .count();
    if valid_members < quorum && (!K::PERSISTENT_ALLOCATOR || evidence_members < quorum) {
        return Err(unavailable(quorum, valid_members));
    }
    let mut votes = BTreeMap::<(u64, Hash), usize>::new();
    let mut certified = BTreeSet::new();
    for member in &members {
        let identities = member
            .roots
            .iter()
            .flatten()
            .map(|root| root.identity())
            .collect::<BTreeSet<_>>();
        for identity in identities {
            *votes.entry(identity).or_default() += 1;
        }
        certified.extend(
            member
                .certificates
                .iter()
                .flatten()
                .map(|root| root.identity()),
        );
    }
    // A certificate is evidence even when its associated root or body
    // is damaged. Never silently fall back behind a known commit.
    let mut eligible = certified.clone();
    eligible.extend(
        votes
            .iter()
            .filter(|(_, count)| **count >= quorum)
            .map(|(identity, _)| *identity),
    );
    let mut eligible = eligible.into_iter().rev();
    let current = eligible
        .next()
        .ok_or_else(|| unavailable(quorum, votes.values().copied().max().unwrap_or(0)))?;
    if eligible.next().is_some_and(|other| other.0 == current.0) {
        return Err(ArgosError::Conflict(
            "divergent metadata roots at the same transaction have quorum evidence".into(),
        ));
    }
    for member in &members {
        for root in member
            .roots
            .iter()
            .chain(member.certificates.iter())
            .flatten()
        {
            if root.identity() == current {
                root.validate_features(true)?;
            }
        }
    }
    if valid_members < quorum && !certified.contains(&current) {
        return Err(unavailable(quorum, valid_members));
    }
    if !full && !certified.contains(&current) {
        return select_members_inner::<K>(backend, pool, arenas, true);
    }
    if !votes.contains_key(&current) {
        return Err(ArgosError::CorruptedMetadata(
            "latest certified metadata root has no intact copy; refusing rollback".into(),
        ));
    }
    Ok((namespace, quorum, members, current))
}

/// Keep the four publication phases separate; avoid spawning and joining
/// a thread for the common single-member case. Multi-member I/O stays parallel.
fn member_phase<T: Send, R: Send>(jobs: Vec<T>, run: impl Fn(T) -> R + Sync) -> Vec<R> {
    if jobs.len() <= 1 {
        return jobs.into_iter().map(run).collect();
    }
    std::thread::scope(|scope| {
        let run = &run;
        let jobs = jobs
            .into_iter()
            .map(|job| scope.spawn(move || run(job)))
            .collect::<Vec<_>>();
        jobs.into_iter()
            .map(|job| job.join().expect("metadata member phase panicked"))
            .collect()
    })
}

impl MetadataTree<TypedKey> {
    /// Change the digest used for newly written tree pages and objects.
    /// The BLAKE3 bootstrap, existing pages and immutable objects are not rewritten.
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
        self.set_digest_preference(sha256)
    }

    pub fn features(&self) -> Result<MetadataFeatures> {
        if let Some(bt) = &self.block_tree {
            return Ok(bt.features());
        }
        self.members
            .iter()
            .find_map(|member| {
                member
                    .root_slot(self.current)
                    .and_then(|slot| member.roots[slot])
                    .and_then(|root| root.physical)
                    .map(|physical| physical.features)
            })
            .ok_or_else(|| wire::corrupt("missing certified features"))
    }

    fn set_digest_preference(&mut self, sha256: bool) -> Result<()> {
        if self.has_pending() || self.fenced {
            return Err(ArgosError::Conflict(
                "feature activation requires a healthy drained writer".into(),
            ));
        }
        if let Some(bt) = self.block_tree.as_mut() {
            let report = bt.enable_sha256_preference(sha256)?;
            self.current = (report.txid, report.root_hash);
            self.visible_revision = self.visible_revision.wrapping_add(1);
            return Ok(());
        }
        self.ensure_certified_base(None)?;
        self.confirm_all(self.configured_members)?;
        let old = self.features()?;
        let mut features = old;
        if sha256 {
            features.incompat |= MetadataFeatures::SHA256_CAPABILITY;
            features.compat |= MetadataFeatures::PREFER_SHA256;
        } else {
            features.compat &= !MetadataFeatures::PREFER_SHA256;
        }
        if old == features {
            return Ok(());
        }
        features.validate(true)?;
        let txid = self
            .current
            .0
            .checked_add(1)
            .ok_or_else(|| ArgosError::Invalid("metadata transaction ID exhausted".into()))?;
        let mut plans = Vec::with_capacity(self.members.len());
        for (index, member) in self.members.iter().enumerate() {
            let slot = member
                .root_slot(self.current)
                .ok_or_else(|| wire::corrupt("missing feature activation member root"))?;
            plans.push((
                index,
                member.prepare_feature_upgrade(&*self.backend, slot, txid, features)?,
            ));
        }
        self.publish_plans(plans, BTreeMap::new(), None, None, None)?;
        self.visible_revision = self.visible_revision.wrapping_add(1);
        // A successful quorum is authoritative even if a member fails after
        // publication. Report the committed state and require repair before
        // claiming all members have been fenced against old software.
        if let Err(err) = self.confirm_all(self.configured_members) {
            self.fenced = true;
            return Err(ArgosError::CommittedDurabilityLoss(format!(
                "feature activation certified but not confirmed on every member: {err}"
            )));
        }
        Ok(())
    }

    /// Format a new empty metadata arena with explicitly negotiated features.
    /// Existing pools must use a certified upgrade transaction instead.
    pub fn format_with_features(
        backend: Arc<dyn StorageBackend>,
        pool: [u8; 16],
        arenas: Vec<Arena>,
        features: MetadataFeatures,
    ) -> Result<Self> {
        Self::format_selected_with_features(backend, pool, arenas, None, features)
    }

    /// Format a ZFS-style `BlockTree` metadata engine using shared per-member
    /// block allocation and self-describing erasure-coded `BlockPtr`s.
    pub fn format_block_tree(
        backend: Arc<dyn StorageBackend>,
        pool: [u8; 16],
        arenas: Vec<Arena>,
        write_layout: block_tree::ptr::BlockWriteLayout,
    ) -> Result<Self> {
        let bt = block_tree::BlockTree::format(backend.clone(), pool, arenas, write_layout)?;
        Ok(Self::from_block_tree(backend, pool, bt))
    }

    /// Open a ZFS-style `BlockTree` metadata engine from its replicated root ring.
    pub fn open_block_tree(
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
        let namespace = block_tree::root::pool_namespace(pool);
        let configured_members = bt.configured_members();
        let quorum = configured_members / 2 + 1;
        let current = bt.current_identity();
        let readonly = bt.readonly().map(ToOwned::to_owned);
        Self {
            backend,
            namespace,
            pool,
            configured_members,
            quorum,
            members: Vec::new(),
            block_tree: Some(bt),
            current,
            fenced: false,
            readonly,
            pending: BTreeMap::new(),
            pending_bytes: 0,
            pending_ops: 0,
            pending_reclaim_only: false,
            pending_inodes: BTreeMap::new(),
            pending_inode_bytes: 0,
            pending_entries: BTreeMap::new(),
            pending_mappings: BTreeMap::new(),
            pending_entry_bytes: 0,
            materialize_inodes: None,
            pending_payloads: Vec::new(),
            pending_payload_bytes: 0,
            pending_payload_replay: false,
            deferred: false,
            drain_verify_every: 1,
            runtime_cache: false,
            visible_revision: 0,
            metrics: Arc::new(PerformanceMetrics::default()),
            decoded_cache: parking_lot::Mutex::new(DecodedCache {
                entries: BTreeMap::new(),
                bytes: 0,
            }),
            point_budget: 0,
            point_cache: parking_lot::Mutex::new(typed_cache::State::default()),
            capacity_alerted: false,
            last_failure_stage: None,
            last_member_errors: BTreeMap::new(),
        }
    }

    pub fn is_block_tree(&self) -> bool {
        self.block_tree.is_some()
    }

    pub fn block_tree(&self) -> Option<&block_tree::BlockTree> {
        self.block_tree.as_ref()
    }

    pub fn block_tree_mut(&mut self) -> Option<&mut block_tree::BlockTree> {
        self.block_tree.as_mut()
    }

    pub(crate) fn metadata_owned_extents(&self) -> Result<Vec<crate::types::PhysicalExtent>> {
        match &self.block_tree {
            Some(bt) => bt.owned_extents(),
            None => Ok(Vec::new()),
        }
    }

    pub(crate) fn oldest_retained_root_txid(&self) -> Result<u64> {
        if let Some(bt) = &self.block_tree {
            return bt.oldest_retained_txid();
        }
        self.members
            .iter()
            .flat_map(|member| member.roots.iter().flatten().map(|root| root.txid))
            .min()
            .ok_or_else(|| wire::corrupt("missing retained metadata root"))
    }

    pub(crate) fn sync_block_tree_state(&mut self) {
        if let Some(bt) = &self.block_tree {
            self.backend = bt.backend().clone();
            self.configured_members = bt.configured_members();
            self.quorum = self.configured_members / 2 + 1;
            self.current = bt.current_identity();
            self.fenced = bt.fenced();
            self.readonly = bt.readonly().map(ToOwned::to_owned);
            self.point_cache.get_mut().clear();
            self.decoded_cache.get_mut().clear();
            self.visible_revision = self.visible_revision.wrapping_add(1);
        }
    }
}

impl<K: TreeKey> MetadataTree<K> {
    /// Initialize previously unused, zero-rooted regions. All members must
    /// be accessible. This is intentionally not an in-place legacy migration.
    pub fn format(
        backend: Arc<dyn StorageBackend>,
        pool: [u8; 16],
        arenas: Vec<Arena>,
    ) -> Result<Self> {
        Self::format_selected(backend, pool, arenas, None)
    }

    pub(super) fn format_selected(
        backend: Arc<dyn StorageBackend>,
        pool: [u8; 16],
        arenas: Vec<Arena>,
        selected: Option<&BTreeSet<String>>,
    ) -> Result<Self> {
        Self::format_selected_with_features(
            backend,
            pool,
            arenas,
            selected,
            MetadataFeatures::default(),
        )
    }

    fn format_selected_with_features(
        backend: Arc<dyn StorageBackend>,
        pool: [u8; 16],
        arenas: Vec<Arena>,
        selected: Option<&BTreeSet<String>>,
        features: MetadataFeatures,
    ) -> Result<Self> {
        features.validate(true)?;
        let quorum = validate_members(&arenas)?;
        let chosen = arenas
            .iter()
            .filter(|arena| selected.is_none_or(|ids| ids.contains(&arena.disk_id)))
            .collect::<Vec<_>>();
        if chosen.len() < quorum {
            return Err(unavailable(quorum, chosen.len()));
        }

        let namespace = namespace_identity(pool, &arenas);
        for arena in &chosen {
            arena.views::<K>(&*backend)?;
            for slot in 0..RESERVED_PAGES {
                if arena.read(&*backend, slot)?.iter().any(|byte| *byte != 0) {
                    return Err(ArgosError::Conflict(format!(
                        "metadata arena on {} is not empty",
                        arena.disk_id
                    )));
                }
            }
        }
        let empty = Root {
            txid: 0,
            tree: None,
            physical: K::PERSISTENT_ALLOCATOR.then_some(wire::PhysicalState {
                features,
                ..Default::default()
            }),
        };
        for arena in &chosen {
            for slot in 0..2 {
                arena.write(
                    &*backend,
                    slot,
                    &empty.encode::<K>(
                        member_identity(namespace, &arena.disk_id),
                        arena.pages(),
                        false,
                    ),
                )?;
            }
            backend.flush_device(&arena.disk_id)?;
        }
        for arena in &chosen {
            for slot in 2..4 {
                arena.write(
                    &*backend,
                    slot,
                    &empty.encode::<K>(
                        member_identity(namespace, &arena.disk_id),
                        arena.pages(),
                        true,
                    ),
                )?;
            }
            backend.flush_device(&arena.disk_id)?;
        }
        Self::open(backend, pool, arenas)
    }

    /// Recover the highest independently verified root on a strict majority
    /// of the supplied *configured* membership, not merely the online set.
    /// A newer minority root is never selected. Missing/unreadable members
    /// are excluded from writes until a separate repair brings them current.
    pub fn open(
        backend: Arc<dyn StorageBackend>,
        pool: [u8; 16],
        arenas: Vec<Arena>,
    ) -> Result<Self> {
        let configured_members = arenas.len();
        let (namespace, quorum, members, current) = select_members::<K>(&*backend, pool, arenas)?;
        Ok(Self {
            backend,
            namespace,
            pool,
            configured_members,
            quorum,
            members,
            block_tree: None,
            current,
            fenced: false,
            readonly: None,
            pending: BTreeMap::new(),
            pending_bytes: 0,
            pending_ops: 0,
            pending_reclaim_only: false,
            pending_inodes: BTreeMap::new(),
            pending_inode_bytes: 0,
            pending_entries: BTreeMap::new(),
            pending_mappings: BTreeMap::new(),
            pending_entry_bytes: 0,
            materialize_inodes: None,
            pending_payloads: Vec::new(),
            pending_payload_bytes: 0,
            pending_payload_replay: false,
            deferred: false,
            drain_verify_every: 1,
            runtime_cache: false,
            visible_revision: 0,
            metrics: Arc::new(PerformanceMetrics::default()),
            decoded_cache: parking_lot::Mutex::new(DecodedCache {
                entries: BTreeMap::new(),
                bytes: 0,
            }),
            point_budget: 0,
            point_cache: parking_lot::Mutex::new(typed_cache::State::default()),
            capacity_alerted: false,
            last_failure_stage: None,
            last_member_errors: BTreeMap::new(),
        })
    }

    #[cfg(test)]
    pub fn test_live_pages(&self) -> Vec<(String, usize, u64)> {
        self.members
            .iter()
            .map(|m| (m.arena.disk_id.clone(), m.diag().0, m.diag().1))
            .collect()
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
    pub(crate) fn has_pending(&self) -> bool {
        !self.pending.is_empty()
            || !self.pending_payloads.is_empty()
            || !self.pending_inodes.is_empty()
            || !self.pending_entries.is_empty()
            || !self.pending_mappings.is_empty()
    }
    /// Readback stride used when a deferred payload group drains. `1` keeps a
    /// complete readback before publication, matching offline repair. `0`
    /// publishes without a foreground readback; Autopilot and scrub provide
    /// the later integrity checks.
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
        for member in &mut self.members {
            member.set_plan_cache(enabled);
        }
    }
    pub(crate) fn deferred(&self) -> bool {
        self.deferred
    }

    /// Accept one already validated foreground edit into a bounded overlay.
    /// All edits in the overlay target the same next certified generation.
    /// The durable identity is not advanced until the entire batch publishes.
    #[cfg(test)]
    pub(crate) fn commit_foreground(&mut self, changes: TreeChanges<K>) -> Result<()> {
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

    fn commit_foreground_edit(&mut self, edit: ForegroundChanges<K>) -> Result<()> {
        self.commit_foreground_with_payloads(edit, Vec::new())
    }

    fn commit_foreground_with_payloads(
        &mut self,
        edit: ForegroundChanges<K>,
        payloads: Vec<payload::PendingPayload>,
    ) -> Result<()> {
        self.check_writable()?;
        if !self.deferred {
            return self.stage_foreground(edit, payloads);
        }
        // Upper counts deliberately include replaced entries. Near the backed
        // allocator limit, shorten the dirty group and actually certify it
        // before acknowledging this operation. This is a pressure signal,
        // not an allocation estimate used to reject writes.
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
        let (roomy, headroom_pages) = if self.block_tree.is_some() {
            // Shared-allocation block trees allocate from the whole pool's
            // shared free space rather than a fixed per-member metadata arena;
            // use a generous headroom estimate so deferred write batches match
            // large-arena pools instead of draining every few MiB.
            (true, 1_048_576u64)
        } else {
            let roomy = self
                .members
                .iter()
                .filter(|member| {
                    member
                        .growth_free(&*self.backend, self.current)
                        .ok()
                        .flatten()
                        .is_some_and(|free| free >= pressure_pages)
                })
                .count()
                >= self.quorum;
            let headroom_pages = self
                .members
                .iter()
                .filter_map(|member| {
                    member
                        .growth_free(&*self.backend, self.current)
                        .ok()
                        .flatten()
                })
                .min()
                .unwrap_or(0);
            (roomy, headroom_pages)
        };
        let pages_per_mapping = 2u64;
        let capacity_ops = headroom_pages
            .saturating_sub(pressure_pages)
            .checked_div(pages_per_mapping)
            .unwrap_or(0);
        let op_limit = capacity_ops.clamp(31, 4096) as usize;
        let bytes_per_op = 256 * 1024usize;
        let record_limit = capacity_ops.saturating_mul(16).clamp(8192, 1 << 20) as usize;
        // A group's payload needs its mappings plus one record per block, so
        // the page budget bounds it directly rather than through a fixed
        // constant that kept every group at the same small size regardless of
        // how much metadata space the pool actually has.
        // Each 256 KiB block costs a mapping record plus its share of the
        // block tree and ledgers, which measured at roughly one metadata page
        // per block. Reserving the other half of the headroom keeps a group
        // from consuming the pages a concurrent publish needs.
        let payload_limit = headroom_pages
            .saturating_sub(pressure_pages)
            .saturating_mul(128 * 1024)
            .clamp(32 * 1024 * 1024u64, 1024 * 1024 * 1024u64) as usize;
        let publish = !roomy
            || self.pending_ops >= op_limit
            || bytes >= op_limit.saturating_mul(bytes_per_op)
            || records >= record_limit
            || payload_bytes >= payload_limit
            || inode_bytes >= 8 * 1024 * 1024
            || inodes >= 8192
            || mappings >= record_limit
            || entries >= 8192
            || entry_bytes >= 4 * 1024 * 1024;
        if !publish {
            return self.stage_foreground(edit, payloads);
        }
        let undo = self.pending_undo(&edit);
        self.stage_foreground(edit, payloads)?;
        let result = self.flush_pending();
        if !self.fenced
            && (matches!(
                result,
                Err(ArgosError::DiskFull { .. } | ArgosError::ReadonlyRequired(_))
            ) || result.as_ref().is_err_and(|error| {
                self.pending_payload_replay && payload::member_unavailable(error)
            }))
        {
            // The newly submitted operation was not acknowledged. Keep the
            // previously accepted overlay, including its staged payloads.
            self.restore_pending(undo);
        }
        result
    }

    fn pending_undo(&self, edit: &ForegroundChanges<K>) -> PendingUndo<K> {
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
        }
    }

    fn restore_pending(&mut self, undo: PendingUndo<K>) {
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
        self.visible_revision = self.visible_revision.wrapping_add(1);
        self.point_cache.get_mut().clear();
        self.decoded_cache.get_mut().clear();
    }

    fn stage_foreground(
        &mut self,
        edit: ForegroundChanges<K>,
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
            self.commit_with_snapshot_mode(&changes, None, None, reclaim)?;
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
        // The graph supplies this evidence only for monotonically allocated
        // node IDs newer than the certified lifecycle cursor. Check that
        // every hinted deletion actually removes a visible pending value.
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
        self.pending_ops += 1;
        self.visible_revision = self.visible_revision.wrapping_add(1);
        Ok(())
    }
    fn admit_verified(&mut self, verified: DecodedCache<K>) {
        if self.runtime_cache && !self.fenced {
            let cache = self.decoded_cache.get_mut();
            for (key, entry) in verified.entries {
                cache.insert(key, entry);
            }
        }
    }

    /// Reject new mutations once recovery has established that this handle
    /// cannot safely publish. Reading the certified root (and any previously
    /// acknowledged deferred overlay) does not require a writable quorum.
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

    /// Known pre-publication capacity and read-only errors retain acknowledged
    /// work; ambiguous publication or payload integrity errors still fence.
    pub(crate) fn flush_pending(&mut self) -> Result<()> {
        if self.fenced {
            return Err(ArgosError::IndeterminateCommit(
                "metadata writer must reopen".into(),
            ));
        }
        if !self.has_pending() {
            return Ok(());
        }
        self.check_writable()?;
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
                    // Materialization is part of the existing group, not a
                    // separate growth operation.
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
        let changes = std::mem::take(&mut self.pending);
        let payloads = std::mem::take(&mut self.pending_payloads);
        let payload_bytes = std::mem::take(&mut self.pending_payload_bytes);
        let pending_bytes = std::mem::take(&mut self.pending_bytes);
        let pending_ops = std::mem::take(&mut self.pending_ops);
        let reclaim = std::mem::take(&mut self.pending_reclaim_only);
        let visible_cache = std::mem::take(self.decoded_cache.get_mut());
        // A payload verification error is never treated as a metadata-space
        // condition. Only the commit planner can return recoverable DiskFull.
        // A zero stride means the foreground policy deferred verification:
        // the certified shard digests still make a later read detect damage.
        let verify_start = Instant::now();
        // Certify the referencing metadata only after every affected payload
        // member has flushed, even when foreground readback is disabled.
        let verified = payload::verify_pending(
            &*self.backend,
            &payloads,
            self.drain_verify_every,
            self.pending_payload_replay,
        );
        self.metrics
            .observe(CommitPhase::PayloadVerify, verify_start.elapsed());
        // Only a positively identified member outage before metadata
        // publication is retryable. Retain the visible group, so reads of
        // previously certified or acknowledged data do not become fenced.
        if verified.as_ref().is_err_and(payload::member_unavailable) {
            self.pending = changes;
            self.pending_payloads = payloads;
            self.pending_payload_bytes = payload_bytes;
            self.pending_bytes = pending_bytes;
            self.pending_ops = pending_ops;
            self.pending_reclaim_only = reclaim;
            *self.decoded_cache.get_mut() = visible_cache;
            if let Some(undo) = materialized_undo {
                self.restore_pending(undo);
            }
            self.pending_payload_replay = true;
            return verified;
        }
        self.pending_payload_replay = false;
        let result = match verified {
            Ok(()) => match self.commit_with_snapshot_mode(&changes, None, None, reclaim) {
                Err(error @ (ArgosError::DiskFull { .. } | ArgosError::ReadonlyRequired(_)))
                    if !self.fenced =>
                {
                    self.pending = changes;
                    self.pending_payloads = payloads;
                    self.pending_payload_bytes = payload_bytes;
                    self.pending_bytes = pending_bytes;
                    self.pending_ops = pending_ops;
                    self.pending_reclaim_only = reclaim;
                    *self.decoded_cache.get_mut() = visible_cache;
                    if let Some(undo) = materialized_undo {
                        self.restore_pending(undo);
                    }
                    return Err(error);
                }
                other => other.map(|_| ()),
            },
            Err(error) => Err(error),
        };
        if let Err(error) = result {
            self.fenced = true;
            self.point_cache.get_mut().clear();
            self.decoded_cache.get_mut().clear();
            return Err(error);
        }
        *self.decoded_cache.get_mut() = visible_cache;
        Ok(())
    }

    /// Page reads/writes count the engine's operations, excluding recovery
    /// scans and device flushes. No full namespace traversal is performed.
    pub fn commit(&mut self, changes: &TreeChanges<K>) -> Result<CommitReport> {
        self.commit_allowed(changes, None)
    }

    pub(super) fn commit_allowed(
        &mut self,
        changes: &TreeChanges<K>,
        allowed: Option<&BTreeSet<String>>,
    ) -> Result<CommitReport> {
        self.commit_with_snapshot(changes, allowed, None)
    }

    pub(super) fn commit_with_snapshot(
        &mut self,
        changes: &TreeChanges<K>,
        allowed: Option<&BTreeSet<String>>,
        snapshot: Option<&SnapshotEdit<K>>,
    ) -> Result<CommitReport> {
        self.commit_with_snapshot_mode(changes, allowed, snapshot, false)
    }

    /// `allow_reserve` lets a commit consume the reclamation reserve. Only the
    /// path that is explicitly reclaiming metadata may do that.
    pub(super) fn commit_with_snapshot_mode(
        &mut self,
        changes: &TreeChanges<K>,
        allowed: Option<&BTreeSet<String>>,
        snapshot: Option<&SnapshotEdit<K>>,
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
        if self.has_pending() {
            return Err(ArgosError::Conflict(
                "drain pending metadata before certified control transaction".into(),
            ));
        }
        self.check_writable()?;
        if let Some(bt) = self.block_tree.as_mut() {
            let commit_start = Instant::now();
            let mut typed_changes = TreeChanges::<TypedKey>::new();
            for (k, v) in changes {
                let tk = k
                    .as_typed_key()
                    .ok_or_else(|| wire::corrupt("block tree requires typed keys"))?;
                typed_changes.insert(tk.clone(), v.clone());
            }
            let typed_snapshot = match snapshot {
                Some(SnapshotEdit::Create(k)) => Some(SnapshotEdit::Create(
                    k.as_typed_key()
                        .ok_or_else(|| wire::corrupt("block tree requires typed snapshot key"))?
                        .clone(),
                )),
                Some(SnapshotEdit::Delete(k)) => Some(SnapshotEdit::Delete(
                    k.as_typed_key()
                        .ok_or_else(|| wire::corrupt("block tree requires typed snapshot key"))?
                        .clone(),
                )),
                None => None,
            };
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
            let result = bt.commit(
                &typed_changes,
                typed_snapshot.as_ref(),
                reclaim_budget,
                allow_meta_reserve,
                &self.metrics,
            );
            self.fenced = bt.fenced();
            let report = result?;
            self.current = (report.txid, report.root_hash);
            if self.point_budget > 0 {
                let cache = self.point_cache.get_mut();
                if snapshot.is_some() {
                    cache.clear();
                } else {
                    for key in changes.keys() {
                        cache.remove(key);
                    }
                    // Shared allocator also mutates REGION (8) and FREE (9);
                    // invalidate those domains from the point cache.
                    cache.clear();
                }
            }
            self.decoded_cache.get_mut().clear();
            self.visible_revision = self.visible_revision.wrapping_add(1);
            self.metrics
                .observe(CommitPhase::Total, commit_start.elapsed());
            return Ok(report);
        }
        let commit_start = Instant::now();
        self.ensure_certified_base(allowed)?;
        let mut recovered = false;
        loop {
            let txid =
                self.current.0.checked_add(1).ok_or_else(|| {
                    ArgosError::Invalid("metadata transaction ID exhausted".into())
                })?;
            // A first publication and any transaction that deletes records may
            // consume the reclamation reserve: those are exactly the commits that
            // can repay it. An explicit caller decision can widen that.
            let allow_reserve =
                allow_reserve || self.current.1 == [0; 32] || changes.values().any(Option::is_none);
            let mut failures = BTreeMap::new();
            let mut capacity_failures = 0usize;
            let mut capacity_error = None;
            let jobs: Vec<_> = self
                .members
                .iter()
                .enumerate()
                .filter_map(|(index, member)| {
                    if allowed.is_some_and(|ids| !ids.contains(&member.arena.disk_id)) {
                        return None;
                    }
                    Some((index, member, member.root_slot(self.current)?))
                })
                .collect();
            let eligible = jobs.len();
            let prepare_start = Instant::now();
            let plans: Vec<(usize, Prepared)> = member_phase(jobs, |(index, member, slot)| {
                (
                    index,
                    member.prepare(&*self.backend, slot, txid, changes, snapshot, allow_reserve),
                )
            })
            .into_iter()
            .filter_map(|(index, plan)| match plan {
                Ok(plan) => Some((index, plan)),
                Err(err) => {
                    failures.insert(self.members[index].arena.disk_id.clone(), err.to_string());
                    if matches!(err, ArgosError::DiskFull { .. }) {
                        capacity_failures += 1;
                        capacity_error.get_or_insert(err);
                    }
                    None
                }
            })
            .collect();
            self.metrics
                .observe(CommitPhase::Prepare, prepare_start.elapsed());
            // Certified root election is separate from writable quorum
            // recovery. A certificate or a shallow root does not prove that
            // the replica body is readable. If fewer replicas can prepare than
            // the preserved quorum, rebuild the damaged/stale members from a
            // verified peer before failing the transaction.
            if plans.len() < self.quorum && capacity_error.is_none() && !recovered {
                recovered = true;
                self.recover_writable_quorum(allowed)?;
                continue;
            }
            let report = self.publish_plans(
                plans,
                failures,
                None,
                Some((eligible, Some(capacity_failures))),
                capacity_error,
            )?;
            // Only the writer can change the root. Point cache entries whose
            // keys were not changed remain valid across certified commits.
            // Snapshot-domain edits are not represented in changes.
            if self.point_budget > 0 {
                let cache = self.point_cache.get_mut();
                if snapshot.is_some() {
                    cache.clear();
                } else {
                    for key in changes.keys() {
                        cache.remove(key);
                    }
                }
            }
            if snapshot.is_some() {
                self.decoded_cache.get_mut().clear();
            } else {
                for key in changes.keys() {
                    self.decoded_cache.get_mut().remove(key);
                }
            }
            self.visible_revision = self.visible_revision.wrapping_add(1);
            self.metrics
                .observe(CommitPhase::Total, commit_start.elapsed());
            return Ok(report);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn replica_health(&self) -> ReplicaHealth {
        if let Some(bt) = &self.block_tree {
            return bt.replica_health();
        }
        let mut current = 0;
        let mut certified = 0;
        let mut stale_members = Vec::new();
        for member in &self.members {
            if let Some(slot) = member.root_slot(self.current) {
                current += 1;
                if member.is_certified(slot) {
                    certified += 1;
                }
            } else {
                stale_members.push(member.arena.disk_id.clone());
            }
        }
        ReplicaHealth {
            configured: self.configured_members,
            present: self.members.len(),
            current,
            certified,
            quorum: self.quorum,
            fenced: self.fenced,
            readonly: self.readonly.clone(),
            stale_members,
            last_failure_stage: self.last_failure_stage,
            last_member_errors: self.last_member_errors.clone(),
        }
    }

    fn record_member_failure(&mut self, stage: &'static str, failures: &BTreeMap<String, String>) {
        self.last_failure_stage = Some(stage);
        for (disk, error) in failures {
            self.last_member_errors
                .entry(disk.clone())
                .or_insert_with(|| error.clone());
        }
        eprintln!("argosfs: metadata transaction failure ({stage}): {failures:?}");
    }

    fn publish_plans(
        &mut self,
        plans: Vec<(usize, Prepared)>,
        mut failures: BTreeMap<String, String>,
        expected: Option<(u64, Hash)>,
        capacity: Option<(usize, Option<usize>)>,
        capacity_error: Option<ArgosError>,
    ) -> Result<CommitReport> {
        if plans.len() < self.quorum {
            self.record_member_failure("prepare", &failures);
            // All current voters either prepared or ran out of local pages.
            // No root has been published; a current quorum blocked solely
            // by capacity is not a loss of the certified base.
            if let Some((ec, ce)) = capacity {
                if ec >= self.quorum && ce.is_some_and(|n| plans.len() + n == ec) {
                    if let Some(err) = capacity_error {
                        if !self.capacity_alerted {
                            eprintln!(
                                "argosfs: paged metadata arena is full on too many current voters; \
                                 writes fail with ENOSPC until space is reclaimed or the \
                                 metadata reserve is enlarged"
                            );
                            self.capacity_alerted = true;
                        }
                        return Err(err);
                    }
                }
            }
            return Err(unavailable(self.quorum, plans.len()));
        }
        let identity = plans[0].1.root.identity();
        if expected.is_some_and(|expected| expected != identity)
            || plans
                .iter()
                .any(|(_, plan)| plan.root.identity() != identity)
        {
            return Err(ArgosError::Conflict(
                "replicas produced different logical metadata roots".into(),
            ));
        }
        // Complete the body write/flush phase on a quorum before publishing
        // any root. A failed body write cannot change an acknowledged root.
        let (logical_pages, allocator_pages) =
            plans
                .iter()
                .fold((0usize, 0usize), |(logical, allocator), (_, plan)| {
                    let (plan_logical, plan_allocator) = plan.body_page_counts();
                    (
                        logical.saturating_add(plan_logical),
                        allocator.saturating_add(plan_allocator),
                    )
                });
        self.metrics
            .add_metadata_body_pages(MetadataBodyPageKind::Logical, logical_pages);
        self.metrics
            .add_metadata_body_pages(MetadataBodyPageKind::Allocator, allocator_pages);
        let body_start = Instant::now();
        let durable: Vec<(usize, Prepared)> = member_phase(plans, |(index, plan)| {
            let result = self.members[index].write_body(&*self.backend, &plan);
            (index, plan, result)
        })
        .into_iter()
        .filter_map(|(index, plan, result)| match result {
            Ok(()) => Some((index, plan)),
            Err(err) => {
                failures.insert(self.members[index].arena.disk_id.clone(), err.to_string());
                None
            }
        })
        .collect();
        self.metrics
            .observe(CommitPhase::Body, body_start.elapsed());
        if durable.len() < self.quorum {
            self.record_member_failure("body", &failures);
            return Err(unavailable(self.quorum, durable.len()));
        }
        // A root write or flush error may nonetheless have reached storage.
        // Drop ambiguous members from this handle and fence the entire
        // writer if a quorum was not confirmed; never retry against stale
        // in-memory allocation state.
        let mut by_index = durable.into_iter().collect::<BTreeMap<_, _>>();
        let namespace = self.namespace;
        let jobs = self
            .members
            .iter_mut()
            .enumerate()
            .filter_map(|(index, member)| Some((index, member, by_index.remove(&index)?)))
            .collect();
        let backend = &*self.backend;
        let root_start = Instant::now();
        let results = member_phase(jobs, |(index, member, plan)| {
            let result = member.publish(backend, namespace, plan);
            (index, member.arena.disk_id.clone(), result)
        });
        self.metrics
            .observe(CommitPhase::Root, root_start.elapsed());
        let mut committed = BTreeMap::new();
        let mut ambiguous = BTreeSet::new();
        for (index, disk, result) in results {
            match result {
                Ok(io) => {
                    committed.insert(disk, io);
                }
                Err(err) => {
                    failures.insert(disk, err.to_string());
                    ambiguous.insert(index);
                }
            }
        }
        let mut index = 0;
        self.members.retain(|_| {
            let keep = !ambiguous.contains(&index);
            index += 1;
            keep
        });
        if committed.len() < self.quorum {
            self.record_member_failure("root", &failures);
            self.fenced = true;
            return Err(ArgosError::IndeterminateCommit(format!(
                "paged metadata root: confirmed {} of {} required members",
                committed.len(),
                self.quorum
            )));
        }
        // Publish independent certificates only after a root quorum is
        // durable. This second barrier prevents silent rollback if an
        // acknowledged root subsequently loses one of its original voters.
        let jobs = self
            .members
            .iter_mut()
            .filter(|member| committed.contains_key(&member.arena.disk_id))
            .collect();
        let backend = &*self.backend;
        let certificate_start = Instant::now();
        let certificates = member_phase(jobs, |member| {
            let result = member.certify(backend, namespace, identity);
            (member.arena.disk_id.clone(), result)
        });
        self.metrics
            .observe(CommitPhase::Certificate, certificate_start.elapsed());
        let mut certified = 0;
        for (disk, result) in certificates {
            match result {
                Ok(()) => {
                    certified += 1;
                    let io = committed.get_mut(&disk).unwrap();
                    io.pages_written += 1;
                    io.pages_read += 1;
                }
                Err(err) => {
                    failures.insert(disk, err.to_string());
                }
            }
        }
        if certified < self.quorum {
            self.record_member_failure("certificate", &failures);
            self.fenced = true;
            return Err(ArgosError::IndeterminateCommit(format!(
                "paged metadata certificate: confirmed {certified} of {} required members",
                self.quorum
            )));
        }
        if !failures.is_empty() {
            self.record_member_failure("partial", &failures);
        }
        // Retain the first causal diagnostic for a stale replica until it
        // actually participates in a successful certified transaction again.
        for disk in committed
            .keys()
            .filter(|disk| !failures.contains_key(*disk))
        {
            self.last_member_errors.remove(disk);
        }
        if self.last_member_errors.is_empty() {
            self.last_failure_stage = None;
        }
        self.current = identity;
        self.capacity_alerted = false;
        Ok(CommitReport {
            txid: identity.0,
            root_hash: identity.1,
            members: committed,
            failures,
        })
    }

    fn ensure_certified_base(&mut self, allowed: Option<&BTreeSet<String>>) -> Result<()> {
        if let Some(bt) = self.block_tree.as_mut() {
            return bt.ensure_certified_base();
        }
        let holders = |tree: &Self| {
            tree.members
                .iter()
                .filter(|m| {
                    allowed.is_none_or(|ids| ids.contains(&m.arena.disk_id))
                        && m.root_slot(tree.current).is_some()
                })
                .count()
        };
        if K::PERSISTENT_ALLOCATOR
            && allowed.is_none()
            && holders(self) < self.quorum
            && self.members.len() >= self.quorum
        {
            // A durable certificate can select a generation with fewer
            // surviving copies than a new transaction requires. Rebuild
            // replicas before issuing mutations rather than rejecting a
            // recoverable pool. Never expand an explicit topology quorum.
            self.recover_writable_quorum(None)?;
        }
        let holders = holders(self);
        if holders < self.quorum {
            return Err(unavailable(self.quorum, holders));
        }
        let mut certified = self
            .members
            .iter()
            .filter(|m| {
                if allowed.is_some_and(|ids| !ids.contains(&m.arena.disk_id)) {
                    return false;
                }
                m.root_slot(self.current)
                    .is_some_and(|slot| m.is_certified(slot))
            })
            .count();
        if certified >= self.quorum {
            return Ok(());
        }
        // The recovered root had physical quorum or a durable certificate.
        // Re-certify it before overwriting any older root slot.
        for member in &mut self.members {
            if allowed.is_some_and(|ids| !ids.contains(&member.arena.disk_id)) {
                continue;
            }
            if member
                .root_slot(self.current)
                .is_some_and(|slot| !member.is_certified(slot))
                && member
                    .certify(&*self.backend, self.namespace, self.current)
                    .is_ok()
            {
                certified += 1;
            }
        }
        if certified < self.quorum {
            return Err(unavailable(self.quorum, certified));
        }
        Ok(())
    }

    /// Count replicas that can actually participate in a write. Unlike the
    /// cheap shallow-root count used on the normal fast path, this requires a
    /// verified body and, for the persistent allocator format, a complete
    /// allocator/alternate-root pairing. It is only consulted after a recovery
    /// scan, never on every commit.
    fn verified_writable_members(&self, allowed: Option<&BTreeSet<String>>) -> usize {
        self.members
            .iter()
            .filter(|member| {
                allowed.is_none_or(|ids| ids.contains(&member.arena.disk_id))
                    && member.root_slot(self.current).is_some_and(|slot| {
                        !K::PERSISTENT_ALLOCATOR
                            || (member.paired(slot) && member.allocator_healthy())
                    })
            })
            .count()
    }

    fn readonly_required(&mut self, message: String) -> ArgosError {
        self.readonly = Some(message.clone());
        ArgosError::ReadonlyRequired(message)
    }

    /// Rebuild damaged or stale replicas from a verified peer. The elected
    /// certified root is already fixed; this only restores a writable quorum
    /// and never changes the logical transaction. If the quorum cannot be
    /// safely restored, the handle becomes read-only instead of treating the
    /// damaged replica as a writable member.
    fn recover_writable_quorum(&mut self, allowed: Option<&BTreeSet<String>>) -> Result<()> {
        if !K::PERSISTENT_ALLOCATOR {
            return Err(unavailable(
                self.quorum,
                self.verified_writable_members(allowed),
            ));
        }
        if allowed.is_some() {
            // Never expand an explicit topology quorum with a full-member
            // repair. The caller selected the eligible replica set.
            return Err(unavailable(
                self.quorum,
                self.verified_writable_members(allowed),
            ));
        }
        let report = match self.repair_stale() {
            Ok(report) => report,
            Err(err) => {
                return Err(self.readonly_required(format!(
                    "writable metadata quorum cannot be restored: {err}"
                )))
            }
        };
        let have = self.verified_writable_members(None);
        if have >= self.quorum {
            return Ok(());
        }
        let failures = report
            .iter()
            .filter_map(|(disk, result)| result.as_ref().err().map(|err| format!("{disk}: {err}")))
            .collect::<Vec<_>>()
            .join("; ");
        Err(self.readonly_required(format!(
            "writable metadata quorum cannot be restored: need {}, have {have} readable replicas{}",
            self.quorum,
            if failures.is_empty() {
                String::new()
            } else {
                format!(": {failures}")
            }
        )))
    }

    pub(super) fn confirm_all(&mut self, count: usize) -> Result<()> {
        if let Some(bt) = self.block_tree.as_mut() {
            return bt.confirm_all(count);
        }
        if self.members.len() != count
            || self
                .members
                .iter()
                .any(|m| m.root_slot(self.current).is_none())
        {
            return Err(ArgosError::Conflict(
                format!("not every configured member has the staged metadata root (txid {}, missing {:?}, present {}/{count})", self.current.0, self.members.iter().filter(|m| m.root_slot(self.current).is_none()).map(|m| &m.arena.disk_id).collect::<Vec<_>>(), self.members.len()),
            ));
        }
        for member in &mut self.members {
            // A paired, already verified certificate belongs to the exact
            // current root. The exclusive writer cannot lose it without a
            // failed publication or a topology change. Do not rewrite and
            // flush it again before every payload transaction.
            if member
                .root_slot(self.current)
                .is_some_and(|slot| member.has_verified_certificate(slot))
            {
                continue;
            }
            member.certify(&*self.backend, self.namespace, self.current)?;
        }
        Ok(())
    }

    /// Rebuild one member's complete metadata replica from a verified source
    /// into a blank device that occupies the same logical slot. The old and
    /// new device may share the same disk ID, so the source and destination
    /// are deliberately separate backends. This does not alter the logical
    /// root, the member set, or the metadata arena geometry.
    pub(super) fn rebuild_replica(
        &self,
        target_disk: &str,
        target_arena: Arena,
        source_disk: Option<&str>,
        source_backend: &dyn StorageBackend,
        target_backend: &dyn StorageBackend,
    ) -> Result<CommitIo> {
        if self.fenced {
            return Err(ArgosError::IndeterminateCommit(
                "paged metadata writer must reopen".into(),
            ));
        }
        if target_arena.disk_id != target_disk {
            return Err(wire::corrupt("replacement arena identity mismatch"));
        }
        let source = match source_disk {
            Some(id) => self
                .members
                .iter()
                .find(|member| member.arena.disk_id == id)
                .ok_or_else(|| wire::corrupt("replacement source member is absent"))?,
            None => self
                .members
                .iter()
                .find(|member| member.arena.disk_id != target_disk)
                .ok_or_else(|| wire::corrupt("replacement has no verified metadata source"))?,
        };
        let source_slot = source
            .root_slot(self.current)
            .ok_or_else(|| wire::corrupt("replacement source lacks the selected root"))?;
        if K::PERSISTENT_ALLOCATOR && !(source.paired(source_slot) && source.allocator_healthy()) {
            return Err(wire::corrupt(
                "replacement source metadata allocator is not verified",
            ));
        }
        let mut target = Member::<K>::open(target_backend, target_arena, self.namespace, false)?;
        // A retry after a failed source scan must not inherit a partially
        // published root. The new device is blank by preflight, so this is
        // only meaningful for the fallback path.
        target.reset_recovery_roots(target_backend)?;
        let mut plan =
            target.prepare_repair_from(target_backend, source_backend, source, source_slot)?;
        if plan.root.identity() != self.current {
            return Err(wire::corrupt(
                "replacement changed the logical metadata root",
            ));
        }
        let slot = plan.slot;
        target.stage_body(target_backend, &mut plan)?;
        let io = target.publish(target_backend, self.namespace, plan)?;
        target.certify_slot(target_backend, self.namespace, self.current, slot)?;
        Ok(CommitIo {
            pages_read: io.pages_read.saturating_add(1),
            pages_written: io.pages_written.saturating_add(1),
        })
    }

    /// Resynchronize verified but stale configured members from the selected
    /// root. Full graph copy is a recovery operation, never a steady-state
    /// commit. An ambiguous repair publication excludes that member until
    /// reopen but cannot change the globally selected logical transaction.
    pub fn repair_stale(
        &mut self,
    ) -> Result<BTreeMap<String, std::result::Result<CommitIo, String>>> {
        if self.fenced {
            return Err(ArgosError::IndeterminateCommit(
                "paged metadata writer must reopen".into(),
            ));
        }
        if let Some(bt) = self.block_tree.as_mut() {
            return bt.repair_stale();
        }
        let mut report = BTreeMap::new();
        let mut ambiguous = BTreeSet::new();
        let mut unreadable = BTreeSet::new();
        if K::PERSISTENT_ALLOCATOR {
            for (index, member) in self.members.iter_mut().enumerate() {
                if let Err(err) = member.refresh_recovery_roots(&*self.backend) {
                    unreadable.insert(index);
                    report.insert(member.arena.disk_id.clone(), Err(err.to_string()));
                }
            }
        }
        if !self.members.iter().enumerate().any(|(index, member)| {
            !unreadable.contains(&index) && member.root_slot(self.current).is_some()
        }) {
            return Err(wire::corrupt(
                "latest certified metadata root has no verified repair source",
            ));
        }
        // Rebuild replicas that already hold the latest root and have a
        // usable allocator first. They can restore their own pairing without
        // a peer, and become the verified source that the remaining replicas
        // need regardless of their configured member order.
        let mut repair_order: Vec<usize> = (0..self.members.len())
            .filter(|index| !unreadable.contains(index))
            .collect();
        repair_order.sort_by_key(|&index| {
            let member = &self.members[index];
            match (
                member.root_slot(self.current).is_some(),
                member.allocator_healthy(),
            ) {
                (true, true) => 0,
                (true, false) => 1,
                (false, _) => 2,
            }
        });
        for index in repair_order {
            if unreadable.contains(&index) {
                continue;
            }
            let disk = self.members[index].arena.disk_id.clone();
            let mut total = CommitIo::default();
            let mut rebuilt = false;
            if K::PERSISTENT_ALLOCATOR && !self.members[index].allocator_healthy() {
                let has_source = self.members.iter().enumerate().any(|(i, member)| {
                    i != index
                        && !unreadable.contains(&i)
                        && !ambiguous.contains(&i)
                        && member.root_slot(self.current).is_some_and(|slot| {
                            !K::PERSISTENT_ALLOCATOR
                                || (member.paired(slot) && member.allocator_healthy())
                        })
                });
                if !has_source {
                    report.insert(
                        disk.clone(),
                        Err("no verified metadata rebuild source".into()),
                    );
                    continue;
                }
                if let Err(err) = self.members[index].reset_recovery_roots(&*self.backend) {
                    ambiguous.insert(index);
                    report.insert(disk.clone(), Err(err.to_string()));
                    continue;
                }
                rebuilt = true;
            }
            // If both old roots are damaged, the first publication restores
            // one root. A second publication replaces the damaged alternate
            // and establishes the exact allocator/root pairing.
            for _ in 0..3 {
                let current_slot = self.members[index].root_slot(self.current);
                if current_slot.is_some_and(|slot| {
                    !K::PERSISTENT_ALLOCATOR
                        || (self.members[index].paired(slot)
                            && self.members[index].allocator_healthy())
                }) {
                    if total.pages_written != 0 {
                        report.insert(disk.clone(), Ok(total));
                    }
                    break;
                }
                let prepared = if let Some(slot) = current_slot {
                    self.members[index].prepare(
                        &*self.backend,
                        slot,
                        self.current.0,
                        &TreeChanges::new(),
                        None,
                        true,
                    )
                } else {
                    let source = self.members.iter().enumerate().find_map(|(i, member)| {
                        if i == index || unreadable.contains(&i) || ambiguous.contains(&i) {
                            return None;
                        }
                        member.root_slot(self.current).and_then(|slot| {
                            (!K::PERSISTENT_ALLOCATOR
                                || (member.paired(slot) && member.allocator_healthy()))
                            .then_some((member, slot))
                        })
                    });
                    match source {
                        Some((source, slot)) => {
                            self.members[index].prepare_repair(&*self.backend, source, slot)
                        }
                        None => Err(wire::corrupt("no verified metadata repair source")),
                    }
                };
                let plan = match prepared {
                    Ok(plan) => plan,
                    Err(err) => {
                        // A readable tree head can still hide a damaged
                        // allocator or descendant. Rebuild the replica from a
                        // verified peer once, then retry the same publication.
                        if !rebuilt
                            && K::PERSISTENT_ALLOCATOR
                            && matches!(
                                err,
                                ArgosError::Checksum(_) | ArgosError::CorruptedMetadata(_)
                            )
                            && self.members.iter().enumerate().any(|(i, member)| {
                                i != index
                                    && !unreadable.contains(&i)
                                    && !ambiguous.contains(&i)
                                    && member.root_slot(self.current).is_some_and(|slot| {
                                        !K::PERSISTENT_ALLOCATOR
                                            || (member.paired(slot) && member.allocator_healthy())
                                    })
                            })
                        {
                            match self.members[index].reset_recovery_roots(&*self.backend) {
                                Ok(()) => {
                                    rebuilt = true;
                                    continue;
                                }
                                Err(reset) => {
                                    ambiguous.insert(index);
                                    report.insert(disk.clone(), Err(reset.to_string()));
                                    break;
                                }
                            }
                        }
                        report.insert(disk.clone(), Err(err.to_string()));
                        break;
                    }
                };
                if plan.root.identity() != self.current {
                    report.insert(
                        disk.clone(),
                        Err("repair changed logical root identity".into()),
                    );
                    break;
                }
                let published_slot = plan.slot;
                if let Err(err) = self.members[index].write_body(&*self.backend, &plan) {
                    report.insert(disk.clone(), Err(err.to_string()));
                    break;
                }
                match self.members[index].publish(&*self.backend, self.namespace, plan) {
                    Ok(io) => {
                        if let Err(err) = self.members[index].certify_slot(
                            &*self.backend,
                            self.namespace,
                            self.current,
                            published_slot,
                        ) {
                            report.insert(disk.clone(), Err(err.to_string()));
                            break;
                        }
                        total.pages_written += io.pages_written + 1;
                        total.pages_read += io.pages_read + 1;
                        if self.members[index]
                            .root_slot(self.current)
                            .is_some_and(|slot| {
                                !K::PERSISTENT_ALLOCATOR
                                    || (self.members[index].paired(slot)
                                        && self.members[index].allocator_healthy())
                            })
                        {
                            report.insert(disk.clone(), Ok(total));
                            break;
                        }
                        report.insert(
                            disk.clone(),
                            Err("metadata repair did not restore allocator pairing".into()),
                        );
                    }
                    Err(err) => {
                        ambiguous.insert(index);
                        report.insert(disk.clone(), Err(err.to_string()));
                        break;
                    }
                }
            }
        }
        let mut index = 0;
        self.members.retain(|_| {
            let keep = !ambiguous.contains(&index);
            index += 1;
            keep
        });
        if self.verified_writable_members(None) >= self.quorum {
            self.readonly = None;
        }
        Ok(report)
    }

    /// Cache decoded authenticated records, never authorization results.
    /// Mutable ledgers are keyed and invalidated on each visible replacement.
    /// Bound the charge using the expanded envelope length.
    pub(super) fn cached_verified<T: Clone + Send + Sync + 'static>(
        &self,
        key: K,
        decode: impl FnOnce(&[u8]) -> Result<T>,
    ) -> Result<T> {
        self.cached_record(key, decode)?
            .ok_or_else(|| wire::corrupt("missing decoded metadata record"))
    }

    pub(super) fn cached_record<T: Clone + Send + Sync + 'static>(
        &self,
        key: K,
        decode: impl FnOnce(&[u8]) -> Result<T>,
    ) -> Result<Option<T>> {
        if self.runtime_cache && !self.fenced {
            if let Some(value) = self.decoded_cache.lock().get(&key)? {
                return Ok(Some(value));
            }
        }
        let Some(bytes) = self.get(key.clone())? else {
            return Ok(None);
        };
        let value = decode(&bytes)?;
        if self.runtime_cache && !self.fenced {
            self.decoded_cache
                .lock()
                .remember(key, &bytes, value.clone());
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
    pub fn get(&self, key: K) -> Result<Option<Vec<u8>>> {
        if !self.fenced {
            if let Some(value) = self.pending.get(&key) {
                return Ok(value.clone());
            }
        }
        self.get_durable(key)
    }

    pub(super) fn get_durable(&self, key: K) -> Result<Option<Vec<u8>>> {
        if self.point_budget == 0 || self.fenced {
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

    fn get_uncached(&self, key: K) -> Result<Option<Vec<u8>>> {
        if let Some(bt) = &self.block_tree {
            if self.fenced {
                return Err(ArgosError::IndeterminateCommit(
                    "paged metadata reader must reopen".into(),
                ));
            }
            let tk = key
                .as_typed_key()
                .ok_or_else(|| wire::corrupt("block tree requires typed key"))?;
            return bt.get(tk);
        }
        if K::PERSISTENT_ALLOCATOR {
            let window = ScanWindow {
                start: Bound::Included(key.clone()),
                end: Bound::Included(key),
                max_records: 1,
                max_bytes: wire::MAX_VALUE + 4096,
                order: ScanOrder::Ascending,
            };
            return Ok(self
                .read_current(|member, slot| member.seek_first(&*self.backend, slot, &window))?
                .map(|(_, value)| value));
        }
        self.read_current(|member, slot| member.get(&*self.backend, slot, &key))
    }

    fn scan_durable(&self, window: &ScanWindow<K>) -> Result<ScanPage<K>> {
        if let Some(bt) = &self.block_tree {
            if self.fenced {
                return Err(ArgosError::IndeterminateCommit(
                    "paged metadata reader must reopen".into(),
                ));
            }
            let typed_window = ScanWindow {
                start: map_bound_to_typed(&window.start)?,
                end: map_bound_to_typed(&window.end)?,
                max_records: window.max_records,
                max_bytes: window.max_bytes,
                order: window.order,
            };
            let page = bt.scan(&typed_window)?;
            let records = page
                .records
                .into_iter()
                .map(|(k, v)| {
                    Ok((
                        K::from_typed_key(k)
                            .ok_or_else(|| wire::corrupt("block tree typed key mismatch"))?,
                        v,
                    ))
                })
                .collect::<Result<Vec<_>>>()?;
            return Ok(ScanPage {
                records,
                more: page.more,
            });
        }
        self.read_current(|member, slot| member.scan(&*self.backend, slot, window))
    }
    /// Seek only the next visible record, without traversing additional
    /// leaves to determine pagination. A closer dirty record bounds the
    /// durable lookup, and tombstones suppress the old value.
    pub(super) fn seek_with_overlay(
        &self,
        window: &ScanWindow<K>,
        local: &TreeChanges<K>,
    ) -> Result<Option<(K, Vec<u8>)>> {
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
        let nearest = |map: &TreeChanges<K>, skip_local: bool| {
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
            let next = if self.block_tree.is_some() {
                let mut single = bound.clone();
                single.max_records = 1;
                self.scan_durable(&single)?.records.into_iter().next()
            } else {
                self.read_current(|member, slot| member.seek_first(&*self.backend, slot, &bound))?
            };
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

    pub fn scan(&self, window: &ScanWindow<K>) -> Result<ScanPage<K>> {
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

    /// Full traversal for recovery, migration and offline verification only.
    pub fn records(&self) -> Result<BTreeMap<K, Vec<u8>>> {
        if self.has_pending() {
            return Err(ArgosError::Conflict(
                "drain pending metadata before full traversal".into(),
            ));
        }
        if let Some(bt) = &self.block_tree {
            if self.fenced {
                return Err(ArgosError::IndeterminateCommit(
                    "paged metadata reader must reopen".into(),
                ));
            }
            return bt
                .records()?
                .into_iter()
                .map(|(k, v)| {
                    Ok((
                        K::from_typed_key(k)
                            .ok_or_else(|| wire::corrupt("block tree typed key mismatch"))?,
                        v,
                    ))
                })
                .collect();
        }
        self.read_current(|member, slot| member.records(&*self.backend, slot))
    }

    fn read_current<T>(&self, read: impl Fn(&Member<K>, usize) -> Result<T>) -> Result<T> {
        if self.fenced {
            return Err(ArgosError::IndeterminateCommit(
                "paged metadata reader must reopen".into(),
            ));
        }
        let mut last = None;
        for member in &self.members {
            if let Some(slot) = member.root_slot(self.current) {
                match read(member, slot) {
                    Ok(result) => return Ok(result),
                    Err(err) => last = Some(err),
                }
            }
        }
        Err(last.unwrap_or_else(|| unavailable(self.quorum, 0)))
    }

    /// Size of a persisted page including its physical checksum.
    pub const fn page_size() -> usize {
        PAGE_SIZE
    }
}

/// A named, immutable metadata generation. The digest contains no local
/// page addresses and is identical on every voting member.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SnapshotInfo {
    pub txid: u64,
    pub root_hash: [u8; 32],
}

impl SnapshotInfo {
    fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() != 40 {
            return Err(wire::corrupt("invalid snapshot descriptor"));
        }
        Ok(Self {
            txid: u64::from_le_bytes(bytes[..8].try_into().unwrap()),
            root_hash: bytes[8..].try_into().unwrap(),
        })
    }
}

fn map_bound_to_typed<K: TreeKey>(bound: &Bound<K>) -> Result<Bound<TypedKey>> {
    Ok(match bound {
        Bound::Included(k) => Bound::Included(
            k.as_typed_key()
                .ok_or_else(|| wire::corrupt("block tree requires typed key"))?
                .clone(),
        ),
        Bound::Excluded(k) => Bound::Excluded(
            k.as_typed_key()
                .ok_or_else(|| wire::corrupt("block tree requires typed key"))?
                .clone(),
        ),
        Bound::Unbounded => Bound::Unbounded,
    })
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

impl MetadataTree<TypedKey> {
    /// Transfer the complete certified logical DAG to a newly formatted
    /// disjoint staging arena. Translate physical pointers but preserve the
    /// logical root identity and every named snapshot. The source remains
    /// authoritative until the caller certifies its configuration switch.
    pub(super) fn transfer_from(&mut self, source: &mut Self) -> Result<CommitReport> {
        if self.fenced
            || source.fenced
            || self.txid() != 0
            || source.txid() == 0
            || self.pool != source.pool
            || !Arc::ptr_eq(&self.backend, &source.backend)
        {
            return Err(ArgosError::Conflict(
                "certified graph transfer requires empty same-pool disjoint staging".into(),
            ));
        }
        for target in &self.members {
            for old in &source.members {
                let a = &target.arena;
                let b = &old.arena;
                if a.disk_id == b.disk_id
                    && a.offset < b.offset.saturating_add(b.length)
                    && b.offset < a.offset.saturating_add(a.length)
                {
                    return Err(ArgosError::Conflict(
                        "certified graph transfer arenas overlap".into(),
                    ));
                }
            }
        }
        source.ensure_certified_base(None)?;
        self.ensure_certified_base(None)?;
        let mut failures = BTreeMap::new();
        let mut plans = Vec::new();
        for (index, target) in self.members.iter().enumerate() {
            let mut last = None;
            let mut plan = None;
            for old in &source.members {
                if let Some(slot) = old.root_slot(source.current) {
                    match target.prepare_repair(&*self.backend, old, slot) {
                        Ok(prepared) => {
                            plan = Some(prepared);
                            break;
                        }
                        Err(err) => last = Some(err.to_string()),
                    }
                }
            }
            if let Some(mut plan) = plan {
                // Stage each replica as soon as its plan is ready. Retaining
                // every replica's staged pages until publication multiplies
                // compaction memory by the member count, which is unbounded
                // for a large namespace. The target arena is disjoint and
                // inactive, so an early body write is safe: it becomes
                // reachable only after the certified configuration switch.
                match target.stage_body(&*self.backend, &mut plan) {
                    Ok(()) => plans.push((index, plan)),
                    Err(err) => {
                        failures.insert(target.arena.disk_id.clone(), err.to_string());
                    }
                }
            } else {
                failures.insert(
                    target.arena.disk_id.clone(),
                    last.unwrap_or_else(|| "no verified certified transfer source".into()),
                );
            }
        }
        let report = self.publish_plans(plans, failures, Some(source.current), None, None)?;
        self.point_cache.get_mut().clear();
        Ok(report)
    }

    /// Transfer the certified logical DAG between two trees whose physical
    /// storage is disjoint even though their logical arena identities overlap.
    /// Used by EC metadata staging: the source EC backend still addresses the
    /// old shard banks while the target backend addresses the new geometry.
    /// The caller is responsible for proving the two physical regions cannot
    /// alias (the staging plan carves the target from free data space).
    pub(super) fn transfer_from_disjoint(&mut self, source: &mut Self) -> Result<CommitReport> {
        if self.fenced
            || source.fenced
            || self.txid() != 0
            || source.txid() == 0
            || self.pool != source.pool
        {
            return Err(ArgosError::Conflict(
                "certified graph transfer requires empty same-pool staging".into(),
            ));
        }
        let source_backend = source.backend.clone();
        source.ensure_certified_base(None)?;
        self.ensure_certified_base(None)?;
        let mut failures = BTreeMap::new();
        let mut plans = Vec::new();
        for (index, target) in self.members.iter().enumerate() {
            let mut last = None;
            let mut plan = None;
            for old in &source.members {
                if let Some(slot) = old.root_slot(source.current) {
                    match target.prepare_repair_from(&*self.backend, &*source_backend, old, slot) {
                        Ok(prepared) => {
                            plan = Some(prepared);
                            break;
                        }
                        Err(err) => last = Some(err.to_string()),
                    }
                }
            }
            if let Some(mut plan) = plan {
                match target.stage_body(&*self.backend, &mut plan) {
                    Ok(()) => plans.push((index, plan)),
                    Err(err) => {
                        failures.insert(target.arena.disk_id.clone(), err.to_string());
                    }
                }
            } else {
                failures.insert(
                    target.arena.disk_id.clone(),
                    last.unwrap_or_else(|| "no verified certified transfer source".into()),
                );
            }
        }
        let report = self.publish_plans(plans, failures, Some(source.current), None, None)?;
        self.point_cache.get_mut().clear();
        Ok(report)
    }

    /// Pin the current catalog without copying its domain trees. This is
    /// an engine snapshot only; callers must separately pin data extents
    /// before offering a filesystem-level snapshot.
    pub fn create_snapshot(&mut self, name: &str) -> Result<SnapshotInfo> {
        let key = snapshot_key(name)?;
        if self.get(key.clone())?.is_some() {
            return Err(ArgosError::AlreadyExists(name.into()));
        }
        self.commit_with_snapshot(
            &TypedChanges::new(),
            None,
            Some(&SnapshotEdit::Create(key.clone())),
        )?;
        match self.get(key).and_then(|bytes| {
            bytes
                .as_deref()
                .map(SnapshotInfo::decode)
                .transpose()?
                .ok_or_else(|| wire::corrupt("committed snapshot missing"))
        }) {
            Ok(info) => Ok(info),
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
        if self.get(key.clone())?.is_none() {
            return Err(ArgosError::NotFound(name.into()));
        }
        self.commit_with_snapshot(&TypedChanges::new(), None, Some(&SnapshotEdit::Delete(key)))
    }

    pub fn snapshot_info(&self, name: &str) -> Result<Option<SnapshotInfo>> {
        if let Some(bt) = &self.block_tree {
            snapshot_key(name)?;
            return bt.snapshot_info(name);
        }
        self.get(snapshot_key(name)?)?
            .as_deref()
            .map(SnapshotInfo::decode)
            .transpose()
    }

    pub fn scan_snapshot(
        &self,
        name: &str,
        window: &ScanWindow<TypedKey>,
    ) -> Result<ScanPage<TypedKey>> {
        window.validate()?;
        if let Some(bt) = &self.block_tree {
            snapshot_key(name)?;
            return bt.scan_snapshot(name, window);
        }
        let key = snapshot_key(name)?;
        self.read_current(|member, slot| member.scan_snapshot(&*self.backend, slot, &key, window))
    }

    pub fn snapshot_page(
        &self,
        after: Option<&str>,
        max_records: usize,
        max_bytes: usize,
    ) -> Result<(Vec<(String, SnapshotInfo)>, bool)> {
        if let Some(bt) = &self.block_tree {
            if let Some(name) = after {
                snapshot_key(name)?;
            }
            return bt.snapshot_page(after, max_records, max_bytes);
        }
        let prefix = TypedKey::new(SNAPSHOT_DOMAIN, &[])?;
        let page = self.scan(&ScanWindow {
            start: match after {
                Some(name) => Bound::Excluded(snapshot_key(name)?),
                None => Bound::Included(prefix.clone()),
            },
            end: Bound::Excluded(prefix.prefix_end().expect("snapshot domain has successor")),
            max_records,
            max_bytes,
            order: ScanOrder::Ascending,
        })?;
        let records = page
            .records
            .into_iter()
            .map(|(key, value)| {
                let name = std::str::from_utf8(&key.as_bytes()[2..])
                    .map_err(|_| wire::corrupt("invalid snapshot name"))?
                    .to_owned();
                snapshot_key(&name)?;
                Ok((name, SnapshotInfo::decode(&value)?))
            })
            .collect::<Result<Vec<_>>>()?;
        Ok((records, page.more))
    }

    /// Minimum backed free pages across healthy current member allocators.
    /// None means a member needs repair or the tree lacks persistent allocation.
    pub fn minimum_backed_free_pages(&self) -> Result<Option<u64>> {
        if self.block_tree.is_some() {
            return Ok(None);
        }
        if self.members.len() != self.configured_members {
            return Ok(None);
        }
        let mut min = u64::MAX;
        for member in &self.members {
            let Some(free) = member.backed_free(&*self.backend, self.current)? else {
                return Ok(None);
            };
            min = min.min(free);
        }
        Ok(Some(min))
    }

    /// Minimum ordinary allocation headroom, excluding the reclamation
    /// reserve. Using raw free pages here can miss an impending ENOSPC.
    pub(crate) fn minimum_growth_free_pages(&self) -> Result<Option<u64>> {
        if self.block_tree.is_some() {
            return Ok(None);
        }
        if self.members.len() != self.configured_members {
            return Ok(None);
        }
        let mut min = u64::MAX;
        for member in &self.members {
            let Some(free) = member.growth_free(&*self.backend, self.current)? else {
                return Ok(None);
            };
            min = min.min(free);
        }
        Ok(Some(min))
    }

    pub(crate) fn highest_referenced_pages(&self) -> Result<BTreeMap<String, u64>> {
        if self.block_tree.is_some() {
            return Ok(BTreeMap::new());
        }
        if self.members.len() != self.configured_members {
            return Err(ArgosError::Invalid(
                "reclaim requires complete membership".into(),
            ));
        }
        self.members
            .iter()
            .map(|m| {
                Ok((
                    m.arena.disk_id.clone(),
                    m.highest_referenced(&*self.backend, self.current)?,
                ))
            })
            .collect()
    }

    /// Full physical/semantic allocator audit; does not run on fast mount.
    /// Results are per member, including stale or corrupt members.
    pub fn audit_allocators(&self) -> BTreeMap<String, Result<()>> {
        if let Some(bt) = &self.block_tree {
            let check = bt.all_owned_blocks().map(|_| ());
            return BTreeMap::from([("shared-block-tree".to_owned(), check)]);
        }
        self.members
            .iter()
            .map(|member| {
                (
                    member.arena.disk_id.clone(),
                    member.audit_allocator(&*self.backend, self.current),
                )
            })
            .collect()
    }
}

#[cfg(test)]
pub(crate) mod tests;
