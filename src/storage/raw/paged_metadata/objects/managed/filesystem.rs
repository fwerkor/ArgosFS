//! Production certified namespace. Explicit view handles and bounded
//! point/range reads never materialize the namespace on mount.
use super::*;
use crate::storage::backend::{FileBlockBackend, StorageBackend};
use crate::storage::raw::paged_metadata::objects::namespace::{
    self as ns, DirectoryPage, NamespaceInode, NamespaceKind, NsKey, NsValue,
};
use crate::storage::raw::paged_metadata::CommitPhase;
use std::{path::PathBuf, sync::Arc, time::Instant};

pub const BLOCK_SIZE: u64 = 64 * 1024;
pub(in crate::storage::raw::paged_metadata::objects) fn valid_namespace_block_size(
    size: u64,
) -> bool {
    size.is_power_of_two() && (4096..=1024 * 1024).contains(&size)
}

const MAX_DEPTH: usize = 1024;

#[derive(Clone, Copy, Debug, Default)]
pub struct InodeUpdate {
    pub mode: Option<u32>,
    pub owner: Option<(u32, u32)>,
    pub atime: Option<u64>,
    pub mtime: Option<u64>,
    pub size: Option<u64>,
}
/// One regular-file creation in a cross-directory namespace transaction.
#[derive(Clone, Copy, Debug)]
pub struct FileCreate<'a> {
    pub parent: u64,
    pub name: &'a [u8],
    pub mode: u32,
    pub umask: u32,
    pub uid: u32,
    pub gid: u32,
}
impl InodeUpdate {
    fn apply(self, inode: &mut NamespaceInode) {
        if let Some(mode) = self.mode {
            inode.chmod(mode);
        }
        if let Some((uid, gid)) = self.owner {
            inode.uid = uid;
            inode.gid = gid;
            inode.mode &= !0o6000;
            inode.xattrs.remove(ns::SECURITY_CAPABILITY);
        }
        if let Some(atime) = self.atime {
            inode.atime_ns = atime;
        }
        if let Some(mtime) = self.mtime {
            inode.mtime_ns = mtime;
        }
        inode.ctime_ns = ns::now_ns();
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(in crate::storage::raw::paged_metadata::objects) struct MetadataReclaim {
    pub epoch: u64,
    pub old: Vec<DataRegion>,
    pub new: Vec<DataRegion>,
}
impl MetadataReclaim {
    pub fn validate(&self) -> Result<()> {
        if self.epoch == 0
            || self.old.is_empty()
            || self.old.len() != self.new.len()
            || self.old.iter().zip(&self.new).any(|(a, b)| {
                a.validate_geometry().is_err()
                    || b.validate_geometry().is_err()
                    || !b.contains_region(a)
            })
            || self.old == self.new
        {
            return Err(corrupt("invalid metadata reclaim intent"));
        }
        Ok(())
    }
}

/// Persisted device observations belong to a physical member incarnation.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct MemberObservation {
    pub device_uuid: uuid::Uuid,
    pub status: crate::types::DiskStatus,
    pub probe: crate::types::DiskProbe,
    pub health: crate::types::HealthCounters,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<crate::types::StorageTier>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub weight: Option<f64>,
}

impl MemberObservation {
    pub(crate) fn validate(&self) -> Result<()> {
        let h = &self.health;
        if self.device_uuid.is_nil()
            || self.weight.is_some_and(|w| !w.is_finite() || w <= 0.0)
            || !matches!(
                self.status,
                crate::types::DiskStatus::Online
                    | crate::types::DiskStatus::Degraded
                    | crate::types::DiskStatus::Draining
            )
            || [
                h.latency_ms,
                h.wear_percent,
                h.temperature_c,
                h.last_smart_refresh_at,
                h.smart_evidence_score,
                h.smart_evidence_updated_at,
                h.recent_reallocated_delta_at,
                h.recent_crc_delta_at,
                h.recent_io_error_delta_at,
            ]
            .iter()
            .any(|n| !n.is_finite())
            || h.latency_ms < 0.0
            || !(0.0..=100.0).contains(&h.wear_percent)
        {
            return Err(invalid("invalid member health observation"));
        }
        Ok(())
    }
}

fn preferred_layout(
    base: &ObjectLayout,
    observations: &BTreeMap<String, MemberObservation>,
    tier: crate::types::StorageTier,
    inode: u64,
) -> ObjectLayout {
    let mut result = base.clone();
    result.tier = tier;
    if !base
        .devices
        .iter()
        .any(|id| observations.get(id).is_some_and(|o| o.tier.is_some()))
    {
        return result;
    }
    let member_tier = |id: &String| {
        observations
            .get(id)
            .and_then(|o| o.tier)
            .unwrap_or_default()
    };
    let preferred = base
        .devices
        .iter()
        .filter(|id| member_tier(id) == tier)
        .count();
    if preferred == 0 || base.devices.len() <= base.parity_shards {
        return result;
    }
    let width = preferred
        .max(base.parity_shards + 1)
        .min(base.devices.len());
    if width == base.devices.len() {
        return result;
    }
    let score = |id: &String| {
        let hash = crate::util::digest_parts(&[&inode.to_le_bytes(), id.as_bytes()]);
        let bits = u64::from_le_bytes(hash[..8].try_into().unwrap()) >> 11;
        let uniform = (bits as f64 + 1.0) / ((1u64 << 53) as f64 + 1.0);
        let weight = observations.get(id).and_then(|o| o.weight).unwrap_or(1.0);
        -uniform.ln() / weight
    };
    // Compute the deterministic weighted score once per member rather
    // than repeatedly hashing member identities in the sort comparator.
    let mut ranked = std::mem::take(&mut result.devices)
        .into_iter()
        .map(|id| {
            let rank = (member_tier(&id) != tier, score(&id));
            (rank, id)
        })
        .collect::<Vec<_>>();
    ranked.sort_by(|(a, aid), (b, bid)| {
        a.0.cmp(&b.0)
            .then_with(|| a.1.total_cmp(&b.1))
            .then_with(|| aid.cmp(bid))
    });
    result.devices = ranked.into_iter().map(|(_, id)| id).collect();
    result.devices.truncate(width);
    result.devices.sort();
    result.data_shards = width - result.parity_shards;
    result
}

pub(in crate::storage::raw::paged_metadata::objects) fn observations_key() -> TypedKey {
    key(LIFECYCLE, b"member-observations")
}

/// Volatile, bounded candidate index for a mounted dedup sweep. It is
/// deliberately not maintained by foreground transactions.
#[derive(Default)]
pub(crate) struct OnlineDedup {
    after: u64,
    candidates: BTreeMap<(u64, crate::types::StorageTier, bool, String), u64>,
    pair: Option<(u64, u64, u64, u64)>, // source, destination, size, next offset
}

/// Use policy-relative inactivity rather than a universal minimum age.
/// A cold demotion must also respect the last metadata change; promotion
/// can happen immediately when the configured policy calls for it.
fn online_tier_target(
    node: &NamespaceInode,
    policy: &crate::control::autopilot::TierPolicy,
    now: u64,
) -> crate::types::StorageTier {
    use crate::types::StorageTier;
    let target = policy.classify(
        false,
        node.size,
        node.boot_critical,
        now,
        node.atime_ns,
        node.mtime_ns,
    );
    if !node.boot_critical
        && target == StorageTier::Cold
        && node.storage_class != StorageTier::Cold
        && policy.policies.cold_after_seconds.is_some_and(|seconds| {
            now.saturating_sub(node.ctime_ns) < seconds.saturating_mul(1_000_000_000)
        })
    {
        return node.storage_class;
    }
    // Admission hysteresis uses the configured size threshold as its scale.
    // Existing hot files keep their place up to the specified upper bound.
    if !node.boot_critical
        && target == StorageTier::Hot
        && node.storage_class != StorageTier::Hot
        && policy
            .policies
            .hot_max_bytes
            .is_some_and(|max| node.size > max - max / 10)
    {
        node.storage_class
    } else {
        target
    }
}

#[derive(Default)]
pub(crate) struct OnlineTier {
    after: u64,
    current: Option<(u64, u64, u64, bool, crate::types::StorageTier)>, // inode, ctime, offset, skipped, target
}

pub struct ManagedFilesystem {
    inner: ManagedObjectGraph,
    leased: bool,
    block_size: u64,
}

impl ManagedFilesystem {
    /// Shared request budget for the write queue and compound transaction.
    pub(crate) const MAX_COMPOUND_WRITES: usize = 128;
    /// Shared payload budget for the write queue and compound transaction.
    pub(crate) const MAX_COMPOUND_WRITE_BYTES: usize = 32 * 1024 * 1024;

    pub fn initialize(tree: TypedMetadata, regions: Vec<DataRegion>) -> Result<Self> {
        Self::initialize_with_block_size(tree, regions, BLOCK_SIZE)
    }
    pub fn supports_block_size(size: u64) -> bool {
        valid_namespace_block_size(size)
    }
    pub fn block_size(&self) -> u64 {
        self.block_size
    }
    pub fn initialize_with_block_size(
        tree: TypedMetadata,
        regions: Vec<DataRegion>,
        block_size: u64,
    ) -> Result<Self> {
        if !valid_namespace_block_size(block_size) {
            return Err(invalid(
                "block size must be a power of two between 4 KiB and 1 MiB",
            ));
        }
        Ok(Self {
            inner: ManagedObjectGraph::initialize_inner(tree, regions, Some(block_size))?,
            leased: false,
            block_size,
        })
    }
    pub fn open(tree: TypedMetadata) -> Result<Self> {
        Self::open_mode(tree, false)
    }
    pub fn open_degraded(tree: TypedMetadata) -> Result<Self> {
        Self::open_mode(tree, true)
    }
    fn open_mode(tree: TypedMetadata, degraded: bool) -> Result<Self> {
        let inner = if degraded {
            ManagedObjectGraph::open_inner_mode(tree, true)?
        } else {
            ManagedObjectGraph::open_inner(tree)?
        };
        let tx = edit::Edit::new(&inner.graph.tree)?;
        let root = ns::inode(&tx, "live", 1)?;
        if root.kind != NamespaceKind::Directory || root.parent != 1 {
            return Err(corrupt("invalid root directory"));
        }
        let lifecycle: Lifecycle = required(&inner.graph.tree, lifecycle_key())?;
        let block_size = lifecycle
            .namespace_block_size
            .filter(|size| valid_namespace_block_size(*size))
            .ok_or_else(|| corrupt("missing or invalid namespace block size"))?;
        Ok(Self {
            inner,
            leased: false,
            block_size,
        })
    }
    /// Acquire all local image locks before reading or formatting any root.
    /// An alias (hard link or symlink) to a locked image also conflicts.
    pub fn format_exclusive_loop(
        devices: Vec<(String, PathBuf)>,
        pool: [u8; 16],
        arenas: Vec<super::super::super::Arena>,
        regions: Vec<DataRegion>,
    ) -> Result<Self> {
        let backend = Arc::new(FileBlockBackend::open_loop_exclusive(devices)?);
        let mut fs = Self::initialize(TypedMetadata::format(backend, pool, arenas)?, regions)?;
        fs.leased = true;
        fs.inner
            .graph
            .tree
            .set_point_cache_budget(128 * 1024 * 1024);
        Ok(fs)
    }
    pub fn open_exclusive_loop(
        devices: Vec<(String, PathBuf)>,
        pool: [u8; 16],
        arenas: Vec<super::super::super::Arena>,
    ) -> Result<Self> {
        let backend = Arc::new(FileBlockBackend::open_loop_exclusive(devices)?);
        let mut fs = Self::open(TypedMetadata::open(backend, pool, arenas)?)?;
        fs.leased = true;
        fs.inner
            .graph
            .tree
            .set_point_cache_budget(128 * 1024 * 1024);
        Ok(fs)
    }
    /// The caller supplies the complete configured arena set and acquires
    /// exclusive locks on every available image. Majority intersection
    /// prevents a second cooperating local writer on a disjoint subset.
    pub fn open_exclusive_loop_degraded(
        devices: Vec<(String, PathBuf)>,
        pool: [u8; 16],
        arenas: Vec<super::super::super::Arena>,
    ) -> Result<Self> {
        let backend = Arc::new(FileBlockBackend::open_loop_exclusive(devices)?);
        let mut fs = Self::open_degraded(TypedMetadata::open(backend, pool, arenas)?)?;
        fs.leased = true;
        fs.inner
            .graph
            .tree
            .set_point_cache_budget(128 * 1024 * 1024);
        Ok(fs)
    }
    pub(in crate::storage::raw) fn initialize_leased(
        tree: TypedMetadata,
        regions: Vec<DataRegion>,
        block_size: u64,
    ) -> Result<Self> {
        let mut fs = Self::initialize_with_block_size(tree, regions, block_size)?;
        fs.leased = true;
        fs.inner
            .graph
            .tree
            .set_point_cache_budget(128 * 1024 * 1024);
        Ok(fs)
    }
    pub(in crate::storage::raw) fn open_leased(
        tree: TypedMetadata,
        degraded: bool,
    ) -> Result<Self> {
        let mut fs = Self::open_mode(tree, degraded)?;
        fs.leased = true;
        fs.inner
            .graph
            .tree
            .set_point_cache_budget(128 * 1024 * 1024);
        Ok(fs)
    }
    pub(crate) fn fence_configuration(&mut self) {
        self.inner.graph.tree.fenced = true;
    }
    pub(crate) fn configuration_fenced(&self) -> bool {
        self.inner.graph.tree.fenced
    }
    pub(crate) fn metadata_replica_health(&self) -> super::super::super::ReplicaHealth {
        self.inner.graph.tree.replica_health()
    }
    /// Payload readback policy for this handle. The mount and offline
    /// repairs may choose different levels; offline handles default to full readback.
    pub fn set_write_verification(
        &mut self,
        verification: crate::storage::raw::paged_metadata::objects::WriteVerification,
    ) {
        self.inner.set_write_verification(verification);
    }
    pub fn write_verification(
        &self,
    ) -> crate::storage::raw::paged_metadata::objects::WriteVerification {
        self.inner.write_verification()
    }
    /// Attach the verified decoded-block cache. The mount path passes a bounded
    /// RAM + disposable L2 cache; offline handles leave it unset.
    pub fn set_block_cache(&mut self, cache: std::sync::Arc<crate::cache::BlockCache>) {
        self.inner.set_block_cache(cache);
    }
    pub fn clear_block_cache(&self) -> Result<()> {
        self.inner.clear_block_cache()
    }
    pub fn block_cache_stats(
        &self,
    ) -> Option<std::collections::BTreeMap<String, serde_json::Value>> {
        self.inner.block_cache_stats()
    }

