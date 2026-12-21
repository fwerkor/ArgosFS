//! Production certified namespace. Explicit view handles and bounded
//! point/range reads never materialize the namespace on mount.
use super::*;
use crate::storage::backend::{FileBlockBackend, StorageBackend};
use crate::storage::raw::paged_metadata::objects::namespace::{
    self as ns, DirectoryPage, NamespaceInode, NamespaceKind, NsKey, NsValue,
};
use crate::storage::raw::paged_metadata::CommitPhase;
use parking_lot::Mutex;
use std::{path::PathBuf, sync::Arc, time::Instant};

pub const BLOCK_SIZE: u64 = 64 * 1024;
pub(in crate::storage::raw::paged_metadata::objects) fn valid_namespace_block_size(
    size: u64,
) -> bool {
    size.is_power_of_two() && (4096..=1024 * 1024).contains(&size)
}

const MAX_DEPTH: usize = 1024;
const READ_AHEAD_BYTES: u64 = 1024 * 1024;
const READ_AHEAD_BLOCKS: u64 = 16;
const READ_AHEAD_MAX_BYTES: u64 = 4 * 1024 * 1024;
const READ_AHEAD_MAX_BLOCKS: u64 = 64;
const READ_AHEAD_STREAMS: usize = 64;
const READ_AHEAD_PENDING_BYTES: usize = 64 * 1024 * 1024;
const READ_AHEAD_PENDING_STREAM_BYTES: usize = 16 * 1024 * 1024;
const READ_AHEAD_MAX_GAP: u64 = 8 * 1024 * 1024;
/// Defensive upper bound for one frontend prefetch_at request (64 blocks).
const PREFETCH_WINDOW_BLOCKS: u64 = 64;

struct PrefetchedBlock {
    object: u64,
    alg: super::super::super::block_tree::ptr::BlockDigestAlg,
    digest: [u8; 32],
    data: Vec<u8>,
}

#[derive(Default)]
struct ReadAheadStream {
    last_end: u64,
    prefetched_until: u64,
    last_used: u64,
    window: u64,
    last_size: u64,
    forward_streak: u32,
    pending: BTreeMap<u64, PrefetchedBlock>,
    pending_order: std::collections::VecDeque<u64>,
    pending_bytes: usize,
}

