//! Unified per-member shared space allocator and deferred metadata retirement.
//!
//! Data blocks (`ManagedObjectGraph`) and metadata blocks (`BlockTree`) share
//! the exact same per-member `REGION` (domain 8) and `FREE` (domain 9) records.
//! Retired metadata blocks and ZFS-style `birth_txid` snapshot deadlists live
//! in internal domain `META_RETIRE_DOMAIN` (15) and follow the exact same
//! `oldest_retained` recovery-root barrier as retired data placements.
use super::ptr::BlockPtr;
use crate::error::{ArgosError, Result};
use crate::storage::raw::paged_metadata::objects::{DataRegion, DataUsage};
use crate::storage::raw::paged_metadata::typed::{decode_record, encode_binary_record};
use crate::storage::raw::paged_metadata::wire::TypedKey;
use crate::storage::raw::paged_metadata::{ScanOrder, ScanWindow, TreeChanges};
use serde::{Deserialize, Serialize};
use std::ops::Bound;

pub(crate) const REGION_DOMAIN: u16 = 8;
pub(crate) const FREE_DOMAIN: u16 = 9;
pub(crate) const META_RETIRE_DOMAIN: u16 = 15;

fn corrupt(message: impl Into<String>) -> ArgosError {
    ArgosError::CorruptedMetadata(message.into())
}

/// Wire-identical to `objects::managed::free::Range`.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct FreeRange {
    pub offset: u64,
    pub length: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct RetiredMetaBlock {
    pub retired_at: u64,
    pub ptr: BlockPtr,
}

fn disk_suffix(disk: &str) -> Result<Vec<u8>> {
    if disk.is_empty() || disk.len() > 512 {
        return Err(ArgosError::Invalid("invalid disk id".into()));
    }
    let mut out = (disk.len() as u16).to_be_bytes().to_vec();
    out.extend_from_slice(disk.as_bytes());
    Ok(out)
}

pub(crate) fn region_key(disk: &str) -> Result<TypedKey> {
    TypedKey::new(REGION_DOMAIN, &disk_suffix(disk)?)
}

pub(crate) fn usage_key(disk: &str) -> Result<TypedKey> {
    let mut bytes = vec![0xff];
    bytes.extend_from_slice(&disk_suffix(disk)?);
    TypedKey::new(REGION_DOMAIN, &bytes)
}

fn free_prefix(disk: &str, tag: u8) -> Result<TypedKey> {
    let mut bytes = vec![tag];
    bytes.extend_from_slice(&disk_suffix(disk)?);
    TypedKey::new(FREE_DOMAIN, &bytes)
}

pub(crate) fn free_offset_key(disk: &str, offset: u64) -> Result<TypedKey> {
    let mut bytes = free_prefix(disk, b'O')?.as_bytes().to_vec();
    bytes.extend_from_slice(&offset.to_be_bytes());
    TypedKey::from_bytes(bytes)
}

pub(crate) fn free_size_key(disk: &str, length: u64, offset: u64) -> Result<TypedKey> {
    let mut bytes = free_prefix(disk, b'S')?.as_bytes().to_vec();
    bytes.extend_from_slice(&length.to_be_bytes());
    bytes.extend_from_slice(&offset.to_be_bytes());
    TypedKey::from_bytes(bytes)
}

pub(crate) fn retire_meta_key(retired_at: u64, block_id: u64) -> TypedKey {
    let mut suffix = [0u8; 17];
    suffix[0] = b'R';
    suffix[1..9].copy_from_slice(&retired_at.to_be_bytes());
    suffix[9..17].copy_from_slice(&block_id.to_be_bytes());
    TypedKey::new(META_RETIRE_DOMAIN, &suffix).expect("fixed retire key")
}

pub(crate) fn deadlist_key(snap_txid: u64, block_id: u64) -> TypedKey {
    let mut suffix = [0u8; 17];
    suffix[0] = b'D';
    suffix[1..9].copy_from_slice(&snap_txid.to_be_bytes());
    suffix[9..17].copy_from_slice(&block_id.to_be_bytes());
    TypedKey::new(META_RETIRE_DOMAIN, &suffix).expect("fixed deadlist key")
}

