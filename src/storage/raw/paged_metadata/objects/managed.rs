//! Managed data-plane prototype for the canonical object graph.
//!
//! A caller must exclusively own the pool/backend for the handle lifetime,
//! including quiescing old asynchronous I/O before reopen. The Rust borrow
//! prevents a same-handle reader from racing reclamation. Production process
//! raw-device leases and production format integration remain release gates.
use super::*;
use crate::storage::raw::paged_metadata::{CommitPhase, DataPlaneByteKind, PerformanceMetrics};
use crate::types::DiskStatus;
use std::sync::Arc;
use std::time::Instant;

mod codec;
mod filesystem;
pub(super) use filesystem::observations_key;
pub(super) use filesystem::valid_namespace_block_size;
pub use filesystem::{FileCreate, InodeUpdate, ManagedFilesystem};
pub(crate) use filesystem::{MemberObservation, OnlineDedup, OnlineTier};
mod free;
mod keys;
pub use keys::ConversionReport;
pub(super) use keys::{registry_key, KeyRegistry};
mod maintenance;
mod replacement;
mod shard_read;
pub use codec::ObjectLayout;
pub(in crate::storage::raw::paged_metadata) use free::block_tree_reclaim_reserve;
pub(super) use free::{audit_free_indexes, audit_free_partition};
pub(super) use maintenance::{evacuation_key, scrub_key};
pub use maintenance::{EvacuationProgress, ScrubFailure, ScrubPage, ScrubProgress};
pub use replacement::ReplacementReport;

#[derive(Clone, Copy, PartialEq, Eq)]
enum BatchRead {
    Demand,
    Prefetch,
}

pub(super) const REGION: u16 = 8;
pub(super) const FREE: u16 = 9;
const MAX_SHARDS: usize = 256;
const MAX_PAYLOAD: usize = 64 * 1024 * 1024;
/// Consecutive native data blocks share a shard-device rotation so each member
/// gets longer contiguous data runs while the mapping still cycles across the
/// pool over sequential writes.
pub(super) const DATA_ROTATION_GROUP_BLOCKS: u64 = 64;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DataRegion {
    pub disk_id: String,
    pub start: u64,
    pub end: u64,
    pub block_size: u64,
    /// Additional disjoint, ordered data intervals (start, exclusive end).
    /// A gap is reserved metadata; adjacent intervals are always coalesced.
    pub additional: Vec<(u64, u64)>,
}
impl DataRegion {
    pub(crate) fn spans(&self) -> impl Iterator<Item = (u64, u64)> + '_ {
        std::iter::once((self.start, self.end)).chain(self.additional.iter().copied())
    }
    pub(crate) fn validate_geometry(&self) -> Result<()> {
        if !(4096..=65536).contains(&self.block_size) || !self.block_size.is_power_of_two() {
            return Err(invalid("invalid managed data geometry"));
        }
        let mut previous = None;
        for (start, end) in self.spans() {
            if start >= end
                || !start.is_multiple_of(self.block_size)
                || !end.is_multiple_of(self.block_size)
                || previous.is_some_and(|p| p >= start)
            {
                return Err(invalid("invalid or unmerged managed data interval"));
            }
            previous = Some(end);
        }
        Ok(())
    }
    pub(crate) fn capacity(&self) -> Result<u64> {
        self.validate_geometry()?;
        self.spans().try_fold(0u64, |total, (start, end)| {
            total
                .checked_add(end - start)
                .ok_or_else(|| corrupt("data capacity overflow"))
        })
    }
    pub(crate) fn contains(&self, start: u64, end: u64) -> bool {
        if start >= end || start < self.start {
            return false;
        }
        if end <= self.end {
            return true;
        }
        let i = self.additional.partition_point(|(a, _)| *a <= start);
        i.checked_sub(1)
            .is_some_and(|i| end <= self.additional[i].1)
    }
    /// Extend this data region over newly admitted physical extents.
    pub(crate) fn grow_extents(&self, extents: &[(u64, u64)]) -> Result<Self> {
        let mut spans = self
            .spans()
            .chain(extents.iter().copied())
            .collect::<Vec<_>>();
        spans.sort_unstable();
        let mut merged: Vec<(u64, u64)> = Vec::new();
        for (start, end) in spans {
            if start >= end {
                return Err(invalid("invalid reclaimed data extent"));
            }
            if let Some(last) = merged.last_mut() {
                if last.1 == start {
                    last.1 = end;
                    continue;
                }
                if start < last.1 {
                    return Err(invalid("overlapping reclaimed data extent"));
                }
            }
            merged.push((start, end));
        }
        let mut next = self.clone();
        next.start = merged[0].0;
        next.end = merged[0].1;
        next.additional = merged.split_off(1);
        next.validate_geometry()?;
        Ok(next)
    }
}

fn region_key(disk: &str) -> Result<TypedKey> {
    TypedKey::new(REGION, &disk_key_suffix(disk)?)
}

/// A per-member authenticated capacity counter, updated in the same
/// transaction as both free indexes and physical ownership.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DataUsage {
    pub disk_id: String,
    pub capacity: u64,
    pub free: u64,
}
fn usage_key(disk: &str) -> Result<TypedKey> {
    let mut bytes = vec![0xff];
    bytes.extend_from_slice(&disk_key_suffix(disk)?);
    TypedKey::new(REGION, &bytes)
}
pub(super) fn deferred_commit_policy_key() -> TypedKey {
    key(LIFECYCLE, b"deferred-commit-policy")
}

fn validate_regions(tree: &TypedMetadata, regions: &[DataRegion], degraded: bool) -> Result<()> {
    if regions.is_empty() {
        return Err(invalid(
            "managed object graph requires at least one data region",
        ));
    }
    let devices = tree
        .backend
        .list_devices()?
        .into_iter()
        .map(|d| (d.device_id.clone(), d))
        .collect::<BTreeMap<_, _>>();
    let mut seen = BTreeSet::new();
    for region in regions {
        region.validate_geometry()?;
        if !seen.insert(&region.disk_id) {
            return Err(invalid("invalid managed data region geometry"));
        }
        if let Some(device) = devices.get(&region.disk_id) {
            let arena_overlap = tree.block_tree().arenas().into_iter().any(|arena| {
                arena.disk_id == region.disk_id
                    && arena
                        .offset
                        .checked_add(arena.length)
                        .is_none_or(|arena_end| {
                            region
                                .spans()
                                .any(|(start, end)| start < arena_end && arena.offset < end)
                        })
            });
            if device.status != DiskStatus::Online
                || arena_overlap
                || region.spans().any(|(_, end)| end > device.capacity)
            {
                return Err(invalid("invalid or overlapping managed data region"));
            }
        } else if !degraded {
            return Err(invalid("unavailable managed member"));
        }
    }
    Ok(())
}

/// How much staged payload the write path reads back before publishing the
/// metadata that references it.
///
/// Every payload write is already hashed in memory and the shard digest is
/// part of the certified record, so a later read still detects corruption.
/// Re-reading every extent through the page cache costs a second full pass
/// over the payload inside the durability barrier. Sampling reduces immediate
/// verification work at the cost of coverage; offline handles default to full
/// verification.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum WriteVerification {
    /// Do not read back in the foreground. Autopilot verifies objects written
    /// since its last checkpoint after the mount goes idle, and a full scrub
    /// remains the exhaustive backstop. This is the normal non-strict mode.
    Background,
    /// Read back one extent per this many, plus the first of every device.
    Sampled(u32),
    /// Read back every staged extent before publication.
    #[default]
    Full,
}

pub struct ManagedObjectGraph {
    graph: ObjectGraph,
    regions: BTreeMap<String, DataRegion>,
    degraded: bool,
    /// Physical members that can serve payload reads.
    available_members: BTreeSet<String>,
    keys: BTreeMap<u64, zeroize::Zeroizing<[u8; 32]>>,
    write_verification: WriteVerification,
    read_retries: usize,
    metrics: Arc<PerformanceMetrics>,
    /// Verified decoded plaintext. Only attached for plaintext pools; encrypted
    /// object reads and pool encryption transitions bypass or purge it.
    block_cache: Option<Arc<crate::cache::BlockCache>>,
    online_scrub: Option<maintenance::OnlineScrubCheckpoint>,
}

