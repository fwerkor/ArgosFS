//! Unified per-member shared space allocator and deferred metadata retirement.
//!
//! Data blocks (`ManagedObjectGraph`) and metadata blocks (`BlockTree`) share
//! the exact same per-member `REGION` (domain 8) and metaslab space-map log
//! (domain 9) records. Each member's DataRegion is partitioned into fixed-size
//! metaslabs; allocation only loads the metaslabs it touches. Retired metadata
//! blocks and ZFS-style `birth_txid` snapshot deadlists live in internal domain
//! `META_RETIRE_DOMAIN` (15).
use super::metaslab::{self, MetaslabCache, SpaceStore};
use super::ptr::BlockPtr;
use crate::error::{ArgosError, Result};
use crate::storage::raw::paged_metadata::objects::{DataRegion, DataUsage};
use crate::storage::raw::paged_metadata::typed::decode_record;
use crate::storage::raw::paged_metadata::wire::TypedKey;
use crate::storage::raw::paged_metadata::{ScanOrder, ScanWindow, TreeChanges};
use serde::{Deserialize, Serialize};
use std::ops::Bound;

pub(crate) const REGION_DOMAIN: u16 = 8;
pub(crate) const FREE_DOMAIN: u16 = 9;
pub(crate) const METASLAB_DOMAIN: u16 = 9;
pub(crate) const METASLAB_GEOMETRY_KEY_TAG: u8 = 0xfe;
pub(crate) const META_RETIRE_DOMAIN: u16 = 15;

fn corrupt(message: impl Into<String>) -> ArgosError {
    ArgosError::CorruptedMetadata(message.into())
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
/// mutating shared `REGION` / metaslab records during a single commit pass.
pub(crate) struct SpaceOverlay<'a, F, S>
where
    F: Fn(&TypedKey) -> Result<Option<Vec<u8>>>,
    S: Fn(&ScanWindow<TypedKey>) -> Result<Vec<(TypedKey, Vec<u8>)>>,
{
    base_get: F,
    base_scan: S,
    base_overlay: &'a TreeChanges<TypedKey>,
    local: TreeChanges<TypedKey>,
    metaslabs: MetaslabCache,
}

struct OverlayStore<'a, F, S>
where
    F: Fn(&TypedKey) -> Result<Option<Vec<u8>>>,
    S: Fn(&ScanWindow<TypedKey>) -> Result<Vec<(TypedKey, Vec<u8>)>>,
{
    base_get: &'a F,
    base_scan: &'a S,
    base_overlay: &'a TreeChanges<TypedKey>,
    local: &'a mut TreeChanges<TypedKey>,
}

impl<F, S> SpaceStore for OverlayStore<'_, F, S>
where
    F: Fn(&TypedKey) -> Result<Option<Vec<u8>>>,
    S: Fn(&ScanWindow<TypedKey>) -> Result<Vec<(TypedKey, Vec<u8>)>>,
{
    fn get_raw(&self, key: &TypedKey) -> Result<Option<Vec<u8>>> {
        if let Some(entry) = self.local.get(key) {
            return Ok(entry.clone());
        }
        if let Some(entry) = self.base_overlay.get(key) {
            return Ok(entry.clone());
        }
        (self.base_get)(key)
    }

    fn put_raw(&mut self, key: TypedKey, value: Vec<u8>) -> Result<()> {
        self.local.insert(key, Some(value));
        Ok(())
    }

    fn remove_raw(&mut self, key: TypedKey) {
        self.local.insert(key, None);
    }

    fn seek_raw(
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
            metaslabs: MetaslabCache::default(),
        }
    }

    fn with_store<T>(
        &mut self,
        f: impl FnOnce(&mut dyn SpaceStore, &mut MetaslabCache) -> Result<T>,
    ) -> Result<T> {
        let Self {
            base_get,
            base_scan,
            base_overlay,
            local,
            metaslabs,
        } = self;
        let mut store = OverlayStore {
            base_get,
            base_scan,
            base_overlay,
            local,
        };
        f(&mut store, metaslabs)
    }

    pub(crate) fn into_changes(mut self) -> Result<TreeChanges<TypedKey>> {
        self.with_store(|store, cache| cache.flush(store))?;
        Ok(self.local)
    }

    fn get<T: serde::de::DeserializeOwned>(&self, key: &TypedKey) -> Result<Option<T>> {
        let bytes = if let Some(entry) = self.local.get(key) {
            entry.clone()
        } else if let Some(entry) = self.base_overlay.get(key) {
            entry.clone()
        } else {
            (self.base_get)(key)?
        };
        bytes.as_deref().map(decode_record).transpose()
    }

    fn require<T: serde::de::DeserializeOwned>(&self, key: &TypedKey) -> Result<T> {
        self.get(key)?
            .ok_or_else(|| corrupt("missing shared space map record"))
    }

    pub(crate) fn usage(&self, disk: &str) -> Result<DataUsage> {
        self.require(&usage_key(disk)?)
    }

    fn region(&self, disk: &str) -> Result<DataRegion> {
        self.require(&region_key(disk)?)
    }

    /// Allocate one contiguous `length`-byte (4 KiB-aligned) extent from `disk`.
    #[allow(dead_code)]
    pub(crate) fn allocate_one(&mut self, disk: &str, length: u64) -> Result<u64> {
        let region = self.region(disk)?;
        let extent = self.with_store(|store, cache| {
            metaslab::allocate_extent(store, cache, &region, length, 0, true, false)
        })?;
        Ok(extent.offset)
    }

    /// Allocate one or more contiguous chunks on `disk` summing to `total` bytes
    /// (4 KiB-aligned), keeping the largest chunk last for root-slack folding.
    pub(crate) fn allocate_fixed_chunks(
        &mut self,
        disk: &str,
        total: u64,
        largest_ranges: bool,
    ) -> Result<Vec<(u64, u64)>> {
        let region = self.region(disk)?;
        self.with_store(|store, cache| {
            metaslab::allocate_fixed_chunks(store, cache, &region, total, largest_ranges)
        })
    }

    /// Allocate extents for a batch of block shard lengths on `disk`, cramming
    /// metadata from the highest free offsets downward.
    pub(crate) fn allocate_batch(
        &mut self,
        disk: &str,
        lengths: &[u64],
    ) -> Result<Vec<(u64, u64)>> {
        let region = self.region(disk)?;
        self.with_store(|store, cache| metaslab::allocate_batch(store, cache, &region, lengths))
    }

    /// Release an extent back to its metaslab space map.
    pub(crate) fn release_one(&mut self, disk: &str, offset: u64, length: u64) -> Result<()> {
        let region = self.region(disk)?;
        self.with_store(|store, cache| {
            metaslab::release_span(store, cache, &region, offset, length)
        })
    }

    pub(crate) fn add_region(&mut self, region: &DataRegion) -> Result<()> {
        self.with_store(|store, _| metaslab::add_region(store, region))
    }

    pub(crate) fn remove_region(&mut self, region: &DataRegion) -> Result<()> {
        self.with_store(|store, _| metaslab::remove_region(store, region))
    }

    /// Grow a member's region (e.g. `grow-members`), adding only newly admitted spans.
    pub(crate) fn grow_region(&mut self, old: &DataRegion, new: &DataRegion) -> Result<()> {
        self.with_store(|store, _| metaslab::grow_region(store, old, new))
    }
}
