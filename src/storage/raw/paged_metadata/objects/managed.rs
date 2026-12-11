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
pub(super) use filesystem::valid_namespace_block_size;
pub(super) use filesystem::{observations_key, MetadataReclaim};
pub use filesystem::{FileCreate, InodeUpdate, ManagedFilesystem};
pub(crate) use filesystem::{MemberObservation, OnlineDedup, OnlineTier};
mod free;
mod keys;
pub use keys::ConversionReport;
pub(super) use keys::{encoding_epoch, registry_key, KeyRegistry};
mod maintenance;
mod replacement;
mod shard_read;
pub use codec::ObjectLayout;
pub(super) use free::audit_free;
pub(in crate::storage::raw::paged_metadata) use free::block_tree_reclaim_reserve;
pub(super) use maintenance::{evacuation_key, scrub_key};
pub use maintenance::{EvacuationProgress, ScrubFailure, ScrubPage, ScrubProgress};
pub use replacement::ReplacementReport;

pub(super) const REGION: u16 = 8;
pub(super) const FREE: u16 = 9;
const MAX_SHARDS: usize = 256;
const MAX_PAYLOAD: usize = 64 * 1024 * 1024;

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
    /// Exclusive end of the highest data span. This is the physical data end
    /// even after a metadata interval is carved out of the middle.
    pub(crate) fn data_end(&self) -> u64 {
        self.additional.last().map_or(self.end, |(_, end)| *end)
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
    /// Remove an interval from the region's own spans, splitting whichever
    /// span contains it. Unlike `reclaim_extent` this hollows the region out;
    /// the interval becomes reserved metadata, not data space.
    pub(crate) fn carve_extent(&mut self, offset: u64, length: u64) -> Result<()> {
        let end = offset
            .checked_add(length)
            .ok_or_else(|| invalid("carved interval overflow"))?;
        self.validate_geometry()?;
        if offset >= end
            || !offset.is_multiple_of(self.block_size)
            || !end.is_multiple_of(self.block_size)
        {
            return Err(invalid("invalid carved interval"));
        }
        let mut result = Vec::with_capacity(self.additional.len() + 2);
        let mut carved = false;
        for (start, span_end) in self.spans() {
            if end <= start || offset >= span_end {
                result.push((start, span_end));
                continue;
            }
            if offset < start || end > span_end {
                return Err(invalid("carved interval crosses a data span"));
            }
            carved = true;
            if start < offset {
                result.push((start, offset));
            }
            if end < span_end {
                result.push((end, span_end));
            }
        }
        if !carved || result.is_empty() {
            return Err(invalid("carved interval is not within the data region"));
        }
        self.start = result[0].0;
        self.end = result[0].1;
        self.additional = result.split_off(1);
        self.validate_geometry()
    }
    pub(crate) fn contains_region(&self, other: &Self) -> bool {
        self.disk_id == other.disk_id
            && self.start <= other.start
            && self.block_size == other.block_size
            && other.spans().all(|(a, b)| self.contains(a, b))
    }
    /// Extend this data region over already-freed physical extents, including
    /// extents below the current start. Used to return a reclaimed EC genesis
    /// metadata bank to data space.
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
    pub(crate) fn reclaim_extent(&mut self, offset: u64, length: u64) -> Result<()> {
        let end = offset
            .checked_add(length)
            .ok_or_else(|| invalid("reclaimed interval overflow"))?;
        self.validate_geometry()?;
        if offset < self.start
            || offset >= end
            || !offset.is_multiple_of(self.block_size)
            || !end.is_multiple_of(self.block_size)
            || self.spans().any(|(a, b)| offset < b && a < end)
        {
            return Err(invalid("invalid or overlapping reclaimed interval"));
        }
        let mut spans = self
            .spans()
            .chain(std::iter::once((offset, end)))
            .collect::<Vec<_>>();
        spans.sort_unstable();
        let mut merged: Vec<(u64, u64)> = Vec::new();
        for (a, b) in spans {
            if let Some(last) = merged.last_mut() {
                if last.1 == a {
                    last.1 = b;
                    continue;
                }
            }
            merged.push((a, b));
        }
        self.start = merged[0].0;
        self.end = merged[0].1;
        self.additional = merged.split_off(1);
        self.validate_geometry()
    }
}