impl ManagedObjectGraph {
    pub fn initialize(tree: TypedMetadata, regions: Vec<DataRegion>) -> Result<Self> {
        Self::initialize_inner(tree, regions, None)
    }

    fn initialize_inner(
        mut tree: TypedMetadata,
        regions: Vec<DataRegion>,
        namespace_block_size: Option<u64>,
    ) -> Result<Self> {
        let metrics = Arc::new(PerformanceMetrics::default());
        tree.set_metrics(metrics.clone());
        validate_regions(&tree, &regions, false)?;
        let mut records = TypedChanges::new();
        for region in &regions {
            for (key, value) in super::super::block_tree::metaslab::region_seed(region)? {
                records.insert(key, Some(value));
            }
        }
        let available_members = regions.iter().map(|r| r.disk_id.clone()).collect();
        let graph = ObjectGraph::initialize_with(tree, true, records, namespace_block_size)?;
        Ok(Self {
            graph,
            degraded: false,
            available_members,
            keys: BTreeMap::new(),
            write_verification: WriteVerification::default(),
            read_retries: crate::util::configured_read_retries(),
            regions: regions
                .into_iter()
                .map(|r| (r.disk_id.clone(), r))
                .collect(),
            metrics,
            block_cache: None,
            online_scrub: None,
        })
    }

    pub fn open(tree: TypedMetadata) -> Result<Self> {
        let graph = Self::open_inner(tree)?;
        let view: View = required(&graph.graph.tree, view_key("live")?)?;
        if view.namespace.is_some() {
            return Err(invalid("namespace arena requires ManagedFilesystem"));
        }
        Ok(graph)
    }

    pub fn open_degraded(tree: TypedMetadata) -> Result<Self> {
        let graph = Self::open_inner_mode(tree, true)?;
        let view: View = required(&graph.graph.tree, view_key("live")?)?;
        if view.namespace.is_some() {
            return Err(invalid("namespace arena requires ManagedFilesystem"));
        }
        Ok(graph)
    }
    fn open_inner(tree: TypedMetadata) -> Result<Self> {
        Self::open_inner_mode(tree, false)
    }
    fn open_inner_mode(mut tree: TypedMetadata, degraded: bool) -> Result<Self> {
        let metrics = Arc::new(PerformanceMetrics::default());
        tree.set_metrics(metrics.clone());
        let graph = ObjectGraph::open_with(tree, true)?;
        if let Some(registry) = read::<KeyRegistry>(&graph.tree, registry_key())? {
            registry.validate()?;
        }
        // Geometry is replicated, including absent members. Page through the
        // REGION domain (skipping usage and metaslab geometry records) so the
        // count is independent of the designated root-voter subset.
        let mut regions = Vec::new();
        let mut after: Option<TypedKey> = None;
        loop {
            let mut window = prefix_window(key(REGION, b""), 256);
            if let Some(after) = after {
                window.start = Bound::Excluded(after);
            }
            let page = graph.tree.scan(&window)?;
            for (key, value) in &page.records {
                if matches!(key.as_bytes().get(2), Some(0xfe | 0xff)) {
                    continue;
                }
                let region: DataRegion = decode_record(value)?;
                if region_key(&region.disk_id)? != *key {
                    return Err(corrupt("data region key mismatch"));
                }
                regions.push(region);
            }
            let Some(last) = page.records.last().map(|(k, _)| k.clone()) else {
                break;
            };
            after = Some(last);
            if !page.more {
                break;
            }
        }
        if regions.is_empty() {
            return Err(corrupt("managed member catalog count mismatch"));
        }
        validate_regions(&graph.tree, &regions, degraded)?;
        for region in &regions {
            let usage: DataUsage = required(&graph.tree, usage_key(&region.disk_id)?)?;
            if usage.disk_id != region.disk_id
                || usage.capacity != region.capacity()?
                || usage.free > usage.capacity
            {
                return Err(corrupt("invalid managed capacity counter"));
            }
        }
        let online = graph
            .tree
            .backend
            .list_devices()?
            .into_iter()
            .filter(|d| d.status == DiskStatus::Online)
            .map(|d| d.device_id)
            .collect::<BTreeSet<_>>();
        let available_members = regions
            .iter()
            .map(|r| r.disk_id.clone())
            .filter(|id| online.contains(id))
            .collect();
        Ok(Self {
            graph,
            degraded,
            available_members,
            keys: BTreeMap::new(),
            write_verification: WriteVerification::default(),
            read_retries: crate::util::configured_read_retries(),
            regions: regions
                .into_iter()
                .map(|r| (r.disk_id.clone(), r))
                .collect(),
            metrics,
            block_cache: None,
            online_scrub: None,
        })
    }

    pub(crate) fn metrics(&self) -> Arc<PerformanceMetrics> {
        self.metrics.clone()
    }

    /// Attach a bounded decoded-block cache to a plaintext pool. Cached bytes
    /// are admitted only after `read_plain` authenticates the whole object.
    pub fn set_block_cache(&mut self, cache: Arc<crate::cache::BlockCache>) {
        self.block_cache = Some(cache);
    }

    /// Drop every cached plaintext block. Called before an encryption
    /// transition so old decoded data cannot outlive the plaintext graph.
    pub fn clear_block_cache(&self) -> Result<()> {
        if let Some(cache) = &self.block_cache {
            cache.clear()?;
        }
        Ok(())
    }

    pub fn block_cache_stats(&self) -> Option<BTreeMap<String, serde_json::Value>> {
        self.block_cache.as_ref().map(|cache| cache.stats())
    }

    pub fn set_write_verification(&mut self, verification: WriteVerification) {
        self.write_verification = verification;
        self.graph.tree.set_drain_verify_every(match verification {
            WriteVerification::Background => 0,
            WriteVerification::Full => 1,
            WriteVerification::Sampled(every) => every.max(1) as usize,
        });
    }

    pub fn write_verification(&self) -> WriteVerification {
        self.write_verification
    }

    pub fn capacity_usage(&self) -> Result<Vec<DataUsage>> {
        self.regions
            .values()
            .map(|region| {
                let usage: DataUsage = required(&self.graph.tree, usage_key(&region.disk_id)?)?;
                if usage.disk_id != region.disk_id
                    || usage.capacity != region.capacity()?
                    || usage.free > usage.capacity
                {
                    return Err(corrupt("invalid managed capacity counter"));
                }
                Ok(usage)
            })
            .collect()
    }

    pub fn txid(&self) -> u64 {
        self.graph.txid()
    }
    /// Inspect mapping metadata; use read_verified for actual I/O.
    pub fn resolve(&self, view: &str, key: BlockKey) -> Result<Option<Object>> {
        self.graph.resolve(view, key)
    }
    pub fn view_digest(&self, view: &str) -> Result<Option<[u8; 32]>> {
        self.graph.view_digest(view)
    }
    pub fn fork_view(&mut self, source: &str, name: &str, writable: bool) -> Result<u64> {
        self.graph.fork_view(source, name, writable)
    }
    pub fn delete_view(&mut self, name: &str) -> Result<()> {
        self.graph.delete_view(name)
    }
    pub fn unmap(&mut self, view: &str, key: BlockKey) -> Result<()> {
        self.graph.unmap(view, key)
    }
    pub fn share_object(&mut self, view: &str, key: BlockKey, object: u64) -> Result<()> {
        self.graph.share_object(view, key, object)
    }
    pub fn rollback_blocks(&mut self, dest: &str, source: &str) -> Result<()> {
        self.graph.rollback_blocks(dest, source)
    }
    pub fn rotate(&mut self) -> Result<()> {
        self.graph.rotate()
    }
    pub fn collect_nodes(&mut self, budget: usize) -> Result<usize> {
        self.graph.collect_nodes(budget)
    }
    pub fn audit(&self) -> Result<audit::AuditReport> {
        self.graph.audit()
    }

    /// Every published view with its name, for bounded policy walks.
    pub(super) fn views(&self) -> Result<Vec<(String, View)>> {
        let page = self.graph.tree.scan(&prefix_window(key(VIEW, b""), 64))?;
        let mut views = Vec::new();
        for (record, value) in page.records {
            if record.as_bytes().len() <= 2 {
                continue;
            }
            let name = std::str::from_utf8(&record.as_bytes()[2..])
                .map_err(|_| corrupt("invalid view name"))?
                .to_string();
            views.push((name, decode_record(&value)?));
        }
        Ok(views)
    }