    pub(crate) fn performance_metrics(
        &self,
    ) -> std::sync::Arc<crate::storage::raw::paged_metadata::PerformanceMetrics> {
        self.inner.metrics()
    }
    pub fn metadata_cache_info(&self) -> super::super::super::CacheInfo {
        self.inner.graph.tree.point_cache_info()
    }
    pub fn set_metadata_cache_budget(&mut self, bytes: usize) {
        self.inner.graph.tree.set_point_cache_budget(bytes);
    }
    pub fn has_exclusive_lease(&self) -> bool {
        self.leased
    }
    pub fn has_exclusive_loop_lease(&self) -> bool {
        self.leased
    }
    fn edit(&self) -> Result<edit::Edit<'_>> {
        Ok(edit::Edit::new(&self.inner.graph.tree)?
            .with_read_hints(&self.inner.graph.namespace_hints))
    }
    /// Physical capacity (not logical capacity under a selected RS layout).
    /// O(number of members) authenticated counter reads; no inode scan.
    pub fn active_key_epoch(&self) -> Result<Option<u64>> {
        self.inner.active_key_epoch()
    }
    pub fn registered_key_epochs(&self) -> Result<Vec<u64>> {
        self.inner.registered_key_epochs()
    }
    pub fn locked_key_epochs(&self) -> Result<Vec<u64>> {
        self.inner.locked_key_epochs()
    }
    pub fn add_key_epoch(&mut self, passphrase: &str) -> Result<u64> {
        self.inner.add_key_epoch(passphrase)
    }
    /// Register the first key epoch. Only an empty graph can take this path;
    /// use `convert_plaintext` for a pool that already holds objects.
    pub fn enable_encryption(&mut self, passphrase: &str) -> Result<u64> {
        self.inner.enable_encryption(passphrase)
    }
    /// Register a key epoch and rewrite every plaintext object into `layout`
    /// so a populated pool becomes encrypted. Resumable: an interrupted sweep
    /// keeps its durable cursor and a later call continues from it.
    pub fn convert_plaintext(
        &mut self,
        passphrase: &str,
        layout: ObjectLayout,
    ) -> Result<ConversionReport> {
        self.inner.convert_plaintext(passphrase, layout)
    }
    /// Resume the existing plaintext conversion epoch after reopening.
    pub fn resume_plaintext_conversion(
        &mut self,
        epoch: u64,
        layout: ObjectLayout,
    ) -> Result<ConversionReport> {
        self.inner.convert_with_layout(epoch, layout)
    }
    pub fn retire_key_epoch(&mut self, epoch: u64) -> Result<()> {
        self.inner.retire_key_epoch(epoch)
    }
    pub fn unlock_epoch(&mut self, epoch: u64, passphrase: &str) -> Result<()> {
        self.inner.unlock_epoch(epoch, passphrase)
    }
    pub fn start_evacuation(
        &mut self,
        disk: &str,
        layout: ObjectLayout,
    ) -> Result<EvacuationProgress> {
        self.flush_pending_metadata()?;
        self.inner.start_evacuation(disk, layout)
    }
    pub fn evacuation_progress(&self) -> Result<Option<EvacuationProgress>> {
        self.inner.evacuation_progress()
    }
    pub fn evacuation_step(&mut self, budget: usize) -> Result<EvacuationProgress> {
        self.flush_pending_metadata()?;
        self.inner.evacuation_step(budget)
    }
    pub fn cancel_scrub(&mut self) -> Result<()> {
        self.flush_pending_metadata()?;
        self.inner.cancel_scrub()
    }
    pub fn cancel_evacuation(&mut self) -> Result<()> {
        self.flush_pending_metadata()?;
        self.inner.cancel_evacuation()
    }
    pub fn start_rekey(&mut self, layout: ObjectLayout) -> Result<ScrubProgress> {
        self.flush_pending_metadata()?;
        self.inner.start_rekey(layout)
    }
    pub fn start_scrub(&mut self, repair: Option<ObjectLayout>) -> Result<ScrubProgress> {
        self.flush_pending_metadata()?;
        self.inner.start_scrub(repair)
    }
    pub(crate) fn start_scrub_original(&mut self) -> Result<ScrubProgress> {
        self.flush_pending_metadata()?;
        self.inner.start_scrub_original()
    }
    pub fn scrub_progress(&self) -> Result<Option<ScrubProgress>> {
        self.inner.scrub_progress()
    }
    pub(crate) fn object_high_water(&self) -> Result<u64> {
        self.inner.object_high_water()
    }
    pub(crate) fn verify_recent_page(
        &mut self,
        after: Option<u64>,
        end: u64,
        budget: usize,
    ) -> Result<ScrubPage> {
        self.flush_pending_metadata()?;
        self.inner.verify_recent_page(after, end, budget)
    }
    pub fn scrub_step(&mut self, budget: usize) -> Result<(ScrubProgress, ScrubPage)> {
        self.flush_pending_metadata()?;
        self.inner.scrub_step(budget)
    }
    pub(crate) fn scrub_step_with_limit(
        &mut self,
        budget: usize,
        max_damaged: Option<u64>,
    ) -> Result<(ScrubProgress, ScrubPage)> {
        self.flush_pending_metadata()?;
        self.inner.scrub_step_with_limit(budget, max_damaged)
    }
    pub fn scrub_page(
        &mut self,
        after: Option<u64>,
        budget: usize,
        repair: Option<&ObjectLayout>,
    ) -> Result<ScrubPage> {
        if repair.is_some() {
            self.flush_pending_metadata()?;
        }
        self.inner.scrub_page(after, budget, repair)
    }
    pub fn reencode_object(&mut self, id: u64, layout: &ObjectLayout) -> Result<()> {
        self.flush_pending_metadata()?;
        self.inner.reencode_object(id, layout)
    }
    pub fn objects_page(&self, after: Option<u64>, budget: usize) -> Result<(Vec<Object>, bool)> {
        self.inner.objects_page(after, budget)
    }
    pub fn repair_metadata_members(
        &mut self,
    ) -> Result<BTreeMap<String, std::result::Result<super::super::super::CommitIo, String>>> {
        self.inner.repair_metadata_members()
    }
    pub(in crate::storage::raw) fn data_regions(&self) -> Vec<DataRegion> {
        self.inner.regions.values().cloned().collect()
    }
    fn segment_reservation_key() -> TypedKey {
        key(LIFECYCLE, b"segment-reservation/v1")
    }
    pub(in crate::storage::raw) fn valid_pending_segment_reservation(
        &self,
        previous: &[DataRegion],
    ) -> Result<bool> {
        let pending: Option<(Vec<DataRegion>, Vec<DataRegion>)> =
            read(&self.inner.graph.tree, Self::segment_reservation_key())?;
        Ok(pending.is_some_and(|(old, new)| old == previous && new == self.data_regions()))
    }
    /// Exact physical intervals of a durable, not yet published extension.
    /// Recovery republishes these instead of re-deriving them from the tail.
    pub(in crate::storage::raw) fn pending_segment_intervals(
        &self,
        previous: &[DataRegion],
    ) -> Result<Option<Vec<(String, u64, u64)>>> {
        let pending: Option<(Vec<DataRegion>, Vec<DataRegion>)> =
            read(&self.inner.graph.tree, Self::segment_reservation_key())?;
        let Some((old, new)) =
            pending.filter(|(old, new)| old == previous && new == &self.data_regions())
        else {
            return Ok(None);
        };
        let mut intervals = Vec::with_capacity(new.len());
        for (short, full) in old.iter().zip(&new) {
            if short.disk_id != full.disk_id || !short.contains_region(full) {
                return Err(corrupt("invalid pending metadata extension"));
            }
            // The reserved range is the set difference `old \ new`. Exactly
            // one contiguous interval may be pending per member.
            let mut removed = Vec::new();
            for (start, end) in short.spans() {
                let mut cursor = start;
                for (a, b) in full.spans().filter(|(a, b)| *a < end && start < *b) {
                    if cursor < a {
                        removed.push((cursor, a));
                    }
                    cursor = cursor.max(b);
                }
                if cursor < end {
                    removed.push((cursor, end));
                }
            }
            let [(start, end)] = removed.as_slice() else {
                return Err(corrupt("pending extension is not one interval"));
            };
            if end <= start {
                return Err(corrupt("empty pending extension interval"));
            }
            intervals.push((full.disk_id.clone(), *start, end - start));
        }
        Ok(Some(intervals))
    }
    fn segment_reclaim_key() -> TypedKey {
        key(LIFECYCLE, b"segment-reclaim/v1")
    }
    pub(in crate::storage::raw) fn highest_referenced_pages(
        &self,
    ) -> Result<BTreeMap<String, u64>> {
        self.inner.graph.tree.highest_referenced_pages()
    }
    pub(in crate::storage::raw) fn prepare_segment_reclaim(
        &mut self,
        epoch: u64,
        new: &[DataRegion],
    ) -> Result<()> {
        if !self.leased || self.inner.degraded {
            return Err(invalid("reclaim requires a complete exclusive pool"));
        }
        let intent = MetadataReclaim {
            epoch,
            old: self.data_regions(),
            new: new.to_vec(),
        };
        intent.validate()?;
        let mut tx = self.edit()?;
        tx.put(Self::segment_reclaim_key(), &intent)?;
        let changes = tx.finish()?;
        self.inner.graph.tree.commit(&changes)?;
        self.sync()
    }
    pub(in crate::storage::raw) fn valid_pending_segment_reclaim(
        &self,
        epoch: u64,
        regions: &[DataRegion],
    ) -> Result<bool> {
        let pending: Option<MetadataReclaim> =
            read(&self.inner.graph.tree, Self::segment_reclaim_key())?;
        if let Some(p) = pending {
            p.validate()?;
            Ok(p.epoch == epoch && p.old == self.data_regions() && p.new == regions)
        } else {
            Ok(false)
        }
    }
    /// Call only after the shorter mapping is durably certified. Until
    /// this commit the released range is not visible to data allocation.
    pub(in crate::storage::raw) fn complete_segment_reclaim(
        &mut self,
        epoch: u64,
        regions: &[DataRegion],
    ) -> Result<()> {
        if !self.valid_pending_segment_reclaim(epoch, regions)? || self.inner.degraded {
            return Err(invalid("no certified complete reclaim intent"));
        }
        let old = self.data_regions();
        let mut tx = self.edit()?;
        for (a, b) in old.iter().zip(regions) {
            free::grow_region(&mut tx, a, b)?;
        }
        tx.remove(Self::segment_reclaim_key());
        tx.remove(Self::segment_reservation_key());
        let changes = tx.finish()?;
        self.inner.graph.tree.commit(&changes)?;
        self.inner.regions = regions
            .iter()
            .map(|r| (r.disk_id.clone(), r.clone()))
            .collect();
        self.sync()
    }
    #[cfg(test)]
    pub(in crate::storage::raw) fn reserve_segment_tail(
        &mut self,
        regions: &[DataRegion],
    ) -> Result<()> {
        if !self.leased || self.inner.degraded {
            return Err(invalid("segment reservation requires complete pool"));
        }
        let old = self.data_regions();
        if old == regions {
            return Ok(());
        }
        if old.len() != regions.len() {
            return Err(invalid("segment region count mismatch"));
        }
        let mut tx = self.edit()?;
        for (a, b) in old.iter().zip(regions) {
            if a.disk_id != b.disk_id
                || a.start != b.start
                || a.block_size != b.block_size
                || a.additional != b.additional
            {
                return Err(invalid("invalid segment region"));
            }
            free::shrink_tail(&mut tx, a, b.end)?;
        }
        tx.remove(Self::segment_reclaim_key());
        tx.put(Self::segment_reservation_key(), &(old, regions))?;
        let changes = tx.finish()?;
        self.inner.graph.tree.commit(&changes)?;
        self.inner.regions = regions
            .iter()
            .map(|r| (r.disk_id.clone(), r.clone()))
            .collect();
        Ok(())
    }
    /// Pick one aligned free interval per member for a metadata extension of
    /// `bytes`. Prefer the tail adjacent to the current data end so the usual
    /// case stays a simple downward truncation; otherwise take the largest
    /// free run fully below the data end and clip it to `bytes`. Returns
    /// `(start, length)` per member, all of exactly `bytes` unless a member
    /// cannot provide it.
    pub(in crate::storage::raw) fn plan_metadata_intervals(
        &self,
        bytes: u64,
    ) -> Result<BTreeMap<String, (u64, u64)>> {
        let mut planned = BTreeMap::new();
        let tails = self.minimum_free_data_tail()?;
        let runs = if tails < bytes {
            Some(self.largest_free_run_below(u64::MAX)?)
        } else {
            None
        };
        for region in self.inner.regions.values() {
            let top = region.data_end();
            let choice = match (&runs, tails >= bytes) {
                (_, true) => (top - bytes, bytes),
                (Some(runs), false) => {
                    let (offset, length) = runs[&region.disk_id];
                    (offset + length - bytes.min(length), bytes.min(length))
                }
                (None, false) => (0, 0),
            };
            planned.insert(region.disk_id.clone(), choice);
        }
        Ok(planned)
    }

    /// Reserve one aligned free interval per member and return the new
    /// geometry. Each member may reserve a different physical range, so this
    /// is what makes non-contiguous metadata growth possible.
    pub(in crate::storage::raw) fn reserve_metadata_intervals(
        &mut self,
        planned: &BTreeMap<String, (u64, u64)>,
    ) -> Result<Vec<DataRegion>> {
        if !self.leased || self.inner.degraded {
            return Err(invalid("metadata reserve requires complete pool"));
        }
        let mut tx = self.edit()?;
        let mut next = Vec::with_capacity(self.inner.regions.len());
        for region in self.inner.regions.values() {
            let (start, length) = planned
                .get(&region.disk_id)
                .copied()
                .ok_or_else(|| invalid("missing planned metadata interval"))?;
            if length == 0 {
                return Err(invalid("empty planned metadata interval"));
            }
            next.push(free::reserve_tail_interval(&mut tx, region, start, length)?);
        }
        next.sort_by(|a, b| a.disk_id.cmp(&b.disk_id));
        tx.put(
            Self::segment_reservation_key(),
            &(self.data_regions(), next.clone()),
        )?;
        tx.remove(Self::segment_reclaim_key());
        let changes = tx.finish()?;
        self.inner.graph.tree.commit(&changes)?;
        self.inner.regions = next
            .iter()
            .map(|r| (r.disk_id.clone(), r.clone()))
            .collect();
        Ok(next)
    }

    /// Apply a pure capacity reduction to the live data geometry. Slot
    /// replacement can need one more vote reservation on the next epoch's
    /// parity slot; that only removes free data ranges, so it does not need
    /// the disjoint metadata-bank staging used for add/remove reshape.
    pub(in crate::storage::raw) fn shorten_data_regions(
        &mut self,
        regions: &[DataRegion],
    ) -> Result<()> {
        if !self.leased || self.inner.degraded {
            return Err(invalid(
                "data geometry change requires a complete exclusive pool",
            ));
        }
        let old = self.data_regions();
        if old == regions {
            return Ok(());
        }
        if old.len() != regions.len() {
            return Err(invalid("data geometry member count mismatch"));
        }
        let mut tx = self.edit()?;
        for (before, after) in old.iter().zip(regions) {
            if before == after {
                continue;
            }
            if !after.contains_region(before) {
                return Err(invalid(
                    "slot replacement may only reserve free data capacity",
                ));
            }
            free::transition_region(&mut tx, before, after)?;
        }
        let changes = tx.finish()?;
        self.inner.graph.tree.commit(&changes)?;
        self.inner.regions = regions
            .iter()
            .map(|region| (region.disk_id.clone(), region.clone()))
            .collect();
        self.sync()
    }

    pub(in crate::storage::raw) fn stage_configuration(
        &mut self,
        arenas: Vec<super::super::super::Arena>,
        regions: &[DataRegion],
        union: Option<Arc<dyn StorageBackend>>,
    ) -> Result<Self> {
        self.stage_configuration_inner(arenas, regions, union, false)
    }
    pub(in crate::storage::raw) fn rebuild_missing_member(
        &self,
        disk: &str,
        destination: &dyn StorageBackend,
    ) -> Result<ReplacementReport> {
        self.inner.rebuild_missing_member(disk, destination)
    }
    pub(in crate::storage::raw) fn rebuild_replica_metadata(
        &self,
        target_disk: &str,
        target_arena: super::super::super::Arena,
        source_disk: Option<&str>,
        source_backend: &dyn StorageBackend,
        target_backend: &dyn StorageBackend,
    ) -> Result<super::super::super::CommitIo> {
        self.inner.graph.tree.rebuild_replica(
            target_disk,
            target_arena,
            source_disk,
            source_backend,
            target_backend,
        )
    }
    pub(in crate::storage::raw) fn copy_member_shards(
        &self,
        disk: &str,
        destination: &dyn StorageBackend,
    ) -> Result<ReplacementReport> {
        self.inner.copy_member_shards(disk, destination)
    }
    pub fn set_metadata_write_layout(&mut self, layout: &ObjectLayout) -> Result<()> {
        self.inner.set_metadata_write_layout(layout)
    }
    pub fn scrub_metadata(
        &mut self,
        repair_layout: Option<&ObjectLayout>,
        repair_original: bool,
    ) -> Result<super::super::super::block_tree::MetadataScrubReport> {
        self.flush_pending_metadata()?;
        self.inner.scrub_metadata(repair_layout, repair_original)
    }
    pub(in crate::storage::raw) fn rebuild_member_metadata_shards(
        &self,
        disk: &str,
        target_arena: super::super::super::Arena,
        destination: &dyn StorageBackend,
        copy_source: bool,
    ) -> Result<ReplacementReport> {
        self.inner
            .rebuild_member_metadata_shards(disk, target_arena, destination, copy_source)
    }
    pub fn live_metadata_block_layouts(&self) -> Result<BTreeSet<(u16, u16, Vec<String>)>> {
        self.inner.live_metadata_block_layouts()
    }
    pub(in crate::storage::raw) fn stage_block_tree_topology(
        &mut self,
        union_backend: &dyn StorageBackend,
        next_epoch: u64,
        next_arenas: &[super::super::super::Arena],
        add_regions: &[DataRegion],
        remove_regions: &[DataRegion],
        grow_regions: &[(DataRegion, DataRegion)],
    ) -> Result<super::super::super::block_tree::root::BlockRoot> {
        self.flush_pending_metadata()?;
        self.inner.stage_block_tree_topology(
            union_backend,
            next_epoch,
            next_arenas,
            add_regions,
            remove_regions,
            grow_regions,
        )
    }
    pub(in crate::storage::raw) fn activate_block_tree_topology(
        &mut self,
        new_backend: Arc<dyn StorageBackend>,
        next_epoch: u64,
        next_arenas: Vec<super::super::super::Arena>,
        next_regions: Vec<DataRegion>,
        next_root: super::super::super::block_tree::root::BlockRoot,
        next_layout: &ObjectLayout,
    ) -> Result<()> {
        self.inner.activate_block_tree_topology(
            new_backend,
            next_epoch,
            next_arenas,
            next_regions,
            next_root,
            next_layout,
        )
    }
    pub fn metadata_create_snapshot(
        &mut self,
        name: &str,
    ) -> Result<super::super::super::SnapshotInfo> {
        self.flush_pending_metadata()?;
        self.inner.graph.tree.create_snapshot(name)
    }
    pub fn metadata_delete_snapshot(&mut self, name: &str) -> Result<()> {
        self.flush_pending_metadata()?;
        self.inner.graph.tree.delete_snapshot(name).map(|_| ())
    }
    pub fn metadata_snapshot_info(
        &self,
        name: &str,
    ) -> Result<Option<super::super::super::SnapshotInfo>> {
        self.inner.graph.tree.snapshot_info(name)
    }
    pub(in crate::storage::raw) fn stage_replacement(
        &mut self,
        arenas: Vec<super::super::super::Arena>,
        regions: &[DataRegion],
        union: Arc<dyn StorageBackend>,
    ) -> Result<Self> {
        self.stage_configuration_inner(arenas, regions, Some(union), true)
    }
    pub(in crate::storage::raw) fn metadata_identity(&self) -> (u64, [u8; 32]) {
        (
            self.inner.graph.tree.txid(),
            self.inner.graph.tree.root_hash(),
        )
    }
    /// Membership and erasure-layout changes can invalidate a maintenance
    /// cursor's selected devices. Metadata-bank relocation alone cannot:
    /// it preserves object IDs, physical payload extents and cursor records.
    pub(in crate::storage::raw) fn check_layout_transition(&self) -> Result<()> {
        if self.scrub_progress()?.is_some_and(|p| !p.complete) {
            return Err(ArgosError::Conflict(
                "finish scrub/rekey before topology change".into(),
            ));
        }
        if self.evacuation_progress()?.is_some_and(|p| !p.complete) {
            return Err(ArgosError::Conflict(
                "finish evacuation before topology change".into(),
            ));
        }
        Ok(())
    }

