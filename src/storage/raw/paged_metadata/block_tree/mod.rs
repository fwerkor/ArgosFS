//! ZFS-style copy-on-write metadata tree with shared block allocation and
//! self-describing erasure-coded `BlockPtr`s.
//!
//! Metadata blocks and data blocks share the exact same per-member physical
//! `DataRegion` free space (`REGION` domain 8 and `FREE` domain 9), checksum,
//! compression, encryption, scrub, rebuild, and deferred-reclamation paths.
//! Only a tiny 256 KiB certified root ring is replicated on every member.
pub mod alloc;
pub mod metaslab;
pub mod node;
pub mod ptr;
pub mod root;

use self::alloc::{
    deadlist_key, deadlist_prefix, meta_prefix, retire_meta_key, snap_index_key, usage_key,
    RetiredMetaBlock, SpaceOverlay, META_RETIRE_DOMAIN,
};
use self::node::{BlockNode, BlockValue, BLOB_MAX, INLINE_MAX};
#[cfg(feature = "sha256-checksums")]
use self::ptr::BlockDigestAlg;
use self::ptr::{BlockPtr, BlockWriteLayout, EXTENT_ALIGN};
use self::root::{
    compute_logical_hash, elect_root, pool_namespace, BlockCert, BlockRoot, RootMember,
    ROOT_RING_BYTES,
};
use crate::backend::StorageBackend;
use crate::error::{ArgosError, Result};
use crate::storage::raw::paged_metadata::objects::{DataRegion, DataUsage, ReplacementReport};
use crate::storage::raw::paged_metadata::typed::{decode_record, encode_binary_record};
use crate::storage::raw::paged_metadata::wire::{Hash, MetadataFeatures, TreeKey, TypedKey};
use crate::storage::raw::paged_metadata::{
    Arena, CommitIo, CommitReport, ReplicaHealth, ScanOrder, ScanPage, ScanWindow, SnapshotEdit,
    SnapshotInfo, TreeChanges, SNAPSHOT_DOMAIN, SNAPSHOT_PIN_DOMAIN,
};
use crate::types::PhysicalExtent;
use parking_lot::Mutex;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound;
use std::sync::Arc;

pub(crate) const ROOT_RING_SIZE: u64 = ROOT_RING_BYTES;
const NODE_CACHE_BUDGET_BYTES: usize = 256 * 1024 * 1024;
/// Foreground commits reclaim only a small metadata/data batch.  On an aged,
/// fragmented tree, reclaiming hundreds of retired metadata blocks per commit
/// rewrites thousands of FREE/RETIRE/FREE-index pages for even a tiny edit
/// (and read-side lock-file commits paid that amplification too).
pub(crate) const AUTO_RECLAIM_BATCH: usize = 64;
/// Explicit/background maintenance drains retirement in larger batches so
/// space reclamation stays prompt without charging every foreground commit.
pub(crate) const MAINTENANCE_RECLAIM_BATCH: usize = 2048;

fn corrupt(message: impl Into<String>) -> ArgosError {
    ArgosError::CorruptedMetadata(message.into())
}

#[derive(Clone, Debug, Default, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct MetadataScrubReport {
    pub scanned: u64,
    pub damaged: u64,
    pub repaired: u64,
    pub failed: u64,
    pub failures: Vec<(u64, String)>,
}

type NodeCacheKey = (u64, [u8; 32]);

struct NodeCacheEntry {
    charge: usize,
    tick: u64,
    node: Arc<BlockNode>,
}

#[derive(Default)]
struct NodeCache {
    entries: BTreeMap<NodeCacheKey, NodeCacheEntry>,
    order: BTreeMap<u64, NodeCacheKey>,
    clock: u64,
    bytes: usize,
}

impl NodeCache {
    fn next_tick(&mut self) -> u64 {
        self.clock = self.clock.wrapping_add(1);
        self.clock
    }

    fn get(&mut self, key: &NodeCacheKey) -> Option<Arc<BlockNode>> {
        let old_tick = self.entries.get(key)?.tick;
        self.order.remove(&old_tick);
        let tick = self.next_tick();
        let entry = self.entries.get_mut(key)?;
        entry.tick = tick;
        let node = Arc::clone(&entry.node);
        self.order.insert(tick, *key);
        Some(node)
    }

    fn insert(&mut self, key: NodeCacheKey, charge: usize, node: Arc<BlockNode>) {
        if charge > NODE_CACHE_BUDGET_BYTES || self.entries.contains_key(&key) {
            return;
        }
        while self.bytes.saturating_add(charge) > NODE_CACHE_BUDGET_BYTES {
            let Some((_, oldest)) = self.order.pop_first() else {
                break;
            };
            if let Some(old) = self.entries.remove(&oldest) {
                self.bytes = self.bytes.saturating_sub(old.charge);
            }
        }
        let tick = self.next_tick();
        self.bytes = self.bytes.saturating_add(charge);
        self.order.insert(tick, key);
        self.entries
            .insert(key, NodeCacheEntry { charge, tick, node });
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
        self.clock = 0;
        self.bytes = 0;
    }
}

#[derive(Clone)]
pub struct BlockTree {
    backend: Arc<dyn StorageBackend>,
    pool: [u8; 16],
    namespace: Hash,
    configured_members: usize,
    quorum: usize,
    epoch: u64,
    members: Vec<RootMember>,
    available: BTreeSet<String>,
    current: BlockRoot,
    write_layout: BlockWriteLayout,
    /// All active vdev layouts eligible for new metadata blocks. Single-vdev
    /// pools have one entry; multi-vdev pools choose weighted by free space.
    write_layouts: Vec<BlockWriteLayout>,
    keys: BTreeMap<u64, [u8; 32]>,
    cache: Arc<Mutex<NodeCache>>,
    reclaim_data_extents: bool,
    fenced: bool,
    readonly: Option<String>,
}

impl BlockTree {
    pub fn format(
        backend: Arc<dyn StorageBackend>,
        pool: [u8; 16],
        arenas: Vec<Arena>,
        write_layout: BlockWriteLayout,
    ) -> Result<Self> {
        write_layout.validate()?;
        if arenas.is_empty() {
            return Err(ArgosError::Invalid(
                "block tree requires at least one voting member".into(),
            ));
        }
        let configured_members = arenas.len();
        let quorum = configured_members / 2 + 1;
        let namespace = pool_namespace(pool);
        let initial = BlockRoot::empty(0);
        let mut members = Vec::with_capacity(arenas.len());
        let mut available = backend
            .list_devices()?
            .into_iter()
            .filter(|d| d.status == crate::types::DiskStatus::Online)
            .map(|d| d.device_id)
            .collect::<BTreeSet<_>>();
        for arena in arenas {
            available.insert(arena.disk_id.clone());
            members.push(RootMember::format(&*backend, arena, namespace, &initial)?);
        }
        let write_layouts = vec![write_layout.clone()];
        Ok(Self {
            backend,
            pool,
            namespace,
            configured_members,
            quorum,
            epoch: 0,
            members,
            available,
            current: initial,
            write_layout,
            write_layouts,
            keys: BTreeMap::new(),
            cache: Arc::new(Mutex::new(NodeCache::default())),
            reclaim_data_extents: true,
            fenced: false,
            readonly: None,
        })
    }

    pub fn open(
        backend: Arc<dyn StorageBackend>,
        pool: [u8; 16],
        arenas: Vec<Arena>,
        max_epoch: u64,
        write_layout: BlockWriteLayout,
    ) -> Result<Self> {
        write_layout.validate()?;
        if arenas.is_empty() {
            return Err(ArgosError::Invalid(
                "block tree requires at least one configured member".into(),
            ));
        }
        let configured_members = arenas.len();
        let quorum = configured_members / 2 + 1;
        let namespace = pool_namespace(pool);
        let mut members = Vec::new();
        let mut available = BTreeSet::new();
        for arena in arenas {
            match RootMember::open(&*backend, arena.clone(), namespace, max_epoch) {
                Ok(member) => {
                    available.insert(member.arena.disk_id.clone());
                    members.push(member);
                }
                Err(err @ ArgosError::IncompatibleFormat(_)) => return Err(err),
                Err(err) if err.is_fatal_device_error() => {
                    // The write layout is the set of members the caller
                    // expects to be present. A member in that set whose root
                    // ring cannot be read must stay in `members` as an empty
                    // repair target, so the all-member barrier can rewrite the
                    // current root (or report a device-specific failure).
                    // Dropping it here leaves a non-degraded pool that opens
                    // but cannot write. Arenas deliberately left out of the
                    // layout (missing/degraded replacement) are skipped so
                    // replacement can operate on the survivors.
                    if write_layout.devices.iter().any(|d| d == &arena.disk_id) {
                        members.push(RootMember::unreadable(arena.clone())?);
                    }
                }
                Err(_) => {}
            }
        }
        let current = elect_root(&members, configured_members)?;
        current.validate_features(false)?;
        #[cfg(feature = "sha256-checksums")]
        let mut write_layout = write_layout;
        #[cfg(feature = "sha256-checksums")]
        if current.features.compat & MetadataFeatures::PREFER_SHA256 != 0 {
            write_layout.digest_alg = BlockDigestAlg::Sha256;
        }
        let readonly = match current.validate_features(true) {
            Ok(()) => None,
            Err(ArgosError::ReadonlyRequired(msg)) => Some(msg),
            Err(err) => return Err(err),
        };
        let volunteer_devices = backend
            .list_devices()
            .ok()
            .unwrap_or_default()
            .into_iter()
            .filter(|d| d.status == crate::types::DiskStatus::Online)
            .map(|d| d.device_id)
            .collect::<BTreeSet<_>>();
        let mut available = if volunteer_devices.is_empty() {
            available
        } else {
            volunteer_devices
        };
        for member in &members {
            available.insert(member.arena.disk_id.clone());
        }
        let write_layouts = vec![write_layout.clone()];
        let tree = Self {
            backend,
            pool,
            namespace,
            configured_members,
            quorum,
            epoch: max_epoch,
            members,
            available,
            current,
            write_layout,
            write_layouts,
            keys: BTreeMap::new(),
            cache: Arc::new(Mutex::new(NodeCache::default())),
            reclaim_data_extents: true,
            fenced: false,
            readonly,
        };
        // Verify root block readability on open when non-empty.
        if let Some(root_ptr) = &tree.current.tree {
            let node = tree.read_node(root_ptr)?;
            if !matches!(&*node, BlockNode::Catalog(_)) {
                return Err(corrupt("block tree root is not a catalog node"));
            }
        }
        Ok(tree)
    }

    pub fn txid(&self) -> u64 {
        self.current.txid
    }

    pub fn root_hash(&self) -> Hash {
        self.current.logical_hash
    }

    pub fn current_identity(&self) -> (u64, Hash) {
        self.current.identity()
    }

    pub fn features(&self) -> MetadataFeatures {
        self.current.features
    }

    pub fn configured_members(&self) -> usize {
        self.configured_members
    }

    pub fn present_members(&self) -> usize {
        self.members.len()
    }