    /// All namespace nodes keyed by id, for a single semantic walk.
    pub(super) fn namespace_nodes(&self) -> Result<BTreeMap<u64, namespace::NsNode>> {
        // A namespace can be arbitrarily large, so page through it instead
        // of asking for one impossible scan window.
        let mut nodes = BTreeMap::new();
        let mut after: Option<TypedKey> = None;
        loop {
            let mut window = prefix_window(key(NODE, b""), 4096);
            if let Some(after) = after {
                window.start = Bound::Excluded(after);
            }
            let page = self.graph.tree.scan(&window)?;
            for (record, value) in &page.records {
                if record.as_bytes().len() != 11 {
                    continue;
                }
                let id = namespace::node_id(&record.as_bytes()[2..])?;
                let mut node = decode_record(value)?;
                let ledger = required(&self.graph.tree, namespace::node_ref_key(id))?;
                namespace::attach_ledger(id, &mut node, ledger)?;
                nodes.insert(id, node);
            }
            let Some(last) = page.records.last().map(|(k, _)| k.clone()) else {
                break;
            };
            after = Some(last);
            if !page.more {
                break;
            }
        }
        Ok(nodes)
    }

    /// Visit the canonical live mapping tree, optionally limited to one inode.
    fn visit_live_mappings(
        &self,
        inode: Option<u64>,
        mut visit: impl FnMut(BlockKey, DataBlock) -> Result<()>,
    ) -> Result<()> {
        let view: View = required(&self.graph.tree, view_key("live")?)?;
        let mut pending = view.root.into_iter().collect::<Vec<_>>();
        while let Some(ptr) = pending.pop() {
            if inode.is_some_and(|id| id < ptr.min.inode || id > ptr.max.inode) {
                continue;
            }
            match verified_node(&self.graph.tree, ptr)?.body {
                NodeBody::Branch(children) => pending.extend(children.into_iter().rev()),
                NodeBody::Leaf(items) => {
                    for (key, db) in items {
                        if inode.is_none_or(|id| key.inode == id) {
                            visit(key, db)?;
                        }
                    }
                }
            }
        }
        Ok(())
    }

    pub(super) fn inode_mappings(
        &self,
        inode: u64,
    ) -> Result<BTreeMap<u64, (DataBlock, Vec<BlockKey>)>> {
        let mut objects = BTreeMap::<u64, (DataBlock, Vec<BlockKey>)>::new();
        self.visit_live_mappings(Some(inode), |key, db| {
            objects
                .entry(db.object)
                .or_insert_with(|| (db, Vec::new()))
                .1
                .push(key);
            Ok(())
        })?;
        Ok(objects)
    }

    /// Only cross-inode owners affect live placement policy. References
    /// from snapshots and retired recovery roots are deliberately excluded.
    pub(super) fn shared_live_objects(&self) -> Result<BTreeMap<u64, BTreeSet<u64>>> {
        let mut first = std::collections::HashMap::new();
        let mut shared = BTreeMap::<_, BTreeSet<_>>::new();
        self.visit_live_mappings(None, |key, db| {
            let original = *first.entry(db.object).or_insert(key.inode);
            if original != key.inode {
                let owners = shared.entry(db.object).or_default();
                owners.insert(original);
                owners.insert(key.inode);
            }
            Ok(())
        })?;
        Ok(shared)
    }

    /// Record a new storage tier for one live inode and its objects.
    pub(super) fn set_storage_class(
        &mut self,
        inode: u64,
        tier: crate::types::StorageTier,
    ) -> Result<()> {
        let mut tx = edit::Edit::new(&self.graph.tree)?;
        let mut node = namespace::inode(&tx, "live", inode)?;
        if node.storage_class == tier {
            return Ok(());
        }
        node.storage_class = tier;
        node.ctime_ns = namespace::now_ns();
        namespace::set_inode(&mut tx, "live", node)?;
        let changes = tx.finish()?;
        self.graph.tree.commit(&changes).map(|_| ())
    }

    pub(super) fn fenced(&self) -> bool {
        self.graph.tree.fenced
    }

    pub fn repair_metadata_members(
        &mut self,
    ) -> Result<BTreeMap<String, std::result::Result<super::super::CommitIo, String>>> {
        self.graph.tree.repair_stale()
    }

    fn ensure_data_barrier(&mut self) -> Result<()> {
        let tree = &mut self.graph.tree;
        tree.check_writable()?;
        // Deliberately conservative: every configured member must certify
        // the current generation before allocating or reusing data space.
        if self.degraded {
            tree.ensure_certified_base()
        } else {
            tree.confirm_all(tree.configured_members)
        }
    }

    fn ensure_layout_available(&self, encoding: &FileBlock) -> Result<()> {
        if self
            .evacuation_progress()?
            .is_some_and(|p| encoding.shards.iter().any(|s| s.disk_id == p.disk))
        {
            return Err(invalid(
                "member excluded from new allocations by evacuation",
            ));
        }
        if self.degraded
            && encoding
                .shards
                .iter()
                .any(|s| !self.available_members.contains(&s.disk_id))
        {
            return Err(invalid(
                "degraded writes require an explicitly available, certified-member layout",
            ));
        }
        Ok(())
    }

    fn prepare_encoding(
        regions: &BTreeMap<String, DataRegion>,
        tx: &mut edit::Edit<'_>,
        mut encoding: FileBlock,
        payloads: &[Vec<u8>],
        native_source: Option<&[u8]>,
    ) -> Result<FileBlock> {
        if encoding.shards.is_empty()
            || encoding.shards.len() > MAX_SHARDS
            || encoding.shards.len() != payloads.len()
            || encoding.raw_size > MAX_PAYLOAD
        {
            return Err(invalid("unsupported managed encoding geometry"));
        }
        ContentDigest::validate_encoding(tx.tree, &encoding)?;
        // Only our own native encoder may supply its original source.
        // For the identity layout, raw and shard hashes cover the same
        // bytes, and exact comparison proves the generated payload matches.
        // All external, compressed, encrypted and parity layouts retain
        // independent per-shard hashing.
        let identity_source = native_source.filter(|source| {
            encoding.layout_id == "managed-rs-v1:1:0"
                && encoding.stripe_id == "managed-rs-v1"
                && !encoding.encrypted
                && encoding.codec == crate::types::Compression::None
                && encoding.shards.len() == 1
                && encoding.raw_size == source.len()
                && encoding.compressed_size == source.len()
                && encoding.shards[0].sha256 == encoding.raw_sha256
        });
        encoding.raw_offset = 0;
        let mut total = 0usize;
        for (shard, payload) in encoding.shards.iter_mut().zip(payloads) {
            total = total
                .checked_add(payload.len())
                .filter(|n| *n <= MAX_PAYLOAD)
                .ok_or_else(|| invalid("managed write exceeds payload budget"))?;
            if payload.is_empty()
                || shard.location.is_some()
                || shard.size != payload.len()
                || match identity_source {
                    Some(source) => payload.as_slice() != source,
                    None => !ContentDigest::matches(payload, &shard.sha256),
                }
            {
                return Err(invalid("managed shard template or checksum mismatch"));
            }
            let region = regions
                .get(&shard.disk_id)
                .ok_or_else(|| invalid("unconfigured placement device"))?;
            let generation = tx.id()?;
            let extent = free::allocate(tx, region, payload.len() as u64, generation)?;
            shard.location = Some(ShardLocation::RawExtent(extent));
        }
        Ok(encoding)
    }

    fn persist_payloads(&mut self, ptr: &BlockPtr, payloads: &[Vec<u8>]) -> Result<()> {
        let sampling = self.write_verification;
        self.write_verification = WriteVerification::Full;
        let result = self
            .persist_payload_batches(
                std::iter::once((ptr, payloads.iter().map(Vec::as_slice))),
                false,
            )
            .map(|_| ());
        self.write_verification = sampling;
        result
    }