    fn stage_configuration_inner(
        &mut self,
        arenas: Vec<super::super::super::Arena>,
        regions: &[DataRegion],
        union: Option<Arc<dyn StorageBackend>>,
        replacing: bool,
    ) -> Result<Self> {
        if !self.leased || self.inner.degraded != replacing {
            return Err(invalid("arena switch requires a complete exclusive pool"));
        }
        self.sync()?;
        self.audit()?;
        let topology = union.is_some();
        let next_ids = regions
            .iter()
            .map(|r| r.disk_id.as_str())
            .collect::<BTreeSet<_>>();
        if replacing || next_ids != self.inner.regions.keys().map(String::as_str).collect() {
            self.check_layout_transition()?;
        }
        let old_regions = self.inner.regions.clone();
        let adjust = |tx: &mut edit::Edit<'_>| -> Result<()> {
            for old in old_regions
                .values()
                .filter(|old| !next_ids.contains(old.disk_id.as_str()))
            {
                free::remove_region(tx, old)?;
            }
            for region in regions {
                if let Some(old) = old_regions.get(&region.disk_id) {
                    if old.start != region.start || old.block_size != region.block_size {
                        return Err(invalid("invalid reserve geometry"));
                    }
                    free::transition_region(tx, old, region)?;
                } else {
                    free::add_region(tx, region)?;
                }
            }
            if topology {
                if let Some(mut records) =
                    tx.get::<BTreeMap<String, MemberObservation>>(observations_key())?
                {
                    records.retain(|id, _| next_ids.contains(id.as_str()));
                    tx.put(observations_key(), &records)?;
                }
                tx.remove(Self::segment_reservation_key());
                tx.remove(Self::segment_reclaim_key());
            }
            if topology
                && tx
                    .get::<EvacuationProgress>(evacuation_key())?
                    .is_some_and(|p| !next_ids.contains(p.disk.as_str()))
            {
                tx.remove(evacuation_key());
            }
            Ok(())
        };
        // Prove all target data geometry and removed-member ownership before
        // any staging writes. All old roots and free indexes remain intact.
        for old in old_regions
            .values()
            .filter(|old| !next_ids.contains(old.disk_id.as_str()))
        {
            if !self
                .inner
                .graph
                .member_placements(&old.disk_id, None, 1)?
                .0
                .is_empty()
            {
                return Err(invalid("member still owns current or retired data"));
            }
        }
        let mut check = self.edit()?;
        adjust(&mut check)?;
        drop(check);
        let source = &mut self.inner.graph.tree;
        if let Some(union) = union {
            source.backend = union;
        }
        let backend = source.backend.clone();
        for arena in &arenas {
            let region = regions
                .iter()
                .find(|r| r.disk_id == arena.disk_id)
                .ok_or_else(|| invalid("missing staged data region"))?;
            if region.spans().any(|(start, end)| {
                start < arena.offset.saturating_add(arena.length) && arena.offset < end
            }) {
                return Err(invalid("staged metadata overlaps new data geometry"));
            }
            if source.members.iter().any(|m| {
                m.arena.disk_id == arena.disk_id
                    && arena.offset < m.arena.offset.saturating_add(m.arena.length)
                    && m.arena.offset < arena.offset.saturating_add(arena.length)
            }) {
                return Err(invalid("staging metadata overlaps active metadata"));
            }
        }
        for arena in &arenas {
            backend.write_at(&arena.disk_id, arena.offset, &[0; 4096 * 4])?;
            backend.flush_device(&arena.disk_id)?;
        }
        let mut target = TypedMetadata::format(backend, source.pool, arenas)?;
        target.transfer_from(source)?;
        target.confirm_all(target.configured_members)?;
        let mut tx = edit::Edit::new(&target)?;
        adjust(&mut tx)?;
        let changes = tx.finish()?;
        target.commit(&changes)?;
        target.confirm_all(target.configured_members)?;
        let mut next = Self::open_leased(target, false)?;
        next.inner.keys = std::mem::take(&mut self.inner.keys);
        next.audit()?;
        // Staging uses synchronous, uncached verification. Once certified,
        // carry the source handle's runtime policy into the new engine.
        // A mounted topology change must not silently turn every subsequent
        // small-file operation into a synchronous replicated commit. Never
        // copy cached records or pending edits across physical generations.
        next.set_metadata_cache_budget(self.inner.graph.tree.point_budget);
        next.set_write_verification(self.write_verification());
        next.set_deferred_metadata(self.deferred_metadata())?;
        next.set_runtime_metadata_cache(self.inner.graph.tree.runtime_cache);
        // Keep the mounted counters continuous across a staged topology
        // change. The new handle otherwise starts a fresh, empty metric set.
        next.inner.metrics = self.inner.metrics.clone();
        next.inner
            .graph
            .tree
            .set_metrics(next.inner.metrics.clone());
        Ok(next)
    }
    /// Stage the certified logical graph into a fresh EC arena whose physical
    /// shard banks are disjoint from the live one but whose logical arena
    /// identity overlaps it. Used by EC topology changes and arena growth.
    pub(in crate::storage::raw) fn stage_configuration_disjoint(
        &mut self,
        arenas: Vec<super::super::super::Arena>,
        regions: &[DataRegion],
        target_backend: Arc<dyn StorageBackend>,
    ) -> Result<Self> {
        if !self.leased || self.inner.degraded {
            return Err(invalid("arena switch requires a complete exclusive pool"));
        }
        self.sync()?;
        self.audit()?;
        let next_ids = regions
            .iter()
            .map(|r| r.disk_id.as_str())
            .collect::<BTreeSet<_>>();
        if next_ids != self.inner.regions.keys().map(String::as_str).collect() {
            self.check_layout_transition()?;
        }
        let old_regions = self.inner.regions.clone();
        let adjust = |tx: &mut edit::Edit<'_>| -> Result<()> {
            for old in old_regions
                .values()
                .filter(|old| !next_ids.contains(old.disk_id.as_str()))
            {
                free::remove_region(tx, old)?;
            }
            for region in regions {
                if let Some(old) = old_regions.get(&region.disk_id) {
                    if old.start != region.start || old.block_size != region.block_size {
                        return Err(invalid("invalid reserve geometry"));
                    }
                    free::transition_region(tx, old, region)?;
                } else {
                    free::add_region(tx, region)?;
                }
            }
            if let Some(mut records) =
                tx.get::<BTreeMap<String, MemberObservation>>(observations_key())?
            {
                records.retain(|id, _| next_ids.contains(id.as_str()));
                tx.put(observations_key(), &records)?;
            }
            tx.remove(Self::segment_reservation_key());
            tx.remove(Self::segment_reclaim_key());
            if tx
                .get::<EvacuationProgress>(evacuation_key())?
                .is_some_and(|p| !next_ids.contains(p.disk.as_str()))
            {
                tx.remove(evacuation_key());
            }
            Ok(())
        };
        for old in old_regions
            .values()
            .filter(|old| !next_ids.contains(old.disk_id.as_str()))
        {
            if !self
                .inner
                .graph
                .member_placements(&old.disk_id, None, 1)?
                .0
                .is_empty()
            {
                return Err(invalid("member still owns current or retired data"));
            }
        }
        let mut check = self.edit()?;
        adjust(&mut check)?;
        drop(check);
        let source = &mut self.inner.graph.tree;
        let pool = source.pool;
        for arena in &arenas {
            target_backend.write_at(&arena.disk_id, arena.offset, &[0; 4096 * 4])?;
            target_backend.flush_device(&arena.disk_id)?;
        }
        let mut target = TypedMetadata::format(target_backend, pool, arenas)?;
        target.transfer_from_disjoint(source)?;
        target.confirm_all(target.configured_members)?;
        let mut tx = edit::Edit::new(&target)?;
        adjust(&mut tx)?;
        let changes = tx.finish()?;
        target.commit(&changes)?;
        target.confirm_all(target.configured_members)?;
        let mut next = Self::open_leased(target, false)?;
        next.inner.keys = std::mem::take(&mut self.inner.keys);
        next.audit()?;
        next.set_metadata_cache_budget(self.inner.graph.tree.point_budget);
        next.set_write_verification(self.write_verification());
        next.set_deferred_metadata(self.deferred_metadata())?;
        next.set_runtime_metadata_cache(self.inner.graph.tree.runtime_cache);
        next.inner.metrics = self.inner.metrics.clone();
        next.inner
            .graph
            .tree
            .set_metrics(next.inner.metrics.clone());
        Ok(next)
    }
    /// Stage a configuration change over an already copied EC arena. The
    /// caller has copied the source logical blocks into a fresh target bank
    /// and verified that the logical arena length is unchanged, so only the
    /// data-region/vote geometry needs a new root.
    pub(in crate::storage::raw) fn stage_configuration_copied(
        &mut self,
        arenas: Vec<super::super::super::Arena>,
        regions: &[DataRegion],
        target_backend: Arc<dyn StorageBackend>,
    ) -> Result<Self> {
        if !self.leased || self.inner.degraded {
            return Err(invalid("arena switch requires a complete exclusive pool"));
        }
        self.sync()?;
        self.audit()?;
        let next_ids = regions
            .iter()
            .map(|r| r.disk_id.as_str())
            .collect::<BTreeSet<_>>();
        if next_ids != self.inner.regions.keys().map(String::as_str).collect() {
            self.check_layout_transition()?;
        }
        let old_regions = self.inner.regions.clone();
        let adjust = |tx: &mut edit::Edit<'_>| -> Result<()> {
            for old in old_regions
                .values()
                .filter(|old| !next_ids.contains(old.disk_id.as_str()))
            {
                free::remove_region(tx, old)?;
            }
            for region in regions {
                if let Some(old) = old_regions.get(&region.disk_id) {
                    if old.start != region.start || old.block_size != region.block_size {
                        return Err(invalid("invalid reserve geometry"));
                    }
                    free::transition_region(tx, old, region)?;
                } else {
                    free::add_region(tx, region)?;
                }
            }
            if let Some(mut records) =
                tx.get::<BTreeMap<String, MemberObservation>>(observations_key())?
            {
                records.retain(|id, _| next_ids.contains(id.as_str()));
                tx.put(observations_key(), &records)?;
            }
            tx.remove(Self::segment_reservation_key());
            tx.remove(Self::segment_reclaim_key());
            if tx
                .get::<EvacuationProgress>(evacuation_key())?
                .is_some_and(|p| !next_ids.contains(p.disk.as_str()))
            {
                tx.remove(evacuation_key());
            }
            Ok(())
        };
        for old in old_regions
            .values()
            .filter(|old| !next_ids.contains(old.disk_id.as_str()))
        {
            if !self
                .inner
                .graph
                .member_placements(&old.disk_id, None, 1)?
                .0
                .is_empty()
            {
                return Err(invalid("member still owns current or retired data"));
            }
        }
        let mut check = self.edit()?;
        adjust(&mut check)?;
        drop(check);
        let source = &mut self.inner.graph.tree;
        let pool = source.pool;
        let mut target = TypedMetadata::open(target_backend, pool, arenas)?;
        target.confirm_all(target.configured_members)?;
        let mut tx = edit::Edit::new(&target)?;
        adjust(&mut tx)?;
        let changes = tx.finish()?;
        target.commit(&changes)?;
        target.confirm_all(target.configured_members)?;
        let mut next = Self::open_leased(target, false)?;
        next.inner.keys = std::mem::take(&mut self.inner.keys);
        next.audit()?;
        next.set_metadata_cache_budget(self.inner.graph.tree.point_budget);
        next.set_write_verification(self.write_verification());
        next.set_deferred_metadata(self.deferred_metadata())?;
        next.set_runtime_metadata_cache(self.inner.graph.tree.runtime_cache);
        next.inner.metrics = self.inner.metrics.clone();
        next.inner
            .graph
            .tree
            .set_metrics(next.inner.metrics.clone());
        Ok(next)
    }
    pub(in crate::storage::raw) fn replace_claimed_backend(
        &mut self,
        backend: Arc<dyn StorageBackend>,
    ) {
        self.inner.graph.tree.backend = backend;
    }
    pub(in crate::storage::raw) fn metadata_backend(&self) -> Arc<dyn StorageBackend> {
        self.inner.graph.tree.backend.clone()
    }
    pub(in crate::storage::raw) fn set_available_members(&mut self, members: BTreeSet<String>) {
        self.inner.available_members = members;
    }

    pub fn minimum_backed_free_pages(&self) -> Result<Option<u64>> {
        self.inner.graph.tree.minimum_backed_free_pages()
    }
    pub(in crate::storage::raw) fn minimum_growth_free_pages(&self) -> Result<Option<u64>> {
        self.inner.graph.tree.minimum_growth_free_pages()
    }
    pub(in crate::storage::raw) fn minimum_free_data_tail(&self) -> Result<u64> {
        let tx = self.edit()?;
        let mut min = u64::MAX;
        for region in self.inner.regions.values() {
            let tail = free::free_tail(&tx, region)?;
            // Keep at least one data page in each member.
            min = min
                .min(tail)
                .min(region.end - region.start - region.block_size);
        }
        Ok(min)
    }

    /// Largest free data interval on each member that ends at or below
    /// `limit`, with its exact start. Non-contiguous metadata growth uses
    /// this instead of only accepting the tail adjacent to the data end.
    pub(in crate::storage::raw) fn largest_free_run_below(
        &self,
        limit: u64,
    ) -> Result<BTreeMap<String, (u64, u64)>> {
        let tx = self.edit()?;
        self.inner
            .regions
            .values()
            .map(|region| {
                Ok((
                    region.disk_id.clone(),
                    free::largest_run_below(&tx, region, limit)?,
                ))
            })
            .collect()
    }
    pub(crate) fn member_observations(&self) -> Result<BTreeMap<String, MemberObservation>> {
        let records: BTreeMap<String, MemberObservation> =
            read(&self.inner.graph.tree, observations_key())?.unwrap_or_default();
        for (id, record) in &records {
            if !self.inner.regions.contains_key(id) {
                return Err(corrupt("observation for unknown member"));
            }
            record.validate()?;
        }
        Ok(records)
    }
    pub(crate) fn set_member_observation(
        &mut self,
        id: &str,
        record: MemberObservation,
    ) -> Result<()> {
        self.set_member_observations(BTreeMap::from([(id.to_owned(), record)]))
    }

    pub(crate) fn set_member_observations(
        &mut self,
        updates: BTreeMap<String, MemberObservation>,
    ) -> Result<()> {
        if updates.is_empty() {
            return Ok(());
        }
        let mut records = self.member_observations()?;
        for (id, record) in updates {
            if !self.inner.regions.contains_key(&id) {
                return Err(invalid("unknown observed member"));
            }
            record.validate()?;
            records.insert(id, record);
        }
        let mut tx = self.edit()?;
        tx.put(observations_key(), &records)?;
        let changes = tx.finish()?;
        self.inner.graph.tree.commit(&changes)?;
        self.sync()
    }
    pub fn compression_policy(&self) -> Result<(crate::types::Compression, i32)> {
        Ok(read(
            &self.inner.graph.tree,
            key(LIFECYCLE, b"compression-policy"),
        )?
        .unwrap_or((crate::types::Compression::Lz4, 3)))
    }
    pub fn set_compression_policy(
        &mut self,
        codec: crate::types::Compression,
        level: i32,
    ) -> Result<()> {
        if !(-7..=22).contains(&level) {
            return Err(invalid("compression level out of range"));
        }
        let mut tx = self.edit()?;
        tx.put(key(LIFECYCLE, b"compression-policy"), &(codec, level))?;
        let changes = tx.finish()?;
        self.inner.graph.tree.commit(&changes)?;
        Ok(())
    }
    pub fn capacity_usage(&self) -> Result<Vec<DataUsage>> {
        self.inner.capacity_usage()
    }
    pub fn view_writable(&self, view: &str) -> Result<bool> {
        Ok(self.edit()?.view(view)?.writable)
    }
    /// Sync must confirm the certified recovery base as well as flush device
    /// caches. Do not report success if a required member or root has failed
    /// since the last data transaction.
    pub fn sync(&mut self) -> Result<()> {
        self.flush_pending_metadata()?;
        self.finish_committed()?;
        // Deferred payload writes are deliberately left unflushed until a
        // barrier, and the commit above flushes only the metadata arena. This
        // is therefore the one flush that guarantees the payload bytes of the
        // generation the commit just certified; it cannot be skipped or folded
        // into an earlier stage without making fsync weaker than it claims.
        self.inner.graph.tree.backend.flush_all()
    }
    /// Certified digest preference for new metadata pages and objects. Drain
    /// the foreground overlay before certifying the new feature root.
    pub fn set_digest_algorithm(&mut self, algorithm: &str) -> Result<()> {
        self.sync()?;
        self.inner.graph.tree.set_digest_algorithm(algorithm)
    }

    /// The on-disk mount policy affects writable FUSE mounts, not explicit
    /// offline transactions, which remain synchronous.
    pub fn strict_durability(&self) -> Result<bool> {
        Ok(self.edit()?.state.strict_durability)
    }
    pub fn set_strict_durability(&mut self, strict: bool) -> Result<()> {
        self.flush_pending_metadata()?;
        let mut edit = self.edit()?;
        if edit.state.strict_durability == strict {
            return Ok(());
        }
        edit.state.strict_durability = strict;
        let changes = edit.finish()?;
        self.inner.graph.tree.commit(&changes)?;
        Ok(())
    }
    pub(crate) fn set_deferred_metadata(&mut self, enabled: bool) -> Result<()> {
        self.inner.graph.tree.set_deferred(enabled)
    }
    pub(crate) fn set_runtime_metadata_cache(&mut self, enabled: bool) {
        self.inner.graph.tree.set_runtime_cache(enabled);
    }
    pub(crate) fn deferred_metadata(&self) -> bool {
        self.inner.graph.tree.deferred()
    }
    pub(crate) fn has_pending_metadata(&self) -> bool {
        self.inner.graph.tree.has_pending()
    }
    pub(crate) fn flush_pending_metadata(&mut self) -> Result<()> {
        let start = Instant::now();
        let result = self.inner.graph.tree.flush_pending();
        self.inner
            .metrics
            .observe(CommitPhase::DeferredDrain, start.elapsed());
        result
    }
    pub(crate) fn visible_revision(&self) -> u64 {
        self.inner.graph.tree.visible_revision()
    }
    /// FUSE FLUSH follows completed writes. Payloads and roots were already
    /// flushed before acknowledgment; only replica certification may remain.
    pub(crate) fn finish_committed(&mut self) -> Result<()> {
        self.inner.ensure_data_barrier()
    }
    /// Bounded maintenance after foreground transactions. Rotate only
    /// when retirement records exist, so idle mounts do not write roots.
    pub fn maintenance_step(&mut self) -> Result<usize> {
        self.flush_pending_metadata()?;
        let tree = &self.inner.graph.tree;
        let pending = tree.scan(&prefix_window(key(RETIRE, b""), 1))?;
        if pending.records.is_empty() {
            return Ok(0);
        }
        let collected = self.inner.collect_retired_batch()?;
        if collected != 0 {
            // Ordinary foreground commits already advanced the recovery
            // root. A further header-only rotation would be redundant.
            return Ok(collected);
        }
        self.rotate()?;
        self.inner.collect_retired_batch()
    }
    /// Logical authenticated identity, independent of physical replica pages.
    pub fn root_hash(&self) -> [u8; 32] {
        self.inner.graph.tree.root_hash()
    }
    pub fn txid(&self) -> u64 {
        self.inner.txid()
    }
    pub fn stat(&self, view: &str, ino: u64) -> Result<NamespaceInode> {
        let mut node = ns::inode(&self.edit()?, view, ino)?;
        if node.kind == NamespaceKind::File {
            node.allocated_sectors = self.inner.graph.allocated_sectors(view, ino)?;
        }
        Ok(node)
    }
    pub fn seek_data_or_hole(&self, view: &str, ino: u64, offset: u64, whence: i32) -> Result<u64> {
        let node = ns::inode(&self.edit()?, view, ino)?;
        if node.kind != NamespaceKind::File {
            return Err(ArgosError::IsDirectory(ino.to_string()));
        }
        if whence != libc::SEEK_DATA && whence != libc::SEEK_HOLE {
            return Err(invalid("unsupported seek mode"));
        }
        if offset >= node.size {
            return Err(ArgosError::NoData("seek at or beyond EOF".into()));
        }
        let hole = whence == libc::SEEK_HOLE;
        let next = self.inner.graph.seek_mapping(view, ino, offset, hole)?;
        if hole {
            return Ok(next.unwrap_or(offset).min(node.size));
        }
        next.filter(|n| *n < node.size)
            .ok_or_else(|| ArgosError::NoData("no data before EOF".into()))
    }
    /// Resolve a byte-oriented path within a named view. Relative symlinks
    /// are interpreted from their containing directory, and absolute links
    /// never escape the selected filesystem view.
    pub fn resolve_path(&self, view: &str, path: &[u8], follow_final: bool) -> Result<u64> {
        use std::collections::VecDeque;
        if path.is_empty() || path.contains(&0) || path.len() > 4096 {
            return Err(invalid("invalid namespace path"));
        }
        let components = |p: &[u8]| -> VecDeque<Vec<u8>> {
            let mut parts = p
                .split(|&b| b == b'/')
                .filter(|part| !part.is_empty())
                .map(<[u8]>::to_vec)
                .collect::<VecDeque<_>>();
            if p.ends_with(b"/") {
                parts.push_back(b".".to_vec());
            }
            parts
        };
        let mut pending = components(path);
        let mut dir = 1;
        let mut links = 0;
        while let Some(part) = pending.pop_front() {
            let node = self.stat(view, dir)?;
            if node.kind != NamespaceKind::Directory {
                return Err(ArgosError::NotDirectory(dir.to_string()));
            }
            match part.as_slice() {
                b"." => continue,
                b".." => {
                    dir = node.parent;
                    continue;
                }
                _ => {}
            }
            let child = self
                .lookup(view, dir, &part)?
                .ok_or_else(|| ArgosError::NotFound(String::from_utf8_lossy(&part).into_owned()))?;
            let n = self.stat(view, child)?;
            if n.kind == NamespaceKind::Symlink && (follow_final || !pending.is_empty()) {
                links += 1;
                if links > 40 {
                    return Err(std::io::Error::from_raw_os_error(libc::ELOOP).into());
                }
                let target = n
                    .symlink
                    .ok_or_else(|| corrupt("missing symbolic-link target"))?;
                if target.starts_with(b"/") {
                    dir = 1;
                }
                let mut head = components(&target);
                head.append(&mut pending);
                if head.iter().map(|part| part.len() + 1).sum::<usize>() > 4096 {
                    return Err(ArgosError::NameTooLong("expanded path".into()));
                }
                pending = head;
            } else {
                dir = child;
            }
        }
        Ok(dir)
    }
    /// Resolve the containing directory without following the final name.
    pub fn resolve_parent<'a>(&self, view: &str, path: &'a [u8]) -> Result<(u64, &'a [u8])> {
        if path.is_empty() || path.len() > 4096 || path.contains(&0) {
            return Err(invalid("invalid namespace path"));
        }
        let (parent, name) = match path.iter().rposition(|&b| b == b'/') {
            Some(i) => (&path[..i], &path[i + 1..]),
            None => (b".".as_slice(), path),
        };
        ns::validate_name(name)?;
        let id = self.resolve_path(view, if parent.is_empty() { b"/" } else { parent }, true)?;
        if self.stat(view, id)?.kind != NamespaceKind::Directory {
            return Err(ArgosError::NotDirectory(id.to_string()));
        }
        Ok((id, name))
    }

    pub fn lookup(&self, view: &str, parent: u64, name: &[u8]) -> Result<Option<u64>> {
        ns::child(&self.edit()?, view, parent, name)
    }
    pub fn readdir(
        &self,
        view: &str,
        parent: u64,
        after: Option<&[u8]>,
        limit: usize,
    ) -> Result<DirectoryPage> {
        let tx = self.edit()?;
        if ns::inode(&tx, view, parent)?.kind != NamespaceKind::Directory {
            return Err(ArgosError::NotDirectory(parent.to_string()));
        }
        tx.ns_page(view, parent, after, limit)
    }
    /// Stable ordinal pagination on an immutable view (FUSE directory
    /// offsets), without a full directory cache or prefix scan.
    pub fn readdir_at(
        &self,
        view: &str,
        parent: u64,
        offset: u64,
        limit: usize,
    ) -> Result<DirectoryPage> {
        let tx = self.edit()?;
        if ns::inode(&tx, view, parent)?.kind != NamespaceKind::Directory {
            return Err(ArgosError::NotDirectory(parent.to_string()));
        }
        tx.ns_page_at(view, parent, offset, limit)
    }

    #[allow(clippy::too_many_arguments)] // POSIX creation parameters
    pub fn create(
        &mut self,
        view: &str,
        parent: u64,
        name: &[u8],
        kind: NamespaceKind,
        mode: u32,
        uid: u32,
        gid: u32,
    ) -> Result<u64> {
        if kind == NamespaceKind::Symlink {
            return Err(invalid("use symlink creation API"));
        }
        self.create_with_umask(view, parent, name, kind, mode, 0, uid, gid)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn create_with_umask(
        &mut self,
        view: &str,
        parent: u64,
        name: &[u8],
        kind: NamespaceKind,
        mode: u32,
        umask: u32,
        uid: u32,
        gid: u32,
    ) -> Result<u64> {
        if kind == NamespaceKind::Symlink || kind.is_special() {
            return Err(invalid("use typed creation API"));
        }
        if kind == NamespaceKind::File {
            return self
                .create_files(
                    view,
                    &[FileCreate {
                        parent,
                        name,
                        mode,
                        umask,
                        uid,
                        gid,
                    }],
                )
                .map(|ids| ids[0]);
        }
        self.create_node(view, parent, name, kind, mode, umask, (uid, gid), None, 0)
    }
    #[allow(clippy::too_many_arguments)]
    pub fn mknod(
        &mut self,
        view: &str,
        parent: u64,
        name: &[u8],
        mode: u32,
        umask: u32,
        rdev: u32,
        uid: u32,
        gid: u32,
    ) -> Result<u64> {
        let kind = NamespaceKind::from_special_mode(mode)?;
        if !kind.is_device() && rdev != 0 {
            return Err(invalid("non-device special inode cannot have rdev"));
        }
        self.create_node(
            view,
            parent,
            name,
            kind,
            mode,
            umask,
            (uid, gid),
            None,
            rdev,
        )
    }

    pub fn symlink(
        &mut self,
        view: &str,
        parent: u64,
        name: &[u8],
        target: &[u8],
        uid: u32,
        gid: u32,
    ) -> Result<u64> {
        if target.is_empty() || target.len() > 4096 || target.contains(&0) {
            return Err(invalid("invalid symlink target"));
        }
        self.create_node(
            view,
            parent,
            name,
            NamespaceKind::Symlink,
            0o777,
            0,
            (uid, gid),
            Some(target.to_vec()),
            0,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn create_node(
        &mut self,
        view: &str,
        parent: u64,
        name: &[u8],
        kind: NamespaceKind,
        mode: u32,
        umask: u32,
        owner: (u32, u32),
        target: Option<Vec<u8>>,
        rdev: u32,
    ) -> Result<u64> {
        let mut tx = self.edit()?;
        let id = Self::stage_create_node(
            &mut tx, view, parent, name, kind, mode, umask, owner, target, rdev,
        )?;
        let changes = tx.finish_foreground()?;
        self.inner.graph.tree.commit_foreground_edit(changes)?;
        Ok(id)
    }
    /// Atomic batch of regular empty files under a single parent. Uses
    /// ordinary inode, ACL, quota and directory-entry validation.
    pub fn create_empty_files(
        &mut self,
        view: &str,
        parent: u64,
        names: &[Vec<u8>],
        mode: u32,
        uid: u32,
        gid: u32,
    ) -> Result<Vec<u64>> {
        self.create_empty_files_with_umask(view, parent, names, mode, 0, uid, gid)
    }
    #[allow(clippy::too_many_arguments)]
    pub fn create_empty_files_with_umask(
        &mut self,
        view: &str,
        parent: u64,
        names: &[Vec<u8>],
        mode: u32,
        umask: u32,
        uid: u32,
        gid: u32,
    ) -> Result<Vec<u64>> {
        let requests = names
            .iter()
            .map(|name| FileCreate {
                parent,
                name,
                mode,
                umask,
                uid,
                gid,
            })
            .collect::<Vec<_>>();
        self.create_files(view, &requests)
    }
    /// Create independent regular files in one authenticated namespace
    /// update, preserving each request's own permissions and quota roots.
    pub fn create_files(&mut self, view: &str, requests: &[FileCreate<'_>]) -> Result<Vec<u64>> {
        self.create_file_inodes(view, requests)
            .map(|nodes| nodes.into_iter().map(|n| n.id).collect())
    }

    /// Return the exact newly committed inode attributes, without another
    /// tree traversal. New empty files have no object mappings.
    pub(crate) fn create_file_inodes(
        &mut self,
        view: &str,
        requests: &[FileCreate<'_>],
    ) -> Result<Vec<NamespaceInode>> {
        if requests.is_empty() || requests.len() > 128 {
            return Err(invalid("empty file batch must contain 1..128 names"));
        }
        let mut tx = self.edit()?;
        let mut parents = BTreeMap::new();
        let now = ns::now_ns();
        let mut updates = BTreeMap::new();
        let mut inodes = Vec::with_capacity(requests.len());
        for &FileCreate {
            parent,
            name,
            mode,
            umask,
            uid,
            gid,
        } in requests
        {
            let (directory, quotas) = match parents.entry(parent) {
                std::collections::btree_map::Entry::Occupied(e) => e.into_mut(),
                std::collections::btree_map::Entry::Vacant(e) => {
                    let directory = ns::inode(&tx, view, parent)?;
                    if directory.kind != NamespaceKind::Directory || directory.links == 0 {
                        return Err(ArgosError::NotDirectory(parent.to_string()));
                    }
                    let quotas = ns::quota::ancestors(&tx, view, parent)?;
                    e.insert((directory, quotas))
                }
            };
            let (mode, access, default) =
                ns::inherited_acl(directory, NamespaceKind::File, mode, umask);
            let gid = if directory.mode & 0o2000 != 0 {
                directory.gid
            } else {
                gid
            };
            let entry = ns::NsKey::Entry(parent, name.to_vec());
            ns::validate_name(name)?;
            if updates.contains_key(&entry) {
                return Err(ArgosError::AlreadyExists("directory entry".into()));
            }
            let id = tx.id()?;
            let inode = NamespaceInode {
                id,
                kind: NamespaceKind::File,
                mode,
                uid,
                gid,
                size: 0,
                allocated_sectors: 0,
                links: 1,
                parent,
                subdirs: 0,
                atime_ns: now,
                mtime_ns: now,
                ctime_ns: now,
                symlink: None,
                xattrs: BTreeMap::new(),
                rdev: 0,
                quota_limit: None,
                quota_used: 0,
                posix_acl_access: access.clone(),
                posix_acl_default: default.clone(),
                nfs4_acl: directory
                    .nfs4_acl
                    .as_ref()
                    .and_then(|acl| crate::acl::nfs4::inherited(acl, false)),
                boot_critical: false,
                storage_class: crate::types::StorageTier::Warm,
            };
            inodes.push(inode.clone());
            updates.insert(ns::NsKey::Inode(id), ns::NsValue::Inode(Box::new(inode)));
            updates.insert(entry, ns::NsValue::Entry(id));
            for &root in quotas.iter() {
                // Empty files are charged zero bytes but already have
                // one reachable link in every ancestor quota.
                updates.insert(
                    ns::NsKey::QuotaMember(id, root),
                    ns::NsValue::QuotaMember(1),
                );
            }
        }
        for (parent, (mut directory, _)) in parents {
            directory.mtime_ns = now;
            directory.ctime_ns = now;
            updates.insert(
                ns::NsKey::Inode(parent),
                ns::NsValue::Inode(Box::new(directory)),
            );
        }
        if tx.tree.deferred()
            && !updates
                .keys()
                .any(|key| matches!(key, ns::NsKey::QuotaMember(..)))
        {
            tx.stage_file_creates(view, updates)?;
        } else {
            tx.ns_insert_batch(view, updates)?;
        }
        let changes = tx.finish_foreground()?;
        self.inner.graph.tree.commit_foreground_edit(changes)?;
        Ok(inodes)
    }
    #[allow(clippy::too_many_arguments)]
    fn stage_create_node(
        tx: &mut edit::Edit<'_>,
        view: &str,
        parent: u64,
        name: &[u8],
        kind: NamespaceKind,
        mode: u32,
        umask: u32,
        owner: (u32, u32),
        target: Option<Vec<u8>>,
        rdev: u32,
    ) -> Result<u64> {
        if ns::child(tx, view, parent, name)?.is_some() {
            return Err(ArgosError::AlreadyExists("directory entry".into()));
        }
        let parent_node = ns::inode(tx, view, parent)?;
        let (mut mode, posix_acl_access, posix_acl_default) =
            ns::inherited_acl(&parent_node, kind, mode, umask);
        let owner = if parent_node.mode & 0o2000 != 0 {
            if kind == NamespaceKind::Directory {
                mode |= 0o2000;
            }
            (owner.0, parent_node.gid)
        } else {
            owner
        };
        let id = tx.id()?;
        let now = ns::now_ns();
        ns::set_inode(
            tx,
            view,
            NamespaceInode {
                id,
                kind,
                mode,
                uid: owner.0,
                gid: owner.1,
                size: target.as_ref().map_or(0, |v| v.len() as u64),
                allocated_sectors: 0,
                links: 1,
                parent,
                subdirs: 0,
                atime_ns: now,
                mtime_ns: now,
                ctime_ns: now,
                symlink: target,
                xattrs: BTreeMap::new(),
                rdev,
                quota_limit: None,
                quota_used: 0,
                posix_acl_access,
                posix_acl_default,
                nfs4_acl: parent_node.nfs4_acl.as_ref().and_then(|acl| {
                    crate::acl::nfs4::inherited(acl, kind == NamespaceKind::Directory)
                }),
                boot_critical: false,
                storage_class: crate::types::StorageTier::Warm,
            },
        )?;
        ns::quota::edge_change(tx, view, parent, id, true)?;
        ns::set_child(tx, view, parent, name, Some(id))?;
        Self::touch_dir(
            tx,
            view,
            parent,
            if kind == NamespaceKind::Directory {
                1
            } else {
                0
            },
        )?;
        Ok(id)
    }
    fn touch_dir(tx: &mut edit::Edit<'_>, view: &str, id: u64, delta: i64) -> Result<()> {
        let mut node = ns::inode(tx, view, id)?;
        if node.kind != NamespaceKind::Directory || node.links == 0 {
            return Err(invalid("parent is not linked directory"));
        }
        node.subdirs = node
            .subdirs
            .checked_add_signed(delta)
            .ok_or_else(|| corrupt("subdirectory count overflow"))?;
        node.mtime_ns = ns::now_ns();
        node.ctime_ns = node.mtime_ns;
        ns::set_inode(tx, view, node)
    }
    pub fn readlink(&self, view: &str, id: u64) -> Result<Vec<u8>> {
        self.stat(view, id)?
            .symlink
            .ok_or_else(|| invalid("inode is not symlink"))
    }
    pub fn getxattr(&self, view: &str, id: u64, name: &str) -> Result<Vec<u8>> {
        let mut inode = self.stat(view, id)?;
        if name == crate::acl::NFS4_ACL_XATTR {
            return inode
                .nfs4_acl
                .as_ref()
                .map(serde_json::to_vec)
                .transpose()?
                .ok_or_else(|| ArgosError::NoData(name.into()));
        }
        match name {
            crate::acl::POSIX_ACL_ACCESS_XATTR => inode
                .posix_acl_access
                .as_ref()
                .map(crate::acl::posix_acl_to_xattr),
            crate::acl::POSIX_ACL_DEFAULT_XATTR => inode
                .posix_acl_default
                .as_ref()
                .map(crate::acl::posix_acl_to_xattr),
            _ => inode.xattrs.remove(name),
        }
        .ok_or_else(|| ArgosError::NoData(name.into()))
    }
    pub fn listxattr(&self, view: &str, id: u64) -> Result<Vec<String>> {
        let inode = self.stat(view, id)?;
        let mut names = Vec::new();
        if inode.posix_acl_access.is_some() {
            names.push(crate::acl::POSIX_ACL_ACCESS_XATTR.into());
        }
        if inode.posix_acl_default.is_some() {
            names.push(crate::acl::POSIX_ACL_DEFAULT_XATTR.into());
        }
        if inode.nfs4_acl.is_some() {
            names.push(crate::acl::NFS4_ACL_XATTR.into());
        }
        names.extend(inode.xattrs.into_keys());
        Ok(names)
    }
    pub fn setxattr(&mut self, view: &str, id: u64, name: &str, value: &[u8]) -> Result<()> {
        let mut tx = self.edit()?;
        let mut inode = ns::inode(&tx, view, id)?;
        match name {
            crate::acl::NFS4_ACL_XATTR => {
                let acl = serde_json::from_slice(value)?;
                crate::acl::nfs4::validate(&acl, inode.kind == NamespaceKind::Directory)?;
                inode.nfs4_acl = Some(acl);
            }
            crate::acl::POSIX_ACL_ACCESS_XATTR | crate::acl::POSIX_ACL_DEFAULT_XATTR => {
                if inode.kind == NamespaceKind::Symlink
                    || name == crate::acl::POSIX_ACL_DEFAULT_XATTR
                        && inode.kind != NamespaceKind::Directory
                {
                    return Err(invalid("ACL not valid for inode kind"));
                }
                let acl = if crate::acl::is_empty_posix_acl_xattr(value) {
                    None
                } else {
                    let acl = crate::acl::parse_posix_acl_xattr(value)?;
                    if acl.entries.len() > 128 {
                        return Err(invalid("ACL entry budget exceeded"));
                    }
                    Some(acl)
                };
                if name == crate::acl::POSIX_ACL_ACCESS_XATTR {
                    if let Some(acl) = &acl {
                        inode.mode = crate::acl::mode_from_access_acl(acl, inode.mode);
                    }
                    inode.posix_acl_access = acl;
                } else {
                    inode.posix_acl_default = acl;
                }
            }
            _ => {
                if !ns::valid_xattr(name)
                    || value.len() > 4096
                    || name == ns::SECURITY_CAPABILITY
                        && (inode.kind != NamespaceKind::File || !ns::valid_capability(value))
                {
                    return Err(invalid("unsupported or oversized user xattr"));
                }
                inode.xattrs.insert(name.into(), value.to_vec());
                if inode.xattrs.len() > 32
                    || inode
                        .xattrs
                        .iter()
                        .map(|(k, v)| k.len() + v.len())
                        .sum::<usize>()
                        > 16384
                {
                    return Err(invalid("inode xattr budget exceeded"));
                }
            }
        }
        inode.ctime_ns = ns::now_ns();
        ns::set_inode(&mut tx, view, inode)?;
        let changes = tx.finish_foreground()?;
        self.inner.graph.tree.commit_foreground_edit(changes)?;
        Ok(())
    }
    pub fn removexattr(&mut self, view: &str, id: u64, name: &str) -> Result<()> {
        let mut tx = self.edit()?;
        let mut inode = ns::inode(&tx, view, id)?;
        let removed = match name {
            crate::acl::POSIX_ACL_ACCESS_XATTR => inode.posix_acl_access.take().is_some(),
            crate::acl::POSIX_ACL_DEFAULT_XATTR => inode.posix_acl_default.take().is_some(),
            crate::acl::NFS4_ACL_XATTR => inode.nfs4_acl.take().is_some(),
            _ => inode.xattrs.remove(name).is_some(),
        };
        if !removed {
            return Err(ArgosError::NoData(name.into()));
        }
        inode.ctime_ns = ns::now_ns();
        ns::set_inode(&mut tx, view, inode)?;
        let changes = tx.finish_foreground()?;
        self.inner.graph.tree.commit_foreground_edit(changes)?;
        Ok(())
    }
    pub fn set_attributes(
        &mut self,
        view: &str,
        id: u64,
        mode: Option<u32>,
        owner: Option<(u32, u32)>,
        times: Option<(u64, u64)>,
    ) -> Result<()> {
        let mut tx = self.edit()?;
        let mut inode = ns::inode(&tx, view, id)?;
        if let Some(mode) = mode {
            inode.chmod(mode);
        }
        if let Some((uid, gid)) = owner {
            inode.uid = uid;
            inode.gid = gid;
            inode.mode &= !0o6000;
            inode.xattrs.remove(ns::SECURITY_CAPABILITY);
        }
        if let Some((atime, mtime)) = times {
            inode.atime_ns = atime;
            inode.mtime_ns = mtime;
        }
        inode.ctime_ns = ns::now_ns();
        ns::set_inode(&mut tx, view, inode)?;
        let changes = tx.finish_foreground()?;
        self.inner.graph.tree.commit_foreground_edit(changes)?;
        Ok(())
    }
    pub fn directory_quota(&self, view: &str, dir: u64) -> Result<(Option<u64>, u64)> {
        let n = self.stat(view, dir)?;
        if n.kind != NamespaceKind::Directory {
            return Err(ArgosError::NotDirectory(dir.to_string()));
        }
        Ok((n.quota_limit, n.quota_used))
    }
    pub fn set_directory_quota(&mut self, view: &str, dir: u64, limit: Option<u64>) -> Result<()> {
        let mut tx = self.edit()?;
        ns::quota::set_limit(&mut tx, view, dir, limit)?;
        let changes = tx.finish_foreground()?;
        self.inner.graph.tree.commit_foreground_edit(changes)?;
        Ok(())
    }
    pub fn link(&mut self, view: &str, ino: u64, parent: u64, name: &[u8]) -> Result<()> {
        let mut tx = self.edit()?;
        let mut node = ns::inode(&tx, view, ino)?;
        if node.links == 0 {
            return Err(invalid("cannot relink an orphan inode"));
        }
        if node.kind == NamespaceKind::Directory {
            return Err(invalid("directory hard links are forbidden"));
        }
        if ns::child(&tx, view, parent, name)?.is_some() {
            return Err(ArgosError::AlreadyExists("directory entry".into()));
        }
        node.links = node
            .links
            .checked_add(1)
            .ok_or_else(|| invalid("inode link count overflow"))?;
        node.ctime_ns = ns::now_ns();
        ns::set_inode(&mut tx, view, node)?;
        ns::quota::edge_change(&mut tx, view, parent, ino, true)?;
        ns::set_child(&mut tx, view, parent, name, Some(ino))?;
        Self::touch_dir(&mut tx, view, parent, 0)?;
        let changes = tx.finish_foreground()?;
        self.inner.graph.tree.commit_foreground_edit(changes)?;
        Ok(())
    }
    fn remove_link(
        tx: &mut edit::Edit<'_>,
        view: &str,
        parent: u64,
        name: &[u8],
        id: u64,
        preserve: bool,
    ) -> Result<()> {
        let mut node = ns::inode(tx, view, id)?;
        if node.kind == NamespaceKind::Directory && !tx.ns_page(view, id, None, 1)?.0.is_empty() {
            return Err(ArgosError::DirectoryNotEmpty(id.to_string()));
        }
        ns::quota::edge_change(tx, view, parent, id, false)?;
        ns::set_child(tx, view, parent, name, None)?;
        Self::touch_dir(
            tx,
            view,
            parent,
            if node.kind == NamespaceKind::Directory {
                -1
            } else {
                0
            },
        )?;
        node.ctime_ns = ns::now_ns();
        node.links = node
            .links
            .checked_sub(1)
            .ok_or_else(|| corrupt("link count underflow"))?;
        if node.links != 0 {
            ns::set_inode(tx, view, node)?;
        } else if preserve {
            ns::set_inode(tx, view, node)?;
            tx.ns_set(view, NsKey::Orphan(id), Some(NsValue::Orphan))?;
        } else {
            tx.remove_inode_blocks(view, id, 0)?;
            tx.ns_set(view, NsKey::Inode(id), None)?;
        }
        Ok(())
    }
    pub fn unlink(&mut self, view: &str, parent: u64, name: &[u8]) -> Result<()> {
        self.unlink_with_preserve(view, parent, name, false)
    }

    /// Use only when the mount owns a live kernel/open reference. The
    /// inode and Block root remain addressable until explicitly reaped.
    pub fn unlink_preserving(&mut self, view: &str, parent: u64, name: &[u8]) -> Result<()> {
        self.unlink_with_preserve(view, parent, name, true)
    }
    fn unlink_with_preserve(
        &mut self,
        view: &str,
        parent: u64,
        name: &[u8],
        preserve: bool,
    ) -> Result<()> {
        let mut tx = self.edit()?;
        let id = ns::child(&tx, view, parent, name)?
            .ok_or_else(|| ArgosError::NotFound("directory entry".into()))?;
        Self::remove_link(&mut tx, view, parent, name, id, preserve)?;
        let mut changes = tx.finish_foreground()?;
        changes.reclaim = true;
        self.inner.graph.tree.commit_foreground_edit(changes)?;
        Ok(())
    }
    pub fn rename(&mut self, view: &str, from: u64, old: &[u8], to: u64, new: &[u8]) -> Result<()> {
        self.rename_with_preserve(view, from, old, to, new, false)
    }

    pub fn rename_preserving_target(
        &mut self,
        view: &str,
        from: u64,
        old: &[u8],
        to: u64,
        new: &[u8],
    ) -> Result<()> {
        self.rename_with_preserve(view, from, old, to, new, true)
    }
    fn rename_with_preserve(
        &mut self,
        view: &str,
        from: u64,
        old: &[u8],
        to: u64,
        new: &[u8],
        preserve: bool,
    ) -> Result<()> {
        let mut tx = self.edit()?;
        let id = ns::child(&tx, view, from, old)?
            .ok_or_else(|| ArgosError::NotFound("rename source".into()))?;
        let target = ns::child(&tx, view, to, new)?;
        if target == Some(id) {
            return Ok(());
        }
        let mut node = ns::inode(&tx, view, id)?;
        if node.kind == NamespaceKind::Directory {
            let mut ancestor = to;
            for depth in 0..MAX_DEPTH {
                if ancestor == id {
                    return Err(invalid("directory rename would create a cycle"));
                }
                if ancestor == 1 {
                    break;
                }
                if depth + 1 == MAX_DEPTH {
                    return Err(invalid("directory ancestry exceeds limit"));
                }
                ancestor = ns::inode(&tx, view, ancestor)?.parent;
            }
        }
        if let Some(target) = target {
            if (ns::inode(&tx, view, target)?.kind == NamespaceKind::Directory)
                != (node.kind == NamespaceKind::Directory)
            {
                return Err(if node.kind == NamespaceKind::Directory {
                    ArgosError::NotDirectory("rename destination".into())
                } else {
                    ArgosError::IsDirectory("rename destination".into())
                });
            }
            Self::remove_link(&mut tx, view, to, new, target, preserve)?;
        }
        ns::quota::move_edge(&mut tx, view, from, to, id)?;
        ns::set_child(&mut tx, view, from, old, None)?;
        ns::set_child(&mut tx, view, to, new, Some(id))?;
        let is_dir = node.kind == NamespaceKind::Directory;
        if from != to {
            Self::touch_dir(&mut tx, view, from, if is_dir { -1 } else { 0 })?;
            Self::touch_dir(&mut tx, view, to, if is_dir { 1 } else { 0 })?;
        } else {
            Self::touch_dir(&mut tx, view, from, 0)?;
        }
        if is_dir {
            node.parent = to;
        }
        node.ctime_ns = ns::now_ns();
        ns::set_inode(&mut tx, view, node)?;
        let changes = tx.finish_foreground()?;
        self.inner.graph.tree.commit_foreground_edit(changes)?;
        Ok(())
    }
    /// Atomically exchange two existing directory entries, including
    /// nonempty directories. Neither inode loses a reference.
    pub fn exchange(
        &mut self,
        view: &str,
        from: u64,
        old: &[u8],
        to: u64,
        new: &[u8],
    ) -> Result<()> {
        let mut tx = self.edit()?;
        let left = ns::child(&tx, view, from, old)?
            .ok_or_else(|| ArgosError::NotFound("exchange source".into()))?;
        let right = ns::child(&tx, view, to, new)?
            .ok_or_else(|| ArgosError::NotFound("exchange destination".into()))?;
        if left == right {
            return Ok(());
        }
        let mut a = ns::inode(&tx, view, left)?;
        let mut b = ns::inode(&tx, view, right)?;
        let ad = a.kind == NamespaceKind::Directory;
        let bd = b.kind == NamespaceKind::Directory;
        for (node, parent, directory) in [(left, to, ad), (right, from, bd)] {
            if !directory {
                continue;
            }
            let mut ancestor = parent;
            for depth in 0..MAX_DEPTH {
                if ancestor == node {
                    return Err(invalid("directory exchange would create a cycle"));
                }
                if ancestor == 1 {
                    break;
                }
                if depth + 1 == MAX_DEPTH {
                    return Err(invalid("directory ancestry exceeds limit"));
                }
                ancestor = ns::inode(&tx, view, ancestor)?.parent;
            }
        }
        if from != to {
            // Remove both quota memberships before adding either replacement;
            // a full quota must permit an exchange whose final usage fits.
            ns::quota::edge_change(&mut tx, view, from, left, false)?;
            ns::quota::edge_change(&mut tx, view, to, right, false)?;
            ns::quota::edge_change(&mut tx, view, from, right, true)?;
            ns::quota::edge_change(&mut tx, view, to, left, true)?;
            Self::touch_dir(&mut tx, view, from, i64::from(bd) - i64::from(ad))?;
            Self::touch_dir(&mut tx, view, to, i64::from(ad) - i64::from(bd))?;
        } else {
            Self::touch_dir(&mut tx, view, from, 0)?;
        }
        ns::set_child(&mut tx, view, from, old, Some(right))?;
        ns::set_child(&mut tx, view, to, new, Some(left))?;
        if ad {
            a.parent = to;
        }
        if bd {
            b.parent = from;
        }
        a.ctime_ns = ns::now_ns();
        b.ctime_ns = a.ctime_ns;
        ns::set_inode(&mut tx, view, a)?;
        ns::set_inode(&mut tx, view, b)?;
        let changes = tx.finish_foreground()?;
        self.inner.graph.tree.commit_foreground_edit(changes)?;
        Ok(())
    }

    /// Caller must have released every kernel lookup and file handle for
    /// this inode. Reaping is a certified range detach, not synchronous
    /// per-block freeing. The persistent orphan marker survives crashes.
    pub fn reap_orphan(&mut self, view: &str, id: u64) -> Result<bool> {
        let mut tx = self.edit()?;
        if tx.ns_get(view, &NsKey::Orphan(id))?.is_none() {
            return Ok(false);
        }
        if ns::inode(&tx, view, id)?.links != 0 {
            return Err(corrupt("orphan inode has links"));
        }
        tx.remove_inode_blocks(view, id, 0)?;
        tx.ns_set(view, NsKey::Inode(id), None)?;
        tx.ns_set(view, NsKey::Orphan(id), None)?;
        let mut changes = tx.finish_foreground()?;
        changes.reclaim = true;
        self.inner.graph.tree.commit_foreground_edit(changes)?;
        Ok(true)
    }
    pub fn pending_orphans(&self, view: &str, limit: usize) -> Result<Vec<u64>> {
        self.edit()?.ns_orphans(view, limit)
    }
    /// After exclusive reopen, when no previous mount handles survive,
    /// recover a bounded page of unlinked inodes.
    pub fn recover_orphans(&mut self, view: &str, budget: usize) -> Result<usize> {
        if !self.leased {
            return Err(invalid("orphan recovery requires exclusive loop lease"));
        }
        let ids = self.pending_orphans(view, budget)?;
        for &id in &ids {
            self.reap_orphan(view, id)?;
        }
        Ok(ids.len())
    }

    /// A bounded arbitrary-offset write is one certified transaction,
    /// including all new Block mappings and the inode size. All allocation
    /// and namespace preflight completes before writing any payload.
    /// Publish a complete regular-file replacement (including a previously
    /// absent directory entry) in a single certified transaction.
    /// The bounded API is for callers requiring whole-file atomicity; large
    /// streaming copies use write_at with explicit durability boundaries.
    #[allow(clippy::too_many_arguments)] // POSIX creation and write parameters
    pub fn replace_file(
        &mut self,
        view: &str,
        parent: u64,
        name: &[u8],
        mode: u32,
        owner: (u32, u32),
        data: &[u8],
        layout: &ObjectLayout,
    ) -> Result<u64> {
        if data.len() > 4 * 1024 * 1024 {
            return Err(invalid("atomic replacement exceeds 4 MiB"));
        }
        self.inner.ensure_data_barrier()?;
        let observations = self.member_observations()?;
        let mut tx = self.edit()?;
        let ino = match ns::child(&tx, view, parent, name)? {
            Some(ino) => ino,
            None => Self::stage_create_node(
                &mut tx,
                view,
                parent,
                name,
                NamespaceKind::File,
                mode,
                0,
                owner,
                None,
                0,
            )?,
        };
        let mut node = ns::inode(&tx, view, ino)?;
        if node.kind != NamespaceKind::File {
            return Err(ArgosError::IsDirectory(ino.to_string()));
        }
        let placement = preferred_layout(layout, &observations, node.storage_class, ino);
        ns::quota::resize(&mut tx, view, ino, node.size, data.len() as u64)?;
        tx.remove_inode_blocks(view, ino, 0)?;
        let mut staged = Vec::new();
        let mut total_payload = 0usize;
        for (index, block) in data.chunks(self.block_size as usize).enumerate() {
            let key = BlockKey {
                inode: ino,
                offset: index as u64 * self.block_size,
            };
            let (object, payloads) = self
                .inner
                .stage_native(&mut tx, view, key, block, &placement)?;
            for payload in &payloads {
                total_payload = total_payload
                    .checked_add(payload.len())
                    .filter(|n| *n <= MAX_PAYLOAD)
                    .ok_or_else(|| invalid("encoded replacement budget exceeded"))?;
            }
            staged.push((object.placement.encoding, payloads));
        }
        node.size = data.len() as u64;
        node.mtime_ns = ns::now_ns();
        node.ctime_ns = node.mtime_ns;
        node.mode &= !0o6000;
        node.xattrs.remove(ns::SECURITY_CAPABILITY);
        ns::set_inode(&mut tx, view, node)?;
        let changes = tx.finish_foreground()?;
        self.inner
            .commit_foreground_payloads(changes, staged.into_iter())?;
        Ok(ino)
    }

    /// Resolve the actual persisted placement for a logical block. Holes
    /// return None; callers do not need a materialized metadata image.
    pub fn file_object(&self, view: &str, ino: u64, offset: u64) -> Result<Option<Object>> {
        if !offset.is_multiple_of(self.block_size) {
            return Err(invalid("file block offset must be aligned"));
        }
        self.stat(view, ino)?;
        self.inner
            .graph
            .resolve(view, BlockKey { inode: ino, offset })
    }

    pub fn file_block(
        &self,
        view: &str,
        ino: u64,
        offset: u64,
    ) -> Result<Option<crate::types::FileBlock>> {
        Ok(self
            .file_object(view, ino, offset)?
            .map(|o| o.placement.encoding))
    }

    /// Share aligned immutable file blocks in a single metadata transaction.
    /// None asks the caller to use its ordinary byte-copy path for boundaries
    /// or incompatible storage classes. No payload is read or written here.
    pub fn clone_aligned_range(
        &mut self,
        view: &str,
        source: (u64, u64),
        destination: (u64, u64),
        length: u64,
        layout: &ObjectLayout,
    ) -> Result<Option<usize>> {
        let (src, from) = source;
        let (dst, to) = destination;
        let block = self.block_size;
        if !from.is_multiple_of(block) || !to.is_multiple_of(block) {
            return Ok(None);
        }
        let mut tx = self.edit()?;
        let input = ns::inode(&tx, view, src)?;
        let mut output = ns::inode(&tx, view, dst)?;
        if input.kind != NamespaceKind::File || output.kind != NamespaceKind::File {
            return Err(ArgosError::IsDirectory("clone range".into()));
        }
        if input.storage_class != output.storage_class
            || input.boot_critical != output.boot_critical
        {
            return Ok(None);
        }
        // Limit metadata work per transaction, independently of payload size.
        let mut count = length.min(input.size.saturating_sub(from)).min(block * 256);
        if count == 0 {
            return Ok(Some(0));
        }
        let end = to
            .checked_add(count)
            .ok_or_else(|| invalid("clone range overflow"))?;
        if !count.is_multiple_of(block) && (from + count != input.size || end < output.size) {
            count = count / block * block;
            if count == 0 {
                return Ok(None);
            }
        }
        let end = to + count;
        if src == dst && from < end && to < from + count {
            return Err(invalid("overlapping clone range"));
        }
        let placement = preferred_layout(
            layout,
            &self.member_observations()?,
            output.storage_class,
            dst,
        );
        let active_epoch = self.active_key_epoch()?;
        let locked = self.locked_key_epochs()?;
        let devices = placement.devices.iter().collect::<BTreeSet<_>>();
        let mut mappings = BTreeMap::new();
        let mut holes = Vec::new();
        for offset in (0..count).step_by(block as usize) {
            let key = BlockKey {
                inode: dst,
                offset: to + offset,
            };
            match self.inner.graph.lookup(
                view,
                BlockKey {
                    inode: src,
                    offset: from + offset,
                },
            )? {
                Some(mapping) => {
                    // A short final source block must never expose bytes past
                    // the cloned range, including on a subsequent extension.
                    if mapping.length > count - offset {
                        return Ok(None);
                    }
                    let object: Object =
                        required(&self.inner.graph.tree, id_key(OBJECT, mapping.object))?;
                    let encoding = &object.placement.encoding;
                    let epoch = encoding_epoch(encoding)?;
                    if encoding.storage_class != placement.tier
                        || codec::geometry(encoding)?
                            != (placement.data_shards, placement.parity_shards)
                        || epoch != active_epoch
                        || epoch.is_some_and(|epoch| locked.contains(&epoch))
                        || encoding
                            .shards
                            .iter()
                            .map(|shard| &shard.disk_id)
                            .collect::<BTreeSet<_>>()
                            != devices
                    {
                        return Ok(None);
                    }
                    mappings.insert(key, mapping);
                }
                None => {
                    if self.inner.graph.lookup(view, key)?.is_some() {
                        holes.push(key);
                    }
                }
            }
        }
        ns::quota::resize(&mut tx, view, dst, output.size, output.size.max(end))?;
        for key in holes {
            tx.replace_mapping(view, key, None)?;
        }
        tx.replace_mappings_batch(view, mappings)?;
        output.size = output.size.max(end);
        output.mtime_ns = ns::now_ns();
        output.ctime_ns = output.mtime_ns;
        output.mode &= !0o6000;
        output.xattrs.remove(ns::SECURITY_CAPABILITY);
        ns::set_inode(&mut tx, view, output)?;
        let changes = tx.finish_foreground()?;
        self.inner
            .commit_foreground_payloads(changes, std::iter::empty::<(FileBlock, Vec<Vec<u8>>)>())?;
        Ok(Some(count as usize))
    }

    pub fn write_at(
        &mut self,
        view: &str,
        ino: u64,
        offset: u64,
        data: &[u8],
        layout: &ObjectLayout,
    ) -> Result<usize> {
        self.write_many(view, &[(ino, offset, data)], layout)?;
        Ok(data.len())
    }

    /// Group independent inode writes in one certified transaction. All
    /// data is prepared and checked before the single metadata publication.
    /// Distinct inodes make partial-block reads from the base generation
    /// unambiguous. Same-inode operations must be serialized by the caller.
    pub fn write_many(
        &mut self,
        view: &str,
        writes: &[(u64, u64, &[u8])],
        layout: &ObjectLayout,
    ) -> Result<()> {
        if writes.is_empty() {
            return Ok(());
        }
        if self.inner.degraded && self.inner.graph.tree.is_block_tree() {
            self.inner.set_metadata_write_layout(layout)?;
        }
        if writes.len() > Self::MAX_COMPOUND_WRITES
            || writes
                .iter()
                .any(|(_, _, data)| data.len() > Self::MAX_COMPOUND_WRITE_BYTES)
            || writes.iter().map(|(_, _, data)| data.len()).sum::<usize>()
                > Self::MAX_COMPOUND_WRITE_BYTES
            || writes
                .iter()
                .map(|(ino, _, _)| ino)
                .collect::<BTreeSet<_>>()
                .len()
                != writes.len()
        {
            return Err(invalid(
                "invalid compound independent-write budget or duplicate inode",
            ));
        }
        if writes.iter().all(|(_, _, data)| data.is_empty()) {
            for &(ino, _, _) in writes {
                if self.stat(view, ino)?.kind != NamespaceKind::File {
                    return Err(ArgosError::IsDirectory(ino.to_string()));
                }
            }
            return Ok(());
        }
        self.inner.ensure_data_barrier()?;
        let observations = self.member_observations()?;
        let mut tx = self.edit()?;
        let mut staged = Vec::new();
        let mut mappings = BTreeMap::new();
        let mut append_only = true;
        let mut inodes = Vec::new();
        let mut total_payload = 0usize;
        let mut accepted_bytes = 0usize;
        let mut aligned_append_bytes = 0usize;
        let mut rewrite_input_bytes = 0usize;
        // Pass 1: resolve every block's exact bytes and encode it. Encoding is
        // pure with respect to the graph and is where the per-block integrity
        // hashing happens, so this pass runs on several threads. Extent
        // allocation stays in the ordered pass below because it mutates the
        // transaction.
        let mut plan: Vec<(BlockKey, std::borrow::Cow<'_, [u8]>, ObjectLayout)> = Vec::new();
        for &(ino, offset, data) in writes {
            let mut node = ns::inode(&tx, view, ino)?;
            if node.kind != NamespaceKind::File {
                return Err(ArgosError::IsDirectory(ino.to_string()));
            }
            if data.is_empty() {
                continue;
            }
            accepted_bytes = accepted_bytes.saturating_add(data.len());
            let placement = preferred_layout(layout, &observations, node.storage_class, ino);
            let logical_end = offset
                .checked_add(data.len() as u64)
                .ok_or_else(|| invalid("file offset overflow"))?;
            ns::quota::resize(&mut tx, view, ino, node.size, node.size.max(logical_end))?;
            let mut done = 0;
            while done < data.len() {
                let current = offset + done as u64;
                let start = current / self.block_size * self.block_size;
                let within = (current - start) as usize;
                let amount = (self.block_size as usize - within).min(data.len() - done);
                append_only &= start >= node.size;
                let key = BlockKey {
                    inode: ino,
                    offset: start,
                };
                let input = &data[done..done + amount];
                let aligned_append =
                    within == 0 && (amount == self.block_size as usize || start >= node.size);
                if aligned_append {
                    aligned_append_bytes = aligned_append_bytes.saturating_add(amount);
                } else {
                    rewrite_input_bytes = rewrite_input_bytes.saturating_add(amount);
                }
                let bytes = if aligned_append {
                    // A new block beginning at or beyond EOF contains no
                    // old suffix to preserve, even for a short write.
                    std::borrow::Cow::Borrowed(input)
                } else {
                    let mut partial = if start >= node.size {
                        Vec::new()
                    } else {
                        self.inner.read_plain(view, key)?.unwrap_or_default()
                    };
                    partial.resize(partial.len().max(within + amount), 0);
                    partial[within..within + amount].copy_from_slice(input);
                    std::borrow::Cow::Owned(partial)
                };
                plan.push((key, bytes, placement.clone()));
                done += amount;
            }
            node.size = node.size.max(logical_end);
            node.mtime_ns = ns::now_ns();
            node.ctime_ns = node.mtime_ns;
            node.mode &= !0o6000;
            node.xattrs.remove(ns::SECURITY_CAPABILITY);
            inodes.push(node);
        }
        // Pass 1: encode every planned block concurrently. Each block keeps the
        // layout `preferred_layout` chose for its own inode, so tier placement
        // and per-inode device subsets still decide where a block lands. Blocks
        // are only batched together when their layouts agree, because the batch
        // shares one layout; a mixed batch is split into runs of equal layout.
        //
        // An encrypted pool binds the object ID into the nonce and associated
        // data, and IDs are only assigned inside the ordered pass, so those
        // pools keep the single-pass encoder.
        let encrypted_pool = self.inner.active_key_epoch().ok().flatten().is_some();
        // A single block gains nothing from a batch and a 2.5 KiB write is one
        // block, so short writes stay on the direct encoder and pay no thread
        // or allocation overhead.
        let batchable = plan.len() >= 2 && !encrypted_pool;
        let mut encoded: Vec<Option<(FileBlock, Vec<Vec<u8>>)>> =
            (0..plan.len()).map(|_| None).collect();
        if batchable {
            let mut start = 0usize;
            while start < plan.len() {
                let mut end = start + 1;
                while end < plan.len() && plan[end].2 == plan[start].2 {
                    end += 1;
                }
                if end - start >= 2 {
                    let blocks = plan[start..end]
                        .iter()
                        .map(|(_, bytes, _)| bytes.as_ref())
                        .collect::<Vec<_>>();
                    let encoded_run = self.inner.preencode_batch(
                        &blocks,
                        &plan[start].2,
                        tx.id()?.saturating_add(1),
                        false,
                    )?;
                    for (offset, value) in encoded_run.into_iter().enumerate() {
                        encoded[start + offset] = Some(value);
                    }
                }
                start = end;
            }
        }
        // Pass 2: allocate extents and record ownership in planned order.
        for (index, (key, bytes, placement)) in plan.into_iter().enumerate() {
            let (object, payloads) = match encoded[index].take() {
                Some((encoding, payloads)) => self
                    .inner
                    .stage_preencoded_record(&mut tx, &bytes, encoding, payloads)?,
                None => self
                    .inner
                    .stage_native_record(&mut tx, &bytes, &placement)?,
            };
            mappings.insert(
                key,
                Mapping {
                    object: object.id,
                    length: object.length,
                },
            );
            for payload in &payloads {
                total_payload = total_payload
                    .checked_add(payload.len())
                    .filter(|n| *n <= MAX_PAYLOAD)
                    .ok_or_else(|| invalid("compound encoded payload budget exceeded"))?;
            }
            staged.push((object.placement.encoding, payloads));
        }
        if append_only && tx.tree.deferred() {
            tx.stage_append_mappings(view, mappings)?;
        } else {
            tx.replace_mappings_batch(view, mappings)?;
        }
        if tx.tree.deferred() {
            for inode in inodes {
                tx.stage_file_inode(view, inode)?;
            }
        } else {
            tx.ns_insert_batch(
                view,
                inodes
                    .into_iter()
                    .map(|inode| {
                        (
                            ns::NsKey::Inode(inode.id),
                            ns::NsValue::Inode(Box::new(inode)),
                        )
                    })
                    .collect(),
            )?;
        }
        let changes = tx.finish_foreground()?;
        self.inner
            .commit_foreground_payloads(changes, staged.into_iter())?;
        self.inner
            .metrics
            .add_data_plane_bytes(DataPlaneByteKind::RangeAccepted, accepted_bytes);
        self.inner
            .metrics
            .add_data_plane_bytes(DataPlaneByteKind::RangeAlignedAppend, aligned_append_bytes);
        self.inner
            .metrics
            .add_data_plane_bytes(DataPlaneByteKind::RangeRewriteInput, rewrite_input_bytes);
        Ok(())
    }
    /// Punch a hole without changing the inode size. Whole mapped
    /// windows are detached by subtree range; only the two boundary
    /// windows can require data reads or replacement payloads.
    pub fn punch_hole(
        &mut self,
        view: &str,
        ino: u64,
        offset: u64,
        length: u64,
        layout: &ObjectLayout,
    ) -> Result<()> {
        if length == 0 {
            return Err(invalid("zero-length hole punch"));
        }
        let requested_end = offset
            .checked_add(length)
            .ok_or_else(|| invalid("hole range overflow"))?;
        let mut node = ns::inode(&self.edit()?, view, ino)?;
        let placement = preferred_layout(
            layout,
            &self.member_observations()?,
            node.storage_class,
            ino,
        );
        if node.kind != NamespaceKind::File {
            return Err(ArgosError::IsDirectory(ino.to_string()));
        }
        if offset >= node.size {
            return Ok(());
        }
        let end = requested_end.min(node.size);
        let first = offset / self.block_size * self.block_size;
        let last = (end - 1) / self.block_size * self.block_size;
        let mut rewrite = Vec::<(BlockKey, Vec<u8>)>::new();
        let mut detach = Vec::<u64>::new();
        for block in [first, last].into_iter().collect::<BTreeSet<_>>() {
            let key = BlockKey {
                inode: ino,
                offset: block,
            };
            let start = offset.saturating_sub(block);
            let stop = end.saturating_sub(block);
            // Complete windows are removed by the bulk range edit.
            if start == 0 && stop >= self.block_size {
                continue;
            }
            let Some(mapping) = self.inner.graph.lookup(view, key)? else {
                continue;
            };
            if start >= mapping.length {
                continue;
            }
            if start == 0 && stop >= mapping.length {
                detach.push(block);
                continue;
            }
            let mut bytes = self
                .inner
                .read_plain(view, key)?
                .ok_or_else(|| corrupt("missing punch boundary mapping"))?;
            if stop >= mapping.length {
                bytes.truncate(start as usize);
            } else {
                bytes[start as usize..stop as usize].fill(0);
            }
            rewrite.push((key, bytes));
        }
        self.inner.ensure_data_barrier()?;
        let mut tx = self.edit()?;
        let aligned_start = offset
            .checked_add(self.block_size - 1)
            .map(|x| x / self.block_size * self.block_size);
        let aligned_end = end / self.block_size * self.block_size;
        if let Some(start) = aligned_start.filter(|n| *n < aligned_end) {
            tx.remove_inode_block_range(view, ino, start, aligned_end - self.block_size)?;
        }
        for block in detach {
            tx.replace_mapping(
                view,
                BlockKey {
                    inode: ino,
                    offset: block,
                },
                None,
            )?;
        }
        let mut staged = Vec::new();
        for (key, bytes) in rewrite {
            let (object, payloads) = self
                .inner
                .stage_native(&mut tx, view, key, &bytes, &placement)?;
            staged.push((object.placement.encoding, payloads));
        }
        node.mtime_ns = ns::now_ns();
        node.ctime_ns = node.mtime_ns;
        node.mode &= !0o6000;
        node.xattrs.remove(ns::SECURITY_CAPABILITY);
        ns::set_inode(&mut tx, view, node)?;
        let changes = tx.finish_foreground()?;
        self.inner
            .commit_foreground_payloads(changes, staged.into_iter())?;
        Ok(())
    }
    /// Shrink removes whole covered Block subtrees without enumerating
    /// their mappings. A partial last block is rewritten in the same
    /// transaction as the inode and range removal, so regrowth cannot
    /// expose truncated historical bytes.
    pub fn truncate(
        &mut self,
        view: &str,
        ino: u64,
        size: u64,
        layout: &ObjectLayout,
    ) -> Result<()> {
        self.update_inode(
            view,
            ino,
            InodeUpdate {
                size: Some(size),
                ..Default::default()
            },
            layout,
        )
    }
    /// Size, mode, ownership and timestamps share one certified publication,
    /// even when a partial last data block needs rewriting.
    pub fn update_inode(
        &mut self,
        view: &str,
        ino: u64,
        update: InodeUpdate,
        layout: &ObjectLayout,
    ) -> Result<()> {
        let inode = self.stat(view, ino)?;
        self.update_inode_from_stat(view, inode, update, layout)
            .map(|_| ())
    }

    /// The mounted frontend holds its exclusive state guard from the
    /// authenticated stat through this call. Reuse that exact inode instead
    /// of repeating the namespace and block-tree lookup before mutation.
    pub(crate) fn update_inode_from_stat(
        &mut self,
        view: &str,
        mut inode: NamespaceInode,
        update: InodeUpdate,
        layout: &ObjectLayout,
    ) -> Result<NamespaceInode> {
        let ino = inode.id;
        let old_size = inode.size;
        let size = update.size.unwrap_or(inode.size);
        if update.size.is_some() && inode.kind != NamespaceKind::File {
            return Err(ArgosError::IsDirectory(ino.to_string()));
        }
        let shrink = size < inode.size;
        let changed = size != inode.size;
        if !changed
            && update.mode.is_none()
            && update.owner.is_none()
            && update.atime.is_none()
            && update.mtime.is_none()
        {
            return Ok(inode);
        }
        inode.size = size;
        if changed {
            inode.mtime_ns = ns::now_ns();
            inode.mode &= !0o6000;
            inode.xattrs.remove(ns::SECURITY_CAPABILITY);
        }
        update.apply(&mut inode);
        if changed {
            inode.mode &= !0o6000;
            inode.xattrs.remove(ns::SECURITY_CAPABILITY);
        }
        let start = size / self.block_size * self.block_size;
        let within = (size - start) as usize;
        let remove_from = if within == 0 {
            Some(start)
        } else {
            start.checked_add(self.block_size)
        };
        if shrink && within != 0 {
            let key = BlockKey {
                inode: ino,
                offset: start,
            };
            if let Some(mut bytes) = self.inner.read_plain(view, key)? {
                if bytes.len() > within {
                    bytes.truncate(within);
                    let placement = preferred_layout(
                        layout,
                        &self.member_observations()?,
                        inode.storage_class,
                        ino,
                    );
                    self.inner
                        .write_native_with_edit(view, key, &bytes, &placement, |tx| {
                            if let Some(offset) = remove_from {
                                tx.remove_inode_blocks(view, ino, offset)?;
                            }
                            ns::quota::resize(tx, view, ino, old_size, size)?;
                            ns::set_inode(tx, view, inode)
                        })?;
                    return self.stat(view, ino);
                }
            }
        }
        let mut tx = self.edit()?;
        if shrink {
            if let Some(offset) = remove_from {
                tx.remove_inode_blocks(view, ino, offset)?;
            }
        }
        ns::quota::resize(&mut tx, view, ino, old_size, size)?;
        if changed {
            ns::set_inode(&mut tx, view, inode.clone())?;
        } else {
            tx.stage_file_inode(view, inode.clone())?;
        }
        let mut changes = tx.finish_foreground()?;
        changes.reclaim = shrink;
        self.inner.graph.tree.commit_foreground_edit(changes)?;
        if changed {
            self.stat(view, ino)
        } else {
            Ok(inode)
        }
    }

    pub fn read_at(&self, view: &str, ino: u64, offset: u64, length: usize) -> Result<Vec<u8>> {
        let node = ns::inode(&self.edit()?, view, ino)?;
        if node.kind != NamespaceKind::File {
            return Err(ArgosError::IsDirectory(ino.to_string()));
        }
        if length > MAX_PAYLOAD {
            return Err(invalid("read budget exceeded"));
        }
        let count = (node.size.saturating_sub(offset)).min(length as u64) as usize;
        let mut output = vec![0; count];
        let mut done = 0;
        while done < count {
            let current = offset + done as u64;
            let start = current / self.block_size * self.block_size;
            let within = (current - start) as usize;
            let amount = (self.block_size as usize - within).min(count - done);
            if let Some(block) = self.inner.read_plain(
                view,
                BlockKey {
                    inode: ino,
                    offset: start,
                },
            )? {
                if within < block.len() {
                    let available = amount.min(block.len() - within);
                    output[done..done + available]
                        .copy_from_slice(&block[within..within + available]);
                }
            }
            done += amount;
        }
        Ok(output)
    }
    /// Whole view operation, both roots published in one certified commit.
    pub fn fork_view(&mut self, source: &str, name: &str, writable: bool) -> Result<u64> {
        self.flush_pending_metadata()?;
        if !self.pending_orphans(source, 1)?.is_empty() {
            return Err(ArgosError::Conflict(
                "snapshot requires no open orphan inodes".into(),
            ));
        }
        self.inner.fork_view(source, name, writable)
    }
    pub fn delete_view(&mut self, name: &str) -> Result<()> {
        self.flush_pending_metadata()?;
        if !self.pending_orphans(name, 1)?.is_empty() {
            return Err(ArgosError::Conflict(
                "view deletion requires no open orphan inodes".into(),
            ));
        }
        self.inner.delete_view(name)
    }
    /// Atomically publish the verified live staging root and all named
    /// historical roots. Every staging view is isolated until this commit.
    pub fn rollback(&mut self, destination: &str, source: &str) -> Result<()> {
        self.flush_pending_metadata()?;
        let mut tx = self.edit()?;
        if !tx.ns_orphans(source, 1)?.is_empty() || !tx.ns_orphans(destination, 1)?.is_empty() {
            return Err(ArgosError::Conflict(
                "rollback requires no open orphan inodes".into(),
            ));
        }
        let source = tx.view(source)?;
        let mut dest = tx.view(destination)?;
        if !dest.writable {
            return Err(ArgosError::PermissionDenied(
                "immutable namespace view".into(),
            ));
        }
        if source.namespace.is_none() {
            return Err(corrupt("source has no namespace root"));
        }
        if source.root == dest.root && source.namespace == dest.namespace {
            return Ok(());
        }
        if let Some(root) = source.root {
            tx.add_node_ref(root)?;
        }
        if let Some(root) = dest.root {
            tx.retire_node(root)?;
        }
        if let Some(root) = &source.namespace {
            tx.ns_add_ref(root)?;
        }
        if let Some(root) = dest.namespace.take() {
            tx.ns_retire(root)?;
        }
        dest.root = source.root;
        dest.namespace = source.namespace;
        tx.put(view_key(destination)?, &dest)?;
        let changes = tx.finish()?;
        self.inner.graph.tree.commit(&changes)?;
        Ok(())
    }
    pub fn rotate(&mut self) -> Result<()> {
        self.flush_pending_metadata()?;
        self.inner.rotate()
    }
    pub fn collect_nodes(&mut self, budget: usize) -> Result<usize> {
        self.flush_pending_metadata()?;
        self.inner.collect_nodes(budget)
    }
    pub fn collect_placements(&mut self, budget: usize) -> Result<usize> {
        self.flush_pending_metadata()?;
        self.inner.collect_placements(budget)
    }
    pub(in crate::storage::raw) fn collect_placements_with_meta_horizon(
        &mut self,
        budget: usize,
        meta_horizon: u64,
    ) -> Result<usize> {
        self.flush_pending_metadata()?;
        self.inner
            .collect_placements_with_meta_horizon(budget, meta_horizon)
    }
    pub fn audit(&self) -> Result<audit::AuditReport> {
        self.inner.audit()
    }
    /// Recompute per-tier live namespace usage. This walks the published
    /// namespace, so it is a telemetry/maintenance query, not a hot path.
    pub fn tier_usage(&self) -> Result<BTreeMap<crate::types::StorageTier, audit::TierUsage>> {
        Ok(self.inner.audit()?.tiers)
    }
    /// One bounded online dedup step. Candidates use size and the first
    /// mapped object's digest; subsequent blocks are independently compared
    /// under the mount lock, so concurrent changes cannot cause false matches.
    /// Returns (finished, logical bytes shared).
    pub(crate) fn online_dedup_step(
        &mut self,
        sweep: &mut OnlineDedup,
        budget: usize,
    ) -> Result<(bool, u64)> {
        if let Some((src, dst, size, mut offset)) = sweep.pair.take() {
            let tx = self.edit()?;
            let (Some(NsValue::Inode(a)), Some(NsValue::Inode(b))) = (
                tx.ns_get("live", &NsKey::Inode(src))?,
                tx.ns_get("live", &NsKey::Inode(dst))?,
            ) else {
                return Ok((false, 0));
            };
            if a.size != size
                || b.size != size
                || a.links == 0
                || b.links == 0
                || a.storage_class != b.storage_class
                || a.boot_critical != b.boot_critical
            {
                return Ok((false, 0));
            }
            drop(tx);
            let mut updates = BTreeMap::new();
            let mut bytes = 0u64;
            let mut verified = BTreeSet::new();
            for _ in 0..budget {
                let Some(next) = self.inner.graph.seek_mapping("live", src, offset, false)? else {
                    offset = size;
                    break;
                };
                if next >= size {
                    offset = size;
                    break;
                }
                offset = next.saturating_add(self.block_size);
                let source = BlockKey {
                    inode: src,
                    offset: next,
                };
                let target = BlockKey {
                    inode: dst,
                    offset: next,
                };
                if let Some(mapping) = self.match_dedup_block(source, target, &mut verified)? {
                    bytes = bytes.saturating_add(mapping.length);
                    updates.insert(target, mapping);
                }
            }
            if !updates.is_empty() {
                self.publish_shared_mappings(updates)?;
            }
            if offset < size {
                sweep.pair = Some((src, dst, size, offset));
            }
            return Ok((false, bytes));
        }
        let page = self.edit()?.ns_inode_page("live", sweep.after, 64)?;
        if page.is_empty() {
            return Ok((true, 0));
        }
        for node in page {
            sweep.after = node.id;
            if node.kind != NamespaceKind::File || node.links == 0 || node.size == 0 {
                continue;
            }
            let Some(offset) = self.inner.graph.seek_mapping("live", node.id, 0, false)? else {
                continue;
            };
            let object = self
                .inner
                .graph
                .resolve(
                    "live",
                    BlockKey {
                        inode: node.id,
                        offset,
                    },
                )?
                .ok_or_else(|| corrupt("missing online dedup candidate"))?;
            let key = (
                node.size,
                node.storage_class,
                node.boot_critical,
                format!("{offset}:{}:{}", object.length, object.digest),
            );
            if let Some(&source) = sweep.candidates.get(&key) {
                if source != node.id {
                    // A deleted or changed representative is harmless; use
                    // the current inode as representative on the next sweep.
                    let existing = self.edit()?.ns_get("live", &NsKey::Inode(source))?;
                    if matches!(existing, Some(NsValue::Inode(ref n)) if n.links != 0 && n.size == node.size)
                    {
                        sweep.pair = Some((source, node.id, node.size, 0));
                        return Ok((false, 0));
                    }
                    sweep.candidates.insert(key, node.id);
                }
            } else if sweep.candidates.len() < 65_536 {
                sweep.candidates.insert(key, node.id);
            }
        }
        Ok((false, 0))
    }

    /// Bounded discretionary tier migration. Only stable files whose
    /// physical placement actually changes are considered. Shared objects
    /// are left in place rather than spending space to split them.
    pub(crate) fn online_tier_step(
        &mut self,
        sweep: &mut OnlineTier,
        policy: &crate::control::autopilot::TierPolicy,
        base: &ObjectLayout,
        now: u64,
    ) -> Result<(bool, u64)> {
        let observations = self.member_observations()?;
        if !observations.values().any(|o| o.tier.is_some()) {
            return Ok((true, 0));
        }
        let (node, mut offset, mut skipped) = if let Some((id, ctime, offset, skipped, target)) =
            sweep.current.take()
        {
            let Some(NsValue::Inode(node)) = self.edit()?.ns_get("live", &NsKey::Inode(id))? else {
                return Ok((false, 0));
            };
            if node.ctime_ns != ctime
                || node.links == 0
                || online_tier_target(&node, policy, now) != target
            {
                return Ok((false, 0));
            }
            (*node, offset, skipped)
        } else {
            let page = self.edit()?.ns_inode_page("live", sweep.after, 64)?;
            if page.is_empty() {
                return Ok((true, 0));
            }
            let mut candidate = None;
            for node in page {
                sweep.after = node.id;
                if node.kind == NamespaceKind::File
                    && node.links != 0
                    && online_tier_target(&node, policy, now) != node.storage_class
                {
                    candidate = Some(node);
                    break;
                }
            }
            let Some(node) = candidate else {
                return Ok((false, 0));
            };
            (node, 0, false)
        };
        let to = online_tier_target(&node, policy, now);
        if to == node.storage_class {
            return Ok((false, 0));
        }
        // A missing destination tier offers no placement benefit.
        if !base.devices.iter().any(|id| {
            observations
                .get(id)
                .and_then(|o| o.tier)
                .unwrap_or_default()
                == to
        }) {
            return Ok((false, 0));
        }
        let Some(template) = policy.tier_layout(to, base) else {
            return Ok((false, 0));
        };
        let next = preferred_layout(&template, &observations, to, node.id);
        let desired = next.devices.iter().collect::<BTreeSet<_>>();
        let mut moved = 0;
        // One physical rewrite at most; skip at most 16 matching blocks.
        for _ in 0..16 {
            let Some(at) = self
                .inner
                .graph
                .seek_mapping("live", node.id, offset, false)?
            else {
                if !skipped {
                    self.inner.set_storage_class(node.id, to)?;
                }
                return Ok((false, moved));
            };
            offset = at.saturating_add(self.block_size);
            let object = self
                .inner
                .graph
                .resolve(
                    "live",
                    BlockKey {
                        inode: node.id,
                        offset: at,
                    },
                )?
                .ok_or_else(|| corrupt("missing tier candidate"))?;
            let encoding = &object.placement.encoding;
            let disks = encoding
                .shards
                .iter()
                .map(|s| &s.disk_id)
                .collect::<BTreeSet<_>>();
            if disks == desired
                && codec::geometry(encoding)? == (next.data_shards, next.parity_shards)
            {
                // A label-only rewrite has no placement benefit.
                if encoding.storage_class != to {
                    skipped = true;
                }
                continue;
            }
            // An actual increase in target-tier placement is required, not
            // merely a different hash-selected set of disks or a new label.
            let member_tier = |id: &str| {
                observations
                    .get(id)
                    .and_then(|o| o.tier)
                    .unwrap_or_default()
            };
            let old_preferred = disks.iter().filter(|id| member_tier(id) == to).count();
            let new_preferred = desired.iter().filter(|id| member_tier(id) == to).count();
            let (_, old_parity) = codec::geometry(encoding)?;
            if new_preferred * disks.len() <= old_preferred * desired.len()
                || next.parity_shards < old_parity
            {
                skipped = true;
                continue;
            }
            // Do not fill a destination to perform optional maintenance.
            // Use conservative per-shard allocation, including alignment.
            let shard_bytes = object
                .length
                .saturating_add(16)
                .div_ceil(next.data_shards as u64);
            if self.capacity_usage()?.iter().any(|usage| {
                if !desired.iter().any(|id| **id == usage.disk_id) {
                    return false;
                }
                let align = self.inner.regions[&usage.disk_id].block_size;
                let cost = shard_bytes.div_ceil(align).saturating_mul(align);
                usage.free <= cost
            }) {
                skipped = true;
                continue;
            }
            if required::<u64>(&self.inner.graph.tree, id_key(OBJECT_REF, object.id))? > 1 {
                skipped = true;
                continue;
            }
            self.inner.reencode_object(object.id, &next)?;
            moved = object.length;
            break;
        }
        sweep.current = Some((node.id, node.ctime_ns, offset, skipped, to));
        Ok((false, moved))
    }

    /// Discover whole-file duplicates using the existing authenticated raw
    /// SHA-256 digests. Sparse holes are represented by absent mappings.
    /// The scan is maintenance-only; foreground writes maintain no index.
    pub fn deduplicate_files(&mut self, max_blocks: usize) -> Result<u64> {
        if max_blocks == 0 {
            return Ok(0);
        }
        self.flush_pending_metadata()?;
        let mut sizes = BTreeMap::<_, Vec<u64>>::new();
        self.edit()?.ns_visit_files("live", |node| {
            if node.size != 0 {
                sizes
                    .entry((node.size, node.storage_class, node.boot_critical))
                    .or_default()
                    .push(node.id);
            }
        })?;
        let mut remaining = max_blocks;
        let mut shared = 0u64;
        let mut verified = BTreeSet::new();
        // Descending size: prioritize larger potential savings.
        for ((size, _, _), ids) in sizes.into_iter().rev() {
            if ids.len() < 2 {
                continue;
            }
            let mut candidates = BTreeMap::<[u8; 32], u64>::new();
            for ino in ids {
                let signature = self.dedup_signature(ino, size)?;
                if let Some(&source) = candidates.get(&signature) {
                    let (blocks, bytes) =
                        self.dedup_pair(source, ino, size, remaining, &mut verified)?;
                    remaining -= blocks;
                    shared = shared.saturating_add(bytes);
                    if remaining == 0 {
                        return Ok(shared);
                    }
                } else {
                    candidates.insert(signature, ino);
                }
            }
        }
        Ok(shared)
    }

    /// Only existing mapped objects are walked, including for large sparse
    /// files. The logical digest is independent of physical placement.
    fn dedup_signature(&self, ino: u64, size: u64) -> Result<[u8; 32]> {
        let mut hash = blake3::Hasher::new();
        self.inner.visit_live_mappings(Some(ino), |key, mapping| {
            if key.offset >= size {
                return Ok(());
            }
            // Candidate discovery walks each mapping leaf once. The object
            // record is already authenticated; final sharing checks equality.
            let object: Object = required(&self.inner.graph.tree, id_key(OBJECT, mapping.object))?;
            hash.update(&key.offset.to_le_bytes());
            hash.update(&mapping.length.to_le_bytes());
            hash.update(object.digest.as_bytes());
            let encoding = &object.placement.encoding;
            hash.update(encoding.layout_id.as_bytes());
            hash.update(&[encoding.storage_class as u8]);
            hash.update(&encoding_epoch(encoding)?.unwrap_or(0).to_le_bytes());
            let devices = encoding
                .shards
                .iter()
                .map(|s| &s.disk_id)
                .collect::<BTreeSet<_>>();
            for disk in devices {
                hash.update(&(disk.len() as u64).to_le_bytes());
                hash.update(disk.as_bytes());
            }
            Ok(())
        })?;
        Ok(*hash.finalize().as_bytes())
    }

    fn dedup_pair(
        &mut self,
        src: u64,
        dst: u64,
        size: u64,
        limit: usize,
        verified: &mut BTreeSet<u64>,
    ) -> Result<(usize, u64)> {
        let mut offset = 0;
        let mut bytes = 0u64;
        let mut updates = BTreeMap::new();
        let mut total = 0usize;
        while total < limit {
            let Some(next) = self.inner.graph.seek_mapping("live", src, offset, false)? else {
                break;
            };
            if next >= size {
                break;
            }
            offset = next.saturating_add(self.block_size);
            let source = BlockKey {
                inode: src,
                offset: next,
            };
            let target = BlockKey {
                inode: dst,
                offset: next,
            };
            let Some(mapping) = self.match_dedup_block(source, target, verified)? else {
                continue;
            };
            updates.insert(target, mapping);
            total += 1;
            bytes = bytes.saturating_add(mapping.length);
            if updates.len() == 256 {
                self.publish_shared_mappings(std::mem::take(&mut updates))?;
            }
        }
        if !updates.is_empty() {
            self.publish_shared_mappings(updates)?;
        }
        Ok((total, bytes))
    }

    fn match_dedup_block(
        &self,
        source: BlockKey,
        target: BlockKey,
        verified: &mut BTreeSet<u64>,
    ) -> Result<Option<Mapping>> {
        let source_mapping = self
            .inner
            .graph
            .lookup("live", source)?
            .ok_or_else(|| corrupt("missing dedup source"))?;
        let Some(target_mapping) = self.inner.graph.lookup("live", target)? else {
            return Ok(None);
        };
        if source_mapping == target_mapping || source_mapping.length != target_mapping.length {
            return Ok(None);
        }
        let a: Object = required(
            &self.inner.graph.tree,
            id_key(OBJECT, source_mapping.object),
        )?;
        let b: Object = required(
            &self.inner.graph.tree,
            id_key(OBJECT, target_mapping.object),
        )?;
        if a.length != b.length || a.digest != b.digest {
            return Ok(None);
        }
        let ae = &a.placement.encoding;
        let be = &b.placement.encoding;
        // Never change a file's existing redundancy, encryption epoch,
        // or tier placement as a side effect of deduplication.
        if ae.storage_class != be.storage_class
            || ae.layout_id != be.layout_id
            || encoding_epoch(ae)? != encoding_epoch(be)?
            || ae
                .shards
                .iter()
                .map(|s| &s.disk_id)
                .collect::<BTreeSet<_>>()
                != be
                    .shards
                    .iter()
                    .map(|s| &s.disk_id)
                    .collect::<BTreeSet<_>>()
        {
            return Ok(None);
        }
        // Only matching candidates require I/O. Verify the retained
        // object before discarding an independently stored copy.
        if verified.insert(a.id) {
            self.inner
                .read_plain("live", source)?
                .ok_or_else(|| corrupt("missing retained dedup payload"))?;
        }
        Ok(Some(Mapping {
            object: a.id,
            length: a.length,
        }))
    }

    fn publish_shared_mappings(&mut self, updates: BTreeMap<BlockKey, Mapping>) -> Result<()> {
        let mut tx = self.edit()?;
        tx.replace_mappings_batch("live", updates)?;
        // No inode metadata, quota, or payload change.
        let changes = tx.finish()?;
        self.inner.graph.tree.commit(&changes)?;
        Ok(())
    }

    /// A tier change with conflicting live owners must copy the affected
    /// object, not relocate the original out from under another inode.
    fn split_object_placement(&mut self, keys: &[BlockKey], layout: &ObjectLayout) -> Result<()> {
        let data = self
            .inner
            .read_plain("live", keys[0])?
            .ok_or_else(|| corrupt("missing shared object during migration"))?;
        self.inner.ensure_data_barrier()?;
        let mut tx = self.edit()?;
        let (object, payloads) = self.inner.stage_native_record(&mut tx, &data, layout)?;
        let mapping = Mapping {
            object: object.id,
            length: object.length,
        };
        tx.replace_mappings_batch(
            "live",
            keys.iter().take(256).map(|key| (*key, mapping)).collect(),
        )?;
        let changes = tx.finish_foreground()?;
        self.inner.commit_foreground_payloads(
            changes,
            std::iter::once((object.placement.encoding, payloads)),
        )?;
        self.flush_pending_metadata()?;
        for page in keys[256.min(keys.len())..].chunks(256) {
            self.publish_shared_mappings(page.iter().map(|key| (*key, mapping)).collect())?;
        }
        Ok(())
    }

    /// Apply a placement policy to the live namespace: count inodes by tier
    /// and, where it is safe, move a file to `target` by re-encoding each of
    /// its current objects. Returns the number of files whose tier changed.
    ///
    /// `boot_critical` paths are kept on the policy's boot tier and are never
    /// demoted; `cold_candidates` older than `age_seconds` may be demoted.
    #[allow(clippy::too_many_arguments)]
    pub fn apply_tier_policy(
        &mut self,
        policy: &crate::control::autopilot::TierPolicy,
        base: &ObjectLayout,
    ) -> Result<TierMigrationReport> {
        let mut report = TierMigrationReport::default();
        let observations = self.member_observations()?;
        let configured = observations
            .values()
            .any(|o| o.tier.is_some() || o.weight.is_some());
        // Collect the candidate set before mutating, so an inode is only
        // visited once and a relocation cannot shift the walk underneath it.
        let mut targets = Vec::new();
        // The tier classifier traverses canonical inode records, not
        // the foreground typed namespace workset.
        self.flush_pending_metadata()?;
        let nodes = self.inner.namespace_nodes()?;
        let view = self
            .inner
            .views()?
            .into_iter()
            .find(|(name, _)| name == "live")
            .map(|(_, view)| view)
            .ok_or_else(|| ArgosError::NotFound("live view".into()))?;
        let root = view
            .namespace
            .as_ref()
            .ok_or_else(|| ArgosError::Invalid("live view has no namespace".into()))?;
        let inodes = namespace::audit_view(&nodes, root)?;
        let now = ns::now_ns();
        for inode in inodes.values() {
            report.scanned = report.scanned.saturating_add(1);
            let next = policy.classify(
                inode.kind == NamespaceKind::Directory,
                inode.size,
                inode.boot_critical,
                now,
                inode.atime_ns,
                inode.mtime_ns,
            );
            if inode.kind != NamespaceKind::File || (next == inode.storage_class && !configured) {
                continue;
            }
            targets.push((inode.id, inode.storage_class, next));
        }
        let mut plans = BTreeMap::new();
        for (id, from, to) in targets {
            let Some(template) = policy.tier_layout(to, base) else {
                report.skipped = report.skipped.saturating_add(1);
                continue;
            };
            plans.insert(
                id,
                (from, to, preferred_layout(&template, &observations, to, id)),
            );
        }
        let mut shared = None;
        for (&id, &(from, to, ref next)) in &plans {
            let objects = self.inner.inode_mappings(id)?;
            let mut failed = false;
            let mut changed = from != to;
            for (object, keys) in objects {
                let current: Object = required(&self.inner.graph.tree, id_key(OBJECT, object))?;
                let encoding = &current.placement.encoding;
                let expected = (next.data_shards, next.parity_shards);
                let actual = codec::geometry(encoding)?;
                let disks = encoding
                    .shards
                    .iter()
                    .map(|s| s.disk_id.as_str())
                    .collect::<BTreeSet<_>>();
                let desired = next
                    .devices
                    .iter()
                    .map(String::as_str)
                    .collect::<BTreeSet<_>>();
                if actual == expected && disks == desired && encoding.storage_class == to {
                    continue;
                }
                // The common unshared path does not scan other inodes.
                // Build the live owner map once, only if a referenced object
                // actually needs relocation.
                let split = if required::<u64>(&self.inner.graph.tree, id_key(OBJECT_REF, object))?
                    > 1
                {
                    if shared.is_none() {
                        shared = Some(self.inner.shared_live_objects()?);
                    }
                    shared
                        .as_ref()
                        .and_then(|owners| owners.get(&object))
                        .is_some_and(|owners| {
                            owners.iter().any(|other| {
                                *other != id
                                    && plans.get(other).is_none_or(|(_, _, layout)| layout != next)
                            })
                        })
                } else {
                    false
                };
                let result = if split {
                    self.split_object_placement(&keys, next)
                } else {
                    self.inner.reencode_object(object, next)
                };
                if let Err(err) = result {
                    if self.inner.fenced() {
                        return Err(err);
                    }
                    report.skipped = report.skipped.saturating_add(1);
                    failed = true;
                    break;
                }
                if split {
                    if let Some(owners) =
                        shared.as_mut().and_then(|objects| objects.get_mut(&object))
                    {
                        owners.remove(&id);
                    }
                }
                changed = true;
            }
            if failed || !changed {
                continue;
            }
            if from != to {
                self.inner.set_storage_class(id, to)?;
            }
            report.migrated = report.migrated.saturating_add(1);
        }
        Ok(report)
    }
}

/// Outcome of applying a tier policy to the live namespace.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct TierMigrationReport {
    pub scanned: u64,
    pub migrated: u64,
    pub skipped: u64,
}

#[cfg(test)]
mod online_tier_tests {
    use super::*;
    use crate::control::autopilot::{PlacementPolicy, TierPolicy};
    use crate::types::StorageTier;

    #[test]
    fn tier_hysteresis_and_cold_migration_timestamp_do_not_bounce() {
        let mut node: NamespaceInode = serde_json::from_value(serde_json::json!({
            "id": 2, "kind": "File", "mode": 384, "uid": 0, "gid": 0,
            "size": 95, "links": 1, "parent": 1, "subdirs": 0,
            "atime_ns": 0, "mtime_ns": 0, "ctime_ns": 0, "symlink": null,
            "xattrs": {}, "rdev": 0, "quota_limit": null, "quota_used": 0,
            "posix_acl_access": null, "posix_acl_default": null,
            "boot_critical": false, "storage_class": "warm"
        }))
        .unwrap();
        let policy = TierPolicy {
            policies: PlacementPolicy {
                hot_max_bytes: Some(100),
                cold_after_seconds: Some(10),
                ..Default::default()
            },
            paths: Default::default(),
        };
        assert_eq!(online_tier_target(&node, &policy, 1), StorageTier::Warm);
        node.size = 90;
        assert_eq!(online_tier_target(&node, &policy, 1), StorageTier::Hot);
        node.storage_class = StorageTier::Hot;
        node.size = 95;
        assert_eq!(online_tier_target(&node, &policy, 1), StorageTier::Hot);
        node.size = 101;
        assert_eq!(online_tier_target(&node, &policy, 1), StorageTier::Warm);
        let now = 20_000_000_000;
        node.ctime_ns = now - 1;
        assert_eq!(online_tier_target(&node, &policy, now), StorageTier::Hot);
        node.ctime_ns = 0;
        assert_eq!(online_tier_target(&node, &policy, now), StorageTier::Cold);
        node.storage_class = StorageTier::Cold;
        node.ctime_ns = now;
        assert_eq!(
            online_tier_target(&node, &policy, now + 1),
            StorageTier::Cold
        );
        node.mtime_ns = now;
        assert_eq!(
            online_tier_target(&node, &policy, now + 1),
            StorageTier::Warm
        );
    }
}