    pub(crate) fn arenas(&self) -> Vec<Arena> {
        self.members.iter().map(|m| m.arena.clone()).collect()
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    pub fn fenced(&self) -> bool {
        self.fenced
    }

    pub fn set_fenced(&mut self, fenced: bool) {
        self.fenced = fenced;
    }

    pub fn readonly(&self) -> Option<&str> {
        self.readonly.as_deref()
    }

    pub fn backend(&self) -> &Arc<dyn StorageBackend> {
        &self.backend
    }

    pub fn replace_backend(&mut self, backend: Arc<dyn StorageBackend>) {
        self.backend = backend;
    }

    pub fn write_layout(&self) -> &BlockWriteLayout {
        &self.write_layout
    }

    pub fn set_write_layout(&mut self, layout: BlockWriteLayout) -> Result<()> {
        layout.validate()?;
        self.write_layout = layout.clone();
        self.write_layouts = vec![layout];
        Ok(())
    }

    /// Register all independent vdev layouts eligible for new metadata blocks.
    pub fn set_write_layouts(&mut self, layouts: Vec<BlockWriteLayout>) -> Result<()> {
        if layouts.is_empty() {
            return Err(ArgosError::Invalid(
                "block tree requires at least one write layout".into(),
            ));
        }
        for layout in &layouts {
            layout.validate()?;
        }
        self.write_layout = layouts[0].clone();
        self.write_layouts = layouts;
        Ok(())
    }

    pub fn write_layouts(&self) -> &[BlockWriteLayout] {
        &self.write_layouts
    }

    /// Pick a vdev for the next metadata commit weighted by free bytes and
    /// device health. Single-vdev pools take the fast path.
    fn choose_write_layout(&self) -> Result<BlockWriteLayout> {
        if self.write_layouts.len() <= 1 {
            return Ok(self.write_layout.clone());
        }
        let devices = self.backend.list_devices()?;
        let present = devices
            .iter()
            .filter(|d| {
                d.status != crate::types::DiskStatus::Offline
                    && d.status != crate::types::DiskStatus::Failed
                    && d.status != crate::types::DiskStatus::Removed
            })
            .map(|d| (d.device_id.clone(), d.status))
            .collect::<BTreeMap<_, _>>();
        let mut candidates: Vec<(usize, u128)> = Vec::new();
        for (index, layout) in self.write_layouts.iter().enumerate() {
            if !layout.devices.iter().all(|d| present.contains_key(d)) {
                continue;
            }
            let mut weight = 0u128;
            let mut all_ok = true;
            for disk in &layout.devices {
                let Some(&status) = present.get(disk) else {
                    all_ok = false;
                    break;
                };
                let ukey = usage_key(disk)?;
                let usage: DataUsage = match self.get(&ukey)? {
                    Some(bytes) => decode_record(&bytes)?,
                    None => {
                        all_ok = false;
                        break;
                    }
                };
                let mut bytes = u128::from(usage.free);
                if status == crate::types::DiskStatus::Degraded {
                    bytes /= 2;
                } else if status == crate::types::DiskStatus::Draining {
                    bytes /= 4;
                }
                weight = weight.saturating_add(bytes);
            }
            if all_ok && weight > 0 {
                candidates.push((index, weight));
            }
        }
        if candidates.is_empty() {
            return Ok(self.write_layout.clone());
        }
        let total: u128 = candidates.iter().map(|(_, w)| *w).sum();
        let hash = crate::util::digest_parts(&[
            &self.current.txid.to_le_bytes(),
            b"ArgosFS/vdev-select/v1",
        ]);
        let mut pick = u128::from(u64::from_le_bytes(hash[..8].try_into().unwrap())) % total;
        for (index, weight) in candidates {
            if pick < weight {
                return Ok(self.write_layouts[index].clone());
            }
            pick -= weight;
        }
        Ok(self.write_layout.clone())
    }

    pub fn set_metadata_key(&mut self, epoch: u64, key: [u8; 32]) {
        self.keys.insert(epoch, key);
    }

    pub(crate) fn set_reclaim_data_extents(&mut self, enabled: bool) {
        self.reclaim_data_extents = enabled;
    }

    pub fn clear_cache(&self) {
        self.cache.lock().clear();
    }

    pub fn can_collect(&self) -> bool {
        !self.fenced
            && self.members.len() == self.configured_members
            && self
                .members
                .iter()
                .all(|m| m.root_slot(self.current.identity()).is_some())
    }

    pub fn oldest_retained_txid(&self) -> Result<u64> {
        self.members
            .iter()
            .flat_map(|m| m.roots.iter().flatten().map(|r| r.txid))
            .min()
            .ok_or_else(|| corrupt("missing retained block tree root"))
    }

    pub(crate) fn replica_health(&self) -> ReplicaHealth {
        let mut current = 0;
        let mut certified = 0;
        let mut stale_members = Vec::new();
        let id = self.current.identity();
        for member in &self.members {
            if let Some(slot) = member.root_slot(id) {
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
            last_failure_stage: None,
            last_member_errors: BTreeMap::new(),
        }
    }

    pub fn check_writable(&self) -> Result<()> {
        if self.fenced {
            return Err(ArgosError::IndeterminateCommit(
                "block tree metadata writer must reopen".into(),
            ));
        }
        if let Some(reason) = &self.readonly {
            return Err(ArgosError::ReadonlyRequired(reason.clone()));
        }
        Ok(())
    }

    fn read_node(&self, ptr: &BlockPtr) -> Result<Arc<BlockNode>> {
        let cache_key = (ptr.block_id, ptr.payload_digest);
        if let Some(node) = self.cache.lock().get(&cache_key) {
            return Ok(node);
        }
        let shards = ptr::read_shards(&*self.backend, ptr, Some(&self.available), false)?;
        let bytes = ptr::decode_block(ptr, shards, &self.keys, &self.pool)?;
        let node = Arc::new(BlockNode::decode(
            &bytes,
            ptr.digest_alg,
            ptr.logical_digest,
        )?);
        self.cache.lock().insert(
            cache_key,
            bytes.len().saturating_add(256),
            Arc::clone(&node),
        );
        Ok(node)
    }

    fn read_node_owned(&self, ptr: &BlockPtr) -> Result<BlockNode> {
        Ok((*self.read_node(ptr)?).clone())
    }

    fn read_value(&self, value: &BlockValue) -> Result<Vec<u8>> {
        match value {
            BlockValue::Inline(bytes) => Ok(bytes.clone()),
            BlockValue::Snapshot { txid, root } => {
                let mut out = txid.to_le_bytes().to_vec();
                out.extend_from_slice(&root.logical_digest);
                Ok(out)
            }
            BlockValue::Blob { len, first } => {
                let mut out = Vec::with_capacity(*len);
                let mut next = Some(first.clone());
                while let Some(ptr) = next {
                    let node = self.read_node(&ptr)?;
                    let BlockNode::Blob {
                        next: following,
                        data,
                    } = &*node
                    else {
                        return Err(corrupt("metadata blob pointer does not refer to blob node"));
                    };
                    if out.len().saturating_add(data.len()) > *len {
                        return Err(corrupt("metadata blob overflow length mismatch"));
                    }
                    out.extend_from_slice(data);
                    next = following.clone();
                }
                if out.len() != *len {
                    return Err(corrupt("metadata blob total length mismatch"));
                }
                Ok(out)
            }
        }
    }

    pub fn get(&self, key: &TypedKey) -> Result<Option<Vec<u8>>> {
        self.get_in_root(self.current.tree.as_ref(), key)
    }

    fn get_in_root(&self, root: Option<&BlockPtr>, key: &TypedKey) -> Result<Option<Vec<u8>>> {
        let Some(root_ptr) = root else {
            return Ok(None);
        };
        let root_node = self.read_node(root_ptr)?;
        let BlockNode::Catalog(domains) = &*root_node else {
            return Err(corrupt("block tree root is not a catalog"));
        };
        let domain = key.domain();
        let Ok(idx) = domains.binary_search_by_key(&domain, |(d, _)| *d) else {
            return Ok(None);
        };
        let mut ptr = domains[idx].1.clone();
        drop(root_node);
        loop {
            let node = self.read_node(&ptr)?;
            match &*node {
                BlockNode::Leaf(entries) => {
                    return match entries.binary_search_by(|(k, _)| k.cmp(key)) {
                        Ok(pos) => self.read_value(&entries[pos].1).map(Some),
                        Err(_) => Ok(None),
                    };
                }
                BlockNode::Branch { children, .. } => {
                    let pos = children.partition_point(|(max, _)| max < key);
                    if pos >= children.len() {
                        return Ok(None);
                    }
                    ptr = children[pos].1.clone();
                }
                _ => return Err(corrupt("unexpected node type during point lookup")),
            }
        }
    }

    pub fn scan(&self, window: &ScanWindow<TypedKey>) -> Result<ScanPage<TypedKey>> {
        self.scan_in_root(self.current.tree.as_ref(), window)
    }

    /// List the domains present in the current root Catalog node.
    pub(crate) fn catalog_domains(&self) -> Result<Vec<u16>> {
        let Some(root_ptr) = self.current.tree.as_ref() else {
            return Ok(Vec::new());
        };
        let node = self.read_node(root_ptr)?;
        let BlockNode::Catalog(domains) = &*node else {
            return Err(corrupt("block tree root is not a catalog"));
        };
        Ok(domains.iter().map(|(domain, _)| *domain).collect())
    }

    fn scan_in_root(
        &self,
        root: Option<&BlockPtr>,
        window: &ScanWindow<TypedKey>,
    ) -> Result<ScanPage<TypedKey>> {
        if window.max_records == 0 || window.max_bytes == 0 {
            return Err(ArgosError::Invalid(
                "metadata scan budget must be nonzero".into(),
            ));
        }
        let empty = match (&window.start, &window.end) {
            (Bound::Included(a), Bound::Included(b)) => a > b,
            (Bound::Included(a) | Bound::Excluded(a), Bound::Included(b) | Bound::Excluded(b)) => {
                a >= b
            }
            _ => false,
        };
        if empty {
            return Ok(ScanPage {
                records: Vec::new(),
                more: false,
            });
        }
        struct Task {
            ptr: BlockPtr,
            level: Option<u8>,
            lower: Option<TypedKey>,
            upper: Option<TypedKey>,
            domain: Option<u16>,
            catalog: bool,
        }
        let below_start = |key: &TypedKey| match &window.start {
            Bound::Included(start) => key < start,
            Bound::Excluded(start) => key <= start,
            Bound::Unbounded => false,
        };
        let past_end = |key: &TypedKey| match &window.end {
            Bound::Included(end) => key > end,
            Bound::Excluded(end) => key >= end,
            Bound::Unbounded => false,
        };
        let descending = window.order == ScanOrder::Descending;
        let mut result = ScanPage {
            records: Vec::new(),
            more: false,
        };
        let mut bytes = 0usize;
        let mut pending = root
            .cloned()
            .into_iter()
            .map(|ptr| Task {
                ptr,
                level: None,
                lower: None,
                upper: None,
                domain: None,
                catalog: true,
            })
            .collect::<Vec<_>>();
        while let Some(task) = pending.pop() {
            let node = self.read_node(&task.ptr)?;
            if task.catalog != matches!(&*node, BlockNode::Catalog(_))
                || (!task.catalog
                    && (node.level().is_none()
                        || task.level.is_some_and(|lvl| node.level() != Some(lvl))
                        || task
                            .upper
                            .as_ref()
                            .is_some_and(|u| node.max_key().as_ref() != Some(u))))
            {
                return Err(corrupt("block tree scan height or upper key mismatch"));
            }
            match &*node {
                BlockNode::Catalog(roots) => {
                    let domain_start = match &window.start {
                        Bound::Included(k) | Bound::Excluded(k) => Some(k.domain()),
                        Bound::Unbounded => None,
                    };
                    let domain_end = match &window.end {
                        Bound::Included(k) | Bound::Excluded(k) => Some(k.domain()),
                        Bound::Unbounded => None,
                    };
                    let next = roots
                        .iter()
                        .filter(|(d, _)| {
                            domain_start.is_none_or(|min| *d >= min)
                                && domain_end.is_none_or(|max| *d <= max)
                        })
                        .map(|(d, ptr)| Task {
                            ptr: ptr.clone(),
                            level: None,
                            lower: None,
                            upper: None,
                            domain: Some(*d),
                            catalog: false,
                        })
                        .collect::<Vec<_>>();
                    if descending {
                        pending.extend(next);
                    } else {
                        pending.extend(next.into_iter().rev());
                    }
                }
                BlockNode::Branch { level, children } => {
                    let mut lower = task.lower;
                    let mut next = Vec::new();
                    for (max, ptr) in children {
                        if task.domain.is_some() && Some(max.domain()) != task.domain {
                            return Err(corrupt("block branch outside catalog domain"));
                        }
                        if lower.as_ref().is_some_and(|k| k >= max) {
                            return Err(corrupt("block scan overlapping branch range"));
                        }
                        if !below_start(max) && !lower.as_ref().is_some_and(past_end) {
                            next.push(Task {
                                ptr: ptr.clone(),
                                level: Some(*level - 1),
                                lower: lower.clone(),
                                upper: Some(max.clone()),
                                domain: task.domain,
                                catalog: false,
                            });
                        }
                        lower = Some(max.clone());
                    }
                    if descending {
                        pending.extend(next);
                    } else {
                        pending.extend(next.into_iter().rev());
                    }
                }
                BlockNode::Leaf(entries) => {
                    if task.domain.is_some()
                        && entries.iter().any(|(k, _)| Some(k.domain()) != task.domain)
                    {
                        return Err(corrupt("block leaf outside catalog domain"));
                    }
                    if task.lower.as_ref().is_some_and(|l| &entries[0].0 <= l) {
                        return Err(corrupt("block scan overlapping leaf range"));
                    }
                    let indices: Vec<usize> = if descending {
                        (0..entries.len()).rev().collect()
                    } else {
                        (0..entries.len()).collect()
                    };
                    for idx in indices {
                        let (key, value) = &entries[idx];
                        if below_start(key) {
                            if descending {
                                return Ok(result);
                            }
                            continue;
                        }
                        if past_end(key) {
                            if descending {
                                continue;
                            }
                            return Ok(result);
                        }
                        let val_len = match value {
                            BlockValue::Inline(b) => b.len(),
                            BlockValue::Blob { len, .. } => *len,
                            BlockValue::Snapshot { .. } => 40,
                        };
                        let cost = key.encoded_len().saturating_add(val_len);
                        if !result.records.is_empty()
                            && (result.records.len() >= window.max_records
                                || bytes.saturating_add(cost) > window.max_bytes)
                        {
                            result.more = true;
                            return Ok(result);
                        }
                        let data = self.read_value(value)?;
                        bytes = bytes.saturating_add(cost);
                        result.records.push((key.clone(), data));
                    }
                }
                BlockNode::Blob { .. } => {
                    return Err(corrupt("unexpected blob node in tree scan"));
                }
            }
        }
        Ok(result)
    }

    pub fn records(&self) -> Result<BTreeMap<TypedKey, Vec<u8>>> {
        let mut out = BTreeMap::new();
        let Some(root_ptr) = self.current.tree.as_ref() else {
            return Ok(out);
        };
        let root_node = self.read_node(root_ptr)?;
        let BlockNode::Catalog(domains) = &*root_node else {
            return Err(corrupt("block tree root is not a catalog"));
        };
        for (domain, ptr) in domains {
            if matches!(
                *domain,
                SNAPSHOT_DOMAIN | SNAPSHOT_PIN_DOMAIN | META_RETIRE_DOMAIN
            ) {
                continue;
            }
            let mut stack = vec![ptr.clone()];
            while let Some(cur) = stack.pop() {
                let node = self.read_node(&cur)?;
                match &*node {
                    BlockNode::Branch { children, .. } => {
                        stack.extend(children.iter().rev().map(|(_, p)| p.clone()));
                    }
                    BlockNode::Leaf(entries) => {
                        for (k, v) in entries {
                            out.insert(k.clone(), self.read_value(v)?);
                        }
                    }
                    _ => return Err(corrupt("unexpected node in records walk")),
                }
            }
        }
        Ok(out)
    }

    fn scan_prefix_all(&self, prefix: TypedKey) -> Result<Vec<(TypedKey, Vec<u8>)>> {
        let mut out = Vec::new();
        let mut start = Bound::Included(prefix.clone());
        let end = prefix
            .prefix_end()
            .map_or(Bound::Unbounded, Bound::Excluded);
        loop {
            let page = self.scan(&ScanWindow {
                start: start.clone(),
                end: end.clone(),
                max_records: 512,
                max_bytes: 32 * 1024 * 1024,
                order: ScanOrder::Ascending,
            })?;
            let last = page.records.last().map(|(k, _)| k.clone());
            out.extend(page.records);
            if !page.more {
                break;
            }
            start = Bound::Excluded(last.unwrap());
        }
        Ok(out)
    }

    /// Return the ordered list of active `SNAPSHOT_DOMAIN` snapshot txids.
    fn active_snapshot_txids(&self) -> Result<Vec<(u64, Vec<u8>)>> {
        let entries = self.scan_prefix_all(meta_prefix(b'S'))?;
        let mut out = Vec::with_capacity(entries.len());
        for (k, _) in entries {
            let suffix = &k.as_bytes()[2..];
            if suffix.len() < 9 || suffix[0] != b'S' {
                return Err(corrupt("invalid snapshot index key"));
            }
            let txid = u64::from_be_bytes(suffix[1..9].try_into().unwrap());
            out.push((txid, suffix[9..].to_vec()));
        }
        Ok(out)
    }

    fn read_snapshot_entry(&self, snap_key: &TypedKey) -> Result<Option<(u64, BlockPtr)>> {
        let Some(root_ptr) = self.current.tree.as_ref() else {
            return Ok(None);
        };
        let root_node = self.read_node(root_ptr)?;
        let BlockNode::Catalog(domains) = &*root_node else {
            return Err(corrupt("block tree root is not a catalog"));
        };
        let Ok(idx) = domains.binary_search_by_key(&SNAPSHOT_DOMAIN, |(d, _)| *d) else {
            return Ok(None);
        };
        let mut ptr = domains[idx].1.clone();
        drop(root_node);
        loop {
            let node = self.read_node(&ptr)?;
            match &*node {
                BlockNode::Leaf(entries) => {
                    return match entries.binary_search_by(|(k, _)| k.cmp(snap_key)) {
                        Ok(pos) => match &entries[pos].1 {
                            BlockValue::Snapshot { txid, root } => Ok(Some((*txid, root.clone()))),
                            _ => Err(corrupt("non-snapshot value in snapshot domain")),
                        },
                        Err(_) => Ok(None),
                    };
                }
                BlockNode::Branch { children, .. } => {
                    let pos = children.partition_point(|(max, _)| max < snap_key);
                    if pos >= children.len() {
                        return Ok(None);
                    }
                    ptr = children[pos].1.clone();
                }
                _ => return Err(corrupt("unexpected node type in snapshot domain")),
            }
        }
    }

    pub fn snapshot_info(&self, name: &str) -> Result<Option<SnapshotInfo>> {
        let key = TypedKey::new(SNAPSHOT_DOMAIN, name.as_bytes())?;
        Ok(self
            .read_snapshot_entry(&key)?
            .map(|(txid, root)| SnapshotInfo {
                txid,
                root_hash: root.logical_digest,
            }))
    }

    pub fn scan_snapshot(
        &self,
        name: &str,
        window: &ScanWindow<TypedKey>,
    ) -> Result<ScanPage<TypedKey>> {
        let key = TypedKey::new(SNAPSHOT_DOMAIN, name.as_bytes())?;
        let (_, root) = self
            .read_snapshot_entry(&key)?
            .ok_or_else(|| ArgosError::NotFound(format!("metadata snapshot {name}")))?;
        self.scan_in_root(Some(&root), window)
    }

    pub fn snapshot_page(
        &self,
        after: Option<&str>,
        limit: usize,
        max_bytes: usize,
    ) -> Result<(Vec<(String, SnapshotInfo)>, bool)> {
        if limit == 0 {
            return Err(ArgosError::Invalid(
                "snapshot page limit must be nonzero".into(),
            ));
        }
        let prefix = TypedKey::new(SNAPSHOT_DOMAIN, &[])?;
        let start = match after {
            Some(name) => Bound::Excluded(TypedKey::new(SNAPSHOT_DOMAIN, name.as_bytes())?),
            None => Bound::Included(prefix.clone()),
        };
        let end = prefix
            .prefix_end()
            .map_or(Bound::Unbounded, Bound::Excluded);
        let page = self.scan(&ScanWindow {
            start,
            end,
            max_records: limit,
            max_bytes,
            order: ScanOrder::Ascending,
        })?;
        let mut out = Vec::with_capacity(page.records.len());
        for (k, v) in page.records {
            if v.len() != 40 {
                return Err(corrupt("invalid snapshot record size"));
            }
            let name = std::str::from_utf8(&k.as_bytes()[2..])
                .map_err(|_| corrupt("invalid snapshot name"))?
                .to_owned();
            let txid = u64::from_le_bytes(v[..8].try_into().unwrap());
            let root_hash: Hash = v[8..40].try_into().unwrap();
            out.push((name, SnapshotInfo { txid, root_hash }));
        }
        Ok((out, page.more))
    }

    /// Commit `changes` (and optional `snapshot` edit) using shared per-member
    /// block allocation and converging COW tree publication.
    pub(in crate::storage::raw) fn commit(
        &mut self,
        changes: &TreeChanges<TypedKey>,
        snapshot: Option<&SnapshotEdit<TypedKey>>,
        reclaim_budget: usize,
        allow_reserve: bool,
        metrics: &crate::storage::raw::paged_metadata::PerformanceMetrics,
    ) -> Result<CommitReport> {
        let (prepared, _overlay) =
            self.prepare_commit(changes, snapshot, reclaim_budget, allow_reserve, metrics)?;
        self.finish_prepared(prepared, Some(metrics))
    }

    /// Prepare all metadata block encoding and allocator decisions for a
    /// commit without writing body/root/certificate pages. `finish_prepared`
    /// can then run the I/O on a cloned `BlockTree` in the background.
    pub(super) fn prepare_commit(
        &mut self,
        changes: &TreeChanges<TypedKey>,
        snapshot: Option<&SnapshotEdit<TypedKey>>,
        reclaim_budget: usize,
        allow_reserve: bool,
        metrics: &crate::storage::raw::paged_metadata::PerformanceMetrics,
    ) -> Result<(PreparedCommit, TreeChanges<TypedKey>)> {
        self.check_writable()?;
        if changes.keys().any(|k| {
            matches!(
                k.domain(),
                SNAPSHOT_DOMAIN | SNAPSHOT_PIN_DOMAIN | META_RETIRE_DOMAIN
            )
        }) {
            return Err(ArgosError::Invalid(
                "reserved internal metadata domain cannot be mutated directly".into(),
            ));
        }
        self.ensure_certified_base()?;
        // If all configured members are present but one returned stale from a
        // prior outage/crash, resync its 256 KiB root ring so deferred
        // reclamation can resume immediately instead of staying stalled.
        if self.members.len() == self.configured_members && !self.can_collect() {
            let _ = self.repair_stale();
        }
        let can_reclaim = self.can_collect();
        let oldest_retained = if can_reclaim {
            self.oldest_retained_txid()?
        } else {
            0
        };
        let layout = self.choose_write_layout()?;
        let prepare_start = std::time::Instant::now();
        let (plan, overlay) = self.plan_commit(
            changes,
            snapshot,
            can_reclaim,
            oldest_retained,
            reclaim_budget,
            &layout,
            self.epoch,
            self.current.features,
            allow_reserve,
        )?;
        metrics.observe(
            crate::storage::raw::paged_metadata::CommitPhase::Prepare,
            prepare_start.elapsed(),
        );
        Ok((PreparedCommit { plan }, overlay))
    }

    pub(super) fn finish_prepared(
        &mut self,
        prepared: PreparedCommit,
        metrics: Option<&crate::storage::raw::paged_metadata::PerformanceMetrics>,
    ) -> Result<CommitReport> {
        self.execute_plan_with_metrics(prepared.plan, metrics)
    }

    /// Reclaim up to `budget` eligible retired metadata blocks back into `FREE`.
    pub fn collect_retired_metadata(&mut self, budget: usize) -> Result<usize> {
        self.collect_retired_metadata_up_to(budget, u64::MAX)
    }

    /// Reclaim up to `budget` eligible retired metadata blocks with
    /// `retired_at <= max_retired_at` so finite reclamation sweeps terminate
    /// cleanly instead of chasing newly retired blocks from their own commits.
    pub fn collect_retired_metadata_up_to(
        &mut self,
        budget: usize,
        max_retired_at: u64,
    ) -> Result<usize> {
        if budget == 0 || !self.can_collect() {
            return Ok(0);
        }
        let oldest = self.oldest_retained_txid()?;
        let eligible: Vec<_> = self
            .eligible_retired_blocks(oldest, budget)?
            .into_iter()
            .filter(|(_, r)| r.retired_at <= max_retired_at)
            .collect();
        let count = eligible.len();
        if count == 0 {
            return Ok(0);
        }
        let noop = crate::storage::raw::paged_metadata::PerformanceMetrics::default();
        self.commit(&TreeChanges::new(), None, count, true, &noop)?;
        Ok(count)
    }

    pub fn rotate(&mut self) -> Result<CommitReport> {
        let noop = crate::storage::raw::paged_metadata::PerformanceMetrics::default();
        self.commit(&TreeChanges::new(), None, 0, true, &noop)
    }

    pub fn enable_sha256_preference(&mut self, prefer: bool) -> Result<CommitReport> {
        self.check_writable()?;
        self.ensure_certified_base()?;
        #[cfg(not(feature = "sha256-checksums"))]
        {
            let _ = prefer;
            Err(ArgosError::IncompatibleFormat(
                "SHA-256 support is not compiled in".into(),
            ))
        }
        #[cfg(feature = "sha256-checksums")]
        {
            let mut features = self.current.features;
            features.incompat |= MetadataFeatures::SHA256_CAPABILITY;
            if prefer {
                features.compat |= MetadataFeatures::PREFER_SHA256;
                self.write_layout.digest_alg = BlockDigestAlg::Sha256;
            } else {
                features.compat &= !MetadataFeatures::PREFER_SHA256;
                self.write_layout.digest_alg = BlockDigestAlg::Blake3;
            }
            let layout = self.write_layout.clone();
            let (plan, _overlay) = self.plan_commit(
                &TreeChanges::new(),
                None,
                false,
                0,
                0,
                &layout,
                self.epoch,
                features,
                true,
            )?;
            self.execute_plan(plan)
        }
    }

    pub fn ensure_certified_base(&mut self) -> Result<()> {
        let id = self.current.identity();
        let holders = self
            .members
            .iter()
            .filter(|m| m.root_slot(id).is_some())
            .count();
        if holders < self.quorum {
            if self.members.len() >= self.quorum {
                let _ = self.repair_stale();
            } else {
                return Err(ArgosError::QuorumUnavailable {
                    operation: "block tree certified base".into(),
                    need: self.quorum,
                    have: holders,
                });
            }
        }
        let mut certified = self
            .members
            .iter()
            .filter(|m| m.root_slot(id).is_some_and(|s| m.is_certified(s)))
            .count();
        if certified >= self.quorum {
            return Ok(());
        }
        let cert = BlockCert {
            epoch: self.current.epoch,
            txid: self.current.txid,
            logical_hash: self.current.logical_hash,
        };
        for member in &mut self.members {
            if let Some(slot) = member.root_slot(id) {
                if !member.is_certified(slot)
                    && member
                        .write_cert(&*self.backend, self.namespace, slot, cert)
                        .is_ok()
                {
                    certified += 1;
                }
            }
        }
        if certified < self.quorum {
            return Err(ArgosError::QuorumUnavailable {
                operation: "block tree certification".into(),
                need: self.quorum,
                have: certified,
            });
        }
        Ok(())
    }

    pub fn confirm_all(&mut self, expected: usize) -> Result<()> {
        self.check_writable()?;
        if self.members.len() != expected {
            return Err(ArgosError::QuorumUnavailable {
                operation: "block tree all-member barrier".into(),
                need: expected,
                have: self.members.len(),
            });
        }
        let id = self.current.identity();
        let cert = BlockCert {
            epoch: self.current.epoch,
            txid: self.current.txid,
            logical_hash: self.current.logical_hash,
        };
        for member in &mut self.members {
            let slot = match member.root_slot(id) {
                Some(slot) => slot,
                None => {
                    let slot = member.next_slot(id);
                    member.write_root(
                        &*self.backend,
                        self.namespace,
                        slot,
                        self.current.clone(),
                    )?;
                    slot
                }
            };
            if !member.is_certified(slot) {
                member.write_cert(&*self.backend, self.namespace, slot, cert)?;
            }
        }
        Ok(())
    }

    pub fn repair_stale(
        &mut self,
    ) -> Result<BTreeMap<String, std::result::Result<CommitIo, String>>> {
        let mut report = BTreeMap::new();
        let id = self.current.identity();
        let cert = BlockCert {
            epoch: self.current.epoch,
            txid: self.current.txid,
            logical_hash: self.current.logical_hash,
        };
        for member in &mut self.members {
            let was_stale = member.root_slot(id).is_none();
            let needs = match member.root_slot(id) {
                Some(slot) => !member.is_certified(slot),
                None => true,
            };
            if !needs {
                continue;
            }
            let slot = member.root_slot(id).unwrap_or_else(|| member.next_slot(id));
            let mut res = member
                .write_root(&*self.backend, self.namespace, slot, self.current.clone())
                .and_then(|()| member.write_cert(&*self.backend, self.namespace, slot, cert));
            // A stale member's alternate root slot still holds an ancient txid
            // that would pin `oldest_retained_txid` and block deferred
            // reclamation across the pool. Once `slot` is durable and
            // certified, advance `1 - slot` to the current root too.
            if was_stale && res.is_ok() {
                let other = 1 - slot;
                res = member
                    .write_root(&*self.backend, self.namespace, other, self.current.clone())
                    .and_then(|()| member.write_cert(&*self.backend, self.namespace, other, cert));
            }
            let res = res
                .map(|()| CommitIo {
                    pages_read: 0,
                    pages_written: if was_stale { 4 } else { 2 },
                })
                .map_err(|e| e.to_string());
            report.insert(member.arena.disk_id.clone(), res);
        }
        Ok(report)
    }

    fn eligible_retired_data_extents(
        &self,
        oldest_retained: u64,
        budget: usize,
        incoming_changes: &TreeChanges<TypedKey>,
    ) -> Result<
        Vec<(
            TypedKey,
            crate::storage::raw::paged_metadata::objects::RetiredExtents,
        )>,
    > {
        if budget == 0 {
            return Ok(Vec::new());
        }
        let prefix = TypedKey::new(21, b"E")?;
        let page = self.scan(&ScanWindow {
            start: Bound::Included(prefix.clone()),
            end: prefix
                .prefix_end()
                .map_or(Bound::Unbounded, Bound::Excluded),
            max_records: budget,
            max_bytes: 16 * 1024 * 1024,
            order: ScanOrder::Ascending,
        })?;
        let mut out = Vec::new();
        for (key, value) in page.records {
            if incoming_changes.contains_key(&key) {
                continue;
            }
            let record: crate::storage::raw::paged_metadata::objects::RetiredExtents =
                decode_record(&value)?;
            if record.retired_at >= self.current.txid || oldest_retained < record.retired_at {
                break;
            }
            out.push((key, record));
        }
        Ok(out)
    }

    fn eligible_retired_blocks(
        &self,
        oldest_retained: u64,
        budget: usize,
    ) -> Result<Vec<(TypedKey, RetiredMetaBlock)>> {
        if budget == 0 {
            return Ok(Vec::new());
        }
        let prefix = meta_prefix(b'R');
        let page = self.scan(&ScanWindow {
            start: Bound::Included(prefix.clone()),
            end: prefix
                .prefix_end()
                .map_or(Bound::Unbounded, Bound::Excluded),
            max_records: budget,
            max_bytes: 16 * 1024 * 1024,
            order: ScanOrder::Ascending,
        })?;
        let mut out = Vec::new();
        for (key, value) in page.records {
            let record: RetiredMetaBlock = decode_record(&value)?;
            if record.retired_at >= self.current.txid || oldest_retained < record.retired_at {
                break;
            }
            out.push((key, record));
        }
        Ok(out)
    }

    #[allow(clippy::too_many_arguments)]
    fn plan_commit(
        &self,
        incoming_changes: &TreeChanges<TypedKey>,
        snapshot: Option<&SnapshotEdit<TypedKey>>,
        can_reclaim: bool,
        oldest_retained: u64,
        reclaim_budget: usize,
        write_layout: &BlockWriteLayout,
        target_epoch: u64,
        new_features: MetadataFeatures,
        allow_reserve: bool,
    ) -> Result<(PlannedCommit, TreeChanges<TypedKey>)> {
        write_layout.validate()?;
        let new_txid = self
            .current
            .txid
            .checked_add(1)
            .ok_or_else(|| ArgosError::Invalid("metadata transaction ID exhausted".into()))?;
        let reclaim_blocks = if can_reclaim && reclaim_budget > 0 {
            self.eligible_retired_blocks(oldest_retained, reclaim_budget)?
        } else {
            Vec::new()
        };
        let reclaim_data = if can_reclaim && reclaim_budget > 0 && self.reclaim_data_extents {
            self.eligible_retired_data_extents(
                oldest_retained,
                reclaim_budget.min(256),
                incoming_changes,
            )?
        } else {
            Vec::new()
        };

        // Fast path for no-op commits (e.g. `rotate()` or feature/epoch-only root bump).
        if incoming_changes.is_empty()
            && reclaim_blocks.is_empty()
            && reclaim_data.is_empty()
            && snapshot.is_none()
        {
            let logical_hash = compute_logical_hash(new_features, self.current.tree.as_ref());
            let root = BlockRoot {
                epoch: target_epoch,
                txid: new_txid,
                next_block_id: self.current.next_block_id,
                features: new_features,
                tree: self.current.tree.clone(),
                logical_hash,
            };
            return Ok((
                PlannedCommit {
                    root,
                    staged: Vec::new(),
                    new_nodes: Vec::new(),
                },
                TreeChanges::new(),
            ));
        }

        let mut base_changes = incoming_changes.clone();

        // Compute snapshot deadlist routing metadata.
        let mut active_snaps = self.active_snapshot_txids()?;
        let mut snap_delete_extra_retire: Vec<BlockPtr> = Vec::new();
        match snapshot {
            Some(SnapshotEdit::Create(snap_key)) => {
                if self.read_snapshot_entry(snap_key)?.is_some() {
                    return Err(ArgosError::Conflict(
                        "metadata snapshot already exists".into(),
                    ));
                }
                let snap_txid = self.current.txid;
                let idx_key = snap_index_key(snap_txid, &snap_key.as_bytes()[2..])?;
                base_changes.insert(idx_key, Some(Vec::new()));
                active_snaps.push((snap_txid, snap_key.as_bytes()[2..].to_vec()));
                active_snaps.sort();
            }
            Some(SnapshotEdit::Delete(snap_key)) => {
                let (del_txid, del_root) = self
                    .read_snapshot_entry(snap_key)?
                    .ok_or_else(|| ArgosError::NotFound("metadata snapshot".into()))?;
                let del_name = &snap_key.as_bytes()[2..];
                let idx_key = snap_index_key(del_txid, del_name)?;
                base_changes.insert(idx_key, None);
                active_snaps.retain(|(t, n)| !(*t == del_txid && n.as_slice() == del_name));
                // Find the newest remaining snapshot strictly <= del_txid (if another
                // snapshot shares del_txid, it inherits the deadlist).
                let prev_snap_txid = active_snaps
                    .iter()
                    .rev()
                    .find(|(t, _)| *t <= del_txid)
                    .map(|(t, _)| *t);
                let has_same_txid_peer = active_snaps.iter().any(|(t, _)| *t == del_txid);
                if !has_same_txid_peer {
                    // Process every entry on `del_txid`'s deadlist.
                    let dl_entries = self.scan_prefix_all(deadlist_prefix(del_txid))?;
                    for (dl_key, dl_bytes) in dl_entries {
                        let ptr: BlockPtr = decode_record(&dl_bytes)?;
                        base_changes.insert(dl_key, None);
                        if let Some(prev) = prev_snap_txid.filter(|&p| ptr.birth_txid <= p) {
                            base_changes.insert(
                                deadlist_key(prev, ptr.block_id),
                                Some(encode_binary_record(&ptr)?),
                            );
                        } else {
                            snap_delete_extra_retire.push(ptr);
                        }
                    }
                }
                // If `del_root` was a synthetic snapshot-only catalog block (created
                // when SNAPSHOT_DOMAIN already existed, so its birth_txid > del_txid),
                // no live tree or other snapshot references it: retire it directly!
                if del_root.birth_txid > del_txid {
                    snap_delete_extra_retire.push(del_root);
                }
            }
            None => {}
        }

        let max_snap_txid = active_snaps.iter().map(|(t, _)| *t).max();

        // Pre-coalesce reclaimed metadata AND eligible retired data extents per
        // disk in memory so adjacent retired blocks from previous commits become
        // a single contiguous `FREE` release instead of thousands of seeks.
        let mut coalesced_reclaims: BTreeMap<String, Vec<(u64, u64)>> = BTreeMap::new();
        for (_, retired) in &reclaim_blocks {
            for shard in &retired.ptr.shards {
                coalesced_reclaims
                    .entry(shard.disk_id.clone())
                    .or_default()
                    .push((shard.offset, shard.length));
            }
        }
        for (_, retired) in &reclaim_data {
            for (disk, offset, length) in &retired.extents {
                coalesced_reclaims
                    .entry(disk.clone())
                    .or_default()
                    .push((*offset, *length));
            }
        }
        for spans in coalesced_reclaims.values_mut() {
            spans.sort_unstable_by_key(|&(off, _)| off);
            let mut merged: Vec<(u64, u64)> = Vec::with_capacity(spans.len());
            for &(off, len) in spans.iter() {
                if let Some(last) = merged.last_mut() {
                    if last.0 + last.1 == off {
                        last.1 += len;
                        continue;
                    }
                }
                merged.push((off, len));
            }
            *spans = merged;
        }

        // Converging fixpoint loop:
        // Passes 0..3 seek exact-fit placement (zero slack).
        // If a FREE leaf boundary or compression boundary prevents exact-fit
        // convergence by pass 3, passes 4..10 switch to fixed-slab mode:
        // allocate one constant `slab_bytes` per device so `space_changes` is
        // bit-for-bit invariant within a placement strategy. If the first
        // fixed-slab attempt fails, prefer long ranges across metaslabs.
        // Each chunk's last resident owns its tail; only a contiguous final
        // tail can go to the root.
        let mut known_killed: BTreeMap<u64, BlockPtr> = BTreeMap::new();
        let mut reserved_lens: Vec<u64> = Vec::new();
        let mut fixed_slab: Option<u64> = None;
        let mut trace: Vec<String> = Vec::new();
        for pass in 0..10usize {
            let mut pass_base = base_changes.clone();
            for (ret_key, _) in &reclaim_blocks {
                pass_base.insert(ret_key.clone(), None);
            }
            for (ret_key, _) in &reclaim_data {
                pass_base.insert(ret_key.clone(), None);
            }
            let mut space = SpaceOverlay::new(
                |k| self.get(k),
                |w| self.scan(w).map(|p| p.records),
                &pass_base,
            );
            // Release coalesced reclaimed metadata extents back into `FREE`.
            for (disk, spans) in &coalesced_reclaims {
                for &(offset, length) in spans {
                    space.release_one(disk, offset, length)?;
                }
            }
            let (reserved_extents, slab_alloc) = if let Some(slab_total) = fixed_slab {
                let mut per_disk_chunks = Vec::with_capacity(write_layout.devices.len());
                for disk in &write_layout.devices {
                    per_disk_chunks.push((
                        disk.clone(),
                        space.allocate_fixed_chunks(disk, slab_total, pass > 4)?,
                    ));
                }
                (
                    None,
                    Some(SlabAllocator::new(per_disk_chunks, &reserved_lens)),
                )
            } else if reserved_lens.is_empty() {
                (None, None)
            } else {
                let mut per_device: Vec<Vec<(u64, u64)>> =
                    Vec::with_capacity(write_layout.devices.len());
                for disk in &write_layout.devices {
                    per_device.push(space.allocate_batch(disk, &reserved_lens)?);
                }
                let by_block = (0..reserved_lens.len())
                    .map(|block_idx| {
                        write_layout
                            .devices
                            .iter()
                            .enumerate()
                            .map(|(dev_idx, disk)| {
                                let (off, len) = per_device[dev_idx][block_idx];
                                (disk.clone(), off, len)
                            })
                            .collect()
                    })
                    .collect();
                (Some(by_block), None)
            };
            if reserved_extents.is_some() || slab_alloc.is_some() {
                for disk in &write_layout.devices {
                    let usage = space.usage(disk)?;
                    let reserve =
                        crate::storage::raw::paged_metadata::objects::block_tree_reclaim_reserve(
                            usage.capacity,
                        );
                    // Ordinary growth stops at `reserve / 2`. When a member is
                    // offline (`!can_reclaim`), even deletion commits cannot
                    // recycle retired blocks yet, so keep an emergency floor
                    // (`reserve / 4`) untouched for clean post-recovery GC!
                    let min_free = if !allow_reserve {
                        reserve / 2
                    } else if !can_reclaim && self.current.txid > 0 {
                        reserve / 4
                    } else {
                        0
                    };
                    if min_free > 0 && usage.free < min_free {
                        return Err(ArgosError::DiskFull {
                            disk_id: disk.clone(),
                            required: min_free.saturating_sub(usage.free),
                            available: usage.free,
                        });
                    }
                }
            }
            let space_changes = space.into_changes()?;

            let mut full_changes = pass_base;
            for (k, v) in space_changes {
                full_changes.insert(k, v);
            }
            for ptr in known_killed.values().chain(&snap_delete_extra_retire) {
                if let Some(snap_txid) = max_snap_txid.filter(|&s| ptr.birth_txid <= s) {
                    full_changes.insert(
                        deadlist_key(snap_txid, ptr.block_id),
                        Some(encode_binary_record(ptr)?),
                    );
                } else {
                    full_changes.insert(
                        retire_meta_key(new_txid, ptr.block_id),
                        Some(encode_binary_record(&RetiredMetaBlock {
                            retired_at: new_txid,
                            ptr: ptr.clone(),
                        })?),
                    );
                }
            }

            let mut builder = TreeBuilder {
                tree: self,
                txid: new_txid,
                next_block_id: self.current.next_block_id,
                layout: write_layout,
                reserved_extents,
                slab_alloc,
                all_placed: true,
                staged: Vec::new(),
                new_nodes: Vec::new(),
                needed_lens: Vec::new(),
                killed: BTreeMap::new(),
                replaced_by: BTreeMap::new(),
                plans: Vec::new(),
            };
            let mut new_tree_root =
                builder.update_catalog(self.current.tree.as_ref(), &full_changes, snapshot)?;

            let killed_matches = builder.killed.len() == known_killed.len()
                && builder.killed.keys().eq(known_killed.keys());

            // In fixed-slab mode, absorb any unused tail of the final chunk
            // into the root Catalog block's ShardPtr.length (the root has no
            // parent block, so its payload_digest is unaffected) so 100% of
            // allocated bytes are owned and immediately reclaimed next commit!
            if fixed_slab.is_some() && killed_matches && builder.all_placed {
                if let Some(slab) = builder.slab_alloc.as_ref() {
                    if let Some(slacks) = slab.final_root_slacks() {
                        let ok = if slacks.iter().all(|&s| s == 0) {
                            true
                        } else if let (Some(root_ptr), Some((last_ptr, _))) =
                            (new_tree_root.as_mut(), builder.staged.last_mut())
                        {
                            if root_ptr.block_id == last_ptr.block_id
                                && root_ptr.shards.len() == slacks.len()
                            {
                                absorb_root_slack(root_ptr, write_layout, &slacks)
                                    && absorb_root_slack(last_ptr, write_layout, &slacks)
                            } else {
                                false
                            }
                        } else {
                            false
                        };
                        if ok {
                            let logical_hash =
                                compute_logical_hash(new_features, new_tree_root.as_ref());
                            let root = BlockRoot {
                                epoch: target_epoch,
                                txid: new_txid,
                                next_block_id: builder.next_block_id,
                                features: new_features,
                                tree: new_tree_root,
                                logical_hash,
                            };
                            return Ok((
                                PlannedCommit {
                                    root,
                                    staged: builder.staged,
                                    new_nodes: builder.new_nodes,
                                },
                                full_changes,
                            ));
                        }
                    }
                }
            }

            let lengths_match = fixed_slab.is_none()
                && builder.all_placed
                && builder.needed_lens.len() == reserved_lens.len()
                && builder.needed_lens == reserved_lens;

            trace.push(format!(
                "p{pass}:k={}/{},km={},n={}/{},placed={},slab={:?}",
                builder.killed.len(),
                known_killed.len(),
                killed_matches,
                builder.needed_lens.len(),
                reserved_lens.len(),
                builder.all_placed,
                fixed_slab,
            ));
            if killed_matches && lengths_match {
                let logical_hash = compute_logical_hash(new_features, new_tree_root.as_ref());
                let root = BlockRoot {
                    epoch: target_epoch,
                    txid: new_txid,
                    next_block_id: builder.next_block_id,
                    features: new_features,
                    tree: new_tree_root,
                    logical_hash,
                };
                return Ok((
                    PlannedCommit {
                        root,
                        staged: builder.staged,
                        new_nodes: builder.new_nodes,
                    },
                    full_changes,
                ));
            }

            if pass >= 3 {
                fixed_slab = Some(builder.next_slab_size(fixed_slab));
            }
            known_killed = builder.killed;
            reserved_lens = builder.needed_lens;
        }
        Err(corrupt(format!(
            "shared metadata allocator failed to converge within pass bound ({})",
            trace.join("; ")
        )))
    }

    fn persist_staged_blocks(
        backend: &dyn StorageBackend,
        staged: &[(BlockPtr, Vec<Vec<u8>>)],
    ) -> Result<usize> {
        if staged.is_empty() {
            return Ok(0);
        }
        type ExtentWrite<'a> = (u64, u64, &'a [u8]);
        let mut by_disk: BTreeMap<&String, Vec<ExtentWrite<'_>>> = BTreeMap::new();
        for (ptr, shards) in staged {
            for (shard_ptr, bytes) in ptr.shards.iter().zip(shards) {
                by_disk.entry(&shard_ptr.disk_id).or_default().push((
                    shard_ptr.offset,
                    shard_ptr.length,
                    bytes.as_slice(),
                ));
            }
        }
        let write_disk = |disk: &String, mut entries: Vec<(u64, u64, &[u8])>| -> Result<()> {
            entries.sort_unstable_by_key(|(off, _, _)| *off);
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
                // Zero-pad each shard to its full 4 KiB-aligned extent length
                // and coalesce adjacent extents into a single sequential write
                // so block devices avoid partial-page read-modify-write I/O.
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
                    backend.write_metadata_shard_batch(disk, &[(run_start, buf.as_slice())])?;
                } else {
                    let writes: Vec<(u64, &[u8])> = entries[i..j]
                        .iter()
                        .map(|&(off, _, data)| (off, data))
                        .collect();
                    backend.write_metadata_shard_batch(disk, &writes)?;
                }
                i = j;
            }
            backend.flush_device(disk)
        };
        let results: Vec<Result<()>> = if by_disk.len() == 1 {
            let (disk, entries) = by_disk.into_iter().next().unwrap();
            vec![write_disk(disk, entries)]
        } else {
            std::thread::scope(|scope| {
                let handles = by_disk
                    .into_iter()
                    .map(|(disk, entries)| scope.spawn(move || write_disk(disk, entries)))
                    .collect::<Vec<_>>();
                handles
                    .into_iter()
                    .map(|h| h.join().expect("metadata shard write worker panicked"))
                    .collect()
            })
        };
        for res in results {
            res?;
        }
        Ok(staged.len())
    }

    fn execute_plan(&mut self, plan: PlannedCommit) -> Result<CommitReport> {
        self.execute_plan_with_metrics(plan, None)
    }

    fn execute_plan_with_metrics(
        &mut self,
        plan: PlannedCommit,
        metrics: Option<&crate::storage::raw::paged_metadata::PerformanceMetrics>,
    ) -> Result<CommitReport> {
        if let Some(m) = metrics {
            let logical_pages: usize = plan
                .staged
                .iter()
                .map(|(ptr, _)| (ptr.logical_size as usize).div_ceil(4096))
                .sum();
            m.add_metadata_body_pages(
                crate::storage::raw::paged_metadata::MetadataBodyPageKind::Logical,
                logical_pages,
            );
        }
        let body_start = std::time::Instant::now();
        let blocks_written = Self::persist_staged_blocks(&*self.backend, &plan.staged)?;
        if let Some(m) = metrics {
            m.observe(
                crate::storage::raw::paged_metadata::CommitPhase::Body,
                body_start.elapsed(),
            );
        }
        let old_id = self.current.identity();
        let new_root = plan.root;
        let cert = BlockCert {
            epoch: new_root.epoch,
            txid: new_root.txid,
            logical_hash: new_root.logical_hash,
        };
        let mut failures = BTreeMap::new();
        let mut committed = BTreeMap::new();
        let mut committed_slots = Vec::new();
        let mut ambiguous = BTreeSet::new();

        // Phase 1: publish new root to inactive slot on every available member
        // in parallel (one parallel flush barrier instead of N serial fsyncs).
        let backend = &*self.backend;
        let namespace = self.namespace;
        let root_start = std::time::Instant::now();
        let root_results: Vec<(usize, usize, String, Result<()>)> = if self.members.len() <= 1 {
            self.members
                .iter_mut()
                .enumerate()
                .map(|(idx, member)| {
                    let slot = member.next_slot(old_id);
                    let disk = member.arena.disk_id.clone();
                    let res = member.write_root(backend, namespace, slot, new_root.clone());
                    (idx, slot, disk, res)
                })
                .collect()
        } else {
            let root_ref = &new_root;
            std::thread::scope(|scope| {
                let handles = self
                    .members
                    .iter_mut()
                    .enumerate()
                    .map(|(idx, member)| {
                        let slot = member.next_slot(old_id);
                        let disk = member.arena.disk_id.clone();
                        let root_clone = root_ref.clone();
                        scope.spawn(move || {
                            let res = member.write_root(backend, namespace, slot, root_clone);
                            (idx, slot, disk, res)
                        })
                    })
                    .collect::<Vec<_>>();
                handles
                    .into_iter()
                    .map(|h| h.join().expect("block tree root write worker panicked"))
                    .collect()
            })
        };
        if let Some(m) = metrics {
            m.observe(
                crate::storage::raw::paged_metadata::CommitPhase::Root,
                root_start.elapsed(),
            );
        }
        for (idx, slot, disk, res) in root_results {
            match res {
                Ok(()) => {
                    committed.insert(
                        disk,
                        CommitIo {
                            pages_read: 0,
                            pages_written: blocks_written + 1,
                        },
                    );
                    committed_slots.push((idx, slot));
                }
                Err(err) => {
                    failures.insert(disk, err.to_string());
                    ambiguous.insert(idx);
                }
            }
        }
        if committed.len() < self.quorum {
            self.fenced = true;
            return Err(ArgosError::IndeterminateCommit(format!(
                "block tree root: confirmed {} of {} required members",
                committed.len(),
                self.quorum
            )));
        }

        // Phase 2: certify new root on quorum in parallel.
        let slot_by_idx: BTreeMap<usize, usize> = committed_slots.into_iter().collect();
        let cert_start = std::time::Instant::now();
        let cert_results: Vec<(String, Result<()>)> = if slot_by_idx.len() <= 1 {
            self.members
                .iter_mut()
                .enumerate()
                .filter_map(|(idx, member)| {
                    let slot = *slot_by_idx.get(&idx)?;
                    let disk = member.arena.disk_id.clone();
                    let res = member.write_cert(backend, namespace, slot, cert);
                    Some((disk, res))
                })
                .collect()
        } else {
            std::thread::scope(|scope| {
                let handles = self
                    .members
                    .iter_mut()
                    .enumerate()
                    .filter_map(|(idx, member)| {
                        let slot = *slot_by_idx.get(&idx)?;
                        let disk = member.arena.disk_id.clone();
                        Some(scope.spawn(move || {
                            let res = member.write_cert(backend, namespace, slot, cert);
                            (disk, res)
                        }))
                    })
                    .collect::<Vec<_>>();
                handles
                    .into_iter()
                    .map(|h| h.join().expect("block tree cert write worker panicked"))
                    .collect()
            })
        };
        if let Some(m) = metrics {
            m.observe(
                crate::storage::raw::paged_metadata::CommitPhase::Certificate,
                cert_start.elapsed(),
            );
        }
        let mut certified = 0usize;
        for (disk, res) in cert_results {
            match res {
                Ok(()) => {
                    certified += 1;
                    if let Some(io) = committed.get_mut(&disk) {
                        io.pages_written += 1;
                    }
                }
                Err(err) => {
                    failures.insert(disk, err.to_string());
                }
            }
        }
        if !ambiguous.is_empty() {
            // Keep the ambiguous member in `members`. Its root or certificate
            // write may have reached the device even though the acknowledgement
            // did not, so it is not safe to read from it (`available`). It is
            // still a configured member: the next all-member barrier can
            // rewrite the current root/certificate once the device answers
            // again. Dropping it here shrinks `members` below the configured
            // count and leaves a live volume whose next write fails with
            // `need N, have N-1` even after the outage has cleared.
            let ambiguous_ids = self
                .members
                .iter()
                .enumerate()
                .filter(|(idx, _)| ambiguous.contains(idx))
                .map(|(_, m)| m.arena.disk_id.clone())
                .collect::<BTreeSet<_>>();
            self.available.retain(|id| !ambiguous_ids.contains(id));
        }
        if certified < self.quorum {
            self.fenced = true;
            return Err(ArgosError::IndeterminateCommit(format!(
                "block tree certificate: confirmed {certified} of {} required members",
                self.quorum
            )));
        }
        self.current = new_root.clone();
        // Admit newly written nodes into the verified cache.
        {
            let mut cache = self.cache.lock();
            for ((ptr, _), node) in plan.staged.iter().zip(plan.new_nodes) {
                cache.insert(
                    (ptr.block_id, ptr.payload_digest),
                    ptr.logical_size as usize + 256,
                    Arc::new(node),
                );
            }
        }
        Ok(CommitReport {
            txid: new_root.txid,
            root_hash: new_root.logical_hash,
            members: committed,
            failures,
        })
    }

    /// Zero-rewrite staged topology transition (add/remove/reshape/grow):
    /// updates ONLY the `REGION`/`FREE` entries for added/removed/grown members
    /// (~4 blocks instead of rewriting the entire metadata tree!), writes the
    /// staged root tagged with `next_epoch` to the inactive root slots, and
    /// returns the staged root ready to be certified after `epochs::publish`.
    #[allow(clippy::too_many_arguments)]
    pub fn stage_topology_transition(
        &self,
        union_backend: &dyn StorageBackend,
        next_epoch: u64,
        next_arenas: &[Arena],
        add_regions: &[DataRegion],
        remove_regions: &[DataRegion],
        grow_regions: &[(DataRegion, DataRegion)],
        extra_changes: &TreeChanges<TypedKey>,
    ) -> Result<BlockRoot> {
        self.check_writable()?;
        let empty = TreeChanges::new();
        let mut space =
            SpaceOverlay::new(|k| self.get(k), |w| self.scan(w).map(|p| p.records), &empty);
        for region in remove_regions {
            space.remove_region(region)?;
        }
        for region in add_regions {
            space.add_region(region)?;
        }
        for (old, new) in grow_regions {
            space.grow_region(old, new)?;
        }
        let mut region_changes = space.into_changes()?;
        for (k, v) in extra_changes {
            region_changes.insert(k.clone(), v.clone());
        }
        // Write the tiny ~4-block diff using the CURRENT (surviving) write layout
        // so that if we crash before `epochs::publish`, `old_epoch` ignores the
        // future-epoch root and all existing blocks remain untouched!
        // Note: if `remove_regions` removes a member, caller must have already
        // evacuated that member so the current write layout or surviving layout
        // excludes removed members.
        let mut stage_layout = self.write_layout.clone();
        let removed_ids: BTreeSet<&str> =
            remove_regions.iter().map(|r| r.disk_id.as_str()).collect();
        if stage_layout
            .devices
            .iter()
            .any(|d| removed_ids.contains(d.as_str()))
        {
            let survivors: Vec<String> = self
                .members
                .iter()
                .map(|m| m.arena.disk_id.clone())
                .filter(|d| !removed_ids.contains(d.as_str()))
                .collect();
            if survivors.is_empty() {
                return Err(ArgosError::Invalid(
                    "cannot remove every member from block tree".into(),
                ));
            }
            let k = stage_layout.k.min(survivors.len());
            let m = survivors.len() - k;
            stage_layout.k = k;
            stage_layout.m = m;
            stage_layout.devices = survivors;
        }
        let (plan, _overlay) = self.plan_commit(
            &region_changes,
            None,
            false,
            0,
            0,
            &stage_layout,
            next_epoch,
            self.current.features,
            true,
        )?;
        Self::persist_staged_blocks(union_backend, &plan.staged)?;
        // Write the staged root (tagged with `next_epoch`) to every new member's
        // Root Ring slot 0 AND every surviving member's inactive slot!
        let old_id = self.current.identity();
        let existing: BTreeMap<&str, &RootMember> = self
            .members
            .iter()
            .map(|m| (m.arena.disk_id.as_str(), m))
            .collect();
        for arena in next_arenas {
            if let Some(member) = existing.get(arena.disk_id.as_str()) {
                let mut m = (*member).clone();
                let slot = m.next_slot(old_id);
                m.write_root(union_backend, self.namespace, slot, plan.root.clone())?;
            } else {
                // Brand new member: format its 256 KiB Root Ring with the staged root!
                RootMember::format(union_backend, arena.clone(), self.namespace, &plan.root)?;
            }
        }
        Ok(plan.root)
    }

    /// Complete a staged topology transition after `epochs::publish(&next)` succeeds.
    pub fn activate_topology(
        &mut self,
        new_backend: Arc<dyn StorageBackend>,
        next_epoch: u64,
        next_arenas: Vec<Arena>,
        next_root: BlockRoot,
        next_layout: BlockWriteLayout,
    ) -> Result<()> {
        next_layout.validate()?;
        let mut new_members = Vec::with_capacity(next_arenas.len());
        let mut new_available = BTreeSet::new();
        let cert = BlockCert {
            epoch: next_root.epoch,
            txid: next_root.txid,
            logical_hash: next_root.logical_hash,
        };
        for arena in next_arenas {
            let mut m = RootMember::open(&*new_backend, arena, self.namespace, next_epoch)?;
            let slot = m
                .root_slot(next_root.identity())
                .unwrap_or_else(|| m.next_slot(next_root.identity()));
            if m.root_slot(next_root.identity()).is_none() {
                m.write_root(&*new_backend, self.namespace, slot, next_root.clone())?;
            }
            if !m.is_certified(slot) {
                m.write_cert(&*new_backend, self.namespace, slot, cert)?;
            }
            new_available.insert(m.arena.disk_id.clone());
            new_members.push(m);
        }
        self.backend = new_backend;
        self.configured_members = new_members.len();
        self.quorum = self.configured_members / 2 + 1;
        self.epoch = next_epoch;
        self.members = new_members;
        self.available = new_available;
        self.current = next_root;
        self.write_layout = next_layout;
        self.cache.lock().clear();
        Ok(())
    }

    /// Collect EVERY unique live `BlockPtr` reachable from `self.current.tree`
    /// (including `SNAPSHOT_DOMAIN` snapshots and `Blob` chains).
    fn collect_live_blocks(&self) -> Result<Vec<BlockPtr>> {
        let mut seen = BTreeSet::new();
        let mut out = Vec::new();
        let mut stack = Vec::new();
        if let Some(root) = &self.current.tree {
            stack.push(root.clone());
        }
        while let Some(ptr) = stack.pop() {
            if !seen.insert(ptr.block_id) {
                continue;
            }
            let node = self.read_node(&ptr)?;
            for child in node.children() {
                stack.push(child.clone());
            }
            out.push(ptr);
        }
        Ok(out)
    }

    /// Visit every unique `BlockPtr` owned by metadata (live tree, snapshots,
    /// snapshot deadlists, and retired metadata blocks) in bounded-memory
    /// traversal order. The callback runs once per block ID; this is the
    /// streaming counterpart of `all_owned_blocks` used by the exhaustive
    /// allocator audit.
    pub fn visit_owned_blocks(&self, mut visit: impl FnMut(&BlockPtr) -> Result<()>) -> Result<()> {
        let max_id = self.current.next_block_id.saturating_sub(1);
        let mut seen = crate::storage::raw::paged_metadata::spill::DiskBitset::new(max_id)?;
        let mut stack = Vec::new();
        if let Some(root) = &self.current.tree {
            stack.push(root.clone());
        }
        while let Some(ptr) = stack.pop() {
            if ptr.block_id == 0 || ptr.block_id > max_id {
                return Err(corrupt("metadata block ID out of lifecycle bounds"));
            }
            if seen.mark(ptr.block_id)? {
                continue;
            }
            visit(&ptr)?;
            let node = self.read_node(&ptr)?;
            for child in node.children() {
                if child.block_id == 0 || child.block_id > max_id {
                    return Err(corrupt("metadata block ID out of lifecycle bounds"));
                }
                if !seen.contains(child.block_id)? {
                    stack.push(child.clone());
                }
            }
        }
        for &tag in b"DR" {
            let prefix = meta_prefix(tag);
            let end = prefix
                .prefix_end()
                .map_or(Bound::Unbounded, Bound::Excluded);
            let mut start = Bound::Included(prefix);
            loop {
                let page = self.scan(&ScanWindow {
                    start: start.clone(),
                    end: end.clone(),
                    max_records: 128,
                    max_bytes: 1024 * 1024,
                    order: ScanOrder::Ascending,
                })?;
                for (_, bytes) in &page.records {
                    let ptr = if tag == b'D' {
                        decode_record::<BlockPtr>(bytes)?
                    } else {
                        decode_record::<RetiredMetaBlock>(bytes)?.ptr
                    };
                    if ptr.block_id == 0 || ptr.block_id > max_id {
                        return Err(corrupt("metadata block ID out of lifecycle bounds"));
                    }
                    if !seen.mark(ptr.block_id)? {
                        visit(&ptr)?;
                    }
                }
                let Some(last) = page.records.last().map(|(key, _)| key.clone()) else {
                    break;
                };
                if !page.more {
                    break;
                }
                start = Bound::Excluded(last);
            }
        }
        Ok(())
    }

    /// Collect EVERY unique `BlockPtr` owned by metadata (live tree, snapshots,
    /// snapshot deadlists, and retired metadata blocks). Used by `audit_free`,
    /// `rebuild_member_metadata_shards`, and diagnostics.
    pub fn all_owned_blocks(&self) -> Result<Vec<BlockPtr>> {
        let mut by_id: BTreeMap<u64, BlockPtr> = BTreeMap::new();
        for ptr in self.collect_live_blocks()? {
            by_id.insert(ptr.block_id, ptr);
        }
        for (_, bytes) in self.scan_prefix_all(meta_prefix(b'D'))? {
            let ptr: BlockPtr = decode_record(&bytes)?;
            by_id.entry(ptr.block_id).or_insert(ptr);
        }
        for (_, bytes) in self.scan_prefix_all(meta_prefix(b'R'))? {
            let record: RetiredMetaBlock = decode_record(&bytes)?;
            by_id.entry(record.ptr.block_id).or_insert(record.ptr);
        }
        Ok(by_id.into_values().collect())
    }

    /// Return every physical shard extent currently owned by metadata blocks
    /// (live + snapshots + deadlists + retired). `audit_free` combines these
    /// with data `PLACEMENT` extents and `FREE` intervals to prove an exact
    /// 100% physical partition of every member's `DataRegion`.
    pub fn owned_extents(&self) -> Result<Vec<PhysicalExtent>> {
        let mut extents = Vec::new();
        for ptr in self.all_owned_blocks()? {
            for shard in &ptr.shards {
                extents.push(shard.as_extent(ptr.birth_txid));
            }
        }
        Ok(extents)
    }

    /// Return distinct `(k, m, devices)` layouts currently present among live
    /// metadata blocks (proving coexisting layouts after topology changes!).
    pub fn live_block_layouts(&self) -> Result<BTreeSet<(u16, u16, Vec<String>)>> {
        let mut layouts = BTreeSet::new();
        for ptr in self.collect_live_blocks()? {
            let devices = ptr.shards.iter().map(|s| s.disk_id.clone()).collect();
            layouts.insert((ptr.k, ptr.m, devices));
        }
        Ok(layouts)
    }

    /// Scrub every live metadata block (including snapshots): read all `k + m`
    /// shards, verify per-shard digests and Merkle payload/logical digests, and
    /// repair damaged shards either in-place (reconstructing the exact verified
    /// shard bytes from parity) or by COW re-encoding into `repair_layout`.
    pub fn scrub_metadata(
        &mut self,
        repair_layout: Option<&BlockWriteLayout>,
        repair_original: bool,
    ) -> Result<MetadataScrubReport> {
        let mut report = MetadataScrubReport::default();
        let mut blocks_to_rewrite = BTreeSet::new();
        let mut seen = BTreeSet::new();
        let mut stack = Vec::new();
        if let Some(root) = &self.current.tree {
            stack.push(root.clone());
        }
        while let Some(ptr) = stack.pop() {
            if !seen.insert(ptr.block_id) {
                continue;
            }
            report.scanned += 1;
            let shards = ptr::read_shards(&*self.backend, &ptr, None, true)?;
            let missing_slots: Vec<usize> = shards
                .iter()
                .enumerate()
                .filter_map(|(i, s)| s.is_none().then_some(i))
                .collect();
            let damaged = !missing_slots.is_empty();
            if damaged {
                report.damaged += 1;
            }
            let decoded = ptr::reconstruct_all_shards(&ptr, shards).and_then(|recovered| {
                let opt: Vec<Option<Vec<u8>>> = recovered.iter().cloned().map(Some).collect();
                let bytes = ptr::decode_block(&ptr, opt, &self.keys, &self.pool)?;
                let node = BlockNode::decode(&bytes, ptr.digest_alg, ptr.logical_digest)?;
                Ok((recovered, node))
            });
            match decoded {
                Ok((recovered, node)) => {
                    for child in node.children() {
                        stack.push(child.clone());
                    }
                    if damaged {
                        if repair_layout.is_some() {
                            blocks_to_rewrite.insert(ptr.block_id);
                        } else if repair_original {
                            let mut repaired_all = true;
                            for slot in missing_slots {
                                let shard = &ptr.shards[slot];
                                if !self.available.contains(&shard.disk_id) {
                                    repaired_all = false;
                                    continue;
                                }
                                let bytes = &recovered[slot];
                                let res = self
                                    .backend
                                    .write_metadata_shard_batch(
                                        &shard.disk_id,
                                        &[(shard.offset, bytes)],
                                    )
                                    .and_then(|()| self.backend.flush_device(&shard.disk_id))
                                    .and_then(|()| {
                                        let _ = self.backend.drop_cache(
                                            &shard.disk_id,
                                            shard.offset,
                                            bytes.len() as u64,
                                        );
                                        let mut check = vec![0u8; bytes.len()];
                                        self.backend.read_metadata_shard_at(
                                            &shard.disk_id,
                                            shard.offset,
                                            &mut check,
                                        )?;
                                        if check != *bytes {
                                            return Err(ArgosError::Checksum(
                                                "metadata scrub repair readback mismatch".into(),
                                            ));
                                        }
                                        Ok(())
                                    });
                                if let Err(err) = res {
                                    repaired_all = false;
                                    report.failed += 1;
                                    report.failures.push((ptr.block_id, err.to_string()));
                                }
                            }
                            if repaired_all {
                                report.repaired += 1;
                            }
                        }
                    }
                }
                Err(err) => {
                    report.failed += 1;
                    report.failures.push((ptr.block_id, err.to_string()));
                }
            }
        }
        if !blocks_to_rewrite.is_empty() {
            if let Some(layout) = repair_layout {
                let count = self.rewrite_blocks(&blocks_to_rewrite, layout)?;
                report.repaired += count;
            }
        }
        Ok(report)
    }

    /// Rebuild (or copy with parity fallback) every metadata block shard stored
    /// on `disk` onto a blank replacement `destination`, preserving exact offsets,
    /// plus initialize the replacement member's 256 KiB Root Ring.
    pub fn rebuild_member_metadata_shards(
        &self,
        disk: &str,
        target_arena: Arena,
        destination: &dyn StorageBackend,
        copy_source: bool,
    ) -> Result<ReplacementReport> {
        let mut report = ReplacementReport::default();
        let disk_id = disk.to_owned();
        let all_blocks = self.all_owned_blocks()?;
        let mut batch: Vec<(u64, Vec<u8>)> = Vec::new();
        for ptr in all_blocks {
            let Some(shard) = ptr.shard_for_disk(disk) else {
                continue;
            };
            let copied = copy_source
                .then(|| {
                    let mut buf = vec![0u8; ptr.shard_size as usize];
                    self.backend
                        .read_metadata_shard_at(&disk_id, shard.offset, &mut buf)
                        .ok()
                        .filter(|()| ptr.digest_alg.digest(&buf) == shard.digest)
                        .map(|()| buf)
                })
                .flatten();
            let bytes = match copied {
                Some(b) => b,
                None => {
                    let mut avail = self.available.clone();
                    avail.remove(disk);
                    let mut shards = ptr::read_shards(&*self.backend, &ptr, Some(&avail), true)?;
                    shards[usize::from(shard.slot)] = None;
                    let mut recovered = ptr::reconstruct_all_shards(&ptr, shards)?;
                    std::mem::take(&mut recovered[usize::from(shard.slot)])
                }
            };
            report.objects += 1;
            report.bytes += bytes.len() as u64;
            batch.push((shard.offset, bytes));
            if batch.len() >= 64 {
                flush_replacement_batch(destination, &disk_id, &batch)?;
                batch.clear();
            }
        }
        if !batch.is_empty() {
            flush_replacement_batch(destination, &disk_id, &batch)?;
        }
        // Write the tiny 256 KiB replicated Root Ring to the replacement member.
        RootMember::format(destination, target_arena, self.namespace, &self.current)?;
        Ok(report)
    }

    /// Evacuate every live metadata block (including snapshots) that has a shard
    /// on `disk` by COW-rewriting those blocks into `new_layout` (which must
    /// not include `disk`), retiring their old extents, and reclaiming them once
    /// the recovery-root barrier rotates.
    pub fn evacuate_metadata_from_member(
        &mut self,
        disk: &str,
        new_layout: &BlockWriteLayout,
    ) -> Result<u64> {
        self.check_writable()?;
        new_layout.validate()?;
        if new_layout.devices.iter().any(|d| d == disk) {
            return Err(ArgosError::Invalid(
                "metadata evacuation layout must exclude the draining member".into(),
            ));
        }
        let targets: BTreeSet<u64> = self
            .collect_live_blocks()?
            .into_iter()
            .filter(|ptr| ptr.uses_disk(disk))
            .map(|ptr| ptr.block_id)
            .collect();
        if targets.is_empty() {
            return Ok(0);
        }
        let moved = self.rewrite_blocks(&targets, new_layout)?;
        // Switch active write layout to `new_layout` so follow-up rotates/GC
        // never allocate back onto the draining member.
        self.write_layout = new_layout.clone();
        Ok(moved)
    }

    /// COW-rewrite a specific set of live metadata block IDs (plus their ancestor
    /// paths up to the root) into `new_layout`, retiring the old blocks in the
    /// same converging shared-space transaction!
    fn rewrite_blocks(
        &mut self,
        targets: &BTreeSet<u64>,
        new_layout: &BlockWriteLayout,
    ) -> Result<u64> {
        if targets.is_empty() {
            return Ok(0);
        }
        self.check_writable()?;
        self.ensure_certified_base()?;
        let new_txid = self
            .current
            .txid
            .checked_add(1)
            .ok_or_else(|| ArgosError::Invalid("metadata transaction ID exhausted".into()))?;
        let dl_existing = self.scan_prefix_all(meta_prefix(b'D'))?;
        let mut dl_by_block: BTreeMap<u64, (TypedKey, u64)> = BTreeMap::new();
        for (k, v) in dl_existing {
            let ptr: BlockPtr = decode_record(&v)?;
            let suffix = &k.as_bytes()[2..];
            if suffix.len() >= 9 && suffix[0] == b'D' {
                let snap_txid = u64::from_be_bytes(suffix[1..9].try_into().unwrap());
                dl_by_block.insert(ptr.block_id, (k, snap_txid));
            }
        }
        let empty = TreeChanges::new();
        let mut known_killed: BTreeMap<u64, BlockPtr> = BTreeMap::new();
        let mut known_replaced: BTreeMap<u64, BlockPtr> = BTreeMap::new();
        let mut reserved_lens: Vec<u64> = Vec::new();
        let mut fixed_slab: Option<u64> = None;
        for pass in 0..10usize {
            let mut space =
                SpaceOverlay::new(|k| self.get(k), |w| self.scan(w).map(|p| p.records), &empty);
            let (reserved_extents, slab_alloc) = if let Some(slab_total) = fixed_slab {
                let mut per_disk_chunks = Vec::with_capacity(new_layout.devices.len());
                for disk in &new_layout.devices {
                    per_disk_chunks.push((
                        disk.clone(),
                        space.allocate_fixed_chunks(disk, slab_total, pass > 4)?,
                    ));
                }
                (
                    None,
                    Some(SlabAllocator::new(per_disk_chunks, &reserved_lens)),
                )
            } else if reserved_lens.is_empty() {
                (None, None)
            } else {
                let mut per_device: Vec<Vec<(u64, u64)>> =
                    Vec::with_capacity(new_layout.devices.len());
                for disk in &new_layout.devices {
                    per_device.push(space.allocate_batch(disk, &reserved_lens)?);
                }
                let by_block = (0..reserved_lens.len())
                    .map(|block_idx| {
                        new_layout
                            .devices
                            .iter()
                            .enumerate()
                            .map(|(dev_idx, disk)| {
                                let (off, len) = per_device[dev_idx][block_idx];
                                (disk.clone(), off, len)
                            })
                            .collect()
                    })
                    .collect();
                (Some(by_block), None)
            };
            let mut full_changes = space.into_changes()?;
            for ptr in known_killed.values() {
                // Every rewritten block is replaced in BOTH the live tree and
                // every snapshot subtree, so the old block can be retired
                // directly; if it was on a snapshot deadlist, move the deadlist
                // entry to its replacement block.
                if let Some((old_dl_key, snap_txid)) = dl_by_block.get(&ptr.block_id) {
                    full_changes.insert(old_dl_key.clone(), None);
                    if let Some(new_ptr) = known_replaced.get(&ptr.block_id) {
                        full_changes.insert(
                            deadlist_key(*snap_txid, new_ptr.block_id),
                            Some(encode_binary_record(new_ptr)?),
                        );
                    }
                }
                full_changes.insert(
                    retire_meta_key(new_txid, ptr.block_id),
                    Some(encode_binary_record(&RetiredMetaBlock {
                        retired_at: new_txid,
                        ptr: ptr.clone(),
                    })?),
                );
            }
            let mut builder = TreeBuilder {
                tree: self,
                txid: new_txid,
                next_block_id: self.current.next_block_id,
                layout: new_layout,
                reserved_extents,
                slab_alloc,
                all_placed: true,
                staged: Vec::new(),
                new_nodes: Vec::new(),
                needed_lens: Vec::new(),
                killed: BTreeMap::new(),
                replaced_by: BTreeMap::new(),
                plans: Vec::new(),
            };
            let mut new_tree_root = builder.update_catalog_with_rewrites(
                self.current.tree.as_ref(),
                &full_changes,
                None,
                targets,
            )?;

            let killed_matches = builder.killed.len() == known_killed.len()
                && builder.killed.keys().eq(known_killed.keys());
            if fixed_slab.is_some() && killed_matches && builder.all_placed {
                if let Some(slab) = builder.slab_alloc.as_ref() {
                    if let Some(slacks) = slab.final_root_slacks() {
                        let absorbed = if slacks.iter().all(|&s| s == 0) {
                            true
                        } else if let (Some(root_ptr), Some((last_ptr, _))) =
                            (new_tree_root.as_mut(), builder.staged.last_mut())
                        {
                            if root_ptr.block_id == last_ptr.block_id
                                && root_ptr.shards.len() == slacks.len()
                            {
                                absorb_root_slack(root_ptr, new_layout, &slacks)
                                    && absorb_root_slack(last_ptr, new_layout, &slacks)
                            } else {
                                false
                            }
                        } else {
                            false
                        };
                        if absorbed {
                            let moved = targets
                                .iter()
                                .filter(|id| builder.killed.contains_key(id))
                                .count() as u64;
                            let logical_hash =
                                compute_logical_hash(self.current.features, new_tree_root.as_ref());
                            let root = BlockRoot {
                                epoch: self.epoch,
                                txid: new_txid,
                                next_block_id: builder.next_block_id,
                                features: self.current.features,
                                tree: new_tree_root,
                                logical_hash,
                            };
                            self.execute_plan(PlannedCommit {
                                root,
                                staged: builder.staged,
                                new_nodes: builder.new_nodes,
                            })?;
                            return Ok(moved);
                        }
                    }
                }
            }
            let lengths_match = fixed_slab.is_none()
                && builder.all_placed
                && builder.needed_lens.len() == reserved_lens.len()
                && builder.needed_lens == reserved_lens;
            if killed_matches && lengths_match {
                let moved = targets
                    .iter()
                    .filter(|id| builder.killed.contains_key(id))
                    .count() as u64;
                let logical_hash =
                    compute_logical_hash(self.current.features, new_tree_root.as_ref());
                let root = BlockRoot {
                    epoch: self.epoch,
                    txid: new_txid,
                    next_block_id: builder.next_block_id,
                    features: self.current.features,
                    tree: new_tree_root,
                    logical_hash,
                };
                self.execute_plan(PlannedCommit {
                    root,
                    staged: builder.staged,
                    new_nodes: builder.new_nodes,
                })?;
                return Ok(moved);
            }
            if pass >= 3 {
                fixed_slab = Some(builder.next_slab_size(fixed_slab));
            }
            known_killed = builder.killed;
            known_replaced = builder.replaced_by;
            reserved_lens = builder.needed_lens;
        }
        Err(corrupt("metadata block rewrite failed to converge"))
    }
}