    /// One data durability barrier per device per compound transaction.
    /// Each device receives its own ordered batch; independent devices
    /// run concurrently. All scoped workers finish before publication or
    /// error return, so no late I/O can target a reused extent.
    fn persist_payload_batches<E, I, P>(
        &mut self,
        objects: impl Iterator<Item = (E, I)>,
        defer: bool,
    ) -> Result<Vec<super::super::payload::PendingPayload>>
    where
        E: std::borrow::Borrow<BlockPtr>,
        I: IntoIterator<Item = P>,
        I::IntoIter: ExactSizeIterator,
        P: AsRef<[u8]> + Into<Vec<u8>> + Sync,
    {
        let unavailable = |err: &ArgosError| {
            matches!(
                err,
                ArgosError::DeviceFailed { .. } | ArgosError::MissingDevice(_)
            )
        };
        let verification = self.write_verification;
        let tree = &mut self.graph.tree;
        let graph_verification = verification;
        let payload_start = Instant::now();
        let mut written_bytes = 0usize;
        let result = (|| {
            let mut batches = BTreeMap::<String, Vec<(u64, u64, P)>>::new();
            for (ptr, payloads) in objects {
                let ptr = ptr.borrow();
                let payloads = payloads.into_iter();
                if ptr.shards.len() != payloads.len() {
                    return Err(corrupt("prepared shard count mismatch"));
                }
                for (shard, data) in ptr.shards.iter().zip(payloads) {
                    written_bytes = written_bytes.saturating_add(data.as_ref().len());
                    batches.entry(shard.disk_id.clone()).or_default().push((
                        shard.offset,
                        shard.length,
                        data,
                    ));
                }
            }
            let backend = &*tree.backend;
            let persist = |disk: &String, batch: &[(u64, u64, P)]| -> Result<()> {
                let mut entries: Vec<(u64, u64, &[u8])> = batch
                    .iter()
                    .map(|(offset, length, data)| (*offset, *length, data.as_ref()))
                    .collect();
                entries.sort_unstable_by_key(|(off, _, _)| *off);
                let write_res = (|| -> Result<()> {
                    const MAX_RUN: usize = 4 * 1024 * 1024;
                    let mut buf = Vec::new();
                    let mut i = 0usize;
                    while i < entries.len() {
                        let (run_start, first_len, _) = entries[i];
                        let mut run_end = run_start.saturating_add(first_len);
                        let mut j = i + 1;
                        while j < entries.len() {
                            let (next_off, next_len, _) = entries[j];
                            let Some(new_end) = next_off.checked_add(next_len) else {
                                break;
                            };
                            if next_off != run_end || (new_end - run_start) as usize > MAX_RUN {
                                break;
                            }
                            run_end = new_end;
                            j += 1;
                        }
                        let run_bytes = (run_end - run_start) as usize;
                        // Pad each shard to its full 4 KiB-aligned extent and
                        // coalesce adjacent extents into one sequential write so
                        // block devices avoid partial-page read-modify-write I/O.
                        if run_bytes > 0
                            && entries[i..j]
                                .iter()
                                .all(|(_, ext_len, data)| data.len() as u64 <= *ext_len)
                        {
                            // Fully populated, aligned extents already have
                            // exact bytes and can share the backend's
                            // positioned vectored write. Only short/unaligned
                            // shards need a padded intermediate buffer.
                            let exact = entries[i..j]
                                .iter()
                                .all(|(_, ext_len, data)| data.len() as u64 == *ext_len);
                            if exact {
                                let writes: Vec<(u64, &[u8])> = entries[i..j]
                                    .iter()
                                    .map(|&(off, _, data)| (off, data))
                                    .collect();
                                backend.write_shard_batch(disk, &writes)?;
                            } else {
                                buf.clear();
                                buf.resize(run_bytes, 0);
                                for &(off, _, data) in &entries[i..j] {
                                    let rel = (off - run_start) as usize;
                                    buf[rel..rel + data.len()].copy_from_slice(data);
                                }
                                backend.write_shard_batch(disk, &[(run_start, buf.as_slice())])?;
                            }
                        } else {
                            let writes: Vec<(u64, &[u8])> = entries[i..j]
                                .iter()
                                .map(|&(off, _, data)| (off, data))
                                .collect();
                            backend.write_shard_batch(disk, &writes)?;
                        }
                        i = j;
                    }
                    Ok(())
                })();
                let result = write_res.and_then(|()| {
                    if !defer {
                        // Sample by position in this device's batch so the
                        // first extent of every device is always read back and
                        // the rest are covered at the configured rate. A
                        // background policy deliberately skips foreground
                        // readback; Autopilot verifies the new objects later.
                        let sample = match graph_verification {
                            WriteVerification::Background => 0usize,
                            WriteVerification::Full => 1usize,
                            WriteVerification::Sampled(every) => every.max(1) as usize,
                        };
                        let verify = batch
                            .iter()
                            .enumerate()
                            .filter(|(index, _)| sample != 0 && index % sample == 0)
                            .map(|(_, (offset, length, data))| (*offset, *length, data.as_ref()))
                            .collect::<Vec<_>>();
                        if sample == 0 {
                            // Skip readback, not the durability barrier.
                            backend.flush_device(disk)?;
                        } else {
                            super::super::payload::verify_batch(backend, disk, &verify)?;
                        }
                    }
                    Ok(())
                });
                // Raw block I/O returns errno rather than a typed outage.
                // Confirm the member itself is unreadable before treating
                // this unpublished edit as recoverable. A localized write
                // failure or readback mismatch remains fenced.
                result.map_err(|error| {
                    if matches!(error, ArgosError::Io(_)) && error.is_fatal_device_error() {
                        let offset = crate::storage::raw::format::PRIMARY_SUPERBLOCK_OFFSET;
                        let _ = backend.drop_cache(disk, offset, 4096);
                        if backend
                            .read_at(disk, offset, &mut [0; 4096])
                            .is_err_and(|probe| probe.is_fatal_device_error())
                        {
                            return ArgosError::DeviceFailed {
                                disk_id: disk.clone(),
                                reason: error.to_string(),
                            };
                        }
                    }
                    error
                })
            };
            if batches.len() <= 1 {
                for (disk, batch) in &batches {
                    persist(disk, batch)?;
                }
            } else {
                std::thread::scope(|scope| {
                    let workers = batches
                        .iter()
                        .map(|(disk, batch)| scope.spawn(|| persist(disk, batch)))
                        .collect::<Vec<_>>();
                    let mut first = None;
                    for worker in workers {
                        let result = worker.join().unwrap_or_else(|_| {
                            Err(ArgosError::Message("managed data worker panicked".into()))
                        });
                        if let Err(err) = result {
                            // Join every worker. An unavailable member must
                            // not mask a simultaneous integrity/unknown I/O
                            // failure on another device.
                            if first
                                .as_ref()
                                .is_none_or(|previous| unavailable(previous) && !unavailable(&err))
                            {
                                first = Some(err);
                            }
                        }
                    }
                    first.map_or(Ok(()), Err)
                })?;
            }
            if !defer {
                return Ok(Vec::new());
            }
            Ok(batches
                .into_iter()
                .flat_map(|(disk, batch)| {
                    batch.into_iter().map(move |(offset, length, bytes)| {
                        super::super::payload::PendingPayload {
                            disk: disk.clone(),
                            offset,
                            length,
                            bytes: bytes.into(),
                        }
                    })
                })
                .collect())
        })();
        if result.as_ref().is_err_and(|err| !unavailable(err)) {
            tree.fenced = true;
        }
        self.metrics
            .observe(CommitPhase::Payload, payload_start.elapsed());
        if result.is_ok() {
            self.metrics
                .add_data_plane_bytes(DataPlaneByteKind::ShardPayloadWritten, written_bytes);
        }
        result
    }

    // Only foreground edits participate in deferred data durability. Offline
    // repairs, relocations and maintenance retain immediate verification.
    fn commit_foreground_payloads<E: std::borrow::Borrow<BlockPtr>>(
        &mut self,
        changes: super::super::ForegroundChanges<TypedKey>,
        objects: impl Iterator<Item = (E, Vec<Vec<u8>>)>,
    ) -> Result<()> {
        let defer = self.graph.tree.deferred();
        let pending = self.persist_payload_batches(objects, defer)?;
        self.graph
            .tree
            .commit_foreground_with_payloads(changes, pending)
    }

    /// The engine allocates addresses itself, validates the complete edit,
    /// writes/flushes/verifies the staged shards, then publishes mapping,
    /// ownership and allocator changes in one quorum transaction.
    /// The decoder is trusted code operating on the supplied encoded bytes.
    pub fn write_new(
        &mut self,
        view: &str,
        key: BlockKey,
        encoding: FileBlock,
        payloads: &[Vec<u8>],
        decode: impl FnOnce(&FileBlock, &[Vec<u8>]) -> Result<Vec<u8>>,
    ) -> Result<u64> {
        self.write_with_edit(view, key, encoding, payloads, decode, |_| Ok(()))
    }