pub(crate) fn deadlist_prefix(snap_txid: u64) -> TypedKey {
    let mut suffix = [0u8; 9];
    suffix[0] = b'D';
    suffix[1..9].copy_from_slice(&snap_txid.to_be_bytes());
    TypedKey::new(META_RETIRE_DOMAIN, &suffix).expect("fixed deadlist prefix")
}

pub(crate) fn snap_index_key(snap_txid: u64, snap_name: &[u8]) -> Result<TypedKey> {
    let mut suffix = Vec::with_capacity(9 + snap_name.len());
    suffix.push(b'S');
    suffix.extend_from_slice(&snap_txid.to_be_bytes());
    suffix.extend_from_slice(snap_name);
    TypedKey::new(META_RETIRE_DOMAIN, &suffix)
}

pub(crate) fn meta_prefix(tag: u8) -> TypedKey {
    TypedKey::new(META_RETIRE_DOMAIN, &[tag]).expect("fixed meta prefix")
}

/// Keep the largest fixed-slab chunk last so any leftover capacity after the
/// staged blocks are placed is the tail of the final chunk, adjacent to the
/// root Catalog block where `final_root_slacks` can absorb it.
pub(crate) fn order_slab_chunks(chunks: &mut [(u64, u64)]) {
    chunks.sort_unstable_by_key(|&(offset, length)| (length, offset));
}

/// Overlay over the durable tree + pending commit changes for reading and
/// mutating shared `REGION` / `FREE` records during a single commit pass.
pub(crate) struct SpaceOverlay<'a, F, S>
where
    F: Fn(&TypedKey) -> Result<Option<Vec<u8>>>,
    S: Fn(&ScanWindow<TypedKey>) -> Result<Vec<(TypedKey, Vec<u8>)>>,
{
    base_get: F,
    base_scan: S,
    base_overlay: &'a TreeChanges<TypedKey>,
    local: TreeChanges<TypedKey>,
}