fn flush_replacement_batch(
    destination: &dyn StorageBackend,
    disk: &String,
    batch: &[(u64, Vec<u8>)],
) -> Result<()> {
    let writes = batch
        .iter()
        .map(|(off, bytes)| (*off, bytes.as_slice()))
        .collect::<Vec<_>>();
    destination.write_metadata_shard_batch(disk, &writes)?;
    destination.flush_device(disk)?;
    for (off, expected) in batch {
        let _ = destination.drop_cache(disk, *off, expected.len() as u64);
        let mut actual = vec![0u8; expected.len()];
        destination.read_metadata_shard_at(disk, *off, &mut actual)?;
        if actual != *expected {
            return Err(ArgosError::Checksum(
                "replacement metadata shard readback mismatch".into(),
            ));
        }
    }
    Ok(())
}

struct PlannedCommit {
    root: BlockRoot,
    staged: Vec<(BlockPtr, Vec<Vec<u8>>)>,
    new_nodes: Vec<BlockNode>,
}

pub(super) struct PreparedCommit {
    plan: PlannedCommit,
}

impl PreparedCommit {
    pub(super) fn txid(&self) -> u64 {
        self.plan.root.txid
    }
}

struct DiskSlabCursor {
    disk_id: String,
    chunks: Vec<(u64, u64)>,
    chunk_idx: usize,
    used_in_chunk: u64,
}