    fn write_with_edit(
        &mut self,
        view: &str,
        key: BlockKey,
        encoding: FileBlock,
        payloads: &[Vec<u8>],
        decode: impl FnOnce(&FileBlock, &[Vec<u8>]) -> Result<Vec<u8>>,
        namespace_edit: impl FnOnce(&mut edit::Edit<'_>) -> Result<()>,
    ) -> Result<u64> {
        self.require_unencrypted_api()?;
        if encoding.encrypted {
            return Err(invalid("external encrypted payload unsupported"));
        }
        self.ensure_data_barrier()?;
        self.ensure_layout_available(&encoding)?;
        let mut tx = edit::Edit::new(&self.graph.tree)?;
        let db = Self::stage_object(
            &self.regions,
            &mut tx,
            view,
            key,
            encoding,
            payloads,
            decode,
        )?;
        let id = db.object;
        namespace_edit(&mut tx)?;
        let changes = tx.finish()?;
        self.persist_payloads(&db.ptr, payloads)?;
        self.graph.tree.commit(&changes)?;
        Ok(id)
    }

    #[allow(clippy::too_many_arguments)]
    fn stage_object(
        regions: &BTreeMap<String, DataRegion>,
        tx: &mut edit::Edit<'_>,
        view: &str,
        key: BlockKey,
        encoding: FileBlock,
        payloads: &[Vec<u8>],
        decode: impl FnOnce(&FileBlock, &[Vec<u8>]) -> Result<Vec<u8>>,
    ) -> Result<DataBlock> {
        let id = tx.id()?;
        Self::stage_object_with_id(regions, tx, view, key, id, encoding, payloads, decode)
    }

    #[allow(clippy::too_many_arguments)]
    fn stage_object_with_id(
        regions: &BTreeMap<String, DataRegion>,
        tx: &mut edit::Edit<'_>,
        view: &str,
        key: BlockKey,
        id: u64,
        encoding: FileBlock,
        payloads: &[Vec<u8>],
        decode: impl FnOnce(&FileBlock, &[Vec<u8>]) -> Result<Vec<u8>>,
    ) -> Result<DataBlock> {
        let db = Self::stage_object_record(regions, tx, id, encoding, payloads, decode)?;
        tx.replace_mapping(view, key, Some(db.clone()))?;
        Ok(db)
    }

    fn stage_object_record(
        regions: &BTreeMap<String, DataRegion>,
        tx: &mut edit::Edit<'_>,
        id: u64,
        encoding: FileBlock,
        payloads: &[Vec<u8>],
        decode: impl FnOnce(&FileBlock, &[Vec<u8>]) -> Result<Vec<u8>>,
    ) -> Result<DataBlock> {
        let encoding = Self::prepare_encoding(regions, tx, encoding, payloads, None)?;
        verify_encoding(&encoding, &decode(&encoding, payloads)?)?;
        Self::record_verified_placement(tx, id, encoding)
    }

    // Callers must validate encoded shard hashes and decoded source content
    // before staging a placement. Builds a compact inline `DataBlock`
    // (`BlockPtr`) with zero `OBJECT`, `OBJECT_REF`, or `PLACEMENT` writes.
    fn record_verified_placement(
        tx: &mut edit::Edit<'_>,
        id: u64,
        encoding: FileBlock,
    ) -> Result<DataBlock> {
        let db = DataBlock::from_file_block(id, 1, tx.tree.staging_txid() + 1, id, &encoding)?;
        tx.register_new_data_block(db.ptr.block_id);
        Ok(db)
    }

    pub fn relocate(
        &mut self,
        id: u64,
        expected_revision: u64,
        encoding: FileBlock,
        payloads: &[Vec<u8>],
        decode: impl FnOnce(&FileBlock, &[Vec<u8>]) -> Result<Vec<u8>>,
    ) -> Result<()> {
        self.require_unencrypted_api()?;
        if encoding.encrypted {
            return Err(invalid("external encrypted payload unsupported"));
        }
        self.relocate_inner(id, expected_revision, encoding, payloads, decode)
    }
    fn relocate_inner(
        &mut self,
        id: u64,
        expected_revision: u64,
        encoding: FileBlock,
        payloads: &[Vec<u8>],
        decode: impl FnOnce(&FileBlock, &[Vec<u8>]) -> Result<Vec<u8>>,
    ) -> Result<()> {
        self.ensure_data_barrier()?;
        self.ensure_layout_available(&encoding)?;
        let current = self
            .graph
            .find_data_block_by_object(id)?
            .ok_or_else(|| ArgosError::Conflict("object placement revision changed".into()))?;
        if current.object != id || current.revision != expected_revision {
            return Err(ArgosError::Conflict(
                "object placement revision changed".into(),
            ));
        }
        let mut tx = edit::Edit::new(&self.graph.tree)?;
        let encoding = Self::prepare_encoding(&self.regions, &mut tx, encoding, payloads, None)?;
        verify_encoding(&encoding, &decode(&encoding, payloads)?)?;
        if current.length() != encoding.raw_size as u64
            || current.digest_string() != encoding.raw_sha256
        {
            return Err(invalid("relocation changes object bytes"));
        }
        let revision = expected_revision
            .checked_add(1)
            .ok_or_else(|| corrupt("placement revision exhausted"))?;
        let new_block_id = tx.id()?;
        let next = DataBlock::from_file_block(
            id,
            revision,
            self.graph.tree.staging_txid() + 1,
            new_block_id,
            &encoding,
        )?;
        tx.rewrite_data_blocks(&BTreeMap::from([(current.ptr.block_id, next.clone())]))?;
        let changes = tx.finish()?;
        self.persist_payloads(&next.ptr, payloads)?;
        self.graph.tree.commit(&changes)?;
        Ok(())
    }

    /// Relocate several data blocks in one certified metadata transaction.
    /// Reads and encodes the batch before opening the edit, then writes all
    /// shards in one payload barrier and COW-updates every affected view's
    /// `NodeBody` leaves in one commit.
    fn reencode_objects(&mut self, requests: &[(DataBlock, ObjectLayout)]) -> Result<usize> {
        self.ensure_data_barrier()?;
        let mut prepared = Vec::with_capacity(requests.len());
        let mut seen = BTreeSet::new();
        for (current, layout) in requests {
            if !seen.insert(current.ptr.block_id) {
                continue;
            }
            let data =
                self.decode_data_block(current, self.read_shards_ptr(&current.ptr, None)?, false)?;
            let (encoding, payloads) = self.encode_relocation_db(current, &data, layout)?;
            prepared.push((current.clone(), encoding, payloads));
        }
        if prepared.is_empty() {
            return Ok(0);
        }
        let mut tx = edit::Edit::new(&self.graph.tree)?;
        let mut replacements = BTreeMap::new();
        let mut staged = Vec::with_capacity(prepared.len());
        for (current, encoding, payloads) in prepared {
            let encoding =
                Self::prepare_encoding(&self.regions, &mut tx, encoding, &payloads, None)?;
            if current.length() != encoding.raw_size as u64
                || current.digest_string() != encoding.raw_sha256
            {
                return Err(invalid("relocation changes object bytes"));
            }
            let revision = current
                .revision
                .checked_add(1)
                .ok_or_else(|| corrupt("placement revision exhausted"))?;
            let new_block_id = tx.id()?;
            let next = DataBlock::from_file_block(
                current.object,
                revision,
                self.graph.tree.staging_txid() + 1,
                new_block_id,
                &encoding,
            )?;
            replacements.insert(current.ptr.block_id, next.clone());
            staged.push((next, payloads));
        }
        tx.rewrite_data_blocks(&replacements)?;
        let changes = tx.finish()?;
        let sampling = self.write_verification;
        self.write_verification = WriteVerification::Full;
        let result = self
            .persist_payload_batches(
                staged
                    .iter()
                    .map(|(db, payloads)| (&db.ptr, payloads.iter().map(Vec::as_slice))),
                false,
            )
            .map(|_| ());
        self.write_verification = sampling;
        result?;
        self.graph.tree.commit(&changes)?;
        Ok(staged.len())
    }

    /// Read the healthy data shards of several blocks in one per-member pass.
    ///
    /// Each block's normal read path reads `k` shards in parallel, but a
    /// sequential file request covers many blocks and repeats that per-block
    /// coordination. This collects every data shard in the batch, groups them
    /// by member, sorts each member's extents and coalesces adjacent extents
    /// into one read. The boolean marks blocks whose payload is needed; false
    /// entries are already-cached blocks whose extents act only as spacers so
    /// a contiguous physical run is not split at cached blocks. Demand reads
    /// substitute parity for known offline data members. Background
    /// prefetch only requests data shards.
    fn read_data_shards_batch(
        &self,
        blocks: &[(&DataBlock, bool)],
        mode: BatchRead,
    ) -> Result<Vec<Vec<Option<Vec<u8>>>>> {
        let mut payloads = blocks
            .iter()
            .map(|(db, _)| vec![None; db.ptr.shards.len()])
            .collect::<Vec<_>>();
        if blocks.is_empty() {
            return Ok(payloads);
        }
        struct PendingShard {
            block: usize,
            slot: usize,
            offset: u64,
            extent_len: u64,
            payload_size: usize,
            alg: BlockDigestAlg,
            digest: [u8; 32],
            needed: bool,
        }
        const MAX_SPAN_BYTES: usize = 4 * 1024 * 1024;
        let mut by_disk: BTreeMap<String, Vec<PendingShard>> = BTreeMap::new();
        for (block_idx, &(db, needed)) in blocks.iter().enumerate() {
            let ptr = &db.ptr;
            if needed {
                ptr.validate()?;
            }
            let k = usize::from(ptr.k);
            let m = usize::from(ptr.m);
            let shard_size = ptr.shard_size as usize;
            if k == 0 || ptr.shards.len() != k + m || shard_size == 0 || shard_size > MAX_PAYLOAD {
                if needed {
                    return Err(corrupt("invalid managed block read geometry"));
                }
                continue;
            }
            let mut pending = Vec::with_capacity(k);
            let mut available = true;
            let recover = self.degraded
                && needed
                && mode == BatchRead::Demand
                && ptr.shards[..k]
                    .iter()
                    .any(|s| !self.available_members.contains(&s.disk_id));
            // Preserve the single-block recovery path's whole-stripe budget
            // and range checks, including parity we won't need to fetch.
            let candidates = if recover {
                if shard_size > MAX_PAYLOAD / ptr.shards.len() {
                    return Err(corrupt("managed read exceeds budget"));
                }
                &ptr.shards[..]
            } else {
                &ptr.shards[..k]
            };
            for (slot, shard) in candidates.iter().enumerate() {
                let Some(region) = self.regions.get(&shard.disk_id) else {
                    if needed {
                        return Err(corrupt("unknown managed data region"));
                    }
                    available = false;
                    break;
                };
                if free::validate_range(
                    region,
                    free::Range {
                        offset: shard.offset,
                        length: shard.length,
                    },
                )
                .is_err()
                    || shard_size as u64 > shard.length
                {
                    if needed {
                        return Err(corrupt("invalid managed shard size"));
                    }
                    available = false;
                    break;
                }
                if pending.len() == k {
                    continue;
                }
                if self.degraded && !self.available_members.contains(&shard.disk_id) {
                    continue;
                }
                pending.push(PendingShard {
                    block: block_idx,
                    slot,
                    offset: shard.offset,
                    extent_len: shard.length,
                    payload_size: shard_size,
                    alg: ptr.digest_alg,
                    digest: shard.digest,
                    needed,
                });
            }
            if available && (!needed || pending.len() == k) {
                for shard in pending {
                    let disk = ptr.shards[shard.slot].disk_id.as_str();
                    if let Some(list) = by_disk.get_mut(disk) {
                        list.push(shard);
                    } else {
                        by_disk.insert(disk.to_owned(), vec![shard]);
                    }
                }
            }
        }
        struct Span {
            disk: String,
            offset: u64,
            extent_end: u64,
            length: usize,
            items: Vec<shard_read::BatchItem>,
        }
        let mut per_disk_spans: Vec<Vec<Span>> = Vec::new();
        for (disk, mut pending) in by_disk {
            pending.sort_unstable_by_key(|shard| shard.offset);
            let mut spans: Vec<Span> = Vec::new();
            let mut current: Option<Span> = None;
            for shard in pending {
                let extent_len = shard.extent_len;
                let extent_end = shard
                    .offset
                    .checked_add(extent_len)
                    .ok_or_else(|| corrupt("coalesced shard extent overflow"))?;
                if !shard.needed {
                    if let Some(span) = current.as_mut() {
                        if span.extent_end == shard.offset {
                            span.extent_end = extent_end;
                            continue;
                        }
                        if !span.items.is_empty() {
                            spans.push(current.take().expect("checked span"));
                        }
                    }
                    current = Some(Span {
                        disk: disk.clone(),
                        offset: shard.offset,
                        extent_end,
                        length: 0,
                        items: Vec::new(),
                    });
                    continue;
                }
                let item = |offset: usize| shard_read::BatchItem {
                    block: shard.block,
                    slot: shard.slot,
                    offset,
                    size: shard.payload_size,
                    alg: shard.alg,
                    digest: shard.digest,
                };
                let extend = current.as_mut().is_some_and(|span| {
                    span.extent_end == shard.offset
                        && (span.items.is_empty()
                            || usize::try_from(shard.offset - span.offset)
                                .ok()
                                .and_then(|relative| relative.checked_add(shard.payload_size))
                                .is_some_and(|length| length <= MAX_SPAN_BYTES))
                        && span.items.len() < u16::MAX as usize
                });
                if extend {
                    let span = current.as_mut().expect("checked span");
                    if span.items.is_empty() {
                        span.offset = shard.offset;
                        span.length = shard.payload_size;
                        span.extent_end = extent_end;
                        span.items.push(item(0));
                    } else {
                        let relative = usize::try_from(shard.offset - span.offset)
                            .map_err(|_| corrupt("coalesced shard offset overflow"))?;
                        span.length = relative + shard.payload_size;
                        span.extent_end = extent_end;
                        span.items.push(item(relative));
                    }
                } else {
                    if let Some(span) = current.take() {
                        if !span.items.is_empty() {
                            spans.push(span);
                        }
                    }
                    current = Some(Span {
                        disk: disk.clone(),
                        offset: shard.offset,
                        extent_end,
                        length: shard.payload_size,
                        items: vec![item(0)],
                    });
                }
            }
            if let Some(span) = current {
                if !span.items.is_empty() {
                    spans.push(span);
                }
            }
            if !spans.is_empty() {
                per_disk_spans.push(spans);
            }
        }
        // Submit spans round-robin across disks instead of disk-by-disk. The
        // bounded worker pool blocks inside the per-device deadline queue, so
        // a disk-grouped submission order can occupy every pool worker with
        // one or two members and starve the rest of the stripe.
        let mut iterators: Vec<_> = per_disk_spans
            .into_iter()
            .map(|spans| spans.into_iter())
            .collect();
        let mut spans: Vec<Span> = Vec::new();
        loop {
            let mut progressed = false;
            for iterator in &mut iterators {
                if let Some(span) = iterator.next() {
                    spans.push(span);
                    progressed = true;
                }
            }
            if !progressed {
                break;
            }
        }
        if spans.is_empty() {
            return Ok(payloads);
        }
        let backend = self.graph.tree.backend.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let pool = shard_read::pool();
        for span in spans {
            pool.submit_batch(shard_read::BatchJob {
                backend: backend.clone(),
                disk: span.disk,
                offset: span.offset,
                length: span.length,
                retries: self.read_retries,
                items: span.items,
                reply: tx.clone(),
            });
        }
        drop(tx);
        for result in rx {
            for (block, slot, payload) in result {
                payloads[block][slot] = payload;
            }
        }
        Ok(payloads)
    }

    fn read_shards_ptr(
        &self,
        ptr: &BlockPtr,
        data_count: Option<usize>,
    ) -> Result<Vec<Option<Vec<u8>>>> {
        self.read_shards_ptr_excluding(ptr, data_count, None)
    }

    fn read_shards_ptr_excluding(
        &self,
        ptr: &BlockPtr,
        data_count: Option<usize>,
        excluded: Option<usize>,
    ) -> Result<Vec<Option<Vec<u8>>>> {
        if ptr.shards.is_empty() || ptr.shards.len() > MAX_SHARDS {
            return Err(corrupt("invalid managed shard count"));
        }
        let shard_size = ptr.shard_size as usize;
        let mut jobs = Vec::with_capacity(ptr.shards.len());
        let mut total = 0usize;
        for (index, shard) in ptr.shards.iter().enumerate() {
            let region = self
                .regions
                .get(&shard.disk_id)
                .ok_or_else(|| corrupt("unknown managed data region"))?;
            free::validate_range(
                region,
                free::Range {
                    offset: shard.offset,
                    length: shard.length,
                },
            )?;
            total = total
                .checked_add(shard_size)
                .filter(|n| *n <= MAX_PAYLOAD)
                .ok_or_else(|| corrupt("managed read exceeds budget"))?;
            if shard_size == 0 || shard_size as u64 > shard.length {
                return Err(corrupt("invalid managed shard size"));
            }
            jobs.push((index, shard, shard_size));
        }
        let mut payloads = vec![None; ptr.shards.len()];
        if data_count.is_none() {
            for (index, payload) in self.read_shard_ptr_jobs(&jobs, ptr.digest_alg) {
                payloads[index] = payload;
            }
            return Ok(payloads);
        }
        let data_end = data_count.unwrap_or(ptr.shards.len()).min(jobs.len());
        let (data, parity) = jobs.split_at(data_end);
        let selected_data;
        let selected_parity;
        let (data, parity) = if let Some(slot) = excluded {
            selected_data = data
                .iter()
                .copied()
                .filter(|job| job.0 != slot)
                .collect::<Vec<_>>();
            selected_parity = parity
                .iter()
                .copied()
                .filter(|job| job.0 != slot)
                .collect::<Vec<_>>();
            (selected_data.as_slice(), selected_parity.as_slice())
        } else {
            (data, parity)
        };
        for (index, payload) in self.read_shard_ptr_jobs(data, ptr.digest_alg) {
            payloads[index] = payload;
        }
        let mut needed = payloads[..data_end].iter().filter(|p| p.is_none()).count();
        let mut next = 0;
        while needed > 0 && next < parity.len() {
            let take = needed.min(parity.len() - next);
            for (index, payload) in
                self.read_shard_ptr_jobs(&parity[next..next + take], ptr.digest_alg)
            {
                if payload.is_some() {
                    needed -= 1;
                }
                payloads[index] = payload;
            }
            next += take;
        }
        Ok(payloads)
    }

    /// Parallelize independent shard reads directly from `BlockPtr` shards
    /// using raw `[u8; 32]` digest verification.
    fn read_shard_ptr_jobs(
        &self,
        jobs: &[(usize, &ShardPtr, usize)],
        alg: BlockDigestAlg,
    ) -> Vec<(usize, Option<Vec<u8>>)> {
        let available = |disk_id: &str| !self.degraded || self.available_members.contains(disk_id);
        let backend = &self.graph.tree.backend;
        let total: usize = jobs.iter().map(|(_, _, size)| *size).sum();
        if jobs.len() <= 1 || total < 16 * 1024 {
            return jobs
                .iter()
                .map(|&(index, shard, size)| {
                    (
                        index,
                        available(&shard.disk_id)
                            .then(|| {
                                shard_read::read_payload(
                                    &**backend,
                                    &shard.disk_id,
                                    shard.offset,
                                    size,
                                    alg,
                                    shard.digest,
                                    self.read_retries,
                                )
                            })
                            .flatten(),
                    )
                })
                .collect();
        }

        let mut results = Vec::with_capacity(jobs.len());
        let (tx, rx) = std::sync::mpsc::channel();
        let pool = shard_read::pool();
        for &(index, shard, size) in jobs {
            if !available(&shard.disk_id) {
                results.push((index, None));
                continue;
            }
            pool.submit(shard_read::Job {
                backend: backend.clone(),
                disk: shard.disk_id.clone(),
                offset: shard.offset,
                size,
                alg,
                digest: shard.digest,
                retries: self.read_retries,
                index,
                reply: tx.clone(),
            });
        }
        drop(tx);
        results.extend(rx);
        results
    }

    pub fn read_verified(
        &self,
        view: &str,
        key: BlockKey,
        decode: impl FnOnce(&FileBlock, &[Vec<u8>]) -> Result<Vec<u8>>,
    ) -> Result<Option<Vec<u8>>> {
        self.require_unencrypted_api()?;
        let Some(db) = self.graph.lookup(view, key)? else {
            return Ok(None);
        };
        let payloads = self
            .read_shards_ptr(&db.ptr, None)?
            .into_iter()
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| ArgosError::Checksum("managed shard missing or damaged".into()))?;
        let encoding = db.to_file_block();
        let data = decode(&encoding, &payloads)?;
        if data.len() as u64 != db.length()
            || db.ptr.digest_alg.digest(&data) != db.ptr.logical_digest
        {
            return Err(ArgosError::Checksum(
                "logical object content verification failed".into(),
            ));
        }
        Ok(Some(data))
    }