fn region_key(disk: &str) -> Result<TypedKey> {
    let prefix = placement_prefix(disk)?;
    TypedKey::new(REGION, &prefix.as_bytes()[2..])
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
    let prefix = placement_prefix(disk)?;
    let mut bytes = vec![0xff];
    bytes.extend_from_slice(&prefix.as_bytes()[2..]);
    TypedKey::new(REGION, &bytes)
}
fn change_free(
    tx: &mut edit::Edit<'_>,
    region: &DataRegion,
    amount: u64,
    release: bool,
) -> Result<()> {
    let key = usage_key(&region.disk_id)?;
    let mut usage: DataUsage = tx.require(key.clone())?;
    if usage.disk_id != region.disk_id
        || usage.capacity != region.capacity()?
        || usage.free > usage.capacity
    {
        return Err(corrupt("invalid managed capacity counter"));
    }
    usage.free = if release {
        usage.free.checked_add(amount)
    } else {
        usage.free.checked_sub(amount)
    }
    .filter(|n| *n <= usage.capacity)
    .ok_or_else(|| corrupt("managed free counter overflow"))?;
    tx.put(key, &usage)
}

fn is_ec_metadata_tree(tree: &TypedMetadata) -> bool {
    tree.members.len() == 1
        && tree.configured_members == 1
        && tree.members[0].arena.disk_id
            == crate::storage::raw::paged_metadata::EC_METADATA_ARENA_ID
}