impl DiskSlabCursor {
    fn take(&mut self, ext_len: u64, remaining: &[u64]) -> Option<(String, u64, u64)> {
        let &(base, len) = self.chunks.get(self.chunk_idx)?;
        let rem = len.saturating_sub(self.used_in_chunk);
        if rem < ext_len {
            // Cannot skip a non-empty chunk without stranding bytes.
            return None;
        }
        let off = base + self.used_in_chunk;
        // Leave at least one block for each subsequent chunk, even if the
        // next block would fit here. Fold only this chunk's contiguous tail
        // into its last owner before the parent encodes the pointer.
        let later_chunks = self.chunks.len() - self.chunk_idx - 1;
        let grant = if later_chunks > 0
            && (remaining.len() == later_chunks
                || remaining.first().is_some_and(|&next| rem - ext_len < next))
        {
            self.chunk_idx += 1;
            self.used_in_chunk = 0;
            rem
        } else {
            self.used_in_chunk += ext_len;
            if self.used_in_chunk == len && self.chunk_idx + 1 < self.chunks.len() {
                self.chunk_idx += 1;
                self.used_in_chunk = 0;
            }
            ext_len
        };
        Some((self.disk_id.clone(), off, grant))
    }

    fn final_slack(&self) -> Option<u64> {
        if self.chunk_idx + 1 != self.chunks.len() {
            return None;
        }
        // The cursor can advance into the final chunk after a block folded the
        // remaining tail of the previous chunk, without ever placing a block in
        // the final chunk.  That chunk is not adjacent to the root extent, so
        // its length must not be added to the root's shard lengths.  Returning
        // None makes the planner retry with a tighter slab instead.
        if self.used_in_chunk == 0 {
            return None;
        }
        let (_, len) = self.chunks.get(self.chunk_idx)?;
        Some(len.saturating_sub(self.used_in_chunk))
    }
}