    /// Reclaim at most a bounded number of retired placements. The previous
    /// root must no longer expose them, and all configured members must
    /// certify that root. The ownership index, retirement record and free
    /// intervals change in the SAME certified transaction.
    pub fn can_collect_placements(&self) -> bool {
        let tree = &self.graph.tree;
        !tree.fenced && tree.block_tree().can_collect()
    }

    fn oldest_retained_for_gc(&mut self) -> Result<u64> {
        if self.graph.tree.fenced {
            return Err(ArgosError::IndeterminateCommit(
                "managed graph must reopen".into(),
            ));
        }
        self.graph
            .tree
            .confirm_all(self.graph.tree.configured_members)?;
        // A repaired member may retain a much older alternate root even
        // after it certifies the newest generation. A numeric txid gap
        // alone does not prove that every old physical reader root rotated.
        self.graph.tree.oldest_retained_root_txid()
    }

    fn stage_collect_placements(
        &self,
        tx: &mut edit::Edit<'_>,
        oldest_retained: u64,
        budget: usize,
    ) -> Result<usize> {
        if !(1..=256).contains(&budget) {
            return Err(invalid("placement GC budget must be 1..256"));
        }
        let (retired, _) = self.graph.retired_extents(None, budget)?;
        let mut done = 0;
        let mut spans = Vec::new();
        for (id, record) in retired {
            if record.retired_at >= self.graph.txid() || oldest_retained < record.retired_at {
                break;
            }
            spans.extend(record.extents);
            tx.remove(retirement_key(b'E', id));
            done += 1;
        }
        if !spans.is_empty() {
            // Coalesce adjacent freed runs across all reclaimed batches in RAM
            // so `FREE` receives contiguous runs instead of tiny fragments.
            for (disk_id, offset, length) in coalesce_extents(spans)? {
                let region = self
                    .regions
                    .get(&disk_id)
                    .ok_or_else(|| corrupt("missing retired data region"))?;
                free::release_span(tx, region, offset, length)?;
            }
        }
        Ok(done)
    }

