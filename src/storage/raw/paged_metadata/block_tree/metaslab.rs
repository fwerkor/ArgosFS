//! Per-member metaslab allocator with append-only space-map logs.
//!
//! Each member's `DataRegion` is partitioned into fixed-size metaslabs.  A
//! metaslab with no persisted records is completely free.  Allocation and
//! release history is persisted as small append-only `SpaceEntry` log records
//! (or compacted snapshots) in domain 9.  Large logs/snapshots become ordinary
//! BlockTree `Blob` values and therefore ordinary `BlockPtr` blocks.  Only the
//! metaslabs touched by an operation are loaded into memory.
use super::alloc::{
    region_key, usage_key, METASLAB_DOMAIN, METASLAB_GEOMETRY_KEY_TAG, REGION_DOMAIN,
};
use crate::error::{ArgosError, Result};
use crate::storage::raw::paged_metadata::objects::{DataRegion, DataUsage};
use crate::storage::raw::paged_metadata::typed::{decode_record, encode_binary_record};
use crate::storage::raw::paged_metadata::wire::TypedKey;
use crate::storage::raw::paged_metadata::ScanOrder;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound;

const TAG_SNAPSHOT: u8 = b'A';
const TAG_DELTA: u8 = b'D';
const TAG_HEADER: u8 = b'H';
const MIN_METASLAB_BYTES: u64 = 256 * 1024;
pub(crate) const MAX_METASLABS: usize = 256;
const MAX_GEOMETRY_ENTRIES: usize = MAX_METASLABS * 16;
const MIN_COMPACT_ENTRIES: u32 = 16;

fn corrupt(message: impl Into<String>) -> ArgosError {
    ArgosError::CorruptedMetadata(message.into())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, Ord, PartialOrd)]