struct SlabAllocator {
    disks: Vec<DiskSlabCursor>,
    prev_lens: Vec<u64>,
    packed: Option<std::vec::IntoIter<Vec<(String, u64, u64)>>>,
}

impl SlabAllocator {
    fn new(per_disk_chunks: Vec<(String, Vec<(u64, u64)>)>, prev_lens: &[u64]) -> Self {
        let disks: Vec<_> = per_disk_chunks
            .into_iter()
            .map(|(disk_id, chunks)| DiskSlabCursor {
                disk_id,
                chunks,
                chunk_idx: 0,
                used_in_chunk: 0,
            })
            .collect();
        let packed = if disks.iter().any(|d| d.chunks.len() > 1) {
            Self::pack(&disks, prev_lens)
        } else {
            None
        };
        Self {
            disks,
            prev_lens: prev_lens.to_vec(),
            packed: packed.map(Vec::into_iter),
        }
    }

    // Best-fit decreasing keeps small shards available to fill holes that
    // sequential placement would strand. Return grants in tree-build order
    // so every parent encodes its children's final offsets and lengths.
    fn pack(disks: &[DiskSlabCursor], lens: &[u64]) -> Option<Vec<Vec<(String, u64, u64)>>> {
        let mut order: Vec<_> = (0..lens.len()).collect();
        order.sort_by_key(|&i| std::cmp::Reverse(lens[i]));
        let mut blocks = vec![Vec::new(); lens.len()];
        for disk in disks {
            let mut free = BTreeSet::new();
            let mut empty = BTreeSet::new();
            let mut last = vec![None; disk.chunks.len()];
            for (i, &(_, len)) in disk.chunks.iter().enumerate() {
                free.insert((len, i));
                empty.insert((len, i));
            }
            for (pos, &block) in order.iter().enumerate() {
                let len = lens[block];
                // Every reservation must acquire an owner. When only one
                // block per untouched chunk remains, stop filling old chunks.
                let candidates = if order.len() - pos == empty.len() {
                    &empty
                } else {
                    &free
                };
                let &(left, i) = candidates.range((len, 0)..).next()?;
                free.remove(&(left, i));
                empty.remove(&(left, i));
                let (base, size) = disk.chunks[i];
                free.insert((left - len, i));
                blocks[block].push((disk.disk_id.clone(), base + (size - left), len));
                last[i] = Some(block);
            }
            for (left, i) in free {
                blocks[last[i]?].last_mut()?.2 += left;
            }
        }
        Some(blocks)
    }