    pub fn collect_placements(&mut self, budget: usize) -> Result<usize> {
        self.collect_placements_with_meta_horizon(budget, u64::MAX)
    }

    pub(super) fn collect_placements_with_meta_horizon(
        &mut self,
        budget: usize,
        meta_horizon: u64,
    ) -> Result<usize> {
        if !(1..=256).contains(&budget) {
            return Err(invalid("placement GC budget must be 1..256"));
        }
        let oldest = self.oldest_retained_for_gc()?;
        let mut tx = edit::Edit::new(&self.graph.tree)?;
        let done = self.stage_collect_placements(&mut tx, oldest, budget)?;
        if done != 0 {
            self.graph.tree.commit(&tx.finish()?)?;
        }
        let meta_done = {
            let reclaimed = self
                .graph
                .tree
                .block_tree_mut()
                .collect_retired_metadata_up_to(budget, meta_horizon)?;
            self.graph.tree.sync_block_tree_state();
            reclaimed
        };
        Ok(done + meta_done)
    }

    /// Update the active write layout used for new COW metadata blocks
    /// (for example when writing with an explicit degraded or evacuation layout).
    pub(super) fn set_metadata_write_layout(&mut self, layout: &ObjectLayout) -> Result<()> {
        self.set_metadata_write_layouts(std::slice::from_ref(layout))
    }