impl<'a, F, S> SpaceOverlay<'a, F, S>
where
    F: Fn(&TypedKey) -> Result<Option<Vec<u8>>>,
    S: Fn(&ScanWindow<TypedKey>) -> Result<Vec<(TypedKey, Vec<u8>)>>,
{
    pub(crate) fn new(base_get: F, base_scan: S, base_overlay: &'a TreeChanges<TypedKey>) -> Self {
        Self {
            base_get,
            base_scan,
            base_overlay,
            local: TreeChanges::new(),
        }
    }

    pub(crate) fn into_changes(self) -> TreeChanges<TypedKey> {
        self.local
    }

    fn raw_get(&self, key: &TypedKey) -> Result<Option<Vec<u8>>> {
        if let Some(entry) = self.local.get(key) {
            return Ok(entry.clone());
        }
        if let Some(entry) = self.base_overlay.get(key) {
            return Ok(entry.clone());
        }
        (self.base_get)(key)
    }

    fn get<T: serde::de::DeserializeOwned>(&self, key: &TypedKey) -> Result<Option<T>> {
        self.raw_get(key)?.as_deref().map(decode_record).transpose()
    }

    fn require<T: serde::de::DeserializeOwned>(&self, key: &TypedKey) -> Result<T> {
        self.get(key)?
            .ok_or_else(|| corrupt("missing shared space map record"))
    }

    fn put(&mut self, key: TypedKey, value: &impl Serialize) -> Result<()> {
        self.local.insert(key, Some(encode_binary_record(value)?));
        Ok(())
    }

    fn remove(&mut self, key: TypedKey) {
        self.local.insert(key, None);
    }

    /// Seek first visible entry in `[start, end]` honoring `base_overlay` and `local`.
    fn seek(
        &self,
        start: Bound<TypedKey>,
        end: Bound<TypedKey>,
        order: ScanOrder,
    ) -> Result<Option<(TypedKey, Vec<u8>)>> {
        let mut cursor_start = start.clone();
        let mut cursor_end = end.clone();
        let mut best_base: Option<(TypedKey, Vec<u8>)> = None;
        loop {
            let window = ScanWindow {
                start: cursor_start.clone(),
                end: cursor_end.clone(),
                max_records: 8,
                max_bytes: 1024 * 1024,
                order,
            };
            let batch = (self.base_scan)(&window)?;
            if batch.is_empty() {
                break;
            }
            let last_key = batch.last().unwrap().0.clone();
            let mut found = None;
            for (k, v) in batch {
                if self.local.contains_key(&k) || self.base_overlay.contains_key(&k) {
                    continue;
                }
                found = Some((k, v));
                break;
            }
            if found.is_some() {
                best_base = found;
                break;
            }
            match order {
                ScanOrder::Ascending => cursor_start = Bound::Excluded(last_key),
                ScanOrder::Descending => cursor_end = Bound::Excluded(last_key),
            }
        }

        // Find the best visible entry across `base_overlay` and `local` in
        // O(log N) without copying the whole range into a temporary map.
        let best_local = match order {
            ScanOrder::Ascending => self
                .local
                .range((start.clone(), end.clone()))
                .find_map(|(k, v)| v.as_ref().map(|bytes| (k.clone(), bytes.clone()))),
            ScanOrder::Descending => self
                .local
                .range((start.clone(), end.clone()))
                .rev()
                .find_map(|(k, v)| v.as_ref().map(|bytes| (k.clone(), bytes.clone()))),
        };
        let best_base_ov = match order {
            ScanOrder::Ascending => self.base_overlay.range((start, end)).find_map(|(k, v)| {
                if self.local.contains_key(k) {
                    None
                } else {
                    v.as_ref().map(|bytes| (k.clone(), bytes.clone()))
                }
            }),
            ScanOrder::Descending => {
                self.base_overlay
                    .range((start, end))
                    .rev()
                    .find_map(|(k, v)| {
                        if self.local.contains_key(k) {
                            None
                        } else {
                            v.as_ref().map(|bytes| (k.clone(), bytes.clone()))
                        }
                    })
            }
        };
        let best_overlay = match (best_local, best_base_ov) {
            (Some(a), Some(b)) => match order {
                ScanOrder::Ascending => Some(if a.0 <= b.0 { a } else { b }),
                ScanOrder::Descending => Some(if a.0 >= b.0 { a } else { b }),
            },
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };

        Ok(match (best_base, best_overlay) {
            (Some(a), Some(b)) => match order {
                ScanOrder::Ascending => Some(if a.0 <= b.0 { a } else { b }),
                ScanOrder::Descending => Some(if a.0 >= b.0 { a } else { b }),
            },
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        })
    }

    pub(crate) fn usage(&self, disk: &str) -> Result<DataUsage> {
        self.require(&usage_key(disk)?)
    }

    fn region(&self, disk: &str) -> Result<DataRegion> {
        self.require(&region_key(disk)?)
    }

    fn change_free(&mut self, region: &DataRegion, amount: u64, release: bool) -> Result<()> {
        let key = usage_key(&region.disk_id)?;
        let mut usage: DataUsage = self.require(&key)?;
        let cap = region.capacity()?;
        if usage.disk_id != region.disk_id || usage.capacity != cap || usage.free > usage.capacity {
            return Err(corrupt("invalid shared space usage counter"));
        }
        usage.free = if release {
            usage.free.checked_add(amount)
        } else {
            usage.free.checked_sub(amount)
        }
        .filter(|&n| n <= usage.capacity)
        .ok_or_else(|| corrupt("shared space free counter overflow"))?;
        self.put(key, &usage)
    }

    fn remove_free_range(&mut self, disk: &str, range: FreeRange) -> Result<()> {
        let ok = free_offset_key(disk, range.offset)?;
        let sk = free_size_key(disk, range.length, range.offset)?;
        if self.require::<FreeRange>(&ok)? != range || self.require::<FreeRange>(&sk)? != range {
            return Err(corrupt("shared free index mismatch on remove"));
        }
        self.remove(ok);
        self.remove(sk);
        Ok(())
    }

    fn insert_free_range(&mut self, region: &DataRegion, range: FreeRange) -> Result<()> {
        if range.length == 0
            || !range.offset.is_multiple_of(region.block_size)
            || !range.length.is_multiple_of(region.block_size)
            || range
                .offset
                .checked_add(range.length)
                .is_none_or(|end| !region.contains(range.offset, end))
        {
            return Err(corrupt("shared free extent outside aligned data region"));
        }
        let ok = free_offset_key(&region.disk_id, range.offset)?;
        let sk = free_size_key(&region.disk_id, range.length, range.offset)?;
        if self.get::<FreeRange>(&ok)?.is_some() || self.get::<FreeRange>(&sk)?.is_some() {
            return Err(corrupt("duplicate shared free range"));
        }
        self.put(ok, &range)?;
        self.put(sk, &range)?;
        Ok(())
    }

    /// Allocate one contiguous `length`-byte (4 KiB-aligned) extent from `disk`.
    pub(crate) fn allocate_one(&mut self, disk: &str, length: u64) -> Result<u64> {
        let region = self.region(disk)?;
        let block = region.block_size;
        let aligned = length
            .checked_add(block - 1)
            .map(|n| n / block * block)
            .filter(|&n| n != 0)
            .ok_or_else(|| ArgosError::Invalid("shared allocation size overflow".into()))?;
        let prefix = free_prefix(disk, b'S')?;
        let start = Bound::Included(free_size_key(disk, aligned, 0)?);
        let end = prefix
            .prefix_end()
            .map_or(Bound::Unbounded, Bound::Excluded);
        let Some((_, bytes)) = self.seek(start, end, ScanOrder::Ascending)? else {
            return Err(ArgosError::DiskFull {
                disk_id: disk.to_owned(),
                required: aligned,
                available: self
                    .get::<DataUsage>(&usage_key(disk)?)?
                    .map_or(0, |u| u.free),
            });
        };
        let range: FreeRange = decode_record(&bytes)?;
        if range.length < aligned {
            return Err(corrupt("shared best-fit index returned undersized range"));
        }
        self.remove_free_range(disk, range)?;
        if range.length > aligned {
            self.insert_free_range(
                &region,
                FreeRange {
                    offset: range.offset + aligned,
                    length: range.length - aligned,
                },
            )?;
        }
        self.change_free(&region, aligned, false)?;
        Ok(range.offset)
    }

    /// Allocate one or more contiguous chunks on `disk` summing to `total` bytes
    /// (4 KiB-aligned), picking largest available ranges first so each chunk
    /// easily fits multiple metadata blocks without ever failing spuriously on
    /// a fragmented disk.
    pub(crate) fn allocate_fixed_chunks(
        &mut self,
        disk: &str,
        total: u64,
    ) -> Result<Vec<(u64, u64)>> {
        let region = self.region(disk)?;
        let prefix = free_prefix(disk, b'S')?;
        let start = Bound::Included(prefix.clone());
        let end = prefix
            .prefix_end()
            .map_or(Bound::Unbounded, Bound::Excluded);
        let mut remaining = total;
        let mut chunks = Vec::new();
        while remaining > 0 {
            let Some((_, bytes)) = self.seek(start.clone(), end.clone(), ScanOrder::Descending)?
            else {
                return Err(ArgosError::DiskFull {
                    disk_id: disk.to_owned(),
                    required: total,
                    available: self
                        .get::<DataUsage>(&usage_key(disk)?)?
                        .map_or(0, |u| u.free),
                });
            };
            let range: FreeRange = decode_record(&bytes)?;
            let take = range.length.min(remaining);
            let alloc_offset = range.offset + range.length - take;
            self.remove_free_range(disk, range)?;
            if range.length > take {
                self.insert_free_range(
                    &region,
                    FreeRange {
                        offset: range.offset,
                        length: range.length - take,
                    },
                )?;
            }
            self.change_free(&region, take, false)?;
            chunks.push((alloc_offset, take));
            remaining -= take;
        }
        // Fill smaller chunks first and keep the largest chunk last.  The
        // staged blocks consume chunks in order; with the largest last, any
        // leftover capacity after the blocks are placed is the tail of the
        // final chunk, adjacent to the root Catalog block, where
        // `final_root_slacks` can absorb it.  With the previous descending
        // order a small trailing chunk could remain entirely unused and
        // unreachable from the root, forcing an oscillating slab retry.
        order_slab_chunks(&mut chunks);
        Ok(chunks)
    }

    /// Allocate extents for a batch of block shard lengths on `disk`.
    /// Scans free extents from HIGHEST offset downward (`O:` descending) and
    /// carves from the END of each chosen range.  Because data blocks carve
    /// from the START of the largest free region (low offsets growing up) and
    /// metadata carves from the HIGHEST offsets downward, reclaimed metadata
    /// holes at the high end are immediately 100% refilled on the next commit
    /// instead of accumulating fragments in `FREE`.
    pub(crate) fn allocate_batch(
        &mut self,
        disk: &str,
        lengths: &[u64],
    ) -> Result<Vec<(u64, u64)>> {
        if lengths.is_empty() {
            return Ok(Vec::new());
        }
        let region = self.region(disk)?;
        let prefix = free_prefix(disk, b'O')?;
        let start = Bound::Included(prefix.clone());
        let mut cursor = prefix
            .prefix_end()
            .map_or(Bound::Unbounded, Bound::Excluded);
        let mut out = Vec::with_capacity(lengths.len());
        let mut next_idx = 0usize;
        while next_idx < lengths.len() {
            let Some((_, bytes)) =
                self.seek(start.clone(), cursor.clone(), ScanOrder::Descending)?
            else {
                break;
            };
            let range: FreeRange = decode_record(&bytes)?;
            cursor = Bound::Excluded(free_offset_key(disk, range.offset)?);
            let mut batch_end = next_idx;
            let mut take = 0u64;
            while batch_end < lengths.len() {
                let next_take = take.checked_add(lengths[batch_end]).ok_or_else(|| {
                    ArgosError::Invalid("shared batch allocation overflow".into())
                })?;
                if next_take > range.length {
                    break;
                }
                take = next_take;
                batch_end += 1;
            }
            if batch_end == next_idx {
                continue;
            }
            self.remove_free_range(disk, range)?;
            if range.length > take {
                self.insert_free_range(
                    &region,
                    FreeRange {
                        offset: range.offset,
                        length: range.length - take,
                    },
                )?;
            }
            self.change_free(&region, take, false)?;
            let mut alloc_offset = range.offset + range.length - take;
            for &len in &lengths[next_idx..batch_end] {
                out.push((alloc_offset, len));
                alloc_offset += len;
            }
            next_idx = batch_end;
        }
        // Fallback if any skipped tiny high-offset holes or fragmentation left
        // unplaced blocks (also produces a clean DiskFull if out of space).
        for &len in &lengths[next_idx..] {
            let offset = self.allocate_one(disk, len)?;
            out.push((offset, len));
        }
        Ok(out)
    }

    /// Release an extent back to `FREE`, coalescing adjacent left/right ranges.
    pub(crate) fn release_one(&mut self, disk: &str, offset: u64, length: u64) -> Result<()> {
        let region = self.region(disk)?;
        let mut range = FreeRange { offset, length };
        if length == 0
            || !offset.is_multiple_of(region.block_size)
            || !length.is_multiple_of(region.block_size)
            || offset
                .checked_add(length)
                .is_none_or(|end| !region.contains(offset, end))
        {
            return Err(corrupt("released metadata extent outside aligned region"));
        }
        let prefix = free_prefix(disk, b'O')?;
        let target = free_offset_key(disk, range.offset)?;
        let lower = Bound::Included(prefix.clone());
        let upper = prefix
            .prefix_end()
            .map_or(Bound::Unbounded, Bound::Excluded);
        if let Some((_, bytes)) = self.seek(
            lower,
            Bound::Included(target.clone()),
            ScanOrder::Descending,
        )? {
            let left: FreeRange = decode_record(&bytes)?;
            let end = left.offset + left.length;
            if end > range.offset {
                return Err(corrupt("metadata reclaim overlaps free predecessor"));
            }
            if end == range.offset {
                self.remove_free_range(disk, left)?;
                range.offset = left.offset;
                range.length = range
                    .length
                    .checked_add(left.length)
                    .ok_or_else(|| corrupt("shared free merge overflow"))?;
            }
        }
        if let Some((_, bytes)) = self.seek(Bound::Excluded(target), upper, ScanOrder::Ascending)? {
            let right: FreeRange = decode_record(&bytes)?;
            let end = range
                .offset
                .checked_add(range.length)
                .ok_or_else(|| corrupt("shared free range overflow"))?;
            if right.offset < end {
                return Err(corrupt("metadata reclaim overlaps free successor"));
            }
            if right.offset == end {
                self.remove_free_range(disk, right)?;
                range.length = range
                    .length
                    .checked_add(right.length)
                    .ok_or_else(|| corrupt("shared free merge overflow"))?;
            }
        }
        self.insert_free_range(&region, range)?;
        self.change_free(&region, length, true)
    }

    pub(crate) fn add_region(&mut self, region: &DataRegion) -> Result<()> {
        let capacity = region.capacity()?;
        let rkey = region_key(&region.disk_id)?;
        if self.get::<DataRegion>(&rkey)?.is_some() {
            return Err(ArgosError::Invalid("shared region already exists".into()));
        }
        self.put(rkey, region)?;
        self.put(
            usage_key(&region.disk_id)?,
            &DataUsage {
                disk_id: region.disk_id.clone(),
                capacity,
                free: capacity,
            },
        )?;
        for (start, end) in region.spans() {
            self.insert_free_range(
                region,
                FreeRange {
                    offset: start,
                    length: end - start,
                },
            )?;
        }
        Ok(())
    }

    pub(crate) fn remove_region(&mut self, region: &DataRegion) -> Result<()> {
        let capacity = region.capacity()?;
        let ukey = usage_key(&region.disk_id)?;
        let usage: DataUsage = self.require(&ukey)?;
        if usage.capacity != capacity || usage.free != capacity {
            return Err(ArgosError::Invalid(
                "member must be completely evacuated before removal".into(),
            ));
        }
        for (start, end) in region.spans() {
            self.remove_free_range(
                &region.disk_id,
                FreeRange {
                    offset: start,
                    length: end - start,
                },
            )?;
        }
        self.remove(region_key(&region.disk_id)?);
        self.remove(ukey);
        Ok(())
    }

    /// Grow a member's region (e.g. `grow-members`), adding only newly admitted spans.
    pub(crate) fn grow_region(&mut self, old: &DataRegion, new: &DataRegion) -> Result<()> {
        let old_cap = old.capacity()?;
        let new_cap = new.capacity()?;
        if new_cap < old_cap || old.disk_id != new.disk_id {
            return Err(ArgosError::Invalid("invalid region growth".into()));
        }
        if old == new {
            return Ok(());
        }
        let added = new_cap - old_cap;
        self.put(region_key(&new.disk_id)?, new)?;
        let ukey = usage_key(&new.disk_id)?;
        let mut usage: DataUsage = self.require(&ukey)?;
        usage.capacity = new_cap;
        self.put(ukey, &usage)?;
        // Compute newly added sub-intervals (new \ old) and release them into FREE.
        let old_spans: Vec<(u64, u64)> = old.spans().collect();
        for (mut s, e) in new.spans() {
            for &(os, oe) in &old_spans {
                if oe <= s {
                    continue;
                }
                if os >= e {
                    break;
                }
                if s < os {
                    self.release_one(&new.disk_id, s, os - s)?;
                }
                s = oe.min(e);
            }
            if s < e {
                self.release_one(&new.disk_id, s, e - s)?;
            }
        }
        let final_usage: DataUsage = self.require(&usage_key(&new.disk_id)?)?;
        if final_usage.free > new_cap || added == 0 {
            return Ok(());
        }
        Ok(())
    }
}