    fn take(&mut self, block_idx: usize, ext_len: u64) -> Option<Vec<(String, u64, u64)>> {
        if let Some(packed) = &mut self.packed {
            let grant = packed.next()?;
            if grant.iter().any(|e| e.2 < ext_len) {
                return None;
            }
            return Some(grant);
        }
        let remaining = self.prev_lens.get(block_idx + 1..).unwrap_or_default();
        let mut out = Vec::with_capacity(self.disks.len());
        for cursor in &mut self.disks {
            out.push(cursor.take(ext_len, remaining)?);
        }
        Some(out)
    }

    fn final_root_slacks(&self) -> Option<Vec<u64>> {
        if let Some(packed) = &self.packed {
            // Tails are already owned, but a shorter build would leak grants.
            return (packed.len() == 0).then(|| vec![0; self.disks.len()]);
        }
        self.disks.iter().map(DiskSlabCursor::final_slack).collect()
    }
}

// TreeBuilder records COW node contents as a plan first. This preserves the
// exact node creation / block-ID / extent-placement order of the old sequential
// builder, while letting `materialize_planned` encode independent ready nodes
// concurrently before placing them in that same order.
#[derive(Clone, Debug, Eq, PartialEq)]
enum PlanPtr {
    Existing(BlockPtr),
    New(usize),
}

fn planned_block_ptr_encoded_len(layout: &BlockWriteLayout) -> usize {
    let nonce = if layout.key.is_some() {
        crate::data::crypto::NONCE_LEN
    } else {
        0
    };
    // Matches BlockPtr::encoded_len for a pointer emitted with `layout`.
    1 + 8
        + 8
        + 2
        + 2
        + 4
        + 4
        + 4
        + 1
        + 1
        + 8
        + 1
        + nonce
        + 32
        + 32
        + 2
        + layout
            .devices
            .iter()
            .map(|disk_id| 2 + 2 + disk_id.len() + 8 + 8 + 32)
            .sum::<usize>()
}

impl PlanPtr {
    fn encoded_len(&self, layout: &BlockWriteLayout) -> usize {
        match self {
            Self::Existing(ptr) => ptr.encoded_len(),
            Self::New(_) => planned_block_ptr_encoded_len(layout),
        }
    }

    fn resolve(self, finalized: &[BlockPtr]) -> Result<BlockPtr> {
        match self {
            Self::Existing(ptr) => Ok(ptr),
            Self::New(index) => finalized
                .get(index)
                .cloned()
                .ok_or_else(|| corrupt("unresolved metadata plan child")),
        }
    }

    fn push_dependency(&self, deps: &mut Vec<usize>) {
        if let Self::New(index) = self {
            deps.push(*index);
        }
    }
}

#[derive(Clone, Debug)]
enum PlanValue {
    Inline(Vec<u8>),
    Blob { len: usize, first: PlanPtr },
    Snapshot { txid: u64, root: PlanPtr },
}

impl PlanValue {
    fn encoded_len(&self, layout: &BlockWriteLayout) -> usize {
        1 + match self {
            Self::Inline(bytes) => 4 + bytes.len(),
            Self::Blob { first, .. } => 4 + first.encoded_len(layout),
            Self::Snapshot { root, .. } => 8 + root.encoded_len(layout),
        }
    }

    fn from_block_value(value: BlockValue) -> Self {
        match value {
            BlockValue::Inline(bytes) => Self::Inline(bytes),
            BlockValue::Blob { len, first } => Self::Blob {
                len,
                first: PlanPtr::Existing(first),
            },
            BlockValue::Snapshot { txid, root } => Self::Snapshot {
                txid,
                root: PlanPtr::Existing(root),
            },
        }
    }

    fn resolve(self, finalized: &[BlockPtr]) -> Result<BlockValue> {
        Ok(match self {
            Self::Inline(bytes) => BlockValue::Inline(bytes),
            Self::Blob { len, first } => BlockValue::Blob {
                len,
                first: first.resolve(finalized)?,
            },
            Self::Snapshot { txid, root } => BlockValue::Snapshot {
                txid,
                root: root.resolve(finalized)?,
            },
        })
    }
}

#[derive(Clone, Debug)]
enum PlanNode {
    Leaf(Vec<(TypedKey, PlanValue)>),
    Branch {
        level: u8,
        children: Vec<(TypedKey, PlanPtr)>,
    },
    Catalog(Vec<(u16, PlanPtr)>),
    Blob {
        next: Option<PlanPtr>,
        data: Vec<u8>,
    },
}

impl PlanNode {
    fn max_key(&self) -> Option<TypedKey> {
        match self {
            Self::Leaf(entries) => entries.last().map(|(key, _)| key.clone()),
            Self::Branch { children, .. } => children.last().map(|(key, _)| key.clone()),
            Self::Catalog(_) | Self::Blob { .. } => None,
        }
    }

    fn encoded_body_len(&self, layout: &BlockWriteLayout) -> usize {
        match self {
            Self::Leaf(entries) => entries
                .iter()
                .map(|(key, value)| key.encoded_len() + value.encoded_len(layout))
                .sum(),
            Self::Branch { children, .. } => children
                .iter()
                .map(|(key, ptr)| key.encoded_len() + ptr.encoded_len(layout))
                .sum(),
            Self::Catalog(roots) => roots
                .iter()
                .map(|(_, ptr)| 2 + ptr.encoded_len(layout))
                .sum(),
            Self::Blob { next, data } => {
                1 + next.as_ref().map_or(0, |ptr| ptr.encoded_len(layout)) + 4 + data.len()
            }
        }
    }

    fn fits(&self, layout: &BlockWriteLayout) -> bool {
        let count = match self {
            Self::Leaf(entries) => entries.len(),
            Self::Branch { children, .. } => children.len(),
            Self::Catalog(roots) => roots.len(),
            Self::Blob { .. } => 1,
        };
        if count <= 1 {
            return true;
        }
        let limit = match self {
            Self::Leaf(_) => node::LEAF_CAPACITY,
            _ => node::BRANCH_CAPACITY,
        };
        node::HEADER_LEN + self.encoded_body_len(layout) <= limit
    }

    fn dependencies(&self) -> Vec<usize> {
        let mut deps = Vec::new();
        match self {
            Self::Leaf(entries) => {
                for (_, value) in entries {
                    match value {
                        PlanValue::Inline(_) => {}
                        PlanValue::Blob { first, .. } => first.push_dependency(&mut deps),
                        PlanValue::Snapshot { root, .. } => root.push_dependency(&mut deps),
                    }
                }
            }
            Self::Branch { children, .. } => {
                for (_, ptr) in children {
                    ptr.push_dependency(&mut deps);
                }
            }
            Self::Catalog(roots) => {
                for (_, ptr) in roots {
                    ptr.push_dependency(&mut deps);
                }
            }
            Self::Blob { next, .. } => {
                if let Some(ptr) = next {
                    ptr.push_dependency(&mut deps);
                }
            }
        }
        deps
    }

    fn resolve(self, finalized: &[BlockPtr]) -> Result<BlockNode> {
        // Each plan is consumed exactly once by materialization. Move its
        // entries into the encoded node instead of cloning every key, inline
        // value and child pointer for each convergence pass.
        Ok(match self {
            Self::Leaf(entries) => BlockNode::Leaf(
                entries
                    .into_iter()
                    .map(|(key, value)| Ok((key, value.resolve(finalized)?)))
                    .collect::<Result<Vec<_>>>()?,
            ),
            Self::Branch { level, children } => BlockNode::Branch {
                level,
                children: children
                    .into_iter()
                    .map(|(key, ptr)| Ok((key, ptr.resolve(finalized)?)))
                    .collect::<Result<Vec<_>>>()?,
            },
            Self::Catalog(roots) => BlockNode::Catalog(
                roots
                    .into_iter()
                    .map(|(domain, ptr)| Ok((domain, ptr.resolve(finalized)?)))
                    .collect::<Result<Vec<_>>>()?,
            ),
            Self::Blob { next, data } => BlockNode::Blob {
                next: next.map(|ptr| ptr.resolve(finalized)).transpose()?,
                data,
            },
        })
    }
}

struct PlannedNode {
    node: PlanNode,
    replaced: Option<BlockPtr>,
    deps: Vec<usize>,
}

#[cfg(test)]
static PARALLEL_ENCODE_BATCHES: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);
#[cfg(test)]
static PARALLEL_ENCODED_NODES: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

#[cfg(test)]
pub(crate) fn reset_parallel_encode_stats() {
    PARALLEL_ENCODE_BATCHES.store(0, std::sync::atomic::Ordering::Relaxed);
    PARALLEL_ENCODED_NODES.store(0, std::sync::atomic::Ordering::Relaxed);
}

#[cfg(test)]
pub(crate) fn parallel_encode_stats() -> (usize, usize) {
    (
        PARALLEL_ENCODE_BATCHES.load(std::sync::atomic::Ordering::Relaxed),
        PARALLEL_ENCODED_NODES.load(std::sync::atomic::Ordering::Relaxed),
    )
}

/// Put allocated metadata extents into the rotated slot order of a block.
fn order_extents_for_devices(
    extents: Vec<(String, u64, u64)>,
    devices: &[String],
) -> Result<Vec<(String, u64, u64)>> {
    if extents.len() != devices.len() {
        return Err(corrupt("metadata extent count does not match device count"));
    }
    let mut by_disk = BTreeMap::new();
    for (disk, offset, length) in extents {
        if by_disk.insert(disk.clone(), (offset, length)).is_some() {
            return Err(corrupt("duplicate metadata extent device"));
        }
    }
    let mut ordered = Vec::with_capacity(devices.len());
    for disk in devices {
        let Some((offset, length)) = by_disk.remove(disk) else {
            return Err(corrupt("metadata extent missing rotated device"));
        };
        ordered.push((disk.clone(), offset, length));
    }
    if !by_disk.is_empty() {
        return Err(corrupt("unexpected metadata extent device"));
    }
    Ok(ordered)
}

/// Extend each shard of the final fixed-slab block by its per-disk slack.
/// `slacks` is in canonical `layout.devices` order while `ptr.shards` is in
/// rotated slot order, so match by device id rather than position.
fn absorb_root_slack(ptr: &mut BlockPtr, layout: &BlockWriteLayout, slacks: &[u64]) -> bool {
    if slacks.len() != layout.devices.len() || ptr.shards.len() != slacks.len() {
        return false;
    }
    if ptr
        .shards
        .iter()
        .any(|shard| !layout.devices.iter().any(|disk| disk == &shard.disk_id))
    {
        return false;
    }
    for (disk, &slack) in layout.devices.iter().zip(slacks) {
        let Some(shard) = ptr.shards.iter_mut().find(|shard| &shard.disk_id == disk) else {
            return false;
        };
        shard.length += slack;
    }
    true
}

fn encode_planned_node(
    block_id: u64,
    node: BlockNode,
    txid: u64,
    layout: &BlockWriteLayout,
    pool: &[u8; 16],
    dry_run: bool,
) -> Result<(BlockNode, ptr::EncodedBlock)> {
    let (logical_bytes, logical_digest) = node.encode(layout.digest_alg)?;
    let encoded = ptr::encode_block_mode(
        &logical_bytes,
        logical_digest,
        block_id,
        txid,
        layout,
        pool,
        dry_run,
    )?;
    Ok((node, encoded))
}

/// Result slot for one encoded node. Written once by whichever worker claims
/// the job and read only after the batch completes.
type EncodeSlot = Mutex<Option<Result<(BlockNode, ptr::EncodedBlock)>>>;

/// One claimable encode job: its result slot, block ID and owned node.
type EncodeJob = Mutex<Option<(usize, u64, BlockNode)>>;

/// One encode batch handed to the resident metadata encode pool.
///
/// The batch owns every node it carries. A worker that is still running can
/// never observe memory the submitter already released, so the deadline and
/// channel-error paths below stay sound without pinning the caller's frame.
///
/// Each job's node sits behind its own mutex so whichever thread claims the
/// job can take the node by value. `resolve` already produced one owned node
/// per job, so cloning it again at encode time copied every leaf and branch
/// a second time for nothing.
struct MetadataEncodeBatch {
    jobs: std::sync::Arc<[EncodeJob]>,
    txid: u64,
    layout: BlockWriteLayout,
    pool: [u8; 16],
    dry_run: bool,
    results: std::sync::Arc<Vec<EncodeSlot>>,
    next: std::sync::atomic::AtomicUsize,
    /// Counts finished jobs rather than woken workers: a worker that never
    /// dequeues the batch contributes nothing and cannot satisfy the barrier.
    completed: std::sync::atomic::AtomicUsize,
    submitter: std::thread::Thread,
}

struct MetadataEncodePool {
    inboxes: Vec<std::sync::mpsc::SyncSender<std::sync::Arc<MetadataEncodeBatch>>>,
}

impl MetadataEncodePool {
    fn new(workers: usize) -> Self {
        let mut inboxes = Vec::with_capacity(workers);
        for _ in 0..workers {
            let (sender, receiver) =
                std::sync::mpsc::sync_channel::<std::sync::Arc<MetadataEncodeBatch>>(2);
            // A pool that cannot start a worker simply has fewer inboxes; the
            // submitter still encodes, so a spawn failure degrades throughput
            // instead of failing a commit.
            if std::thread::Builder::new()
                .name("argosfs-metadata-encode".into())
                .spawn(move || {
                    while let Ok(batch) = receiver.recv() {
                        loop {
                            let index = batch
                                .next
                                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            if index >= batch.jobs.len() {
                                break;
                            }
                            let (slot, block_id, node) = match batch.jobs[index].lock().take() {
                                Some(job) => job,
                                None => continue,
                            };
                            // Each slot is written exactly once and only read
                            // after the batch completes, so a private mutex
                            // keeps that store off the other workers' path.
                            *batch.results[slot].lock() = Some(encode_planned_node(
                                block_id,
                                node,
                                batch.txid,
                                &batch.layout,
                                &batch.pool,
                                batch.dry_run,
                            ));
                            let previous = batch
                                .completed
                                .fetch_add(1, std::sync::atomic::Ordering::Release);
                            if previous + 1 >= batch.jobs.len() {
                                batch.submitter.unpark();
                            }
                        }
                    }
                })
                .is_ok()
            {
                inboxes.push(sender);
            }
        }
        Self { inboxes }
    }
}

fn metadata_encode_pool() -> &'static MetadataEncodePool {
    static POOL: std::sync::OnceLock<MetadataEncodePool> = std::sync::OnceLock::new();
    POOL.get_or_init(|| MetadataEncodePool::new(crate::util::cached_parallelism().clamp(1, 16)))
}