    pub(super) fn set_metadata_write_layouts(&mut self, layouts: &[ObjectLayout]) -> Result<()> {
        self.graph.tree.finish_background_sync()?;
        let prefer_sha256 = {
            #[cfg(feature = "sha256-checksums")]
            {
                self.graph.tree.features()?.compat & super::super::MetadataFeatures::PREFER_SHA256
                    != 0
            }
            #[cfg(not(feature = "sha256-checksums"))]
            {
                false
            }
        };
        let alg = {
            #[cfg(feature = "sha256-checksums")]
            if prefer_sha256 {
                super::super::block_tree::ptr::BlockDigestAlg::Sha256
            } else {
                super::super::block_tree::ptr::BlockDigestAlg::Blake3
            }
            #[cfg(not(feature = "sha256-checksums"))]
            {
                let _ = prefer_sha256;
                super::super::block_tree::ptr::BlockDigestAlg::Blake3
            }
        };
        let bt_layouts = layouts
            .iter()
            .map(|layout| {
                super::super::block_tree::ptr::BlockWriteLayout::from_object_layout(layout, alg)
            })
            .collect::<Vec<_>>();
        self.graph
            .tree
            .block_tree_mut()
            .set_write_layouts(bt_layouts)?;
        Ok(())
    }

    /// Scrub every live metadata block, verifying shard and Merkle digests and
    /// repairing damaged shards from parity.
    pub fn scrub_metadata(
        &mut self,
        repair_layout: Option<&ObjectLayout>,
        repair_original: bool,
    ) -> Result<super::super::block_tree::MetadataScrubReport> {
        let alg = {
            #[cfg(feature = "sha256-checksums")]
            if self.graph.tree.features()?.compat & super::super::MetadataFeatures::PREFER_SHA256
                != 0
            {
                super::super::block_tree::ptr::BlockDigestAlg::Sha256
            } else {
                super::super::block_tree::ptr::BlockDigestAlg::Blake3
            }
            #[cfg(not(feature = "sha256-checksums"))]
            {
                super::super::block_tree::ptr::BlockDigestAlg::Blake3
            }
        };
        let bt_layout = repair_layout
            .map(|l| super::super::block_tree::ptr::BlockWriteLayout::from_object_layout(l, alg));
        let report = self
            .graph
            .tree
            .block_tree_mut()
            .scrub_metadata(bt_layout.as_ref(), repair_original)?;
        self.graph.tree.sync_block_tree_state();
        Ok(report)
    }

    pub(super) fn rebuild_member_metadata_shards(
        &self,
        disk: &str,
        target_arena: super::super::Arena,
        destination: &dyn crate::backend::StorageBackend,
        copy_source: bool,
    ) -> Result<ReplacementReport> {
        self.graph.tree.block_tree().rebuild_member_metadata_shards(
            disk,
            target_arena,
            destination,
            copy_source,
        )
    }

    pub(super) fn evacuate_metadata_from_member(
        &mut self,
        disk: &str,
        layout: &ObjectLayout,
    ) -> Result<u64> {
        let alg = {
            #[cfg(feature = "sha256-checksums")]
            if self.graph.tree.features()?.compat & super::super::MetadataFeatures::PREFER_SHA256
                != 0
            {
                super::super::block_tree::ptr::BlockDigestAlg::Sha256
            } else {
                super::super::block_tree::ptr::BlockDigestAlg::Blake3
            }
            #[cfg(not(feature = "sha256-checksums"))]
            {
                super::super::block_tree::ptr::BlockDigestAlg::Blake3
            }
        };
        let bt_layout =
            super::super::block_tree::ptr::BlockWriteLayout::from_object_layout(layout, alg);
        let moved = self
            .graph
            .tree
            .block_tree_mut()
            .evacuate_metadata_from_member(disk, &bt_layout)?;
        self.graph.tree.sync_block_tree_state();
        Ok(moved)
    }

    pub(super) fn live_metadata_block_layouts(&self) -> Result<BTreeSet<(u16, u16, Vec<String>)>> {
        self.graph.tree.block_tree().live_block_layouts()
    }

    pub(super) fn stage_block_tree_topology(
        &self,
        union_backend: &dyn crate::backend::StorageBackend,
        next_epoch: u64,
        next_arenas: &[super::super::Arena],
        add_regions: &[DataRegion],
        remove_regions: &[DataRegion],
        grow_regions: &[(DataRegion, DataRegion)],
    ) -> Result<super::super::block_tree::root::BlockRoot> {
        let mut extra = TypedChanges::new();
        let next_ids: BTreeSet<&str> = next_arenas.iter().map(|a| a.disk_id.as_str()).collect();
        if self
            .evacuation_progress()?
            .is_some_and(|p| !next_ids.contains(p.disk.as_str()))
        {
            extra.insert(evacuation_key(), None);
        }
        self.graph.tree.block_tree().stage_topology_transition(
            union_backend,
            next_epoch,
            next_arenas,
            add_regions,
            remove_regions,
            grow_regions,
            &extra,
        )
    }

    pub(super) fn activate_block_tree_topology(
        &mut self,
        new_backend: Arc<dyn crate::backend::StorageBackend>,
        next_epoch: u64,
        next_arenas: Vec<super::super::Arena>,
        next_regions: Vec<DataRegion>,
        next_root: super::super::block_tree::root::BlockRoot,
        next_layout: &ObjectLayout,
    ) -> Result<()> {
        let alg = {
            #[cfg(feature = "sha256-checksums")]
            if next_root.features.compat & super::super::MetadataFeatures::PREFER_SHA256 != 0 {
                super::super::block_tree::ptr::BlockDigestAlg::Sha256
            } else {
                super::super::block_tree::ptr::BlockDigestAlg::Blake3
            }
            #[cfg(not(feature = "sha256-checksums"))]
            {
                super::super::block_tree::ptr::BlockDigestAlg::Blake3
            }
        };
        let bt_layout =
            super::super::block_tree::ptr::BlockWriteLayout::from_object_layout(next_layout, alg);
        self.graph.tree.block_tree_mut().activate_topology(
            new_backend,
            next_epoch,
            next_arenas,
            next_root,
            bt_layout,
        )?;
        self.graph.tree.sync_block_tree_state();
        self.regions = next_regions
            .into_iter()
            .map(|r| (r.disk_id.clone(), r))
            .collect();
        self.available_members = self.regions.keys().cloned().collect();
        self.degraded = false;
        Ok(())
    }

    /// Reclaim eligible namespace, block-tree, and coalesced retired-extent
    /// records in one certified edit. The shared base is still pinned until publish.
    fn collect_retired_batch(&mut self) -> Result<usize> {
        let oldest = if self.can_collect_placements() {
            Some(self.oldest_retained_for_gc()?)
        } else {
            None
        };
        let (mut nodes_budget, mut placements_budget) = (128, 128);
        let mut done = loop {
            let mut tx = edit::Edit::new(&self.graph.tree)?;
            let nodes = ObjectGraph::stage_collect_nodes(&mut tx, nodes_budget)?;
            let placements = if let Some(oldest) = oldest {
                self.stage_collect_placements(&mut tx, oldest, placements_budget)?
            } else {
                0
            };
            if nodes + placements == 0 {
                break 0;
            }
            match self.graph.tree.commit(&tx.finish()?) {
                Ok(_) => break nodes + placements,
                Err(ArgosError::DiskFull { .. })
                    if !self.graph.tree.fenced && (nodes_budget > 1 || placements_budget > 1) =>
                {
                    nodes_budget = (nodes_budget / 2).max(1);
                    placements_budget = (placements_budget / 2).max(1);
                }
                Err(error) => return Err(error),
            }
        };
        // A fragmented FREE tree can retire many metadata blocks per edit.
        // Let explicit maintenance drain a larger bounded batch so cleanup
        // does not exhaust the reserve while deleting objects, without paying
        // that metadata churn inside every foreground commit.
        let meta = self
            .graph
            .tree
            .block_tree_mut()
            .collect_retired_metadata(super::super::block_tree::MAINTENANCE_RECLAIM_BATCH)?;
        self.graph.tree.sync_block_tree_state();
        done += meta;
        Ok(done)
    }
}