pub(crate) struct FreeRange {
    pub offset: u64,
    pub length: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct MetaslabGeometry {
    pub block_size: u64,
    pub metaslab_size: u64,
    pub metaslabs: Vec<FreeRange>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
struct MetaslabHeader {
    snapshot_seq: u64,
    latest_seq: u64,
    delta_count: u32,
    log_entries: u32,
    live_ranges: u32,
    free_bytes: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
struct SpaceMapSnapshot {
    ranges: Vec<FreeRange>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
enum SpaceEntryKind {
    Alloc = 0,
    Free = 1,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
struct SpaceEntry {
    kind: SpaceEntryKind,
    offset: u64,
    length: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
struct SpaceMapDelta {
    entries: Vec<SpaceEntry>,
}

fn disk_suffix(disk: &str) -> Result<Vec<u8>> {
    if disk.is_empty() || disk.len() > 512 {
        return Err(ArgosError::Invalid("invalid disk id".into()));
    }
    let mut out = (disk.len() as u16).to_be_bytes().to_vec();
    out.extend_from_slice(disk.as_bytes());
    Ok(out)
}

fn metaslab_prefix(disk: &str, index: u16) -> Result<Vec<u8>> {
    let mut bytes = disk_suffix(disk)?;
    bytes.extend_from_slice(&index.to_be_bytes());
    Ok(bytes)
}

fn header_key(disk: &str, index: u16) -> Result<TypedKey> {
    let mut bytes = metaslab_prefix(disk, index)?;
    bytes.push(TAG_HEADER);
    TypedKey::new(METASLAB_DOMAIN, &bytes)
}

fn snapshot_key(disk: &str, index: u16, seq: u64) -> Result<TypedKey> {
    let mut bytes = metaslab_prefix(disk, index)?;
    bytes.push(TAG_SNAPSHOT);
    bytes.extend_from_slice(&seq.to_be_bytes());
    TypedKey::new(METASLAB_DOMAIN, &bytes)
}

fn delta_key(disk: &str, index: u16, seq: u64) -> Result<TypedKey> {
    let mut bytes = metaslab_prefix(disk, index)?;
    bytes.push(TAG_DELTA);
    bytes.extend_from_slice(&seq.to_be_bytes());
    TypedKey::new(METASLAB_DOMAIN, &bytes)
}

fn disk_log_prefix(disk: &str) -> Result<TypedKey> {
    TypedKey::new(METASLAB_DOMAIN, &disk_suffix(disk)?)
}

pub(crate) fn geometry_key(disk: &str) -> Result<TypedKey> {
    let mut bytes = vec![METASLAB_GEOMETRY_KEY_TAG];
    bytes.extend_from_slice(&disk_suffix(disk)?);
    TypedKey::new(REGION_DOMAIN, &bytes)
}

/// Minimal read/write view over a transaction's pending tree changes.
pub(crate) trait SpaceStore {
    fn get_raw(&self, key: &TypedKey) -> Result<Option<Vec<u8>>>;
    fn put_raw(&mut self, key: TypedKey, value: Vec<u8>) -> Result<()>;
    fn remove_raw(&mut self, key: TypedKey);
    fn seek_raw(
        &self,
        start: Bound<TypedKey>,
        end: Bound<TypedKey>,
        order: ScanOrder,
    ) -> Result<Option<(TypedKey, Vec<u8>)>>;
}

fn get_record<T: serde::de::DeserializeOwned, S: SpaceStore + ?Sized>(
    store: &S,
    key: &TypedKey,
) -> Result<Option<T>> {
    store
        .get_raw(key)?
        .as_deref()
        .map(decode_record)
        .transpose()
}

fn put_record<T: Serialize, S: SpaceStore + ?Sized>(
    store: &mut S,
    key: TypedKey,
    value: &T,
) -> Result<()> {
    store.put_raw(key, encode_binary_record(value)?)
}

fn partition_region(region: &DataRegion) -> Result<MetaslabGeometry> {
    region.validate_geometry()?;
    let block = region.block_size;
    let total = region.capacity()?;
    let total_blocks = total / block;
    if total_blocks == 0 {
        return Err(corrupt("managed region has no allocatable blocks"));
    }
    let min_blocks = MIN_METASLAB_BYTES.div_ceil(block).max(1);
    let mut target_blocks = (total_blocks.div_ceil(MAX_METASLABS as u64)).max(min_blocks);
    loop {
        let mut metaslabs = Vec::new();
        for (start, end) in region.spans() {
            let mut cursor = start;
            while cursor < end {
                let chunk = (target_blocks * block).min(end - cursor);
                metaslabs.push(FreeRange {
                    offset: cursor,
                    length: chunk,
                });
                cursor += chunk;
            }
        }
        if metaslabs.len() <= MAX_METASLABS || target_blocks >= total_blocks {
            return Ok(MetaslabGeometry {
                block_size: block,
                metaslab_size: target_blocks * block,
                metaslabs,
            });
        }
        target_blocks = target_blocks.saturating_mul(2);
    }
}

fn validate_geometry(region: &DataRegion, geom: &MetaslabGeometry) -> Result<()> {
    region.validate_geometry()?;
    if geom.block_size != region.block_size
        || geom.metaslab_size == 0
        || !geom.metaslab_size.is_multiple_of(region.block_size)
        || geom.metaslabs.is_empty()
        || geom.metaslabs.len() > MAX_GEOMETRY_ENTRIES
    {
        return Err(corrupt("invalid managed metaslab geometry"));
    }
    let mut previous_end = 0u64;
    let mut spans = region.spans().peekable();
    for range in &geom.metaslabs {
        if range.length == 0
            || !range.offset.is_multiple_of(region.block_size)
            || !range.length.is_multiple_of(region.block_size)
            || range.offset < previous_end
            || range.length > geom.metaslab_size
            || range.offset.checked_add(range.length).is_none()
        {
            return Err(corrupt("invalid managed metaslab range"));
        }
        while spans.peek().is_some_and(|&(_, end)| end <= range.offset) {
            spans.next();
        }
        let Some(&(_, end)) = spans.peek() else {
            return Err(corrupt("metaslab outside managed data region"));
        };
        if range.offset < region.start || range.offset + range.length > end {
            return Err(corrupt("metaslab outside managed data region"));
        }
        previous_end = range.offset + range.length;
    }
    let covered: u64 = geom
        .metaslabs
        .iter()
        .try_fold(0u64, |n, r| n.checked_add(r.length))
        .ok_or_else(|| corrupt("metaslab capacity overflow"))?;
    if covered != region.capacity()? {
        return Err(corrupt("metaslab geometry does not cover data region"));
    }
    Ok(())
}

fn load_geometry<S: SpaceStore + ?Sized>(store: &S, disk: &str) -> Result<MetaslabGeometry> {
    get_record(store, &geometry_key(disk)?)?
        .ok_or_else(|| corrupt("missing managed metaslab geometry"))
}

fn load_usage<S: SpaceStore + ?Sized>(store: &S, disk: &str) -> Result<DataUsage> {
    get_record(store, &usage_key(disk)?)?.ok_or_else(|| corrupt("missing managed capacity counter"))
}

fn store_usage<S: SpaceStore + ?Sized>(
    store: &mut S,
    region: &DataRegion,
    usage: &mut DataUsage,
    amount: u64,
    release: bool,
) -> Result<()> {
    let cap = region.capacity()?;
    if usage.disk_id != region.disk_id || usage.capacity != cap || usage.free > usage.capacity {
        return Err(corrupt("invalid managed capacity counter"));
    }
    usage.free = if release {
        usage.free.checked_add(amount)
    } else {
        usage.free.checked_sub(amount)
    }
    .filter(|&n| n <= usage.capacity)
    .ok_or_else(|| corrupt("managed free counter overflow"))?;
    put_record(store, usage_key(&region.disk_id)?, usage)
}

fn compact_threshold(live_ranges: usize) -> u32 {
    ((live_ranges as u32).saturating_mul(2)).max(MIN_COMPACT_ENTRIES)
}

fn insert_free(state: &mut BTreeMap<u64, u64>, range: FreeRange) -> Result<()> {
    let end = range
        .offset
        .checked_add(range.length)
        .ok_or_else(|| corrupt("free range overflow"))?;
    if let Some((&prev_off, &prev_len)) = state.range(..=range.offset).next_back() {
        let prev_end = prev_off + prev_len;
        if prev_end > range.offset {
            return Err(corrupt("free range overlap"));
        }
    }
    if let Some((&next_off, _)) = state.range(range.offset..).next() {
        if next_off < end {
            return Err(corrupt("free range overlap"));
        }
    }
    let mut merged = range;
    if let Some((&prev_off, &prev_len)) = state.range(..merged.offset).next_back() {
        if prev_off + prev_len == merged.offset {
            state.remove(&prev_off);
            merged.offset = prev_off;
            merged.length += prev_len;
        }
    }
    let merged_end = merged.offset + merged.length;
    if let Some((&next_off, &next_len)) = state.range(merged_end..).next() {
        if next_off == merged_end {
            state.remove(&next_off);
            merged.length += next_len;
        }
    }
    state.insert(merged.offset, merged.length);
    Ok(())
}

fn take_free_range(
    state: &mut BTreeMap<u64, u64>,
    range_off: u64,
    range_len: u64,
    alloc_off: u64,
    alloc_len: u64,
) -> Result<()> {
    if alloc_len == 0
        || alloc_off < range_off
        || alloc_off
            .checked_add(alloc_len)
            .is_none_or(|end| end > range_off + range_len)
    {
        return Err(corrupt("allocation outside selected free range"));
    }
    state.remove(&range_off);
    if alloc_off > range_off {
        state.insert(range_off, alloc_off - range_off);
    }
    let alloc_end = alloc_off + alloc_len;
    let range_end = range_off + range_len;
    if alloc_end < range_end {
        state.insert(alloc_end, range_end - alloc_end);
    }
    Ok(())
}

fn apply_entry(
    state: &mut BTreeMap<u64, u64>,
    entry: SpaceEntry,
    bounds: FreeRange,
    block: u64,
) -> Result<()> {
    let range = FreeRange {
        offset: entry.offset,
        length: entry.length,
    };
    if range.length == 0
        || !range.offset.is_multiple_of(block)
        || !range.length.is_multiple_of(block)
        || range.offset < bounds.offset
        || range
            .offset
            .checked_add(range.length)
            .is_none_or(|end| end > bounds.offset + bounds.length)
    {
        return Err(corrupt("space-map entry outside metaslab"));
    }
    match entry.kind {
        SpaceEntryKind::Alloc => {
            let Some((&off, &len)) = state.range(..=range.offset).next_back() else {
                return Err(corrupt("space-map allocation of non-free extent"));
            };
            if range.offset + range.length > off + len {
                return Err(corrupt("space-map allocation crosses free range"));
            }
            take_free_range(state, off, len, range.offset, range.length)
        }
        SpaceEntryKind::Free => insert_free(state, range),
    }
}

struct Meta {
    bounds: FreeRange,
    header: MetaslabHeader,
    had_header: bool,
    state: BTreeMap<u64, u64>,
    ops: Vec<SpaceEntry>,
}

impl Meta {
    fn free_bytes(&self) -> u64 {
        self.state.values().copied().fold(0u64, u64::saturating_add)
    }
}

#[derive(Default)]
pub(crate) struct MetaslabCache {
    metas: BTreeMap<(String, u16), Meta>,
    dirty: BTreeSet<(String, u16)>,
    /// Immutable region geometry already decoded and validated for this
    /// allocation transaction. Usage and free maps remain uncached.
    geometries: BTreeMap<String, std::sync::Arc<MetaslabGeometry>>,
}

impl MetaslabCache {
    fn geometry_for_allocation<S: SpaceStore + ?Sized>(
        &mut self,
        store: &S,
        region: &DataRegion,
    ) -> Result<std::sync::Arc<MetaslabGeometry>> {
        if !self.geometries.contains_key(&region.disk_id) {
            let geometry = load_geometry(store, &region.disk_id)?;
            validate_geometry(region, &geometry)?;
            self.geometries
                .insert(region.disk_id.clone(), std::sync::Arc::new(geometry));
        }
        Ok(std::sync::Arc::clone(&self.geometries[&region.disk_id]))
    }
    fn ensure_loaded<S: SpaceStore + ?Sized>(
        &mut self,
        store: &S,
        disk: &str,
        index: u16,
        bounds: FreeRange,
        block: u64,
    ) -> Result<()> {
        let key = (disk.to_owned(), index);
        if self.metas.contains_key(&key) {
            return Ok(());
        }
        let header: Option<MetaslabHeader> = get_record(store, &header_key(disk, index)?)?;
        let mut state = BTreeMap::new();
        if let Some(header) = header {
            if header.latest_seq < header.snapshot_seq || header.free_bytes > bounds.length {
                return Err(corrupt("invalid metaslab header"));
            }
            if header.snapshot_seq > 0 {
                let snapshot: SpaceMapSnapshot =
                    get_record(store, &snapshot_key(disk, index, header.snapshot_seq)?)?
                        .ok_or_else(|| corrupt("missing metaslab snapshot"))?;
                for range in snapshot.ranges {
                    if range.length == 0
                        || range.offset < bounds.offset
                        || range
                            .offset
                            .checked_add(range.length)
                            .is_none_or(|end| end > bounds.offset + bounds.length)
                    {
                        return Err(corrupt("metaslab snapshot range outside bounds"));
                    }
                    insert_free(&mut state, range)?;
                }
            } else {
                state.insert(bounds.offset, bounds.length);
            }
            let mut deltas = 0u32;
            let mut entries = 0u32;
            for seq in (header.snapshot_seq + 1)..=header.latest_seq {
                let delta: SpaceMapDelta = get_record(store, &delta_key(disk, index, seq)?)?
                    .ok_or_else(|| corrupt("missing metaslab delta log record"))?;
                deltas = deltas
                    .checked_add(1)
                    .ok_or_else(|| corrupt("metaslab delta count overflow"))?;
                for &entry in &delta.entries {
                    apply_entry(&mut state, entry, bounds, block)?;
                    entries = entries
                        .checked_add(1)
                        .ok_or_else(|| corrupt("metaslab log entry overflow"))?;
                }
            }
            if deltas != header.delta_count || entries != header.log_entries {
                return Err(corrupt("metaslab delta log metadata mismatch"));
            }
            if state.len() as u32 != header.live_ranges
                || state.values().copied().sum::<u64>() != header.free_bytes
            {
                return Err(corrupt("metaslab free state mismatch"));
            }
            self.metas.insert(
                key,
                Meta {
                    bounds,
                    header,
                    had_header: true,
                    state,
                    ops: Vec::new(),
                },
            );
        } else {
            state.insert(bounds.offset, bounds.length);
            self.metas.insert(
                key,
                Meta {
                    bounds,
                    header: MetaslabHeader {
                        snapshot_seq: 0,
                        latest_seq: 0,
                        delta_count: 0,
                        log_entries: 0,
                        live_ranges: 1,
                        free_bytes: bounds.length,
                    },
                    had_header: false,
                    state,
                    ops: Vec::new(),
                },
            );
        }
        Ok(())
    }

    fn record_alloc(&mut self, key: &(String, u16), offset: u64, length: u64) -> Result<()> {
        let meta = self
            .metas
            .get_mut(key)
            .ok_or_else(|| corrupt("metaslab cache miss"))?;
        meta.ops.push(SpaceEntry {
            kind: SpaceEntryKind::Alloc,
            offset,
            length,
        });
        self.dirty.insert(key.clone());
        Ok(())
    }

    fn record_free(&mut self, key: &(String, u16), offset: u64, length: u64) -> Result<()> {
        let meta = self
            .metas
            .get_mut(key)
            .ok_or_else(|| corrupt("metaslab cache miss"))?;
        meta.ops.push(SpaceEntry {
            kind: SpaceEntryKind::Free,
            offset,
            length,
        });
        self.dirty.insert(key.clone());
        Ok(())
    }

    /// Persist all dirty metaslabs as append-only delta records, compacting a
    /// metaslab to a snapshot when its log exceeds the live-range multiple.
    pub(crate) fn flush<S: SpaceStore + ?Sized>(&mut self, store: &mut S) -> Result<()> {
        let dirty = std::mem::take(&mut self.dirty);
        for key in dirty {
            let Some(meta) = self.metas.get_mut(&key) else {
                continue;
            };
            let (disk, index) = key.clone();
            if meta.ops.is_empty() {
                continue;
            }
            let full = meta.state.len() == 1
                && meta
                    .state
                    .get(&meta.bounds.offset)
                    .is_some_and(|&len| len == meta.bounds.length);
            if full {
                if meta.had_header {
                    if meta.header.snapshot_seq > 0 {
                        store.remove_raw(snapshot_key(&disk, index, meta.header.snapshot_seq)?);
                    }
                    for seq in (meta.header.snapshot_seq + 1)..=meta.header.latest_seq {
                        store.remove_raw(delta_key(&disk, index, seq)?);
                    }
                    store.remove_raw(header_key(&disk, index)?);
                    meta.had_header = false;
                    meta.header = MetaslabHeader {
                        snapshot_seq: 0,
                        latest_seq: 0,
                        delta_count: 0,
                        log_entries: 0,
                        live_ranges: 1,
                        free_bytes: meta.bounds.length,
                    };
                    meta.ops.clear();
                }
                continue;
            }
            let ops = std::mem::take(&mut meta.ops);
            let live_ranges = meta.state.len();
            let threshold = compact_threshold(live_ranges);
            let projected = meta
                .header
                .log_entries
                .saturating_add(u32::try_from(ops.len()).unwrap_or(u32::MAX));
            let next_seq = meta
                .header
                .latest_seq
                .checked_add(1)
                .ok_or_else(|| corrupt("metaslab log sequence exhausted"))?;
            if projected > threshold {
                write_snapshot(store, &disk, index, meta, next_seq)?;
            } else {
                put_record(
                    store,
                    delta_key(&disk, index, next_seq)?,
                    &SpaceMapDelta {
                        entries: ops.clone(),
                    },
                )?;
                let header = MetaslabHeader {
                    snapshot_seq: meta.header.snapshot_seq,
                    latest_seq: next_seq,
                    delta_count: meta.header.delta_count.saturating_add(1),
                    log_entries: projected,
                    live_ranges: live_ranges as u32,
                    free_bytes: meta.free_bytes(),
                };
                put_record(store, header_key(&disk, index)?, &header)?;
                meta.header = header;
                meta.had_header = true;
            }
        }
        Ok(())
    }
}

fn write_snapshot<S: SpaceStore + ?Sized>(
    store: &mut S,
    disk: &str,
    index: u16,
    meta: &mut Meta,
    next_seq: u64,
) -> Result<()> {
    if meta.header.snapshot_seq > 0 {
        store.remove_raw(snapshot_key(disk, index, meta.header.snapshot_seq)?);
    }
    for seq in (meta.header.snapshot_seq + 1)..=meta.header.latest_seq {
        store.remove_raw(delta_key(disk, index, seq)?);
    }
    let ranges = meta
        .state
        .iter()
        .map(|(&offset, &length)| FreeRange { offset, length })
        .collect::<Vec<_>>();
    put_record(
        store,
        snapshot_key(disk, index, next_seq)?,
        &SpaceMapSnapshot { ranges },
    )?;
    let header = MetaslabHeader {
        snapshot_seq: next_seq,
        latest_seq: next_seq,
        delta_count: 0,
        log_entries: 0,
        live_ranges: meta.state.len() as u32,
        free_bytes: meta.free_bytes(),
    };
    put_record(store, header_key(disk, index)?, &header)?;
    meta.header = header;
    meta.had_header = true;
    Ok(())
}

fn find_metaslab(geom: &MetaslabGeometry, offset: u64) -> Result<(u16, FreeRange)> {
    let pos = geom
        .metaslabs
        .partition_point(|r| r.offset + r.length <= offset);
    let range = *geom
        .metaslabs
        .get(pos)
        .ok_or_else(|| corrupt("extent outside metaslab geometry"))?;
    if offset < range.offset || offset >= range.offset + range.length {
        return Err(corrupt("extent outside metaslab geometry"));
    }
    Ok((pos as u16, range))
}

/// Allocate one aligned extent from the low end (data) or high end (metadata).
pub(crate) fn allocate_extent<S: SpaceStore + ?Sized>(
    store: &mut S,
    cache: &mut MetaslabCache,
    region: &DataRegion,
    requested: u64,
    generation: u64,
    high: bool,
    check_reserve: bool,
) -> Result<crate::types::PhysicalExtent> {
    let block = region.block_size;
    let length = requested
        .checked_add(block - 1)
        .map(|n| n / block * block)
        .filter(|n| *n != 0)
        .ok_or_else(|| ArgosError::Invalid("managed allocation size overflow".into()))?;
    let geometry = cache.geometry_for_allocation(store, region)?;
    let mut usage = load_usage(store, &region.disk_id)?;
    let available = if check_reserve {
        usage.free.saturating_sub(
            crate::storage::raw::paged_metadata::objects::block_tree_reclaim_reserve(
                usage.capacity,
            ),
        )
    } else {
        usage.free
    };
    if length > available {
        return Err(ArgosError::DiskFull {
            disk_id: region.disk_id.clone(),
            required: length,
            available,
        });
    }
    let count = geometry.metaslabs.len();
    let order: Vec<usize> = if high {
        (0..count).rev().collect()
    } else {
        (0..count).collect()
    };
    for index in order {
        let bounds = geometry.metaslabs[index];
        let header_free =
            if let Some(existing) = cache.metas.get(&(region.disk_id.clone(), index as u16)) {
                existing.free_bytes()
            } else if let Some(header) =
                get_record::<MetaslabHeader, _>(store, &header_key(&region.disk_id, index as u16)?)?
            {
                header.free_bytes
            } else {
                bounds.length
            };
        if header_free < length {
            continue;
        }
        cache.ensure_loaded(store, &region.disk_id, index as u16, bounds, block)?;
        let key = (region.disk_id.clone(), index as u16);
        let chosen = {
            let meta = cache.metas.get(&key).expect("loaded metaslab");
            if high {
                meta.state
                    .iter()
                    .rev()
                    .find(|(_, &len)| len >= length)
                    .map(|(&off, &len)| (off, len))
            } else {
                meta.state
                    .iter()
                    .find(|(_, &len)| len >= length)
                    .map(|(&off, &len)| (off, len))
            }
        };
        let Some((range_off, range_len)) = chosen else {
            continue;
        };
        let alloc_off = if high {
            range_off + range_len - length
        } else {
            range_off
        };
        {
            let meta = cache.metas.get_mut(&key).expect("loaded metaslab");
            take_free_range(&mut meta.state, range_off, range_len, alloc_off, length)?;
        }
        cache.record_alloc(&key, alloc_off, length)?;
        store_usage(store, region, &mut usage, length, false)?;
        return Ok(crate::types::PhysicalExtent {
            disk_id: region.disk_id.clone(),
            offset: alloc_off,
            length,
            generation,
            flags: 0,
        });
    }
    // A single allocation larger than one metaslab may span physically
    // contiguous free metaslabs. Keep the space-map operations per metaslab.
    if geometry.metaslabs.iter().any(|m| m.length < length) {
        let order: Vec<usize> = if high {
            (0..count).rev().collect()
        } else {
            (0..count).collect()
        };
        for start_pos in 0..order.len() {
            let start_idx = order[start_pos];
            let mut plan = Vec::new();
            let mut remaining = length;
            let mut cursor = if high {
                // For high-end allocation, start at the end of this metaslab.
                let bounds = geometry.metaslabs[start_idx];
                let key = (region.disk_id.clone(), start_idx as u16);
                cache.ensure_loaded(store, &region.disk_id, start_idx as u16, bounds, block)?;
                let meta = cache.metas.get(&key).expect("loaded metaslab");
                let Some((&off, &len)) = meta.state.iter().next_back() else {
                    continue;
                };
                off + len
            } else {
                let bounds = geometry.metaslabs[start_idx];
                let key = (region.disk_id.clone(), start_idx as u16);
                cache.ensure_loaded(store, &region.disk_id, start_idx as u16, bounds, block)?;
                let meta = cache.metas.get(&key).expect("loaded metaslab");
                let Some((&off, _)) = meta.state.iter().next() else {
                    continue;
                };
                off
            };
            let _ = &mut remaining;
            // Walk forward (low) or backward (high) through adjacent metaslabs.
            let mut pos = start_pos;
            let mut ok = true;
            while remaining > 0 {
                if pos >= order.len() {
                    ok = false;
                    break;
                }
                let idx = order[pos];
                let bounds = geometry.metaslabs[idx];
                if pos > start_pos {
                    let prev_bounds = geometry.metaslabs[order[pos - 1]];
                    if high {
                        cursor = prev_bounds.offset;
                    } else {
                        cursor = prev_bounds.offset + prev_bounds.length;
                    }
                }
                if !high && cursor < bounds.offset {
                    ok = false;
                    break;
                }
                if !high && cursor >= bounds.offset + bounds.length {
                    ok = false;
                    break;
                }
                if high && (cursor <= bounds.offset || cursor > bounds.offset + bounds.length) {
                    ok = false;
                    break;
                }
                let key = (region.disk_id.clone(), idx as u16);
                cache.ensure_loaded(store, &region.disk_id, idx as u16, bounds, block)?;
                if high {
                    // Allocate backwards from `cursor` inside this metaslab.
                    let meta = cache.metas.get(&key).expect("loaded metaslab");
                    let Some((&off, &len)) = meta.state.range(..cursor).next_back() else {
                        ok = false;
                        break;
                    };
                    if off + len != cursor {
                        ok = false;
                        break;
                    }
                    let take = len.min(remaining);
                    let alloc_off = cursor - take;
                    plan.push((key, off, len, alloc_off, take));
                    cursor = alloc_off;
                    remaining -= take;
                } else {
                    let meta = cache.metas.get(&key).expect("loaded metaslab");
                    let Some(&len) = meta.state.get(&cursor) else {
                        ok = false;
                        break;
                    };
                    let take = len.min(remaining);
                    plan.push((key, cursor, len, cursor, take));
                    cursor += take;
                    remaining -= take;
                }
                pos += 1;
            }
            if !ok || remaining != 0 {
                continue;
            }
            let start_offset = if high {
                cursor
            } else {
                start_offset_from_plan(&plan)
            };
            for (key, range_off, range_len, alloc_off, alloc_len) in plan {
                let meta = cache.metas.get_mut(&key).expect("loaded metaslab");
                take_free_range(&mut meta.state, range_off, range_len, alloc_off, alloc_len)?;
                cache.record_alloc(&key, alloc_off, alloc_len)?;
            }
            store_usage(store, region, &mut usage, length, false)?;
            return Ok(crate::types::PhysicalExtent {
                disk_id: region.disk_id.clone(),
                offset: start_offset,
                length,
                generation,
                flags: 0,
            });
        }
    }
    Err(ArgosError::DiskFull {
        disk_id: region.disk_id.clone(),
        required: length,
        available: usage.free,
    })
}

type PlannedSpan = ((String, u16), u64, u64, u64, u64);

fn start_offset_from_plan(plan: &[PlannedSpan]) -> u64 {
    plan.first().map_or(0, |entry| entry.1)
}

/// Allocate extents for a list of shard lengths, packing them into free ranges
/// from the high end of each metaslab.
pub(crate) fn allocate_batch<S: SpaceStore + ?Sized>(
    store: &mut S,
    cache: &mut MetaslabCache,
    region: &DataRegion,
    lengths: &[u64],
) -> Result<Vec<(u64, u64)>> {
    if lengths.is_empty() {
        return Ok(Vec::new());
    }
    let block = region.block_size;
    let geometry = cache.geometry_for_allocation(store, region)?;
    let mut usage = load_usage(store, &region.disk_id)?;
    let mut out = Vec::with_capacity(lengths.len());
    let mut meta_cursor = geometry.metaslabs.len();
    for &raw_len in lengths {
        let length = raw_len
            .checked_add(block - 1)
            .map(|n| n / block * block)
            .filter(|n| *n != 0)
            .ok_or_else(|| ArgosError::Invalid("shared allocation size overflow".into()))?;
        let mut allocated = None;
        while meta_cursor > 0 {
            let index = (meta_cursor - 1) as u16;
            let bounds = geometry.metaslabs[index as usize];
            let key = (region.disk_id.clone(), index);
            let free_hint = cache
                .metas
                .get(&key)
                .map(Meta::free_bytes)
                .unwrap_or(bounds.length);
            if free_hint < length {
                meta_cursor -= 1;
                continue;
            }
            cache.ensure_loaded(store, &region.disk_id, index, bounds, block)?;
            let chosen = {
                let meta = cache.metas.get(&key).expect("loaded metaslab");
                meta.state
                    .iter()
                    .rev()
                    .find(|(_, &len)| len >= length)
                    .map(|(&off, &len)| (off, len))
            };
            if let Some((range_off, range_len)) = chosen {
                let alloc_off = range_off + range_len - length;
                let meta = cache.metas.get_mut(&key).expect("loaded metaslab");
                take_free_range(&mut meta.state, range_off, range_len, alloc_off, length)?;
                cache.record_alloc(&key, alloc_off, length)?;
                allocated = Some((alloc_off, length));
                break;
            }
            meta_cursor -= 1;
        }
        let Some((offset, len)) = allocated else {
            return Err(ArgosError::DiskFull {
                disk_id: region.disk_id.clone(),
                required: length,
                available: usage.free,
            });
        };
        store_usage(store, region, &mut usage, len, false)?;
        out.push((offset, len));
    }
    Ok(out)
}

/// Carve chunks summing to `total` from the high end of the data region for
/// fixed-slab metadata placement.
pub(crate) fn allocate_fixed_chunks<S: SpaceStore + ?Sized>(
    store: &mut S,
    cache: &mut MetaslabCache,
    region: &DataRegion,
    total: u64,
    largest_ranges: bool,
) -> Result<Vec<(u64, u64)>> {
    if total == 0 {
        return Ok(Vec::new());
    }
    let block = region.block_size;
    let geometry = cache.geometry_for_allocation(store, region)?;
    let mut usage = load_usage(store, &region.disk_id)?;
    if largest_ranges {
        return allocate_largest_fixed_chunks(store, cache, region, &geometry, usage, total);
    }
    let mut remaining = total;
    let mut chunks = Vec::new();
    let mut meta_cursor = geometry.metaslabs.len();
    while remaining > 0 {
        if meta_cursor == 0 {
            return Err(ArgosError::DiskFull {
                disk_id: region.disk_id.clone(),
                required: total,
                available: usage.free,
            });
        }
        let index = (meta_cursor - 1) as u16;
        let bounds = geometry.metaslabs[index as usize];
        let key = (region.disk_id.clone(), index);
        let free_hint = cache
            .metas
            .get(&key)
            .map(Meta::free_bytes)
            .unwrap_or(bounds.length);
        if free_hint == 0 {
            meta_cursor -= 1;
            continue;
        }
        cache.ensure_loaded(store, &region.disk_id, index, bounds, block)?;
        let mut progressed = false;
        loop {
            if remaining == 0 {
                break;
            }
            // Choose the largest free range first so fragmented space is
            // covered by the fewest possible chunks. The fixed-slab placement
            // assigns at most one shard per staged block per disk, so fewer
            // chunks are easier to consume without leaving an unowned fragment.
            let chosen = {
                let meta = cache.metas.get(&key).expect("loaded metaslab");
                meta.state
                    .iter()
                    .max_by(|(a_off, a_len), (b_off, b_len)| {
                        a_len.cmp(b_len).then_with(|| a_off.cmp(b_off))
                    })
                    .map(|(&off, &len)| (off, len))
            };
            let Some((range_off, range_len)) = chosen else {
                break;
            };
            let take = range_len.min(remaining);
            let alloc_off = range_off + range_len - take;
            let meta = cache.metas.get_mut(&key).expect("loaded metaslab");
            take_free_range(&mut meta.state, range_off, range_len, alloc_off, take)?;
            cache.record_alloc(&key, alloc_off, take)?;
            store_usage(store, region, &mut usage, take, false)?;
            chunks.push((alloc_off, take));
            remaining -= take;
            progressed = true;
        }
        if !progressed {
            meta_off_advance(&mut meta_cursor);
        } else if remaining > 0 {
            let meta = cache.metas.get(&key).expect("loaded metaslab");
            if meta.free_bytes() == 0 {
                meta_cursor -= 1;
            }
        }
    }
    crate::storage::raw::paged_metadata::block_tree::alloc::order_slab_chunks(&mut chunks);
    Ok(chunks)
}

// A retry can escape a fragmented high end by preferring large chunks across
// metaslabs, while retaining a high-offset tie-break for comparable ranges.
fn allocate_largest_fixed_chunks<S: SpaceStore + ?Sized>(
    store: &mut S,
    cache: &mut MetaslabCache,
    region: &DataRegion,
    geometry: &MetaslabGeometry,
    mut usage: DataUsage,
    total: u64,
) -> Result<Vec<(u64, u64)>> {
    if usage.free < total {
        return Err(ArgosError::DiskFull {
            disk_id: region.disk_id.clone(),
            required: total,
            available: usage.free,
        });
    }
    let mut ranges = Vec::new();
    let mut full_bytes = 0u64;
    for (index, &bounds) in geometry.metaslabs.iter().enumerate().rev() {
        let index = index as u16;
        let key = (region.disk_id.clone(), index);
        cache.ensure_loaded(store, &region.disk_id, index, bounds, region.block_size)?;
        let meta = cache.metas.get(&key).expect("loaded metaslab");
        for (&off, &len) in &meta.state {
            ranges.push((len, off, index));
            if len == geometry.metaslab_size {
                full_bytes = full_bytes.saturating_add(len);
            }
        }
        // Full-sized ranges cannot be beaten by an earlier metaslab; equal
        // lengths also prefer the higher offsets we have already visited.
        if full_bytes >= total {
            break;
        }
    }
    ranges.sort_unstable_by(|a, b| b.cmp(a));
    let mut remaining = total;
    let mut chunks = Vec::new();
    for (range_len, range_off, index) in ranges {
        let take = range_len.min(remaining);
        let alloc_off = range_off + range_len - take;
        let key = (region.disk_id.clone(), index);
        let meta = cache.metas.get_mut(&key).expect("loaded metaslab");
        take_free_range(&mut meta.state, range_off, range_len, alloc_off, take)?;
        cache.record_alloc(&key, alloc_off, take)?;
        chunks.push((alloc_off, take));
        remaining -= take;
        if remaining == 0 {
            store_usage(store, region, &mut usage, total, false)?;
            super::alloc::order_slab_chunks(&mut chunks);
            return Ok(chunks);
        }
    }
    Err(corrupt(
        "managed free counter disagrees with metaslab ranges",
    ))
}

fn meta_off_advance(cursor: &mut usize) {
    *cursor = cursor.saturating_sub(1);
}

/// Release a physical span back to the metaslabs covering it.
pub(crate) fn release_span<S: SpaceStore + ?Sized>(
    store: &mut S,
    cache: &mut MetaslabCache,
    region: &DataRegion,
    offset: u64,
    length: u64,
) -> Result<()> {
    let block = region.block_size;
    let geometry = cache.geometry_for_allocation(store, region)?;
    let mut usage = load_usage(store, &region.disk_id)?;
    let mut cursor = offset;
    let end = offset
        .checked_add(length)
        .ok_or_else(|| corrupt("released extent overflow"))?;
    if length == 0 || !offset.is_multiple_of(block) || !length.is_multiple_of(block) {
        return Err(corrupt("released extent outside aligned region"));
    }
    while cursor < end {
        let (index, bounds) = find_metaslab(&geometry, cursor)?;
        let piece_end = end.min(bounds.offset + bounds.length);
        let piece_len = piece_end - cursor;
        let key = (region.disk_id.clone(), index);
        cache.ensure_loaded(store, &region.disk_id, index, bounds, block)?;
        {
            let meta = cache.metas.get_mut(&key).expect("loaded metaslab");
            insert_free(
                &mut meta.state,
                FreeRange {
                    offset: cursor,
                    length: piece_len,
                },
            )?;
        }
        cache.record_free(&key, cursor, piece_len)?;
        cursor = piece_end;
    }
    store_usage(store, region, &mut usage, length, true)
}

pub(crate) fn add_region<S: SpaceStore + ?Sized>(store: &mut S, region: &DataRegion) -> Result<()> {
    let capacity = region.capacity()?;
    let rkey = region_key(&region.disk_id)?;
    if get_record::<DataRegion, _>(store, &rkey)?.is_some() {
        return Err(ArgosError::Invalid("shared region already exists".into()));
    }
    let geometry = partition_region(region)?;
    put_record(store, rkey, region)?;
    put_record(store, geometry_key(&region.disk_id)?, &geometry)?;
    put_record(
        store,
        usage_key(&region.disk_id)?,
        &DataUsage {
            disk_id: region.disk_id.clone(),
            capacity,
            free: capacity,
        },
    )?;
    Ok(())
}

pub(crate) fn remove_region<S: SpaceStore + ?Sized>(
    store: &mut S,
    region: &DataRegion,
) -> Result<()> {
    let capacity = region.capacity()?;
    let ukey = usage_key(&region.disk_id)?;
    let usage: DataUsage =
        get_record(store, &ukey)?.ok_or_else(|| corrupt("missing managed capacity counter"))?;
    if usage.capacity != capacity || usage.free != capacity {
        return Err(ArgosError::Invalid(
            "member must be completely evacuated before removal".into(),
        ));
    }
    // Remove every persisted metaslab record for this disk.
    let prefix = disk_log_prefix(&region.disk_id)?;
    let end = prefix
        .prefix_end()
        .map_or(Bound::Unbounded, Bound::Excluded);
    while let Some((key, _)) = store.seek_raw(
        Bound::Included(prefix.clone()),
        end.clone(),
        ScanOrder::Ascending,
    )? {
        store.remove_raw(key);
    }
    store.remove_raw(geometry_key(&region.disk_id)?);
    store.remove_raw(region_key(&region.disk_id)?);
    store.remove_raw(ukey);
    Ok(())
}

pub(crate) fn grow_region<S: SpaceStore + ?Sized>(
    store: &mut S,
    old: &DataRegion,
    new: &DataRegion,
) -> Result<()> {
    let old_cap = old.capacity()?;
    let new_cap = new.capacity()?;
    if new_cap < old_cap || old.disk_id != new.disk_id {
        return Err(ArgosError::Invalid("invalid region growth".into()));
    }
    if old == new {
        return Ok(());
    }
    let mut geometry = load_geometry(store, &old.disk_id)?;
    validate_geometry(old, &geometry)?;
    let added = new_cap - old_cap;
    // Physical growth appends a tail. Existing log keys contain slab
    // indices, so never sort new ranges into the middle of the old ones.
    let end = new.spans().last().unwrap().1;
    let start = end - added;
    if added == 0 || old.grow_extents(&[(start, end)])? != *new {
        return Err(ArgosError::Invalid("expected aligned tail growth".into()));
    }
    let slots = (MAX_GEOMETRY_ENTRIES - geometry.metaslabs.len()).min(MAX_METASLABS);
    if slots > 0 {
        let block = geometry.block_size;
        let size = (added / block).div_ceil(slots as u64) * block;
        geometry.metaslab_size = geometry.metaslab_size.max(size);
        let mut cursor = start;
        while cursor < end {
            let length = geometry.metaslab_size.min(end - cursor);
            geometry.metaslabs.push(FreeRange {
                offset: cursor,
                length,
            });
            cursor += length;
        }
    } else {
        // Repeated resizes can fill the geometry table. Extend its last
        // entry and checkpoint the old free map plus the newly free tail.
        let index = (geometry.metaslabs.len() - 1) as u16;
        let last = &mut geometry.metaslabs[index as usize];
        if last.offset + last.length != start {
            return Err(ArgosError::Invalid(
                "no slot for a disjoint growth extent".into(),
            ));
        }
        let mut cache = MetaslabCache::default();
        cache.ensure_loaded(store, &old.disk_id, index, *last, old.block_size)?;
        let mut meta = cache.metas.remove(&(old.disk_id.clone(), index)).unwrap();
        if meta.had_header {
            insert_free(
                &mut meta.state,
                FreeRange {
                    offset: start,
                    length: added,
                },
            )?;
            let seq = meta
                .header
                .latest_seq
                .checked_add(1)
                .ok_or_else(|| corrupt("metaslab log sequence exhausted"))?;
            write_snapshot(store, &old.disk_id, index, &mut meta, seq)?;
        }
        last.length += added;
        geometry.metaslab_size = geometry.metaslab_size.max(last.length);
    }
    validate_geometry(new, &geometry)?;
    put_record(store, geometry_key(&new.disk_id)?, &geometry)?;
    put_record(store, region_key(&new.disk_id)?, new)?;
    let ukey = usage_key(&new.disk_id)?;
    let mut usage: DataUsage =
        get_record(store, &ukey)?.ok_or_else(|| corrupt("missing managed capacity counter"))?;
    if usage.disk_id != new.disk_id || usage.capacity != old_cap || usage.free > usage.capacity {
        return Err(corrupt("invalid managed capacity counter"));
    }
    usage.capacity = new_cap;
    usage.free = usage
        .free
        .checked_add(added)
        .filter(|&n| n <= new_cap)
        .ok_or_else(|| corrupt("managed free counter overflow"))?;
    put_record(store, ukey, &usage)
}

pub(in crate::storage::raw::paged_metadata) fn validate_geometry_for_audit(
    region: &DataRegion,
    geometry: &MetaslabGeometry,
) -> Result<()> {
    validate_geometry(region, geometry)
}

pub(in crate::storage::raw::paged_metadata) fn decode_header_for_audit(
    bytes: &[u8],
) -> Result<(u64, u64, u32, u32, u32, u64)> {
    let h: MetaslabHeader = decode_record(bytes)?;
    Ok((
        h.snapshot_seq,
        h.latest_seq,
        h.delta_count,
        h.log_entries,
        h.live_ranges,
        h.free_bytes,
    ))
}

pub(in crate::storage::raw::paged_metadata) fn decode_snapshot_for_audit(
    bytes: &[u8],
) -> Result<Vec<FreeRange>> {
    Ok(decode_record::<SpaceMapSnapshot>(bytes)?.ranges)
}

pub(in crate::storage::raw::paged_metadata) fn decode_delta_for_audit(
    bytes: &[u8],
) -> Result<Vec<(bool, u64, u64)>> {
    Ok(decode_record::<SpaceMapDelta>(bytes)?
        .entries
        .into_iter()
        .map(|e| (e.kind == SpaceEntryKind::Free, e.offset, e.length))
        .collect())
}

/// Parse a domain-9 key into `(disk_id, metaslab_index, tag, seq)`.
pub(in crate::storage::raw::paged_metadata) fn parse_log_key(
    key: &TypedKey,
) -> Result<(String, u16, u8, u64)> {
    let bytes = key.as_bytes();
    // Domain id (2 bytes) + disk suffix (u16 length + bytes) + index + tag + seq.
    if bytes.len() < 2 + 2 + 2 + 1 {
        return Err(corrupt("truncated metaslab log key"));
    }
    let disk_len = u16::from_be_bytes(bytes[2..4].try_into().unwrap()) as usize;
    let disk_end = 4 + disk_len;
    if bytes.len() < disk_end + 2 + 1 {
        return Err(corrupt("truncated metaslab log key"));
    }
    let disk = std::str::from_utf8(&bytes[4..disk_end])
        .map_err(|_| corrupt("invalid metaslab log disk id"))?
        .to_owned();
    let index = u16::from_be_bytes(bytes[disk_end..disk_end + 2].try_into().unwrap());
    let tag = bytes[disk_end + 2];
    let seq = if tag == TAG_HEADER {
        if bytes.len() != disk_end + 3 {
            return Err(corrupt("invalid metaslab header key length"));
        }
        0
    } else {
        if bytes.len() != disk_end + 3 + 8 {
            return Err(corrupt("invalid metaslab log key length"));
        }
        u64::from_be_bytes(bytes[disk_end + 3..disk_end + 11].try_into().unwrap())
    };
    Ok((disk, index, tag, seq))
}

pub(in crate::storage::raw::paged_metadata) fn tag_header() -> u8 {
    TAG_HEADER
}
pub(in crate::storage::raw::paged_metadata) fn tag_snapshot() -> u8 {
    TAG_SNAPSHOT
}
pub(in crate::storage::raw::paged_metadata) fn tag_delta() -> u8 {
    TAG_DELTA
}

pub(in crate::storage::raw::paged_metadata) fn audit_apply_snapshot(
    state: &mut BTreeMap<u64, u64>,
    bounds: FreeRange,
    ranges: Vec<FreeRange>,
) -> Result<()> {
    state.clear();
    for range in ranges {
        if range.length == 0
            || range.offset < bounds.offset
            || range
                .offset
                .checked_add(range.length)
                .is_none_or(|end| end > bounds.offset + bounds.length)
        {
            return Err(corrupt("metaslab snapshot range outside bounds"));
        }
        insert_free(state, range)?;
    }
    Ok(())
}

pub(in crate::storage::raw::paged_metadata) fn audit_apply_entries(
    state: &mut BTreeMap<u64, u64>,
    bounds: FreeRange,
    block: u64,
    entries: Vec<(bool, u64, u64)>,
) -> Result<usize> {
    for (is_free, offset, length) in entries {
        let entry = SpaceEntry {
            kind: if is_free {
                SpaceEntryKind::Free
            } else {
                SpaceEntryKind::Alloc
            },
            offset,
            length,
        };
        apply_entry(state, entry, bounds, block)?;
    }
    Ok(1)
}

pub(in crate::storage::raw::paged_metadata) fn audit_initial_free(
    bounds: FreeRange,
) -> BTreeMap<u64, u64> {
    BTreeMap::from([(bounds.offset, bounds.length)])
}

/// Build the initial `REGION`/geometry/usage records for one fresh member.
pub(crate) fn region_seed(region: &DataRegion) -> Result<Vec<(TypedKey, Vec<u8>)>> {
    let capacity = region.capacity()?;
    let geometry = partition_region(region)?;
    Ok(vec![
        (region_key(&region.disk_id)?, encode_binary_record(region)?),
        (
            geometry_key(&region.disk_id)?,
            encode_binary_record(&geometry)?,
        ),
        (
            usage_key(&region.disk_id)?,
            encode_binary_record(&DataUsage {
                disk_id: region.disk_id.clone(),
                capacity,
                free: capacity,
            })?,
        ),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Mem(BTreeMap<TypedKey, Vec<u8>>);

    impl SpaceStore for Mem {
        fn get_raw(&self, key: &TypedKey) -> Result<Option<Vec<u8>>> {
            Ok(self.0.get(key).cloned())
        }
        fn put_raw(&mut self, key: TypedKey, value: Vec<u8>) -> Result<()> {
            self.0.insert(key, value);
            Ok(())
        }
        fn remove_raw(&mut self, key: TypedKey) {
            self.0.remove(&key);
        }
        fn seek_raw(
            &self,
            start: Bound<TypedKey>,
            end: Bound<TypedKey>,
            order: ScanOrder,
        ) -> Result<Option<(TypedKey, Vec<u8>)>> {
            let mut it = self.0.range((start, end)).filter(|(_, v)| !v.is_empty());
            let found = if order == ScanOrder::Descending {
                it.next_back()
            } else {
                it.next()
            };
            Ok(found.map(|(k, v)| (k.clone(), v.clone())))
        }
    }

    #[test]
    fn region_partition_is_fixed_size_and_bounded() {
        let region = DataRegion {
            disk_id: "disk-0000".into(),
            start: 4096,
            end: 4096 + 48 * 1024 * 1024,
            block_size: 4096,
            additional: Vec::new(),
        };
        let geom = partition_region(&region).unwrap();
        validate_geometry(&region, &geom).unwrap();
        assert!(
            (128..=MAX_METASLABS).contains(&geom.metaslabs.len()),
            "got {} metaslabs",
            geom.metaslabs.len()
        );
        assert!(geom
            .metaslabs
            .iter()
            .all(|r| r.length <= geom.metaslab_size && r.length > 0));
    }

    #[test]
    fn repeated_growth_keeps_allocated_tail_when_geometry_fills() {
        let step = MIN_METASLAB_BYTES * MAX_METASLABS as u64;
        let mut region = DataRegion {
            disk_id: "member".into(),
            start: 4096,
            end: 4096 + step,
            block_size: 4096,
            additional: vec![],
        };
        let mut store = Mem::default();
        add_region(&mut store, &region).unwrap();
        for _ in 1..MAX_GEOMETRY_ENTRIES / MAX_METASLABS {
            let next = region
                .grow_extents(&[(region.end, region.end + step)])
                .unwrap();
            grow_region(&mut store, &region, &next).unwrap();
            region = next;
        }
        assert_eq!(
            load_geometry(&store, "member").unwrap().metaslabs.len(),
            MAX_GEOMETRY_ENTRIES
        );
        let mut cache = MetaslabCache::default();
        let old = allocate_extent(&mut store, &mut cache, &region, 4096, 1, true, false).unwrap();
        cache.flush(&mut store).unwrap();
        assert_eq!(old.offset + 4096, region.end);
        for _ in 0..2 {
            let next = region
                .grow_extents(&[(region.end, region.end + 4096)])
                .unwrap();
            grow_region(&mut store, &region, &next).unwrap();
            region = next;
        }
        let mut cache = MetaslabCache::default();
        let added = allocate_extent(&mut store, &mut cache, &region, 8192, 2, true, false).unwrap();
        assert_eq!(added.offset, old.offset + 4096);
        cache.flush(&mut store).unwrap();
        let usage = load_usage(&store, "member").unwrap();
        assert_eq!(usage.capacity - usage.free, 12288);
    }

    #[test]
    fn fixed_chunks_takes_largest_fragments_first() {
        let region = DataRegion {
            disk_id: "disk-0000".into(),
            start: 4096,
            end: 4096 + 256 * 1024,
            block_size: 4096,
            additional: Vec::new(),
        };
        let mut store = Mem::default();
        add_region(&mut store, &region).unwrap();
        let geom = load_geometry(&store, &region.disk_id).unwrap();
        let bounds = geom.metaslabs[0];
        let mut ranges = (0..13)
            .map(|i| FreeRange {
                offset: bounds.offset + i * 8192,
                length: 4096,
            })
            .collect::<Vec<_>>();
        ranges.push(FreeRange {
            offset: bounds.offset + 13 * 8192,
            length: 8192,
        });
        let free_bytes = ranges.iter().map(|r| r.length).sum();
        let header = MetaslabHeader {
            snapshot_seq: 1,
            latest_seq: 1,
            delta_count: 0,
            log_entries: 0,
            live_ranges: ranges.len() as u32,
            free_bytes,
        };
        put_record(&mut store, header_key(&region.disk_id, 0).unwrap(), &header).unwrap();
        put_record(
            &mut store,
            snapshot_key(&region.disk_id, 0, 1).unwrap(),
            &SpaceMapSnapshot { ranges },
        )
        .unwrap();
        put_record(
            &mut store,
            usage_key(&region.disk_id).unwrap(),
            &DataUsage {
                disk_id: region.disk_id.clone(),
                capacity: region.capacity().unwrap(),
                free: free_bytes,
            },
        )
        .unwrap();
        let mut cache = MetaslabCache::default();
        let chunks = allocate_fixed_chunks(&mut store, &mut cache, &region, 45_056, false).unwrap();
        assert_eq!(chunks.len(), 10);
        assert_eq!(
            chunks.iter().map(|(_, len)| *len).collect::<Vec<_>>(),
            [vec![4096; 9], vec![8192]].concat()
        );
        assert_eq!(chunks.iter().map(|(_, len)| *len).sum::<u64>(), 45_056);
        assert_eq!(
            cache.metas[&("disk-0000".to_string(), 0)].free_bytes(),
            4 * 4096
        );
    }

    #[test]
    fn fixed_chunks_retry_prefers_contiguous_space_across_metaslabs() {
        let region = DataRegion {
            disk_id: "disk-0000".into(),
            start: 4096,
            end: 4096 + 512 * 1024,
            block_size: 4096,
            additional: Vec::new(),
        };
        let mut store = Mem::default();
        add_region(&mut store, &region).unwrap();
        let geometry = load_geometry(&store, &region.disk_id).unwrap();
        assert_eq!(geometry.metaslabs.len(), 2);
        let low = geometry.metaslabs[0];
        let high = geometry.metaslabs[1];
        let ranges = (0..16)
            .map(|i| FreeRange {
                offset: high.offset + i * 8192,
                length: 4096,
            })
            .collect::<Vec<_>>();
        let free_bytes = ranges.iter().map(|r| r.length).sum::<u64>();
        put_record(
            &mut store,
            header_key(&region.disk_id, 1).unwrap(),
            &MetaslabHeader {
                snapshot_seq: 1,
                latest_seq: 1,
                live_ranges: ranges.len() as u32,
                free_bytes,
                ..MetaslabHeader::default()
            },
        )
        .unwrap();
        put_record(
            &mut store,
            snapshot_key(&region.disk_id, 1, 1).unwrap(),
            &SpaceMapSnapshot { ranges },
        )
        .unwrap();
        let initial_free = low.length + free_bytes;
        let mut usage = load_usage(&store, &region.disk_id).unwrap();
        usage.free = initial_free;
        put_record(&mut store, usage_key(&region.disk_id).unwrap(), &usage).unwrap();

        let mut cache = MetaslabCache::default();
        let total = 96 * 1024;
        let chunks = allocate_fixed_chunks(&mut store, &mut cache, &region, total, true).unwrap();
        assert_eq!(chunks, vec![(low.offset + low.length - total, total)]);
        assert_eq!(
            load_usage(&store, &region.disk_id).unwrap().free,
            initial_free - total
        );
        cache.flush(&mut store).unwrap();
        release_span(&mut store, &mut cache, &region, chunks[0].0, total).unwrap();
        assert_eq!(
            load_usage(&store, &region.disk_id).unwrap().free,
            initial_free
        );
    }

    #[test]
    fn append_only_log_compacts_after_threshold() {
        let region = DataRegion {
            disk_id: "disk-0000".into(),
            start: 4096,
            end: 4096 + 1024 * 1024,
            block_size: 4096,
            additional: Vec::new(),
        };
        let mut store = Mem::default();
        add_region(&mut store, &region).unwrap();
        // Repeated allocations append deltas and lazily compact to a snapshot
        // instead of growing without bound.
        let mut cache = MetaslabCache::default();
        let mut extents = Vec::new();
        for _ in 0..40 {
            let ext =
                allocate_extent(&mut store, &mut cache, &region, 4096, 1, false, false).unwrap();
            extents.push(ext);
            cache.flush(&mut store).unwrap();
            assert!(store.0.len() < 100);
        }
        let snapshots = store
            .0
            .keys()
            .filter(|k| {
                parse_log_key(k)
                    .map(|v| v.2 == TAG_SNAPSHOT)
                    .unwrap_or(false)
            })
            .count();
        assert!(snapshots >= 1);
        for ext in extents {
            release_span(&mut store, &mut cache, &region, ext.offset, ext.length).unwrap();
        }
        cache.flush(&mut store).unwrap();
        // Fully free metaslabs drop their logs and return to the implicit state.
        assert_eq!(
            store
                .0
                .keys()
                .filter(|k| parse_log_key(k).map(|v| v.2 == TAG_HEADER).unwrap_or(false))
                .count(),
            0
        );
    }
}