/// Encode one independent batch on the resident pool, with the submitting
/// thread joining the work.
///
/// Resident workers replace the scoped `spawn`/`join` pair this path used per
/// batch. Spawning and joining sixteen threads costs about a millisecond of
/// clone, mmap, futex wake and teardown, which exceeded the encode time of a
/// typical metadata batch; the resident pool keeps the same parallelism for a
/// wide commit while a narrow one pays only a channel send.
fn encode_batch_parallel(
    jobs: Vec<(u64, BlockNode)>,
    txid: u64,
    layout: &BlockWriteLayout,
    pool: &[u8; 16],
    dry_run: bool,
    workers: usize,
) -> Result<Vec<Result<(BlockNode, ptr::EncodedBlock)>>> {
    let total = jobs.len();
    let encoded_jobs: std::sync::Arc<[EncodeJob]> = jobs
        .into_iter()
        .enumerate()
        .map(|(index, (block_id, node))| Mutex::new(Some((index, block_id, node))))
        .collect();
    let results: std::sync::Arc<Vec<EncodeSlot>> =
        std::sync::Arc::new((0..total).map(|_| Mutex::new(None)).collect());
    let pool_ref = metadata_encode_pool();
    let batch = std::sync::Arc::new(MetadataEncodeBatch {
        jobs: encoded_jobs,
        txid,
        layout: layout.clone(),
        pool: *pool,
        dry_run,
        results: results.clone(),
        next: std::sync::atomic::AtomicUsize::new(0),
        completed: std::sync::atomic::AtomicUsize::new(0),
        submitter: std::thread::current(),
    });
    for sender in pool_ref.inboxes.iter().take(workers) {
        // A full or closed inbox only reduces the worker count for this
        // batch; the submitter below always makes progress on it.
        let _ = sender.try_send(std::sync::Arc::clone(&batch));
    }
    // The submitter encodes too. Waiting would park this thread for exactly
    // as long as the batch takes, which was the largest single cost of a
    // small commit; joining the work removes that wait and gives the batch
    // one more core on the same data.
    loop {
        let index = batch
            .next
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if index >= total {
            break;
        }
        let (slot, block_id, node) = match batch.jobs[index].lock().take() {
            Some(job) => job,
            None => continue,
        };
        *batch.results[slot].lock() = Some(encode_planned_node(
            block_id,
            node,
            batch.txid,
            &batch.layout,
            &batch.pool,
            batch.dry_run,
        ));
        batch
            .completed
            .fetch_add(1, std::sync::atomic::Ordering::Release);
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while batch.completed.load(std::sync::atomic::Ordering::Acquire) < total {
        if std::time::Instant::now() > deadline {
            return Err(ArgosError::Message(
                "metadata encode workers did not complete".into(),
            ));
        }
        // A worker unparks the submitter once the batch is complete, so the
        // timeout only bounds the pathological case.
        std::thread::park_timeout(std::time::Duration::from_millis(50));
    }
    Ok(batch
        .results
        .iter()
        .map(|slot| {
            slot.lock()
                .take()
                .unwrap_or_else(|| Err(corrupt("missing metadata encode result")))
        })
        .collect())
}

struct TreeBuilder<'a> {
    tree: &'a BlockTree,
    txid: u64,
    next_block_id: u64,
    layout: &'a BlockWriteLayout,
    reserved_extents: Option<Vec<Vec<(String, u64, u64)>>>,
    slab_alloc: Option<SlabAllocator>,
    all_placed: bool,
    staged: Vec<(BlockPtr, Vec<Vec<u8>>)>,
    new_nodes: Vec<BlockNode>,
    needed_lens: Vec<u64>,
    killed: BTreeMap<u64, BlockPtr>,
    replaced_by: BTreeMap<u64, BlockPtr>,
    plans: Vec<PlannedNode>,
}

enum EditVal<'a> {
    Bytes(&'a [u8]),
    Snapshot { txid: u64, root: PlanPtr },
}

impl<'a> TreeBuilder<'a> {
    fn next_slab_size(&self, previous: Option<u64>) -> u64 {
        let needed: u64 = self.needed_lens.iter().sum();
        let minimum = needed.saturating_add(16 * 1024);
        let (Some(prev), Some(slab)) = (previous, &self.slab_alloc) else {
            // Start with the exact observed shard total. Extra slab capacity
            // is only useful when a retry actually needs more blocks; on
            // fragmented free space, over-allocating can create more chunks
            // than there are blocks to own them.
            return needed;
        };
        // Changing the slab changes FREE and invalidates placement hints.
        // Retry a sufficient reservation with the observed lengths first.
        if prev >= needed && slab.prev_lens != self.needed_lens {
            return prev;
        }
        if !self.all_placed {
            return prev.saturating_add(32 * 1024).max(minimum);
        }
        if slab.final_root_slacks().is_none() {
            needed
        } else {
            prev
        }
    }

    fn plan_node(&mut self, node: PlanNode, replaced: Option<BlockPtr>) -> Result<PlanPtr> {
        if let Some(old) = &replaced {
            self.killed.insert(old.block_id, old.clone());
        }
        let index = self.plans.len();
        let deps = node.dependencies();
        if deps.iter().any(|&dep| dep >= index) {
            return Err(corrupt("metadata plan dependency order mismatch"));
        }
        self.plans.push(PlannedNode {
            node,
            replaced,
            deps,
        });
        Ok(PlanPtr::New(index))
    }

    fn materialize_planned(&mut self) -> Result<Vec<BlockPtr>> {
        // Plans are in the old `store_node` call order, so every child plan has
        // a smaller index. A batch may extend while all of its dependencies are
        // already finalized; those nodes are independent and encode on scoped
        // worker threads. Block IDs and extent placement are still assigned in
        // plan order below, keeping on-disk layout and convergence identical.
        let mut plans = std::mem::take(&mut self.plans);
        if plans.is_empty() {
            return Ok(Vec::new());
        }
        let layout = self.layout;
        let txid = self.txid;
        let pool = self.tree.pool;
        let dry_run = self.reserved_extents.is_none() && self.slab_alloc.is_none();
        let mut finalized = Vec::with_capacity(plans.len());
        let mut start = 0usize;
        while start < plans.len() {
            let mut end = start + 1;
            while end < plans.len() && plans[end].deps.iter().all(|&dep| dep < start) {
                end += 1;
            }
            let mut jobs = Vec::with_capacity(end - start);
            let batch = &mut plans[start..end];
            for plan in batch {
                let block_id = self.next_block_id;
                self.next_block_id = block_id
                    .checked_add(1)
                    .ok_or_else(|| corrupt("metadata block ID exhausted"))?;
                let node = std::mem::replace(&mut plan.node, PlanNode::Catalog(Vec::new()))
                    .resolve(&finalized)?;
                jobs.push((block_id, node));
            }
            let work_bytes: usize = jobs.iter().map(|(_, node)| node.encoded_body_len()).sum();
            let workers = crate::util::cached_parallelism()
                .clamp(1, 16)
                .min(jobs.len());
            let parallel = workers > 1 && (jobs.len() >= 4 || work_bytes >= 32 * 1024);
            #[cfg(test)]
            if parallel {
                PARALLEL_ENCODE_BATCHES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                PARALLEL_ENCODED_NODES.fetch_add(jobs.len(), std::sync::atomic::Ordering::Relaxed);
            }
            let results: Vec<Result<(BlockNode, ptr::EncodedBlock)>> = if !parallel {
                jobs.into_iter()
                    .map(|(block_id, node)| {
                        encode_planned_node(block_id, node, txid, layout, &pool, dry_run)
                    })
                    .collect()
            } else {
                encode_batch_parallel(jobs, txid, layout, &pool, dry_run, workers)?
            };
            for (plan, result) in plans[start..end].iter().zip(results) {
                let (node, encoded) = result?;
                let ext_len = encoded.extent_len();
                let idx = self.needed_lens.len();
                self.needed_lens.push(ext_len);
                let extents = if let Some(slab) = self.slab_alloc.as_mut() {
                    if let Some(exts) = slab.take(idx, ext_len) {
                        exts
                    } else {
                        self.all_placed = false;
                        encoded
                            .devices
                            .iter()
                            .map(|d| (d.clone(), EXTENT_ALIGN * (idx as u64 + 1), ext_len))
                            .collect()
                    }
                } else if let Some(reserved) = self
                    .reserved_extents
                    .as_ref()
                    .and_then(|v| v.get(idx))
                    .filter(|exts| {
                        exts.len() == encoded.devices.len()
                            && exts.iter().all(|(_, _, l)| *l >= ext_len)
                    })
                {
                    reserved.clone()
                } else {
                    self.all_placed = false;
                    encoded
                        .devices
                        .iter()
                        .map(|d| (d.clone(), EXTENT_ALIGN * (idx as u64 + 1), ext_len))
                        .collect()
                };
                let extents = order_extents_for_devices(extents, &encoded.devices)?;
                let (ptr, shards) = encoded.finalize(extents)?;
                if let Some(old) = &plan.replaced {
                    self.replaced_by.insert(old.block_id, ptr.clone());
                }
                self.staged.push((ptr.clone(), shards));
                self.new_nodes.push(node);
                finalized.push(ptr);
            }
            start = end;
        }
        Ok(finalized)
    }

    fn resolve_root(&mut self, planned: Option<PlanPtr>) -> Result<Option<BlockPtr>> {
        let finalized = self.materialize_planned()?;
        planned.map(|ptr| ptr.resolve(&finalized)).transpose()
    }

    fn plan_blob(&mut self, bytes: &[u8]) -> Result<PlanValue> {
        if bytes.len() <= INLINE_MAX {
            return Ok(PlanValue::Inline(bytes.to_vec()));
        }
        let mut next = None;
        for chunk in bytes.chunks(BLOB_MAX).rev() {
            let ptr = self.plan_node(
                PlanNode::Blob {
                    next,
                    data: chunk.to_vec(),
                },
                None,
            )?;
            next = Some(ptr);
        }
        Ok(PlanValue::Blob {
            len: bytes.len(),
            first: next.ok_or_else(|| corrupt("empty overflow blob"))?,
        })
    }

    fn kill_blob_chain(&mut self, first: &BlockPtr) -> Result<()> {
        let mut cur = Some(first.clone());
        while let Some(ptr) = cur {
            let node = self.tree.read_node(&ptr)?;
            self.killed.insert(ptr.block_id, ptr);
            match &*node {
                BlockNode::Blob { next, .. } => cur = next.clone(),
                _ => return Err(corrupt("blob chain points to non-blob node")),
            }
        }
        Ok(())
    }

    fn rewrite_blob_chain(
        &mut self,
        first: &BlockPtr,
        targets: &BTreeSet<u64>,
    ) -> Result<(PlanPtr, bool)> {
        let mut chain = Vec::new();
        let mut cur = Some(first.clone());
        let mut any_hit = false;
        while let Some(ptr) = cur {
            let hit = targets.contains(&ptr.block_id);
            any_hit |= hit;
            let node = self.tree.read_node_owned(&ptr)?;
            match node {
                BlockNode::Blob { next, data } => {
                    chain.push((ptr, data));
                    cur = next;
                }
                _ => return Err(corrupt("blob chain points to non-blob node")),
            }
        }
        if !any_hit {
            return Ok((PlanPtr::Existing(first.clone()), false));
        }
        let mut next = None;
        for (old_ptr, data) in chain.into_iter().rev() {
            let new_ptr = self.plan_node(PlanNode::Blob { next, data }, Some(old_ptr))?;
            next = Some(new_ptr);
        }
        Ok((next.unwrap(), true))
    }

    fn rewrite_node_if_needed(
        &mut self,
        ptr: &BlockPtr,
        targets: &BTreeSet<u64>,
    ) -> Result<(PlanPtr, bool)> {
        let self_hit = targets.contains(&ptr.block_id);
        let node = self.tree.read_node_owned(ptr)?;
        match node {
            BlockNode::Catalog(domains) => {
                let mut changed = self_hit;
                let mut next = Vec::with_capacity(domains.len());
                for (d, child) in domains {
                    let (new_child, c) = self.rewrite_node_if_needed(&child, targets)?;
                    changed |= c;
                    next.push((d, new_child));
                }
                if changed {
                    Ok((
                        self.plan_node(PlanNode::Catalog(next), Some(ptr.clone()))?,
                        true,
                    ))
                } else {
                    Ok((PlanPtr::Existing(ptr.clone()), false))
                }
            }
            BlockNode::Branch { level, children } => {
                let mut changed = self_hit;
                let mut next = Vec::with_capacity(children.len());
                for (k, child) in children {
                    let (new_child, c) = self.rewrite_node_if_needed(&child, targets)?;
                    changed |= c;
                    next.push((k, new_child));
                }
                if changed {
                    Ok((
                        self.plan_node(
                            PlanNode::Branch {
                                level,
                                children: next,
                            },
                            Some(ptr.clone()),
                        )?,
                        true,
                    ))
                } else {
                    Ok((PlanPtr::Existing(ptr.clone()), false))
                }
            }
            BlockNode::Leaf(entries) => {
                let mut changed = self_hit;
                let mut next = Vec::with_capacity(entries.len());
                for (k, v) in entries {
                    let new_v = match v {
                        BlockValue::Inline(b) => PlanValue::Inline(b),
                        BlockValue::Blob { len, first } => {
                            let (new_first, c) = self.rewrite_blob_chain(&first, targets)?;
                            changed |= c;
                            PlanValue::Blob {
                                len,
                                first: new_first,
                            }
                        }
                        BlockValue::Snapshot { txid, root } => {
                            let (new_root, c) = self.rewrite_node_if_needed(&root, targets)?;
                            changed |= c;
                            PlanValue::Snapshot {
                                txid,
                                root: new_root,
                            }
                        }
                    };
                    next.push((k, new_v));
                }
                if changed {
                    Ok((
                        self.plan_node(PlanNode::Leaf(next), Some(ptr.clone()))?,
                        true,
                    ))
                } else {
                    Ok((PlanPtr::Existing(ptr.clone()), false))
                }
            }
            BlockNode::Blob { .. } => Err(corrupt("unexpected blob node in tree rewrite")),
        }
    }

    fn update_catalog(
        &mut self,
        root: Option<&BlockPtr>,
        changes: &TreeChanges<TypedKey>,
        snapshot: Option<&SnapshotEdit<TypedKey>>,
    ) -> Result<Option<BlockPtr>> {
        let empty = BTreeSet::new();
        self.update_catalog_with_rewrites(root, changes, snapshot, &empty)
    }

    fn update_catalog_with_rewrites(
        &mut self,
        root: Option<&BlockPtr>,
        changes: &TreeChanges<TypedKey>,
        snapshot: Option<&SnapshotEdit<TypedKey>>,
        rewrite_targets: &BTreeSet<u64>,
    ) -> Result<Option<BlockPtr>> {
        let planned = self.plan_catalog_with_rewrites(root, changes, snapshot, rewrite_targets)?;
        self.resolve_root(planned)
    }