fn validate_regions(tree: &TypedMetadata, regions: &[DataRegion], degraded: bool) -> Result<()> {
    let ec = is_ec_metadata_tree(tree);
    let block_tree = tree.is_block_tree();
    let present_members = if let Some(bt) = tree.block_tree() {
        bt.present_members()
    } else {
        tree.members.len()
    };
    if (!degraded && present_members != tree.configured_members)
        || (!ec && !block_tree && regions.len() != tree.configured_members)
        || (block_tree && regions.len() != tree.configured_members)
        || (ec && regions.is_empty())
    {
        return Err(invalid(
            "managed object graph requires all configured metadata members",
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
        if ec || block_tree {
            if let Some(device) = devices.get(&region.disk_id) {
                if device.status != DiskStatus::Online
                    || region.spans().any(|(_, end)| end > device.capacity)
                {
                    return Err(invalid("invalid managed data region"));
                }
            } else if !degraded {
                return Err(invalid("unavailable managed member"));
            }
            continue;
        }
        let arena = tree
            .members
            .iter()
            .find(|m| m.arena.disk_id == region.disk_id);
        match (arena, devices.get(&region.disk_id)) {
            (Some(arena), Some(device)) => {
                let arena_end = arena
                    .arena
                    .offset
                    .checked_add(arena.arena.length)
                    .ok_or_else(|| invalid("metadata arena overflow"))?;
                if device.status != DiskStatus::Online
                    || region.spans().any(|(start, end)| {
                        end > device.capacity || (start < arena_end && arena.arena.offset < end)
                    })
                {
                    return Err(invalid("invalid or overlapping managed data region"));
                }
            }
            (None, _) if degraded => {}
            _ => return Err(invalid("unavailable managed member")),
        }
    }
    if !ec
        && !block_tree
        && tree
            .members
            .iter()
            .any(|m| !seen.contains(&m.arena.disk_id))
    {
        return Err(corrupt("configured member has no data region"));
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
    /// Physical members that can serve payload reads. With EC metadata the
    /// metadata tree has one synthetic member, so data-plane availability is
    /// tracked separately from the metadata replica set.
    available_members: BTreeSet<String>,
    ec_metadata: bool,
    keys: BTreeMap<u64, zeroize::Zeroizing<[u8; 32]>>,
    write_verification: WriteVerification,
    read_retries: usize,
    metrics: Arc<PerformanceMetrics>,
    /// Verified decoded plaintext. Only attached for plaintext pools; encrypted
    /// object reads and pool encryption transitions bypass or purge it.
    block_cache: Option<Arc<crate::cache::BlockCache>>,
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
            records.insert(
                region_key(&region.disk_id)?,
                Some(encode_binary_record(region)?),
            );
            let capacity = region.capacity()?;
            records.insert(
                usage_key(&region.disk_id)?,
                Some(encode_binary_record(&DataUsage {
                    disk_id: region.disk_id.clone(),
                    capacity,
                    free: capacity,
                })?),
            );
            for (start, end) in region.spans() {
                let extent = free::Range {
                    offset: start,
                    length: end - start,
                };
                for key in free::range_keys(&region.disk_id, extent)? {
                    records.insert(key, Some(encode_binary_record(&extent)?));
                }
            }
        }
        let ec_metadata = is_ec_metadata_tree(&tree);
        let available_members = regions.iter().map(|r| r.disk_id.clone()).collect();
        let graph = ObjectGraph::initialize_with(tree, true, records, namespace_block_size)?;
        Ok(Self {
            graph,
            degraded: false,
            available_members,
            ec_metadata,
            keys: BTreeMap::new(),
            write_verification: WriteVerification::default(),
            read_retries: crate::util::configured_read_retries(),
            regions: regions
                .into_iter()
                .map(|r| (r.disk_id.clone(), r))
                .collect(),
            metrics,
            block_cache: None,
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
        // Geometry is replicated, including absent members. Bound startup
        // by the configured member count; no data extent or inode scan. A
        // pool-wide EC metadata arena has one logical metadata member but
        // many physical data regions, so its region catalog may exceed that
        // logical count.
        let ec_metadata = is_ec_metadata_tree(&graph.tree);
        let limit = if ec_metadata {
            512
        } else {
            graph
                .tree
                .configured_members
                .checked_mul(2)
                .and_then(|n| n.checked_add(1))
                .ok_or_else(|| corrupt("member count overflow"))?
        };
        let page = graph.tree.scan(&prefix_window(key(REGION, b""), limit))?;
        if page.more
            || (!ec_metadata && page.records.len() != graph.tree.configured_members * 2)
            || (ec_metadata && (page.records.is_empty() || !page.records.len().is_multiple_of(2)))
        {
            return Err(corrupt("managed member catalog count mismatch"));
        }
        let mut regions = Vec::new();
        for (key, value) in page.records {
            if key.as_bytes().get(2) == Some(&0xff) {
                continue;
            }
            let region: DataRegion = decode_record(&value)?;
            if region_key(&region.disk_id)? != key {
                return Err(corrupt("data region key mismatch"));
            }
            regions.push(region);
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
        let available_members = regions.iter().map(|r| r.disk_id.clone()).collect();
        Ok(Self {
            graph,
            degraded,
            available_members,
            ec_metadata,
            keys: BTreeMap::new(),
            write_verification: WriteVerification::default(),
            read_retries: crate::util::configured_read_retries(),
            regions: regions
                .into_iter()
                .map(|r| (r.disk_id.clone(), r))
                .collect(),
            metrics,
            block_cache: None,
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
        mut visit: impl FnMut(BlockKey, Mapping) -> Result<()>,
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
                    for (key, mapping) in items {
                        if inode.is_none_or(|id| key.inode == id) {
                            visit(key, mapping)?;
                        }
                    }
                }
            }
        }
        Ok(())
    }

    pub(super) fn inode_mappings(&self, inode: u64) -> Result<BTreeMap<u64, Vec<BlockKey>>> {
        let mut objects = BTreeMap::<_, Vec<_>>::new();
        self.visit_live_mappings(Some(inode), |key, mapping| {
            objects.entry(mapping.object).or_default().push(key);
            Ok(())
        })?;
        Ok(objects)
    }

    /// Only cross-inode owners affect live placement policy. References
    /// from snapshots and retired recovery roots are deliberately excluded.
    pub(super) fn shared_live_objects(&self) -> Result<BTreeMap<u64, BTreeSet<u64>>> {
        let mut first = std::collections::HashMap::new();
        let mut shared = BTreeMap::<_, BTreeSet<_>>::new();
        self.visit_live_mappings(None, |key, mapping| {
            let original = *first.entry(mapping.object).or_insert(key.inode);
            if original != key.inode {
                let owners = shared.entry(mapping.object).or_default();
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
            tree.ensure_certified_base(None)
        } else {
            // Metadata-only mutations may commit with a quorum while a
            // configured member is temporarily unavailable. Before allocating
            // payload space, bring that replica (including its allocator pair)
            // back to the certified base. Never reuse extents until it agrees.
            if !self.ec_metadata
                && !tree.is_block_tree()
                && tree.members.len() == tree.configured_members
                && tree.members.iter().any(|member| {
                    member
                        .root_slot(tree.current)
                        .is_none_or(|slot| !member.paired(slot))
                        || !member.allocator_healthy()
                })
            {
                for (disk, result) in tree.repair_stale()? {
                    result.map_err(|reason| ArgosError::DeviceFailed {
                        disk_id: disk,
                        reason,
                    })?;
                }
            }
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

    fn persist_payloads(&mut self, encoding: &FileBlock, payloads: &[Vec<u8>]) -> Result<()> {
        // This path publishes outside the deferred overlay, so it covers
        // offline relocation, repair and re-encoding. Those operations are
        // evidence for a degraded or repaired member and keep a complete
        // readback regardless of the foreground sampling policy.
        let sampling = self.write_verification;
        self.write_verification = WriteVerification::Full;
        let result = self
            .persist_payload_batches(
                std::iter::once((encoding, payloads.iter().map(Vec::as_slice))),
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
        E: std::borrow::Borrow<FileBlock>,
        I: IntoIterator<Item = P>,
        I::IntoIter: ExactSizeIterator,
        P: AsRef<[u8]> + Into<Vec<u8>> + Sync,
    {
        // These buffers target only fresh, privately allocated extents.
        // No allocator/mapping changes have been accepted or certified.
        // An explicitly unavailable member can reject this edit without
        // fencing earlier accepted work. Unknown I/O failures and checksum
        // mismatches still require reopening, as do publication failures.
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
            for (encoding, payloads) in objects {
                let encoding = encoding.borrow();
                let payloads = payloads.into_iter();
                if encoding.shards.len() != payloads.len() {
                    return Err(corrupt("prepared shard count mismatch"));
                }
                for (shard, data) in encoding.shards.iter().zip(payloads) {
                    let Some(ShardLocation::RawExtent(extent)) = &shard.location else {
                        return Err(corrupt("missing prepared data placement"));
                    };
                    written_bytes = written_bytes.saturating_add(data.as_ref().len());
                    batches.entry(extent.disk_id.clone()).or_default().push((
                        extent.offset,
                        extent.length,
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
                            buf.clear();
                            buf.resize(run_bytes, 0);
                            for &(off, _, data) in &entries[i..j] {
                                let rel = (off - run_start) as usize;
                                buf[rel..rel + data.len()].copy_from_slice(data);
                            }
                            backend.write_shard_batch(disk, &[(run_start, buf.as_slice())])?;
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
    fn commit_foreground_payloads<E: std::borrow::Borrow<FileBlock>>(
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
        let object = Self::stage_object(
            &self.regions,
            &mut tx,
            view,
            key,
            encoding,
            payloads,
            decode,
        )?;
        let id = object.id;
        namespace_edit(&mut tx)?;
        let changes = tx.finish()?;
        self.persist_payloads(&object.placement.encoding, payloads)?;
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
    ) -> Result<Object> {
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
    ) -> Result<Object> {
        let object = Self::stage_object_record(regions, tx, id, encoding, payloads, decode)?;
        tx.replace_mapping(
            view,
            key,
            Some(Mapping {
                object: id,
                length: object.length,
            }),
        )?;
        Ok(object)
    }

    fn stage_object_record(
        regions: &BTreeMap<String, DataRegion>,
        tx: &mut edit::Edit<'_>,
        id: u64,
        encoding: FileBlock,
        payloads: &[Vec<u8>],
        decode: impl FnOnce(&FileBlock, &[Vec<u8>]) -> Result<Vec<u8>>,
    ) -> Result<Object> {
        let encoding = Self::prepare_encoding(regions, tx, encoding, payloads, None)?;
        verify_encoding(&encoding, &decode(&encoding, payloads)?)?;
        Self::record_verified_placement(tx, id, encoding)
    }

    // Callers must validate encoded shard hashes and decoded source content
    // before staging a placement. This helper does not perform data I/O.
    fn record_verified_placement(
        tx: &mut edit::Edit<'_>,
        id: u64,
        encoding: FileBlock,
    ) -> Result<Object> {
        let object = Object {
            id,
            length: encoding.raw_size as u64,
            digest: encoding.raw_sha256.clone(),
            placement: Placement {
                revision: 1,
                written_txid: tx.tree.txid() + 1,
                encoding,
            },
        };
        tx.index_placement(id, &object.placement)?;
        tx.put_verified(
            id_key(OBJECT, id),
            encode_binary_record(&object)?,
            (object.id, object.length),
        );
        tx.put_cached(id_key(OBJECT_REF, id), 0u64)?;
        Ok(object)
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
        let mut tx = edit::Edit::new(&self.graph.tree)?;
        let mut object: Object = tx.require(id_key(OBJECT, id))?;
        if object.id != id
            || object.placement.revision != expected_revision
            || tx.object_ref_count(id)? == 0
        {
            return Err(ArgosError::Conflict(
                "object placement revision changed".into(),
            ));
        }
        let encoding = Self::prepare_encoding(&self.regions, &mut tx, encoding, payloads, None)?;
        verify_encoding(&encoding, &decode(&encoding, payloads)?)?;
        if object.length != encoding.raw_size as u64 || object.digest != encoding.raw_sha256 {
            return Err(invalid("relocation changes object bytes"));
        }
        let revision = expected_revision
            .checked_add(1)
            .ok_or_else(|| corrupt("placement revision exhausted"))?;
        let next = Placement {
            revision,
            written_txid: self.graph.tree.txid() + 1,
            encoding,
        };
        tx.index_placement(id, &next)?;
        tx.retire_placement(id, object.placement)?;
        object.placement = next;
        tx.put(id_key(OBJECT, id), &object)?;
        let changes = tx.finish()?;
        self.persist_payloads(&object.placement.encoding, payloads)?;
        self.graph.tree.commit(&changes)?;
        Ok(())
    }

    /// Relocate several objects in one certified metadata transaction.
    ///
    /// Evacuation used to call `reencode_object` once per object, so every
    /// 64 KiB object paid a complete metadata body/root/certificate barrier.
    /// Reading and encoding the batch before opening the edit keeps the
    /// transaction bounded, while one payload barrier and one metadata commit
    /// cover the whole batch.
    fn reencode_objects(
        &mut self,
        requests: &[(u64, u64)],
        layout: &ObjectLayout,
    ) -> Result<usize> {
        self.ensure_data_barrier()?;
        let mut prepared = Vec::with_capacity(requests.len());
        let mut seen = BTreeSet::new();
        for &(id, expected_revision) in requests {
            if !seen.insert(id) {
                continue;
            }
            let object: Object = required(&self.graph.tree, id_key(OBJECT, id))?;
            if object.id != id || object.placement.revision != expected_revision {
                return Err(ArgosError::Conflict(
                    "object placement revision changed".into(),
                ));
            }
            let data = self.decode_object(
                id,
                &object.placement.encoding,
                self.read_shards(&object.placement.encoding)?,
            )?;
            let mut object_layout = layout.clone();
            object_layout.tier = object.placement.encoding.storage_class;
            let (encoding, payloads) = self.encode_relocation(&object, &data, &object_layout)?;
            prepared.push((id, expected_revision, encoding, payloads));
        }
        if prepared.is_empty() {
            return Ok(0);
        }
        let mut tx = edit::Edit::new(&self.graph.tree)?;
        let mut staged = Vec::with_capacity(prepared.len());
        for (id, expected_revision, encoding, payloads) in prepared {
            let mut object: Object = tx.require(id_key(OBJECT, id))?;
            if object.id != id
                || object.placement.revision != expected_revision
                || tx.object_ref_count(id)? == 0
            {
                return Err(ArgosError::Conflict(
                    "object placement revision changed".into(),
                ));
            }
            let encoding =
                Self::prepare_encoding(&self.regions, &mut tx, encoding, &payloads, None)?;
            if object.length != encoding.raw_size as u64 || object.digest != encoding.raw_sha256 {
                return Err(invalid("relocation changes object bytes"));
            }
            let revision = expected_revision
                .checked_add(1)
                .ok_or_else(|| corrupt("placement revision exhausted"))?;
            let next = Placement {
                revision,
                written_txid: self.graph.tree.txid() + 1,
                encoding,
            };
            tx.index_placement(id, &next)?;
            tx.retire_placement(id, object.placement)?;
            object.placement = next;
            tx.put(id_key(OBJECT, id), &object)?;
            staged.push((object, payloads));
        }
        let changes = tx.finish()?;
        let sampling = self.write_verification;
        self.write_verification = WriteVerification::Full;
        let result = self
            .persist_payload_batches(
                staged.iter().map(|(object, payloads)| {
                    (
                        &object.placement.encoding,
                        payloads.iter().map(Vec::as_slice),
                    )
                }),
                false,
            )
            .map(|_| ());
        self.write_verification = sampling;
        result?;
        self.graph.tree.commit(&changes)?;
        Ok(staged.len())
    }

    fn read_shards(&self, encoding: &FileBlock) -> Result<Vec<Option<Vec<u8>>>> {
        self.read_shards_mode(encoding, None)
    }

    // Foreground reads need only authenticated data shards when all are
    // present. Scrub/repair and verification always use read_shards instead.
    fn read_shards_mode(
        &self,
        encoding: &FileBlock,
        data_count: Option<usize>,
    ) -> Result<Vec<Option<Vec<u8>>>> {
        if encoding.shards.is_empty() || encoding.shards.len() > MAX_SHARDS {
            return Err(corrupt("invalid managed shard count"));
        }
        let mut jobs = Vec::with_capacity(encoding.shards.len());
        let mut total = 0usize;
        for (index, shard) in encoding.shards.iter().enumerate() {
            let Some(ShardLocation::RawExtent(extent)) = &shard.location else {
                return Err(corrupt("missing managed extent"));
            };
            if shard.disk_id != extent.disk_id {
                return Err(corrupt("managed shard device identity mismatch"));
            }
            let region = self
                .regions
                .get(&extent.disk_id)
                .ok_or_else(|| corrupt("unknown managed data region"))?;
            free::validate_range(
                region,
                free::Range {
                    offset: extent.offset,
                    length: extent.length,
                },
            )?;
            total = total
                .checked_add(shard.size)
                .filter(|n| *n <= MAX_PAYLOAD)
                .ok_or_else(|| corrupt("managed read exceeds budget"))?;
            if shard.size == 0 || shard.size as u64 > extent.length {
                return Err(corrupt("invalid managed shard size"));
            }
            jobs.push((index, shard, extent));
        }
        let mut payloads = vec![None; encoding.shards.len()];
        if data_count.is_none() {
            // Verification/scrub must inspect every shard. Submit the whole
            // stripe at once so data and parity reads overlap; splitting them
            // into two waves doubled the stripe latency.
            for (index, payload) in self.read_shard_jobs(&jobs) {
                payloads[index] = payload;
            }
            return Ok(payloads);
        }
        let data_end = data_count.unwrap_or(encoding.shards.len()).min(jobs.len());
        let (data, parity) = jobs.split_at(data_end);
        for (index, payload) in self.read_shard_jobs(data) {
            payloads[index] = payload;
        }
        // A foreground read needs one parity shard per missing data shard,
        // not the whole parity set. Reading all of it turned a single
        // degraded member into a 1.8x byte amplification for 5+5.
        let mut needed = payloads[..data_end].iter().filter(|p| p.is_none()).count();
        let mut next = 0;
        while needed > 0 && next < parity.len() {
            let take = needed.min(parity.len() - next);
            for (index, payload) in self.read_shard_jobs(&parity[next..next + take]) {
                if payload.is_some() {
                    needed -= 1;
                }
                payloads[index] = payload;
            }
            next += take;
        }
        Ok(payloads)
    }

    /// Parallelize independent shard reads without creating a set of OS
    /// threads for each object. The shared queue bounds cross-request work.
    fn read_shard_jobs(
        &self,
        jobs: &[(usize, &crate::types::Shard, &PhysicalExtent)],
    ) -> Vec<(usize, Option<Vec<u8>>)> {
        let available = |extent: &PhysicalExtent| {
            !self.degraded || self.available_members.contains(&extent.disk_id)
        };
        let backend = &self.graph.tree.backend;
        let total: usize = jobs.iter().map(|(_, shard, _)| shard.size).sum();
        if jobs.len() <= 1 || total < 16 * 1024 {
            return jobs
                .iter()
                .map(|(index, shard, extent)| {
                    (
                        *index,
                        available(extent)
                            .then(|| {
                                shard_read::read_payload(
                                    &**backend,
                                    &extent.disk_id,
                                    extent.offset,
                                    shard.size,
                                    &shard.sha256,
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
        for &(index, shard, extent) in jobs {
            if !available(extent) {
                results.push((index, None));
                continue;
            }
            pool.submit(shard_read::Job {
                backend: backend.clone(),
                disk: extent.disk_id.clone(),
                offset: extent.offset,
                size: shard.size,
                digest: shard.sha256.clone(),
                retries: self.read_retries,
                index,
                reply: tx.clone(),
            });
        }
        drop(tx);
        // Wait for every queued job; no worker retains a reference to a
        // caller's buffers or performs I/O against an unleased backend.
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
        self.graph.read_verified(view, key, |encoding| {
            let payloads = self
                .read_shards(encoding)?
                .into_iter()
                .collect::<Option<Vec<_>>>()
                .ok_or_else(|| ArgosError::Checksum("managed shard missing or damaged".into()))?;
            decode(encoding, &payloads)
        })
    }

    /// Reclaim at most a bounded number of retired placements. The previous
    /// root must no longer expose them, and all configured members must
    /// certify that root. The ownership index, retirement record and free
    /// intervals change in the SAME certified transaction.
    pub fn can_collect_placements(&self) -> bool {
        let tree = &self.graph.tree;
        if let Some(bt) = tree.block_tree() {
            return !tree.fenced && bt.can_collect();
        }
        !tree.fenced
            && tree.members.len() == tree.configured_members
            && tree
                .members
                .iter()
                .all(|m| m.root_slot(tree.current).is_some())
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
        if !(1..=32).contains(&budget) {
            return Err(invalid("placement GC budget must be 1..32"));
        }
        let (retired, _) = self.graph.retired_placements(None, budget)?;
        let mut done = 0;
        for (id, record) in retired {
            if record.retired_at >= self.graph.txid() || oldest_retained < record.retired_at {
                break;
            }
            if record.placement.encoding.shards.len() > MAX_SHARDS {
                return Err(corrupt("invalid retired placement fanout"));
            }
            for shard in &record.placement.encoding.shards {
                let Some(ShardLocation::RawExtent(extent)) = &shard.location else {
                    return Err(corrupt("missing retired extent"));
                };
                let index = placement_key(extent)?;
                let owner: PlacementOwner = tx.require(index.clone())?;
                if owner.object != record.object
                    || owner.revision != record.placement.revision
                    || owner.slot != shard.slot
                    || owner.extent != *extent
                {
                    return Err(corrupt("retired physical owner mismatch"));
                }
                let region = self
                    .regions
                    .get(&extent.disk_id)
                    .ok_or_else(|| corrupt("missing retired data region"))?;
                free::release(tx, region, extent)?;
                tx.remove(index);
            }
            tx.remove(retirement_key(b'P', id));
            done += 1;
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
        if !(1..=32).contains(&budget) {
            return Err(invalid("placement GC budget must be 1..32"));
        }
        let oldest = self.oldest_retained_for_gc()?;
        let mut tx = edit::Edit::new(&self.graph.tree)?;
        let done = self.stage_collect_placements(&mut tx, oldest, budget)?;
        if done != 0 {
            self.graph.tree.commit(&tx.finish()?)?;
        }
        let meta_done = if let Some(bt) = self.graph.tree.block_tree_mut() {
            let reclaimed = bt.collect_retired_metadata_up_to(budget, meta_horizon)?;
            self.graph.tree.sync_block_tree_state();
            reclaimed
        } else {
            0
        };
        Ok(done + meta_done)
    }

    /// Update the active write layout used for new COW metadata blocks in a
    /// `BlockTree` pool (for example when writing with an explicit degraded or
    /// evacuation layout).
    pub(super) fn set_metadata_write_layout(&mut self, layout: &ObjectLayout) -> Result<()> {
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
        let bt_layout =
            super::super::block_tree::ptr::BlockWriteLayout::from_object_layout(layout, alg);
        if let Some(bt) = self.graph.tree.block_tree_mut() {
            bt.set_write_layout(bt_layout)?;
        }
        Ok(())
    }

    /// Scrub every live metadata block in a `BlockTree` pool, verifying shard
    /// and Merkle digests and repairing damaged shards from parity.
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
        let Some(bt) = self.graph.tree.block_tree_mut() else {
            return Ok(Default::default());
        };
        let report = bt.scrub_metadata(bt_layout.as_ref(), repair_original)?;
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
        let Some(bt) = self.graph.tree.block_tree() else {
            return Err(invalid("metadata shard rebuild requires a block-tree pool"));
        };
        bt.rebuild_member_metadata_shards(disk, target_arena, destination, copy_source)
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
        let Some(bt) = self.graph.tree.block_tree_mut() else {
            return Ok(0);
        };
        let moved = bt.evacuate_metadata_from_member(disk, &bt_layout)?;
        self.graph.tree.sync_block_tree_state();
        Ok(moved)
    }

    pub(super) fn live_metadata_block_layouts(&self) -> Result<BTreeSet<(u16, u16, Vec<String>)>> {
        match self.graph.tree.block_tree() {
            Some(bt) => bt.live_block_layouts(),
            None => Ok(BTreeSet::new()),
        }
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
        let bt = self
            .graph
            .tree
            .block_tree()
            .ok_or_else(|| invalid("not a block-tree pool"))?;
        bt.stage_topology_transition(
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
        let bt = self
            .graph
            .tree
            .block_tree_mut()
            .ok_or_else(|| invalid("not a block-tree pool"))?;
        bt.activate_topology(new_backend, next_epoch, next_arenas, next_root, bt_layout)?;
        self.graph.tree.sync_block_tree_state();
        self.regions = next_regions
            .into_iter()
            .map(|r| (r.disk_id.clone(), r))
            .collect();
        self.available_members = self.regions.keys().cloned().collect();
        self.degraded = false;
        Ok(())
    }

    /// Reclaim eligible namespace, block-tree and physical placement records
    /// in one certified edit. The shared base is still pinned until publish.
    fn collect_retired_batch(&mut self) -> Result<usize> {
        let oldest = if self.can_collect_placements() {
            Some(self.oldest_retained_for_gc()?)
        } else {
            None
        };
        let (mut nodes_budget, mut placements_budget) = (32, 16);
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
                    // Prepare failed without publication. Retry a smaller edit
                    // rather than giving up on reclamation at the space limit.
                    nodes_budget = (nodes_budget / 2).max(1);
                    placements_budget = (placements_budget / 2).max(1);
                }
                Err(error) => return Err(error),
            }
        };
        if let Some(bt) = self.graph.tree.block_tree_mut() {
            let meta = bt.collect_retired_metadata(16)?;
            self.graph.tree.sync_block_tree_state();
            done += meta;
        }
        Ok(done)
    }
}