#[derive(Default)]
struct ReadAheadState {
    clock: u64,
    pending_bytes: usize,
    views: BTreeMap<String, BTreeMap<u64, ReadAheadStream>>,
}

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
    vdev_layouts: Vec<ObjectLayout>,
    read_ahead: Mutex<ReadAheadState>,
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

    /// Choose a concrete vdev layout for one new data block. If the caller's
    /// layout matches a configured vdev, selection is weighted across all
    /// available vdevs by free space, health and tier preference. Explicit
    /// non-vdev layouts (degraded/evacuation/custom) pass through unchanged.
    fn select_vdev_layout(
        &self,
        base: &ObjectLayout,
        tier: crate::types::StorageTier,
        seed: u64,
    ) -> Result<ObjectLayout> {
        if self.vdev_layouts.len() <= 1 {
            return Ok(base.clone());
        }
        let base_is_vdev = self.vdev_layouts.iter().any(|l| {
            l.devices == base.devices
                && l.data_shards == base.data_shards
                && l.parity_shards == base.parity_shards
        });
        if !base_is_vdev {
            return Ok(base.clone());
        }
        let usage = self
            .inner
            .capacity_usage()?
            .into_iter()
            .map(|u| (u.disk_id, (u.free, u.capacity)))
            .collect::<BTreeMap<_, _>>();
        let observations = self.member_observations().unwrap_or_default();
        let mut candidates: Vec<(ObjectLayout, u128)> = Vec::new();
        for layout in &self.vdev_layouts {
            if !layout
                .devices
                .iter()
                .all(|d| self.inner.available_members.contains(d))
            {
                continue;
            }
            let mut weight = 0u128;
            let mut healthy = true;
            for disk in &layout.devices {
                let Some(&(free, _cap)) = usage.get(disk) else {
                    healthy = false;
                    break;
                };
                let obs = observations.get(disk);
                let status = obs.map_or(crate::types::DiskStatus::Online, |o| o.status);
                let health_factor: u128 = match status {
                    crate::types::DiskStatus::Online => 100,
                    crate::types::DiskStatus::Degraded => 50,
                    crate::types::DiskStatus::Draining => 10,
                    _ => {
                        healthy = false;
                        break;
                    }
                };
                let tier_factor: u128 = match obs.and_then(|o| o.tier) {
                    Some(t) if t == tier => 200,
                    Some(_) => 50,
                    None => 100,
                };
                let user_weight = obs.and_then(|o| o.weight).unwrap_or(1.0).max(0.01);
                let base_weight = u128::from(free) * health_factor * tier_factor / 100;
                weight = weight.saturating_add((base_weight as f64 * user_weight).max(0.0) as u128);
            }
            if healthy && weight > 0 {
                let mut chosen = base.clone();
                chosen.data_shards = layout.data_shards;
                chosen.parity_shards = layout.parity_shards;
                chosen.devices = layout.devices.clone();
                candidates.push((chosen, weight));
            }
        }
        if candidates.is_empty() {
            return Ok(base.clone());
        }
        let total: u128 = candidates.iter().map(|(_, w)| *w).sum();
        if total == 0 {
            return Ok(candidates[0].0.clone());
        }
        let hash =
            crate::util::digest_parts(&[&seed.to_le_bytes(), b"ArgosFS/data-vdev-select/v1"]);
        let mut pick = u128::from(u64::from_le_bytes(hash[..8].try_into().unwrap())) % total;
        for (layout, weight) in candidates {
            if pick < weight {
                return Ok(layout);
            }
            pick -= weight;
        }
        Ok(base.clone())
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
            vdev_layouts: Vec::new(),
            read_ahead: Mutex::new(ReadAheadState::default()),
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
            vdev_layouts: Vec::new(),
            read_ahead: Mutex::new(ReadAheadState::default()),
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
        let ids: Vec<String> = devices.iter().map(|(id, _)| id.clone()).collect();
        let backend = Arc::new(FileBlockBackend::open_loop_exclusive(devices)?);
        let n = ids.len().max(1);
        let m = n / 2;
        let layout = super::super::super::block_tree::ptr::BlockWriteLayout {
            k: n - m,
            m,
            devices: ids,
            compression: crate::types::Compression::Lz4,
            compression_level: 0,
            digest_alg: super::super::super::block_tree::ptr::BlockDigestAlg::Blake3,
            key_epoch: 0,
            key: None,
        };
        let mut fs = Self::initialize(
            TypedMetadata::format(backend, pool, arenas, layout)?,
            regions,
        )?;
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
        let ids: Vec<String> = devices.iter().map(|(id, _)| id.clone()).collect();
        let backend = Arc::new(FileBlockBackend::open_loop_exclusive(devices)?);
        let n = ids.len().max(1);
        let m = n / 2;
        let layout = super::super::super::block_tree::ptr::BlockWriteLayout {
            k: n - m,
            m,
            devices: ids,
            compression: crate::types::Compression::Lz4,
            compression_level: 0,
            digest_alg: super::super::super::block_tree::ptr::BlockDigestAlg::Blake3,
            key_epoch: 0,
            key: None,
        };
        let mut fs = Self::open(TypedMetadata::open(backend, pool, arenas, 0, layout)?)?;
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
        let ids: Vec<String> = devices.iter().map(|(id, _)| id.clone()).collect();
        let backend = Arc::new(FileBlockBackend::open_loop_exclusive(devices)?);
        let n = ids.len().max(1);
        let m = n / 2;
        let layout = super::super::super::block_tree::ptr::BlockWriteLayout {
            k: n - m,
            m,
            devices: ids,
            compression: crate::types::Compression::Lz4,
            compression_level: 0,
            digest_alg: super::super::super::block_tree::ptr::BlockDigestAlg::Blake3,
            key_epoch: 0,
            key: None,
        };
        let mut fs = Self::open_degraded(TypedMetadata::open(backend, pool, arenas, 0, layout)?)?;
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
        self.clear_read_ahead();
        self.inner.set_block_cache(cache);
    }
    pub fn clear_block_cache(&self) -> Result<()> {
        self.clear_read_ahead();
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
        self.clear_read_ahead();
        let result = self.inner.add_key_epoch(passphrase);
        self.clear_read_ahead();
        result
    }
    /// Register the first key epoch. Only an empty graph can take this path;
    /// use `convert_plaintext` for a pool that already holds objects.
    pub fn enable_encryption(&mut self, passphrase: &str) -> Result<u64> {
        self.clear_read_ahead();
        let result = self.inner.enable_encryption(passphrase);
        self.clear_read_ahead();
        result
    }
    /// Register a key epoch and rewrite every plaintext object into `layout`
    /// so a populated pool becomes encrypted. Resumable: an interrupted sweep
    /// keeps its durable cursor and a later call continues from it.
    pub fn convert_plaintext(
        &mut self,
        passphrase: &str,
        layout: ObjectLayout,
    ) -> Result<ConversionReport> {
        self.clear_read_ahead();
        let result = self.inner.convert_plaintext(passphrase, layout);
        self.clear_read_ahead();
        result
    }
    /// Resume the existing plaintext conversion epoch after reopening.
    pub fn resume_plaintext_conversion(
        &mut self,
        epoch: u64,
        layout: ObjectLayout,
    ) -> Result<ConversionReport> {
        self.clear_read_ahead();
        let result = self.inner.convert_with_layout(epoch, layout);
        self.clear_read_ahead();
        result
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
    /// Offline-only grouped scrub checkpoint; each scan page remains bounded.
    pub(crate) fn scrub_checkpointed(
        &mut self,
        page_budget: usize,
        max_pages: usize,
        max_elapsed: std::time::Duration,
    ) -> Result<ScrubProgress> {
        self.flush_pending_metadata()?;
        self.inner
            .scrub_checkpointed(page_budget, max_pages, max_elapsed)
    }
    pub(crate) fn online_scrub_step(
        &mut self,
        budget: usize,
        max_damaged: Option<u64>,
        now: Instant,
    ) -> Result<(ScrubProgress, ScrubPage)> {
        self.flush_pending_metadata()?;
        self.inner.online_scrub_step(budget, max_damaged, now)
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
    pub(in crate::storage::raw) fn rebuild_missing_member(
        &self,
        disk: &str,
        destination: &dyn StorageBackend,
    ) -> Result<ReplacementReport> {
        self.inner.rebuild_missing_member(disk, destination)
    }
    pub(in crate::storage::raw) fn copy_member_shards(
        &self,
        disk: &str,
        destination: &dyn StorageBackend,
    ) -> Result<ReplacementReport> {
        self.inner.copy_member_shards(disk, destination)
    }
    pub fn set_metadata_write_layout(&mut self, layout: &ObjectLayout) -> Result<()> {
        if self.vdev_layouts.len() > 1 {
            let mut layouts = self.vdev_layouts.clone();
            if let Some(pos) = layouts.iter().position(|l| {
                l.devices == layout.devices
                    && l.data_shards == layout.data_shards
                    && l.parity_shards == layout.parity_shards
            }) {
                layouts[pos] = layout.clone();
            } else {
                layouts[0] = layout.clone();
            }
            self.vdev_layouts = layouts.clone();
            return self.inner.set_metadata_write_layouts(&layouts);
        }
        if !self.vdev_layouts.is_empty() {
            self.vdev_layouts[0] = layout.clone();
        }
        self.inner.set_metadata_write_layout(layout)
    }

    /// Install the pool's independent vdev layouts for multi-vdev placement
    /// and block-tree metadata selection.
    pub(in crate::storage::raw) fn configure_vdevs(
        &mut self,
        layouts: Vec<ObjectLayout>,
    ) -> Result<()> {
        if layouts.is_empty() {
            return Ok(());
        }
        self.inner.set_metadata_write_layouts(&layouts)?;
        self.vdev_layouts = layouts;
        Ok(())
    }

    pub fn vdev_layouts(&self) -> &[ObjectLayout] {
        &self.vdev_layouts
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
    pub(in crate::storage::raw) fn metadata_identity(&self) -> (u64, [u8; 32]) {
        (
            self.inner.graph.tree.txid(),
            self.inner.graph.tree.root_hash(),
        )
    }
    /// Membership and erasure-layout changes can invalidate a maintenance
    /// cursor's selected devices.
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
    /// The replacement source is read-only after synchronization. Pin its
    /// original leases while a fault decorator routes destination writes
    /// to a different physical member with the same logical slot.
    pub(in crate::storage::raw) fn pin_replacement_source(
        &mut self,
        backend: Arc<dyn StorageBackend>,
    ) {
        self.inner
            .graph
            .tree
            .block_tree_mut()
            .replace_backend(backend);
        self.inner.graph.tree.sync_block_tree_state();
    }
    #[cfg(test)]
    pub(in crate::storage::raw) fn metadata_backend(&self) -> Arc<dyn StorageBackend> {
        self.inner.graph.tree.backend.clone()
    }
    pub(in crate::storage::raw) fn set_available_members(&mut self, members: BTreeSet<String>) {
        self.inner.available_members = members;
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
        // barrier, and the commit above handles metadata durability. This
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
    /// Persistent pool default deferred-commit policy. Pools created before
    /// the policy record existed, or formatted with defaults, use the
    /// built-in defaults.
    pub fn deferred_commit_policy(&self) -> Result<crate::types::DeferredCommitPolicy> {
        let policy = read::<crate::types::DeferredCommitPolicy>(
            &self.inner.graph.tree,
            deferred_commit_policy_key(),
        )?
        .unwrap_or_default();
        policy.validate().map_err(|e| invalid(&e))?;
        Ok(policy)
    }

    /// Persist the pool default deferred-commit policy. Runtime mount options
    /// may override it without rewriting the pool.
    pub fn set_deferred_commit_policy(
        &mut self,
        policy: crate::types::DeferredCommitPolicy,
    ) -> Result<()> {
        policy.validate().map_err(|e| invalid(&e))?;
        self.flush_pending_metadata()?;
        let mut tx = self.edit()?;
        tx.put(deferred_commit_policy_key(), &policy)?;
        let changes = tx.finish()?;
        self.inner.graph.tree.commit(&changes)?;
        Ok(())
    }

    /// Apply a runtime deferred-commit policy to this mounted engine.
    pub(crate) fn configure_deferred_commit_policy(
        &mut self,
        policy: crate::types::DeferredCommitPolicy,
    ) -> Result<()> {
        self.inner.graph.tree.set_deferred_commit_policy(policy)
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
    pub(crate) fn background_metadata_sync(&mut self) -> Result<()> {
        let start = Instant::now();
        let result = self.inner.graph.tree.background_sync();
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
    /// Fast O(log N) check whether any retired logical nodes or coalesced
    /// data extents are waiting to be reclaimed.
    pub fn has_retired_work(&self) -> Result<bool> {
        self.inner.graph.has_retired()
    }
    /// Drain all eligible retired logical nodes, coalesced data extents, and
    /// retired metadata blocks until no retired logical/data records remain.
    pub fn collect_all(&mut self) -> Result<usize> {
        self.flush_pending_metadata()?;
        let mut total = 0usize;
        let mut empty_rounds = 0usize;
        for _ in 0..4096 {
            if !self.inner.graph.has_retired()? {
                break;
            }
            let step = self.maintenance_step()?;
            total = total.saturating_add(step);
            if step == 0 {
                empty_rounds += 1;
                if empty_rounds >= 2 {
                    break;
                }
            } else {
                empty_rounds = 0;
            }
        }
        Ok(total)
    }
    /// Bounded maintenance after foreground transactions. Rotate only
    /// when retirement records exist, so idle mounts do not write roots.
    pub fn maintenance_step(&mut self) -> Result<usize> {
        self.flush_pending_metadata()?;
        if !self.inner.graph.has_retired()? {
            return Ok(0);
        }
        let collected = self.inner.collect_retired_batch()?;
        if collected != 0 {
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
            staged.push((object.ptr, payloads));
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
                Some(db) => {
                    // A short final source block must never expose bytes past
                    // the cloned range, including on a subsequent extension.
                    if db.length() > count - offset {
                        return Ok(None);
                    }
                    let epoch = db.key_epoch();
                    if db.storage_class != placement.tier
                        || (usize::from(db.ptr.k), usize::from(db.ptr.m))
                            != (placement.data_shards, placement.parity_shards)
                        || epoch != active_epoch
                        || epoch.is_some_and(|epoch| locked.contains(&epoch))
                        || db
                            .ptr
                            .shards
                            .iter()
                            .map(|shard| &shard.disk_id)
                            .collect::<BTreeSet<_>>()
                            != devices
                    {
                        return Ok(None);
                    }
                    mappings.insert(key, db);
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
            .commit_foreground_payloads(changes, std::iter::empty::<(BlockPtr, Vec<Vec<u8>>)>())?;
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
        if self.inner.degraded {
            self.inner.set_metadata_write_layout(layout)?;
        }
        if writes.len() > Self::MAX_COMPOUND_WRITES
            || writes
                .iter()
                .any(|(_, _, data)| data.len() > Self::MAX_COMPOUND_WRITE_BYTES)
            || writes.iter().map(|(_, _, data)| data.len()).sum::<usize>()
                > Self::MAX_COMPOUND_WRITE_BYTES
            || writes.iter().enumerate().any(|(index, (ino, _, _))| {
                writes[..index].iter().any(|(other, _, _)| other == ino)
            })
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
        let mut plan: Vec<(
            BlockKey,
            std::borrow::Cow<'_, [u8]>,
            std::sync::Arc<ObjectLayout>,
        )> = Vec::new();
        for &(ino, offset, data) in writes {
            let mut node = ns::inode(&tx, view, ino)?;
            if node.kind != NamespaceKind::File {
                return Err(ArgosError::IsDirectory(ino.to_string()));
            }
            if data.is_empty() {
                continue;
            }
            accepted_bytes = accepted_bytes.saturating_add(data.len());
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
                let selected = self.select_vdev_layout(
                    layout,
                    node.storage_class,
                    ino.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ start.rotate_left(17),
                )?;
                let placement = std::sync::Arc::new(preferred_layout(
                    &selected,
                    &observations,
                    node.storage_class,
                    ino,
                ));
                plan.push((key, bytes, placement));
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
        // Pass 2: allocate extents and build inline DataBlock (`BlockPtr`) mappings.
        for (index, (key, bytes, placement)) in plan.into_iter().enumerate() {
            let (db, payloads) = match encoded[index].take() {
                Some((encoding, payloads)) => self
                    .inner
                    .stage_preencoded_record(&mut tx, &bytes, encoding, payloads)?,
                None => self
                    .inner
                    .stage_native_record(&mut tx, &bytes, &placement)?,
            };
            for payload in &payloads {
                total_payload = total_payload
                    .checked_add(payload.len())
                    .filter(|n| *n <= MAX_PAYLOAD)
                    .ok_or_else(|| invalid("compound encoded payload budget exceeded"))?;
            }
            staged.push((db.ptr.clone(), payloads));
            mappings.insert(key, db);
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
            let Some(db) = self.inner.graph.lookup(view, key)? else {
                continue;
            };
            let len = db.length();
            if start >= len {
                continue;
            }
            if start == 0 && stop >= len {
                detach.push(block);
                continue;
            }
            let mut bytes = self
                .inner
                .read_plain(view, key)?
                .ok_or_else(|| corrupt("missing punch boundary mapping"))?;
            if stop >= len {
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
            let (db, payloads) = self
                .inner
                .stage_native(&mut tx, view, key, &bytes, &placement)?;
            staged.push((db.ptr, payloads));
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
                    let selected = self.select_vdev_layout(
                        layout,
                        inode.storage_class,
                        ino.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ start.rotate_left(17),
                    )?;
                    let placement = preferred_layout(
                        &selected,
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

    fn read_ahead_windows(&self) -> (u64, u64) {
        let min_window = READ_AHEAD_BYTES
            .min(self.block_size.saturating_mul(READ_AHEAD_BLOCKS))
            .max(self.block_size);
        let max_window = READ_AHEAD_MAX_BYTES
            .min(self.block_size.saturating_mul(READ_AHEAD_MAX_BLOCKS))
            .max(min_window);
        (min_window, max_window)
    }

    fn clear_read_ahead(&self) {
        let mut state = self.read_ahead.lock();
        state.pending_bytes = 0;
        state.views.clear();
    }

    fn read_ahead_covers(&self, view: &str, ino: u64, offset: u64) -> bool {
        self.read_ahead
            .lock()
            .views
            .get(view)
            .and_then(|streams| streams.get(&ino))
            .is_some_and(|stream| offset < stream.prefetched_until)
    }

    fn read_ahead_range(
        &self,
        view: &str,
        ino: u64,
        offset: u64,
        end: u64,
        file_size: u64,
    ) -> Option<(u64, u64)> {
        let (min_window, max_window) = self.read_ahead_windows();
        let mut state = self.read_ahead.lock();
        state.clock = state.clock.wrapping_add(1);
        let clock = state.clock;
        let exists = state
            .views
            .get(view)
            .is_some_and(|streams| streams.contains_key(&ino));
        if !exists {
            let count: usize = state.views.values().map(BTreeMap::len).sum();
            if count >= READ_AHEAD_STREAMS {
                let mut victim = None;
                for (victim_view, streams) in &state.views {
                    for (&victim_ino, stream) in streams {
                        if victim
                            .as_ref()
                            .is_none_or(|(last_used, _, _)| stream.last_used < *last_used)
                        {
                            victim = Some((stream.last_used, victim_view.clone(), victim_ino));
                        }
                    }
                }
                if let Some((_, victim_view, victim_ino)) = victim {
                    let removed = state
                        .views
                        .get_mut(&victim_view)
                        .and_then(|streams| streams.remove(&victim_ino));
                    if let Some(removed) = removed {
                        state.pending_bytes =
                            state.pending_bytes.saturating_sub(removed.pending_bytes);
                        if state
                            .views
                            .get(&victim_view)
                            .is_some_and(BTreeMap::is_empty)
                        {
                            state.views.remove(&victim_view);
                        }
                    }
                }
            }
            state
                .views
                .entry(view.to_owned())
                .or_default()
                .entry(ino)
                .or_default();
        }
        let stream = state
            .views
            .get_mut(view)
            .and_then(|streams| streams.get_mut(&ino))
            .expect("read-ahead stream");
        if stream.window == 0 {
            stream.window = min_window;
            stream.last_size = min_window;
        }
        let mut continuing = false;
        let mut forward_gap = false;
        if stream.last_end != 0 && end > stream.last_end {
            if offset <= stream.last_end {
                continuing = true;
            } else if offset < stream.prefetched_until
                || (offset.saturating_sub(stream.last_end) <= READ_AHEAD_MAX_GAP
                    && stream.forward_streak >= 2)
            {
                continuing = true;
                forward_gap = true;
            }
        }
        stream.last_used = clock;
        if !continuing {
            let was_forward = stream.last_end != 0
                && offset > stream.last_end
                && offset.saturating_sub(stream.last_end) <= READ_AHEAD_MAX_GAP;
            stream.forward_streak = if was_forward {
                stream.forward_streak.saturating_add(1).min(2)
            } else {
                0
            };
            stream.last_end = end;
            stream.prefetched_until = end;
            stream.window = min_window;
            stream.last_size = min_window;
            return None;
        }
        stream.last_end = stream.last_end.max(end);
        if forward_gap {
            stream.forward_streak = stream.forward_streak.saturating_add(1).min(2);
        }
        if file_size <= end || stream.prefetched_until > end.saturating_add(stream.last_size / 2) {
            return None;
        }
        let size = stream.window;
        let aligned_start =
            end.saturating_add(self.block_size - 1) / self.block_size * self.block_size;
        let start = stream.prefetched_until.max(aligned_start);
        let stop = start.saturating_add(size).min(file_size);
        if stop <= start {
            return None;
        }
        stream.prefetched_until = stop;
        stream.last_size = stop - start;
        stream.window = stream
            .window
            .saturating_mul(2)
            .clamp(min_window, max_window);
        Some((start, stop))
    }

    fn pending_matches(item: &PrefetchedBlock, db: &DataBlock) -> bool {
        item.data.len() == db.ptr.logical_size as usize
            && item.object == db.object
            && item.alg == db.ptr.digest_alg
            && item.digest == db.ptr.logical_digest
            && db.key_epoch().is_none()
    }

    fn copy_prefetched_range(
        &self,
        view: &str,
        ino: u64,
        block_start: u64,
        db: &DataBlock,
        within: usize,
        dst: &mut [u8],
    ) -> bool {
        let state = self.read_ahead.lock();
        let Some(item) = state
            .views
            .get(view)
            .and_then(|streams| streams.get(&ino))
            .and_then(|stream| stream.pending.get(&block_start))
        else {
            return false;
        };
        if !Self::pending_matches(item, db) || within >= item.data.len() {
            return false;
        }
        let n = dst.len().min(item.data.len() - within);
        dst[..n].copy_from_slice(&item.data[within..within + n]);
        true
    }

    /// Copy a demanded plaintext block subrange directly from the decoded
    /// block cache (L1, promoted prefetch or L2). This avoids cloning the
    /// whole 64 KiB block into a temporary Vec on every cache hit.
    fn copy_cached_range(&self, db: &DataBlock, within: usize, dst: &mut [u8]) -> bool {
        if db.key_epoch().is_some() || dst.is_empty() {
            return false;
        }
        let Some(cache) = &self.inner.block_cache else {
            return false;
        };
        let expected = db.ptr.logical_size as usize;
        // A short stored block can be followed by a hole after file
        // extension. Copy only its data and keep the zeroed output tail.
        let start = within.min(expected);
        let len = dst.len().min(expected - start);
        let digest = db.digest_string();
        let key = format!("object:{}:{digest}", db.object);
        cache.copy_range(&key, Some(&digest), expected, start, &mut dst[..len])
    }

    fn has_prefetched(&self, view: &str, ino: u64, block_start: u64, db: &DataBlock) -> bool {
        let state = self.read_ahead.lock();
        state
            .views
            .get(view)
            .and_then(|streams| streams.get(&ino))
            .and_then(|stream| stream.pending.get(&block_start))
            .is_some_and(|item| Self::pending_matches(item, db))
    }

    fn store_prefetched(&self, view: &str, ino: u64, entries: Vec<(u64, PrefetchedBlock)>) {
        if entries.is_empty() {
            return;
        }
        let mut state = self.read_ahead.lock();
        for (block_start, item) in entries {
            let len = item.data.len();
            if len > READ_AHEAD_PENDING_STREAM_BYTES {
                continue;
            }
            while state.pending_bytes.saturating_add(len) > READ_AHEAD_PENDING_BYTES {
                let mut victim = None;
                for (victim_view, streams) in &state.views {
                    for (&victim_ino, stream) in streams {
                        if stream.pending_bytes == 0 || (victim_view == view && victim_ino == ino) {
                            continue;
                        }
                        if victim
                            .as_ref()
                            .is_none_or(|(last_used, _, _)| stream.last_used < *last_used)
                        {
                            victim = Some((stream.last_used, victim_view.clone(), victim_ino));
                        }
                    }
                }
                let Some((_, victim_view, victim_ino)) = victim else {
                    break;
                };
                let freed = state
                    .views
                    .get_mut(&victim_view)
                    .and_then(|streams| streams.get_mut(&victim_ino))
                    .map_or(0, |stream| {
                        let freed = stream.pending_bytes;
                        stream.pending.clear();
                        stream.pending_order.clear();
                        stream.pending_bytes = 0;
                        freed
                    });
                if freed == 0 {
                    break;
                }
                state.pending_bytes = state.pending_bytes.saturating_sub(freed);
            }
            let stream_bytes = state
                .views
                .get(view)
                .and_then(|streams| streams.get(&ino))
                .map_or(0, |stream| stream.pending_bytes);
            let other_bytes = state.pending_bytes.saturating_sub(stream_bytes);
            let cap = READ_AHEAD_PENDING_STREAM_BYTES
                .min(READ_AHEAD_PENDING_BYTES.saturating_sub(other_bytes));
            if !state
                .views
                .get(view)
                .is_some_and(|streams| streams.contains_key(&ino))
            {
                continue;
            }
            let (added, removed) = {
                let stream = state
                    .views
                    .get_mut(view)
                    .and_then(|streams| streams.get_mut(&ino))
                    .expect("existing read-ahead stream");
                let mut removed = 0usize;
                if let Some(old) = stream.pending.remove(&block_start) {
                    removed += old.data.len();
                    stream.pending_bytes = stream.pending_bytes.saturating_sub(old.data.len());
                }
                while stream.pending_bytes.saturating_add(len) > cap {
                    let Some(old_key) = stream.pending_order.pop_front() else {
                        break;
                    };
                    if let Some(old) = stream.pending.remove(&old_key) {
                        removed += old.data.len();
                        stream.pending_bytes = stream.pending_bytes.saturating_sub(old.data.len());
                    }
                }
                if stream.pending_bytes.saturating_add(len) > cap {
                    (0, removed)
                } else {
                    stream.pending.insert(block_start, item);
                    stream.pending_order.push_back(block_start);
                    stream.pending_bytes = stream.pending_bytes.saturating_add(len);
                    (len, removed)
                }
            };
            state.pending_bytes = state.pending_bytes.saturating_add(added);
            state.pending_bytes = state.pending_bytes.saturating_sub(removed);
        }
    }

    /// Best-effort asynchronous decoded read-ahead, held under the same read
    /// ownership as ordinary reads. Re-resolve the current mapping; never
    /// retain raw extent pointers across a write, relocation, encryption
    /// transition or reclaim.
    pub(crate) fn prefetch_at(&self, view: &str, ino: u64, offset: u64, length: u64) -> Result<()> {
        let Some(cache) = &self.inner.block_cache else {
            return Ok(());
        };
        if self.read_ahead_covers(view, ino, offset) {
            return Ok(());
        }
        let node = ns::inode(&self.edit()?, view, ino)?;
        if node.kind != NamespaceKind::File {
            return Ok(());
        }
        if self.inner.active_key_epoch()?.is_some() {
            return Ok(());
        }
        let end = offset
            .saturating_add(length.min(self.block_size.saturating_mul(PREFETCH_WINDOW_BLOCKS)))
            .min(node.size);
        let mut start = offset / self.block_size * self.block_size;
        let mut batch = Vec::new();
        while start < end {
            if let Some(db) = self.inner.graph.lookup(
                view,
                BlockKey {
                    inode: ino,
                    offset: start,
                },
            )? {
                if db.external_layout.is_none() && db.key_epoch().is_none() {
                    batch.push(db);
                }
            }
            start = start
                .checked_add(self.block_size)
                .ok_or_else(|| invalid("read-ahead block range overflow"))?;
        }
        if batch.is_empty() {
            return Ok(());
        }
        // Resolve all metadata first: a lookup failure must leave no claims.
        let mut claimed = Vec::new();
        let refs = batch
            .iter()
            .map(|db| {
                let key = format!("object:{}:{}", db.object, db.digest_string());
                let needed = cache.claim_prefetch(&key, db.ptr.logical_size as usize);
                if needed {
                    claimed.push(key);
                }
                (db, needed)
            })
            .collect::<Vec<_>>();
        let result = self.inner.prefetch_data_blocks(&refs);
        for key in claimed {
            cache.finish_prefetch(&key);
        }
        result
    }

    pub fn read_at(&self, view: &str, ino: u64, offset: u64, length: usize) -> Result<Vec<u8>> {
        self.read_at_internal(view, ino, offset, length, true)
    }

    /// Demand-only read used by the FUSE frontend, which performs its own
    /// asynchronous look-ahead. It never blocks the caller on speculative
    /// blocks; prefetched blocks already in the volatile cache are promoted
    /// normally by `materialize_blocks`.
    pub(crate) fn read_at_demand(
        &self,
        view: &str,
        ino: u64,
        offset: u64,
        length: usize,
    ) -> Result<Vec<u8>> {
        self.read_at_internal(view, ino, offset, length, false)
    }

    fn read_at_internal(
        &self,
        view: &str,
        ino: u64,
        offset: u64,
        length: usize,
        speculative: bool,
    ) -> Result<Vec<u8>> {
        let node = ns::inode(&self.edit()?, view, ino)?;
        if node.kind != NamespaceKind::File {
            return Err(ArgosError::IsDirectory(ino.to_string()));
        }
        if length > MAX_PAYLOAD {
            return Err(invalid("read budget exceeded"));
        }
        let count = (node.size.saturating_sub(offset)).min(length as u64) as usize;
        if count == 0 {
            return Ok(Vec::new());
        }
        let end = offset.saturating_add(count as u64);
        let plaintext = self.inner.active_key_epoch()?.is_none();
        let cache_read_ahead = speculative && plaintext && self.inner.block_cache.is_some();
        let mut output = vec![0; count];
        let mut requested_blocks: Vec<(u64, DataBlock, usize, usize, usize, bool)> = Vec::new();
        let mut block_start = offset / self.block_size * self.block_size;
        while block_start < end {
            if let Some(db) = self.inner.graph.lookup(
                view,
                BlockKey {
                    inode: ino,
                    offset: block_start,
                },
            )? {
                let within = if block_start < offset {
                    (offset - block_start) as usize
                } else {
                    0
                };
                let out_pos = if block_start < offset {
                    0
                } else {
                    (block_start - offset) as usize
                };
                let amount = (self.block_size as usize)
                    .saturating_sub(within)
                    .min(count.saturating_sub(out_pos));
                let copied = plaintext
                    && amount > 0
                    && (self.copy_prefetched_range(
                        view,
                        ino,
                        block_start,
                        &db,
                        within,
                        &mut output[out_pos..out_pos + amount],
                    ) || self.copy_cached_range(
                        &db,
                        within,
                        &mut output[out_pos..out_pos + amount],
                    ));
                // Keep already-copied blocks in the list as spacers so a
                // large request can still coalesce contiguous shard runs
                // across them instead of splitting the physical I/O.
                requested_blocks.push((block_start, db, within, out_pos, amount, !copied));
            }
            block_start = block_start
                .checked_add(self.block_size)
                .ok_or_else(|| invalid("file block range overflow"))?;
        }
        let mut prefetch_blocks: Vec<(u64, DataBlock)> = Vec::new();
        if cache_read_ahead {
            if let Some((start, stop)) = self.read_ahead_range(view, ino, offset, end, node.size) {
                let mut block_start = start / self.block_size * self.block_size;
                while block_start < stop {
                    if let Some(db) = self.inner.graph.lookup(
                        view,
                        BlockKey {
                            inode: ino,
                            offset: block_start,
                        },
                    )? {
                        if db.key_epoch().is_none()
                            && !self.has_prefetched(view, ino, block_start, &db)
                        {
                            prefetch_blocks.push((block_start, db));
                        }
                    }
                    block_start = block_start
                        .checked_add(self.block_size)
                        .ok_or_else(|| invalid("read-ahead block range overflow"))?;
                }
            }
        }
        if requested_blocks.iter().any(|entry| entry.5) || !prefetch_blocks.is_empty() {
            let requested_count = requested_blocks.len();
            let combined = {
                let mut refs = Vec::with_capacity(requested_count + prefetch_blocks.len());
                refs.extend(
                    requested_blocks
                        .iter()
                        .map(|(_, db, _, _, _, needed)| (db, *needed)),
                );
                refs.extend(prefetch_blocks.iter().map(|(_, db)| (db, true)));
                self.inner.materialize_blocks_marked(&refs, requested_count)
            };
            let mut requested_decoded: Vec<Option<Vec<u8>>> = Vec::new();
            let mut prefetched_decoded: Vec<Vec<u8>> = Vec::new();
            match combined {
                Ok(decoded) => {
                    let mut decoded = decoded.into_iter();
                    requested_decoded.extend(decoded.by_ref().take(requested_count));
                    prefetched_decoded.extend(decoded.flatten());
                }
                Err(error) => {
                    if !requested_blocks.iter().any(|entry| entry.5) {
                        // A readahead failure must not fail a read whose
                        // requested blocks were already satisfied elsewhere.
                    } else if prefetch_blocks.is_empty() {
                        return Err(error);
                    } else {
                        let refs = requested_blocks
                            .iter()
                            .map(|(_, db, _, _, _, needed)| (db, *needed))
                            .collect::<Vec<_>>();
                        requested_decoded = self
                            .inner
                            .materialize_blocks_marked(&refs, requested_count)?;
                    }
                }
            }
            for ((_, _, within, out_pos, amount, _), data) in
                requested_blocks.into_iter().zip(requested_decoded)
            {
                if let Some(data) = data {
                    if within < data.len() && amount > 0 {
                        let n = amount.min(data.len() - within);
                        output[out_pos..out_pos + n].copy_from_slice(&data[within..within + n]);
                    }
                }
            }
            if cache_read_ahead {
                let mut pending_entries = Vec::with_capacity(prefetched_decoded.len());
                for ((block_start, db), data) in prefetch_blocks.into_iter().zip(prefetched_decoded)
                {
                    pending_entries.push((
                        block_start,
                        PrefetchedBlock {
                            object: db.object,
                            alg: db.ptr.digest_alg,
                            digest: db.ptr.logical_digest,
                            data,
                        },
                    ));
                }
                self.store_prefetched(view, ino, pending_entries);
            }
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
                    bytes = bytes.saturating_add(mapping.length());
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
            let db = self
                .inner
                .graph
                .lookup(
                    "live",
                    BlockKey {
                        inode: node.id,
                        offset: at,
                    },
                )?
                .ok_or_else(|| corrupt("missing tier candidate"))?;
            let disks = db
                .ptr
                .shards
                .iter()
                .map(|s| &s.disk_id)
                .collect::<BTreeSet<_>>();
            if disks == desired
                && (usize::from(db.ptr.k), usize::from(db.ptr.m))
                    == (next.data_shards, next.parity_shards)
            {
                if db.storage_class != to {
                    skipped = true;
                }
                continue;
            }
            let member_tier = |id: &str| {
                observations
                    .get(id)
                    .and_then(|o| o.tier)
                    .unwrap_or_default()
            };
            let old_preferred = disks.iter().filter(|id| member_tier(id) == to).count();
            let new_preferred = desired.iter().filter(|id| member_tier(id) == to).count();
            let old_parity = usize::from(db.ptr.m);
            if new_preferred * disks.len() <= old_preferred * desired.len()
                || next.parity_shards < old_parity
            {
                skipped = true;
                continue;
            }
            let shard_bytes = db
                .length()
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
            if read::<u64>(&self.inner.graph.tree, id_key(SHARED_REF, db.ptr.block_id))?.is_some() {
                skipped = true;
                continue;
            }
            self.inner.reencode_object(db.object, &next)?;
            moved = db.length();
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

    /// Only existing mapped data blocks are walked, including for large sparse
    /// files. Uses inline `BlockPtr` directly — zero `OBJECT` lookups.
    fn dedup_signature(&self, ino: u64, size: u64) -> Result<[u8; 32]> {
        let mut hash = blake3::Hasher::new();
        self.inner.visit_live_mappings(Some(ino), |key, db| {
            if key.offset >= size {
                return Ok(());
            }
            hash.update(&key.offset.to_le_bytes());
            hash.update(&db.length().to_le_bytes());
            hash.update(&[db.ptr.digest_alg.to_wire()]);
            hash.update(&db.ptr.logical_digest);
            hash.update(&db.ptr.k.to_le_bytes());
            hash.update(&db.ptr.m.to_le_bytes());
            hash.update(&[db.storage_class as u8]);
            hash.update(&db.ptr.key_epoch.to_le_bytes());
            let devices = db
                .ptr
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
            let Some(db) = self.match_dedup_block(source, target, verified)? else {
                continue;
            };
            let len = db.length();
            updates.insert(target, db);
            total += 1;
            bytes = bytes.saturating_add(len);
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
    ) -> Result<Option<DataBlock>> {
        let a = self
            .inner
            .graph
            .lookup("live", source)?
            .ok_or_else(|| corrupt("missing dedup source"))?;
        let Some(b) = self.inner.graph.lookup("live", target)? else {
            return Ok(None);
        };
        if a.ptr.block_id == b.ptr.block_id
            || a.length() != b.length()
            || a.ptr.digest_alg != b.ptr.digest_alg
            || a.ptr.logical_digest != b.ptr.logical_digest
        {
            return Ok(None);
        }
        // Never change a file's existing redundancy, encryption epoch,
        // or tier placement as a side effect of deduplication.
        if a.storage_class != b.storage_class
            || a.ptr.k != b.ptr.k
            || a.ptr.m != b.ptr.m
            || a.ptr.key_epoch != b.ptr.key_epoch
            || a.ptr
                .shards
                .iter()
                .map(|s| &s.disk_id)
                .collect::<BTreeSet<_>>()
                != b.ptr
                    .shards
                    .iter()
                    .map(|s| &s.disk_id)
                    .collect::<BTreeSet<_>>()
        {
            return Ok(None);
        }
        if verified.insert(a.object) {
            self.inner
                .read_plain("live", source)?
                .ok_or_else(|| corrupt("missing retained dedup payload"))?;
        }
        Ok(Some(a))
    }

    fn publish_shared_mappings(&mut self, updates: BTreeMap<BlockKey, DataBlock>) -> Result<()> {
        let mut tx = self.edit()?;
        tx.replace_mappings_batch("live", updates)?;
        let changes = tx.finish()?;
        self.inner.graph.tree.commit(&changes)?;
        Ok(())
    }

    /// A tier change with conflicting live owners must copy the affected
    /// block, not relocate the original out from under another inode.
    fn split_object_placement(&mut self, keys: &[BlockKey], layout: &ObjectLayout) -> Result<()> {
        let data = self
            .inner
            .read_plain("live", keys[0])?
            .ok_or_else(|| corrupt("missing shared object during migration"))?;
        self.inner.ensure_data_barrier()?;
        let mut tx = self.edit()?;
        let (db, payloads) = self.inner.stage_native_record(&mut tx, &data, layout)?;
        tx.replace_mappings_batch(
            "live",
            keys.iter()
                .take(256)
                .map(|key| (*key, db.clone()))
                .collect(),
        )?;
        let changes = tx.finish_foreground()?;
        self.inner
            .commit_foreground_payloads(changes, std::iter::once((db.ptr.clone(), payloads)))?;
        self.flush_pending_metadata()?;
        for page in keys[256.min(keys.len())..].chunks(256) {
            self.publish_shared_mappings(page.iter().map(|key| (*key, db.clone())).collect())?;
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
            for (object, (current, keys)) in objects {
                let expected = (next.data_shards, next.parity_shards);
                let actual = (usize::from(current.ptr.k), usize::from(current.ptr.m));
                let disks = current
                    .ptr
                    .shards
                    .iter()
                    .map(|s| s.disk_id.as_str())
                    .collect::<BTreeSet<_>>();
                let desired = next
                    .devices
                    .iter()
                    .map(String::as_str)
                    .collect::<BTreeSet<_>>();
                if actual == expected && disks == desired && current.storage_class == to {
                    continue;
                }
                let split = if read::<u64>(
                    &self.inner.graph.tree,
                    id_key(SHARED_REF, current.ptr.block_id),
                )?
                .is_some()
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