    fn plan_catalog_with_rewrites(
        &mut self,
        root: Option<&BlockPtr>,
        changes: &TreeChanges<TypedKey>,
        snapshot: Option<&SnapshotEdit<TypedKey>>,
        rewrite_targets: &BTreeSet<u64>,
    ) -> Result<Option<PlanPtr>> {
        let before: BTreeMap<u16, BlockPtr> = match root {
            Some(ptr) => match &*self.tree.read_node(ptr)? {
                BlockNode::Catalog(domains) => domains.iter().cloned().collect(),
                _ => return Err(corrupt("block tree root is not a catalog")),
            },
            None => BTreeMap::new(),
        };
        let before_plan: BTreeMap<u16, PlanPtr> = before
            .iter()
            .map(|(&d, p)| (d, PlanPtr::Existing(p.clone())))
            .collect();
        let mut roots = before_plan.clone();

        // Group ordinary key changes by domain.
        let mut by_domain: BTreeMap<u16, Vec<(&TypedKey, Option<EditVal<'_>>)>> = BTreeMap::new();
        for (key, value) in changes {
            by_domain
                .entry(key.domain())
                .or_default()
                .push((key, value.as_deref().map(EditVal::Bytes)));
        }

        // Handle snapshot create/delete on SNAPSHOT_DOMAIN.
        if let Some(edit) = snapshot {
            match edit {
                SnapshotEdit::Create(snap_key) => {
                    let captured: Vec<(u16, BlockPtr)> = before
                        .iter()
                        .filter(|(d, _)| {
                            !matches!(
                                **d,
                                SNAPSHOT_DOMAIN | SNAPSHOT_PIN_DOMAIN | META_RETIRE_DOMAIN
                            )
                        })
                        .map(|(&d, p)| (d, p.clone()))
                        .collect();
                    if captured.is_empty() {
                        return Err(ArgosError::Invalid(
                            "cannot snapshot an empty metadata catalog".into(),
                        ));
                    }
                    let historical = if !before.contains_key(&SNAPSHOT_DOMAIN)
                        && !before.contains_key(&SNAPSHOT_PIN_DOMAIN)
                        && !before.contains_key(&META_RETIRE_DOMAIN)
                    {
                        PlanPtr::Existing(
                            root.cloned()
                                .ok_or_else(|| corrupt("snapshot base missing"))?,
                        )
                    } else {
                        self.plan_node(
                            PlanNode::Catalog(
                                captured
                                    .into_iter()
                                    .map(|(d, p)| (d, PlanPtr::Existing(p)))
                                    .collect(),
                            ),
                            None,
                        )?
                    };
                    by_domain.entry(SNAPSHOT_DOMAIN).or_default().push((
                        snap_key,
                        Some(EditVal::Snapshot {
                            txid: self.tree.current.txid,
                            root: historical,
                        }),
                    ));
                }
                SnapshotEdit::Delete(snap_key) => {
                    by_domain
                        .entry(SNAPSHOT_DOMAIN)
                        .or_default()
                        .push((snap_key, None));
                }
            }
        }

        // Apply domain changes AND targeted rewrites in one clean pass per
        // domain. Place cold user/object domains first and hot internal
        // allocator/retire domains (REGION=8, FREE=9, META_RETIRE=15) last
        // right before the Catalog so hot blocks sit contiguously at the tail
        // of each commit slab and coalesce cleanly when replaced on the next
        // commit without stranding cold leaves in the middle of FREE!
        let mut all_domains: Vec<u16> = roots
            .keys()
            .copied()
            .chain(by_domain.keys().copied())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        all_domains.sort_by_key(|&d| {
            let hot = matches!(
                d,
                alloc::REGION_DOMAIN | alloc::FREE_DOMAIN | META_RETIRE_DOMAIN
            );
            (hot, d)
        });
        for domain in all_domains {
            let domain_changes = by_domain.remove(&domain);
            let existing = roots.get(&domain).cloned();
            let updated = match (existing, domain_changes) {
                (Some(ptr), Some(edits)) => {
                    self.apply_domain_edits(ptr, &edits, rewrite_targets)?
                }
                (None, Some(edits)) => self.build_empty_domain(&edits)?,
                (Some(ptr), None) if !rewrite_targets.is_empty() => {
                    let ptr = match ptr {
                        PlanPtr::Existing(ptr) => ptr,
                        PlanPtr::New(_) => return Err(corrupt("unexpected planned domain root")),
                    };
                    let (new_ptr, _) = self.rewrite_node_if_needed(&ptr, rewrite_targets)?;
                    Some(new_ptr)
                }
                (other, None) => other,
            };
            match updated {
                Some(ptr) => {
                    roots.insert(domain, ptr);
                }
                None => {
                    roots.remove(&domain);
                }
            }
        }

        let catalog_hit = root.is_some_and(|r| rewrite_targets.contains(&r.block_id));
        if roots == before_plan && !catalog_hit {
            return Ok(root.cloned().map(PlanPtr::Existing));
        }
        if roots.is_empty() {
            if let Some(old) = root {
                self.killed.insert(old.block_id, old.clone());
            }
            return Ok(None);
        }
        let new_catalog = self.plan_node(
            PlanNode::Catalog(roots.into_iter().collect()),
            root.cloned(),
        )?;
        Ok(Some(new_catalog))
    }

    fn build_empty_domain(
        &mut self,
        edits: &[(&TypedKey, Option<EditVal<'_>>)],
    ) -> Result<Option<PlanPtr>> {
        let mut entries = Vec::new();
        for &(key, ref val) in edits {
            let Some(val) = val else {
                continue;
            };
            let bv = match val {
                EditVal::Bytes(b) => self.plan_blob(b)?,
                EditVal::Snapshot { txid, root } => PlanValue::Snapshot {
                    txid: *txid,
                    root: root.clone(),
                },
            };
            entries.push((key.clone(), bv));
        }
        if entries.is_empty() {
            return Ok(None);
        }
        let leaves = self.pack_and_store_leaves(entries)?;
        self.build_branch_levels(leaves, 0)
    }

    fn pack_and_store_leaves(
        &mut self,
        entries: Vec<(TypedKey, PlanValue)>,
    ) -> Result<Vec<(TypedKey, PlanPtr)>> {
        // `fits` re-sums the encoded length of the whole leaf on every entry,
        // which makes packing a large domain quadratic. Track the running
        // length instead. The limit and the per-entry length are unchanged, so
        // the split points are identical to the previous walk.
        let mut out = Vec::new();
        let mut cur: Vec<(TypedKey, PlanValue)> = Vec::new();
        let mut cur_len = node::HEADER_LEN;
        let limit = node::LEAF_CAPACITY;
        for (k, v) in entries {
            let item_len = k.encoded_len() + v.encoded_len(self.layout);
            // A single entry always fits, matching `fits`.
            if !cur.is_empty() && cur_len + item_len > limit {
                let max = cur.last().unwrap().0.clone();
                let ptr = self.plan_node(PlanNode::Leaf(std::mem::take(&mut cur)), None)?;
                out.push((max, ptr));
                cur_len = node::HEADER_LEN;
            }
            cur_len += item_len;
            cur.push((k, v));
        }
        if !cur.is_empty() {
            let max = cur.last().unwrap().0.clone();
            let ptr = self.plan_node(PlanNode::Leaf(cur), None)?;
            out.push((max, ptr));
        }
        Ok(out)
    }

    fn build_branch_levels(
        &mut self,
        mut items: Vec<(TypedKey, PlanPtr)>,
        mut child_level: u8,
    ) -> Result<Option<PlanPtr>> {
        if items.is_empty() {
            return Ok(None);
        }
        while items.len() > 1 {
            let level = child_level
                .checked_add(1)
                .ok_or_else(|| corrupt("block tree height overflow"))?;
            let mut parents = Vec::new();
            let mut cur: Vec<(TypedKey, PlanPtr)> = Vec::new();
            for item in items {
                cur.push(item);
                let node = PlanNode::Branch {
                    level,
                    children: cur,
                };
                if !node.fits(self.layout) {
                    let PlanNode::Branch { mut children, .. } = node else {
                        unreachable!()
                    };
                    let last = children.pop().unwrap();
                    let max = children.last().unwrap().0.clone();
                    let ptr = self.plan_node(PlanNode::Branch { level, children }, None)?;
                    parents.push((max, ptr));
                    cur = vec![last];
                } else {
                    let PlanNode::Branch { children, .. } = node else {
                        unreachable!()
                    };
                    cur = children;
                }
            }
            if !cur.is_empty() {
                let max = cur.last().unwrap().0.clone();
                let ptr = self.plan_node(
                    PlanNode::Branch {
                        level,
                        children: cur,
                    },
                    None,
                )?;
                parents.push((max, ptr));
            }
            items = parents;
            child_level = level;
        }
        Ok(Some(items.pop().unwrap().1))
    }

    fn apply_domain_edits(
        &mut self,
        root: PlanPtr,
        edits: &[(&TypedKey, Option<EditVal<'_>>)],
        rewrite_targets: &BTreeSet<u64>,
    ) -> Result<Option<PlanPtr>> {
        let root_ptr = match &root {
            PlanPtr::Existing(ptr) => ptr.clone(),
            PlanPtr::New(_) => return Err(corrupt("domain root was not finalized")),
        };
        let root_level = self
            .tree
            .read_node(&root_ptr)?
            .level()
            .ok_or_else(|| corrupt("domain root is not leaf or branch"))?;
        let pieces = self.apply_to_node(root_ptr, edits, rewrite_targets)?;
        self.build_branch_levels(pieces, root_level)
    }

    fn apply_to_node(
        &mut self,
        ptr: BlockPtr,
        edits: &[(&TypedKey, Option<EditVal<'_>>)],
        rewrite_targets: &BTreeSet<u64>,
    ) -> Result<Vec<(TypedKey, PlanPtr)>> {
        let node = self.tree.read_node_owned(&ptr)?;
        match node {
            BlockNode::Leaf(entries) => {
                // Merge sorted existing entries with sorted edits.
                //
                // `entries` is already sorted and unique: the node decoder
                // rejects an out-of-order leaf and `encode` re-checks the
                // invariant before sealing it. Building a `BTreeMap` from it
                // and draining it back therefore re-sorted and re-allocated
                // every untouched entry for no gain. One two-pointer pass over
                // the two sorted runs produces the same sequence directly.
                let mut changed = rewrite_targets.contains(&ptr.block_id);
                let mut merged: Vec<(TypedKey, PlanValue)> =
                    Vec::with_capacity(entries.len().saturating_add(edits.len()));
                let mut existing = entries.into_iter().peekable();
                for &(key, ref val) in edits {
                    // Keep every untouched entry that sorts before this edit.
                    while let Some((existing_key, _)) = existing.peek() {
                        if *existing_key >= *key {
                            break;
                        }
                        let (existing_key, value) = existing.next().expect("peeked entry");
                        merged.push((existing_key, PlanValue::from_block_value(value)));
                    }
                    // The entry the edit names, if it exists.
                    let replaced = match existing.peek() {
                        Some((existing_key, _)) if *existing_key == *key => existing
                            .next()
                            .map(|(_, value)| PlanValue::from_block_value(value)),
                        _ => None,
                    };
                    match val {
                        Some(edit_val) => {
                            if let Some(PlanValue::Blob { first, .. }) = replaced {
                                let first_ptr = match first {
                                    PlanPtr::Existing(ptr) => ptr,
                                    PlanPtr::New(_) => {
                                        return Err(corrupt("unexpected planned blob child"))
                                    }
                                };
                                self.kill_blob_chain(&first_ptr)?;
                            }
                            let bv = match edit_val {
                                EditVal::Bytes(b) => self.plan_blob(b)?,
                                EditVal::Snapshot { txid, root } => PlanValue::Snapshot {
                                    txid: *txid,
                                    root: root.clone(),
                                },
                            };
                            merged.push((key.clone(), bv));
                            changed = true;
                        }
                        None => {
                            if let Some(old) = replaced {
                                if let PlanValue::Blob { first, .. } = old {
                                    let first_ptr = match first {
                                        PlanPtr::Existing(ptr) => ptr,
                                        PlanPtr::New(_) => {
                                            return Err(corrupt("unexpected planned blob child"))
                                        }
                                    };
                                    self.kill_blob_chain(&first_ptr)?;
                                }
                                changed = true;
                            }
                        }
                    }
                }
                for (key, value) in existing {
                    merged.push((key, PlanValue::from_block_value(value)));
                }
                // Rewrite untouched blob/snapshot children if targeted.
                if !rewrite_targets.is_empty() {
                    for (key, value) in merged.iter_mut() {
                        if edits.binary_search_by(|(ek, _)| (*ek).cmp(key)).is_ok() {
                            continue;
                        }
                        match value {
                            PlanValue::Blob { first, .. } => {
                                let first_ptr = match first {
                                    PlanPtr::Existing(ptr) => ptr.clone(),
                                    PlanPtr::New(_) => {
                                        return Err(corrupt("unexpected planned blob child"))
                                    }
                                };
                                let (new_first, c) =
                                    self.rewrite_blob_chain(&first_ptr, rewrite_targets)?;
                                if c {
                                    *first = new_first;
                                    changed = true;
                                }
                            }
                            PlanValue::Snapshot { root, .. } => {
                                let root_ptr = match root {
                                    PlanPtr::Existing(ptr) => ptr.clone(),
                                    PlanPtr::New(_) => {
                                        return Err(corrupt("unexpected planned snapshot root"))
                                    }
                                };
                                let (new_root, c) =
                                    self.rewrite_node_if_needed(&root_ptr, rewrite_targets)?;
                                if c {
                                    *root = new_root;
                                    changed = true;
                                }
                            }
                            PlanValue::Inline(_) => {}
                        }
                    }
                }
                if !changed {
                    let max = merged.last().unwrap().0.clone();
                    return Ok(vec![(max, PlanPtr::Existing(ptr))]);
                }
                self.killed.insert(ptr.block_id, ptr);
                if merged.is_empty() {
                    return Ok(Vec::new());
                }
                let candidate = PlanNode::Leaf(merged);
                if candidate.fits(self.layout) {
                    let max = candidate.max_key().unwrap();
                    let new_ptr = self.plan_node(candidate, None)?;
                    Ok(vec![(max, new_ptr)])
                } else {
                    let PlanNode::Leaf(entries) = candidate else {
                        unreachable!()
                    };
                    self.pack_and_store_leaves(entries)
                }
            }
            BlockNode::Branch { level, children } => {
                // Partition sorted `edits` across children ranges.
                let mut new_children: Vec<(TypedKey, PlanPtr)> = Vec::with_capacity(children.len());
                let mut changed = rewrite_targets.contains(&ptr.block_id);
                let mut edit_idx = 0usize;
                let last_child = children.len() - 1;
                for (i, (child_max, child_ptr)) in children.into_iter().enumerate() {
                    let start = edit_idx;
                    if i == last_child {
                        edit_idx = edits.len();
                    } else {
                        while edit_idx < edits.len() && edits[edit_idx].0 <= &child_max {
                            edit_idx += 1;
                        }
                    }
                    let slice = &edits[start..edit_idx];
                    if slice.is_empty() {
                        if !rewrite_targets.is_empty() {
                            let (rewritten, c) =
                                self.rewrite_node_if_needed(&child_ptr, rewrite_targets)?;
                            changed |= c;
                            new_children.push((child_max, rewritten));
                        } else {
                            new_children.push((child_max, PlanPtr::Existing(child_ptr)));
                        }
                    } else {
                        let replaced = self.apply_to_node(child_ptr, slice, rewrite_targets)?;
                        changed = true;
                        new_children.extend(replaced);
                    }
                }
                if !changed {
                    let max = new_children.last().unwrap().0.clone();
                    return Ok(vec![(max, PlanPtr::Existing(ptr))]);
                }
                self.killed.insert(ptr.block_id, ptr);
                if new_children.is_empty() {
                    return Ok(Vec::new());
                }
                // Store 1 or more branch nodes at `level`.
                //
                // `fits` sums the encoded length of every child, so calling it
                // once per appended child re-walked the whole node each time
                // and made packing quadratic in the fanout. Track the running
                // length instead and check the limit against it. The limit and
                // the per-child length are unchanged, so the split points are
                // identical to the previous walk.
                let mut out = Vec::new();
                let mut cur: Vec<(TypedKey, PlanPtr)> = Vec::new();
                let mut cur_len = node::HEADER_LEN;
                let limit = node::BRANCH_CAPACITY;
                for item in new_children {
                    let item_len = item.0.encoded_len() + item.1.encoded_len(self.layout);
                    // A single child always fits, matching `fits`.
                    if !cur.is_empty() && cur_len + item_len > limit {
                        let max = cur.last().unwrap().0.clone();
                        let new_ptr = self.plan_node(
                            PlanNode::Branch {
                                level,
                                children: std::mem::take(&mut cur),
                            },
                            None,
                        )?;
                        out.push((max, new_ptr));
                        cur_len = node::HEADER_LEN;
                    }
                    cur_len += item_len;
                    cur.push(item);
                }
                if !cur.is_empty() {
                    let max = cur.last().unwrap().0.clone();
                    let new_ptr = self.plan_node(
                        PlanNode::Branch {
                            level,
                            children: cur,
                        },
                        None,
                    )?;
                    out.push((max, new_ptr));
                }
                Ok(out)
            }
            _ => Err(corrupt("unexpected node type in domain edit")),
        }
    }
}

#[cfg(test)]
mod slab_cursor_tests {
    use super::DiskSlabCursor;

    #[test]
    fn planned_block_ptr_length_matches_finalized_pointer() {
        use super::{planned_block_ptr_encoded_len, ptr, BlockNode, BlockValue, TypedKey};
        use crate::types::Compression;
        let logical = BlockNode::Leaf(vec![(
            TypedKey::new(30, b"k").unwrap(),
            BlockValue::Inline(b"value".to_vec()),
        )]);
        let (bytes, digest) = logical.encode(ptr::BlockDigestAlg::Blake3).unwrap();
        for (key_epoch, key) in [(0u64, None), (1u64, Some([7u8; 32]))] {
            let layout = ptr::BlockWriteLayout {
                k: 2,
                m: 1,
                devices: vec!["disk-0000".into(), "disk-0001".into(), "disk-0002".into()],
                compression: Compression::Lz4,
                compression_level: 0,
                digest_alg: ptr::BlockDigestAlg::Blake3,
                key_epoch,
                key,
            };
            let encoded =
                ptr::encode_block_mode(&bytes, digest, 9, 3, &layout, &[1u8; 16], false).unwrap();
            let extents = encoded
                .devices
                .iter()
                .map(|disk| (disk.clone(), 4096, encoded.extent_len()))
                .collect();
            let (pointer, _) = encoded.finalize(extents).unwrap();
            assert_eq!(
                pointer.encoded_len(),
                planned_block_ptr_encoded_len(&layout)
            );
        }
    }

    fn cursor(chunks: Vec<(u64, u64)>) -> DiskSlabCursor {
        DiskSlabCursor {
            disk_id: "disk-0000".into(),
            chunks,
            chunk_idx: 0,
            used_in_chunk: 0,
        }
    }

    #[test]
    fn unused_final_chunk_after_exact_chunk_fill_has_no_root_slack() {
        let mut cur = cursor(vec![(0, 8192), (65536, 28672)]);
        // The last block fills the first chunk exactly; the cursor advances to
        // the untouched final chunk.
        let _ = cur.take(4096, &[]).unwrap();
        let taken = cur.take(4096, &[]).unwrap();
        assert_eq!(taken, ("disk-0000".to_string(), 4096, 4096));
        assert_eq!(cur.chunk_idx, 1);
        assert_eq!(cur.used_in_chunk, 0);
        assert_eq!(cur.final_slack(), None);
    }

    #[test]
    fn unused_final_chunk_after_tail_fold_has_no_root_slack() {
        let mut cur = cursor(vec![(0, 4096), (65536, 28672)]);
        // A last block with a stale next-block hint folds the whole 4 KiB
        // chunk and advances the cursor into the untouched final chunk.
        let taken = cur.take(4096, &[4096]).unwrap();
        assert_eq!(taken, ("disk-0000".to_string(), 0, 4096));
        assert_eq!(cur.chunk_idx, 1);
        assert_eq!(cur.used_in_chunk, 0);
        assert_eq!(cur.final_slack(), None);
    }

    #[test]
    fn fragmented_slab_preserves_large_slots_and_rejects_stale_plans() {
        let make = || {
            super::SlabAllocator::new(
                vec![("a".into(), vec![(0, 8192), (32768, 8192)])],
                &[4096, 8192, 4096],
            )
        };
        let mut slab = make();
        assert_eq!(slab.take(0, 4096).unwrap()[0].1, 32768);
        assert_eq!(slab.take(1, 8192).unwrap()[0].1, 0);
        assert_eq!(slab.final_root_slacks(), None);
        assert_eq!(slab.take(2, 4096).unwrap()[0].1, 36864);
        assert_eq!(slab.final_root_slacks(), Some(vec![0]));
        assert!(slab.take(3, 4096).is_none());
        assert!(make().take(0, 8192).is_none());
    }

    #[test]
    fn fragmented_slab_distributes_more_slack_than_one_chunk_can_hold() {
        let mut slab = super::SlabAllocator::new(
            vec![
                ("a".into(), vec![(0, 16384), (32768, 16384), (65536, 16384)]),
                ("b".into(), vec![(0, 49152)]),
            ],
            &[4096; 4],
        );
        let mut placements = (0..4)
            .map(|i| slab.take(i, 4096).unwrap())
            .collect::<Vec<_>>();
        let slack = slab.final_root_slacks().unwrap();
        for (extent, tail) in placements.last_mut().unwrap().iter_mut().zip(slack) {
            extent.2 += tail;
        }
        for disk in 0..2 {
            let mut spans = placements
                .iter()
                .map(|block| (block[disk].1, block[disk].2));
            for &(base, len) in &slab.disks[disk].chunks {
                let mut end = base;
                while end < base + len {
                    let (offset, grant) = spans.next().unwrap();
                    assert_eq!(offset, end);
                    assert!(grant >= 4096);
                    end += grant;
                }
                assert_eq!(end, base + len);
            }
            assert_eq!(spans.next(), None);
        }
    }

    #[test]
    fn slab_chunks_are_ordered_smallest_first_largest_last() {
        let mut chunks = vec![(0, 32768), (32768, 4096), (65536, 8192)];
        super::alloc::order_slab_chunks(&mut chunks);
        assert_eq!(chunks, vec![(32768, 4096), (65536, 8192), (0, 32768)]);
    }

    #[test]
    fn used_final_chunk_reports_only_its_remaining_tail() {
        let mut cur = cursor(vec![(0, 4096), (8192, 16384)]);
        let _ = cur.take(4096, &[]).unwrap();
        assert_eq!((cur.chunk_idx, cur.used_in_chunk), (1, 0));
        let _ = cur.take(4096, &[]).unwrap();
        assert_eq!((cur.chunk_idx, cur.used_in_chunk), (1, 4096));
        assert_eq!(cur.final_slack(), Some(12288));
    }
}
