//! Metaslab-backed shared allocator helpers used by the managed object graph.
//! Data allocation walks metaslabs from the low end while metadata uses the
//! high end; the actual space-map log and validation live in
//! `block_tree::metaslab`.
use super::*;
use crate::storage::raw::paged_metadata::block_tree::metaslab::{
    self, FreeRange, MetaslabGeometry,
};
use crate::types::PhysicalExtent;
use std::collections::{BTreeMap, BTreeSet};

pub(super) type Range = FreeRange;

pub(super) fn validate_range(region: &DataRegion, range: FreeRange) -> Result<()> {
    if region.block_size == 0
        || range.length == 0
        || !range.offset.is_multiple_of(region.block_size)
        || !range.length.is_multiple_of(region.block_size)
        || range
            .offset
            .checked_add(range.length)
            .is_none_or(|end| !region.contains(range.offset, end))
    {
        return Err(corrupt("managed extent outside aligned data region"));
    }
    Ok(())
}

/// Slop space reserved on each member of a shared-allocation `BlockTree` pool
/// so ordinary data/growth writes return ENOSPC before consuming the last
/// blocks needed for COW deletions, unlinks, and deferred reclamation.
pub(in crate::storage::raw::paged_metadata) fn block_tree_reclaim_reserve(capacity: u64) -> u64 {
    let floor = (2 * 1024 * 1024).min(capacity / 4);
    (capacity / 32).min(32 * 1024 * 1024).max(floor)
}

pub(super) fn allocate(
    tx: &mut edit::Edit<'_>,
    region: &DataRegion,
    requested: u64,
    generation: u64,
) -> Result<PhysicalExtent> {
    tx.space_allocate(region, requested, generation)
}

pub(super) fn release_span(
    tx: &mut edit::Edit<'_>,
    region: &DataRegion,
    offset: u64,
    length: u64,
) -> Result<()> {
    tx.space_release_span(region, offset, length)
}

/// Decoded allocator metadata returned by the streaming free-space audit.
pub(in crate::storage::raw::paged_metadata::objects) struct FreeAudit {
    pub regions: BTreeMap<String, DataRegion>,
    pub free_extents: usize,
    pub free_bytes: u128,
}

struct CurrentMetaslab {
    disk: String,
    index: u16,
    bounds: FreeRange,
    block_size: u64,
    state: BTreeMap<u64, u64>,
    snapshot_seq: u64,
    last_seq: u64,
    delta_count: u32,
    log_entries: u32,
    header_seen: bool,
    finalized: bool,
}

/// Stream `REGION` and metaslab space-map records, reconstruct every metaslab
/// free range, verify headers and log sequences, and hand each free extent to
/// the shared partition audit. Only one metaslab is live in memory at once.
pub(in crate::storage::raw::paged_metadata::objects) fn audit_free_indexes(
    tree: &TypedMetadata,
    mut push_free_extent: impl FnMut(&str, u64, u64) -> Result<()>,
) -> Result<FreeAudit> {
    use crate::storage::raw::paged_metadata::block_tree::alloc::{
        region_key, usage_key, METASLAB_DOMAIN, REGION_DOMAIN,
    };
    use crate::storage::raw::paged_metadata::block_tree::metaslab::{
        audit_apply_entries, audit_apply_snapshot, audit_initial_free, decode_delta_for_audit,
        decode_header_for_audit, decode_snapshot_for_audit, parse_log_key, tag_delta, tag_header,
        tag_snapshot, validate_geometry_for_audit,
    };
    use crate::storage::raw::paged_metadata::objects::audit::spool::RecordCursor;

    let mut regions = BTreeMap::<String, DataRegion>::new();
    let mut usage = BTreeMap::<String, DataUsage>::new();
    let mut geometries = BTreeMap::<String, MetaslabGeometry>::new();
    let mut region_cursor = RecordCursor::domain(tree, REGION_DOMAIN)?;
    while let Some((key, value)) = region_cursor.next()? {
        let bytes = key.as_bytes();
        let tag = bytes.get(2).copied();
        if tag == Some(0xff) {
            let count: DataUsage = decode_record(&value)?;
            if usage_key(&count.disk_id)? != key
                || usage.insert(count.disk_id.clone(), count).is_some()
            {
                return Err(corrupt("managed usage index mismatch"));
            }
        } else if tag == Some(0xfe) {
            let geom: MetaslabGeometry = decode_record(&value)?;
            let disk = std::str::from_utf8(
                &bytes[5..]
                    .split_at_checked(u16::from_be_bytes(bytes[3..5].try_into().unwrap()) as usize)
                    .ok_or_else(|| corrupt("truncated metaslab geometry key"))?
                    .0,
            )
            .map_err(|_| corrupt("invalid metaslab geometry member ID"))?
            .to_owned();
            if metaslab::geometry_key(&disk)? != key || geometries.insert(disk, geom).is_some() {
                return Err(corrupt("managed metaslab geometry index mismatch"));
            }
        } else {
            let region: DataRegion = decode_record(&value)?;
            if region_key(&region.disk_id)? != key
                || regions.insert(region.disk_id.clone(), region).is_some()
            {
                return Err(corrupt("managed region index mismatch"));
            }
        }
    }
    let region_list = regions.values().cloned().collect::<Vec<_>>();
    validate_regions(tree, &region_list, true)?;
    if usage.len() != regions.len() || geometries.len() != regions.len() {
        return Err(corrupt(
            "missing managed capacity counters or metaslab geometry",
        ));
    }
    for (id, region) in &regions {
        let geom = geometries
            .get(id)
            .ok_or_else(|| corrupt("missing managed metaslab geometry"))?;
        validate_geometry_for_audit(region, geom)?;
    }

    let mut free_totals = BTreeMap::<String, u64>::new();
    let mut free_extents = 0usize;
    let mut free_bytes = 0u128;
    let mut seen = BTreeSet::<(String, u16)>::new();

    fn emit_state(
        current: &CurrentMetaslab,
        push_free_extent: &mut impl FnMut(&str, u64, u64) -> Result<()>,
        free_totals: &mut BTreeMap<String, u64>,
        free_extents: &mut usize,
        free_bytes: &mut u128,
    ) -> Result<()> {
        for (&offset, &length) in &current.state {
            let range = FreeRange { offset, length };
            validate_range_for_bounds(current.bounds, current.block_size, range)?;
            let total = free_totals.entry(current.disk.clone()).or_default();
            *total = total
                .checked_add(length)
                .ok_or_else(|| corrupt("free byte overflow"))?;
            *free_extents = free_extents
                .checked_add(1)
                .ok_or_else(|| corrupt("free extent count overflow"))?;
            *free_bytes = free_bytes
                .checked_add(u128::from(length))
                .ok_or_else(|| corrupt("free byte overflow"))?;
            push_free_extent(&current.disk, offset, length)?;
        }
        Ok(())
    }

    fn validate_range_for_bounds(bounds: FreeRange, block: u64, range: FreeRange) -> Result<()> {
        if range.length == 0
            || !range.offset.is_multiple_of(block)
            || !range.length.is_multiple_of(block)
            || range.offset < bounds.offset
            || range
                .offset
                .checked_add(range.length)
                .is_none_or(|end| end > bounds.offset + bounds.length)
        {
            return Err(corrupt("metaslab free range outside bounds"));
        }
        Ok(())
    }

    let mut current: Option<CurrentMetaslab> = None;
    let mut cursor = RecordCursor::domain(tree, METASLAB_DOMAIN)?;
    while let Some((key, value)) = cursor.next()? {
        if key.domain() != METASLAB_DOMAIN {
            return Err(corrupt("unexpected managed allocator domain"));
        }
        let (disk, index, tag, seq) = parse_log_key(&key)?;
        let region = regions
            .get(&disk)
            .ok_or_else(|| corrupt("metaslab log has no region"))?;
        let geom = geometries
            .get(&disk)
            .ok_or_else(|| corrupt("metaslab log has no geometry"))?;
        if usize::from(index) >= geom.metaslabs.len() {
            return Err(corrupt("metaslab log index outside geometry"));
        }
        let bounds = geom.metaslabs[usize::from(index)];
        let block = region.block_size;
        let switches = current
            .as_ref()
            .is_none_or(|c| c.disk != disk || c.index != index);
        if switches {
            if let Some(prev) = current.take() {
                if prev.finalized {
                    // ok
                } else {
                    return Err(corrupt("metaslab log is missing its header"));
                }
            }
            seen.insert((disk.clone(), index));
            current = Some(CurrentMetaslab {
                disk: disk.clone(),
                index,
                bounds,
                block_size: block,
                state: audit_initial_free(bounds),
                snapshot_seq: 0,
                last_seq: 0,
                delta_count: 0,
                log_entries: 0,
                header_seen: false,
                finalized: false,
            });
        }
        let cur = current.as_mut().expect("current metaslab");
        if cur.finalized {
            return Err(corrupt("metaslab records after header"));
        }
        if tag == tag_snapshot() {
            if seq == 0 || cur.snapshot_seq != 0 {
                return Err(corrupt("invalid metaslab snapshot sequence"));
            }
            let ranges = decode_snapshot_for_audit(&value)?;
            audit_apply_snapshot(&mut cur.state, bounds, ranges)?;
            cur.snapshot_seq = seq;
            cur.last_seq = seq;
        } else if tag == tag_delta() {
            if seq != cur.last_seq + 1 || seq == 0 {
                return Err(corrupt("metaslab delta log sequence gap"));
            }
            let entries = decode_delta_for_audit(&value)?;
            audit_apply_entries(&mut cur.state, bounds, block, entries.clone())?;
            cur.last_seq = seq;
            cur.delta_count = cur
                .delta_count
                .checked_add(1)
                .ok_or_else(|| corrupt("metaslab delta count overflow"))?;
            cur.log_entries = cur
                .log_entries
                .checked_add(entries.len() as u32)
                .ok_or_else(|| corrupt("metaslab log entry overflow"))?;
        } else if tag == tag_header() {
            let (snapshot_seq, latest_seq, delta_count, log_entries, live_ranges, core_free) =
                decode_header_for_audit(&value)?;
            let actual_free: u64 = cur.state.values().copied().sum();
            if cur.header_seen
                || snapshot_seq != cur.snapshot_seq
                || latest_seq != cur.last_seq
                || delta_count != cur.delta_count
                || log_entries != cur.log_entries
                || live_ranges as usize != cur.state.len()
                || core_free != actual_free
                || core_free > bounds.length
            {
                return Err(corrupt("metaslab header does not match its log"));
            }
            cur.header_seen = true;
            cur.finalized = true;
            emit_state(
                cur,
                &mut push_free_extent,
                &mut free_totals,
                &mut free_extents,
                &mut free_bytes,
            )?;
        } else {
            return Err(corrupt("unknown metaslab log record tag"));
        }
    }
    if let Some(prev) = current {
        if !prev.finalized {
            return Err(corrupt("metaslab log is missing its header"));
        }
    }
    // Metaslabs with no persisted log records are entirely free.
    for (id, geom) in &geometries {
        for (index, bounds) in geom.metaslabs.iter().enumerate() {
            if seen.contains(&(id.clone(), index as u16)) {
                continue;
            }
            let total = free_totals.entry(id.clone()).or_default();
            *total = total
                .checked_add(bounds.length)
                .ok_or_else(|| corrupt("free byte overflow"))?;
            free_extents = free_extents
                .checked_add(1)
                .ok_or_else(|| corrupt("free extent count overflow"))?;
            free_bytes = free_bytes
                .checked_add(u128::from(bounds.length))
                .ok_or_else(|| corrupt("free byte overflow"))?;
            push_free_extent(id, bounds.offset, bounds.length)?;
        }
    }

    for (id, region) in &regions {
        let count = usage
            .get(id)
            .ok_or_else(|| corrupt("missing managed capacity counter"))?;
        let free_total = free_totals.get(id).copied().unwrap_or(0);
        if count.disk_id != *id
            || count.capacity != region.capacity()?
            || count.free != free_total
            || count.free > count.capacity
        {
            return Err(corrupt("managed capacity audit mismatch"));
        }
    }
    Ok(FreeAudit {
        regions,
        free_extents,
        free_bytes,
    })
}

/// Independent exhaustive partition audit. Check every byte of each region
/// belongs to exactly one free interval or current/retired physical owner.
pub(in crate::storage::raw::paged_metadata::objects) fn audit_free_partition(
    allocator: FreeAudit,
    mut next_extent: impl FnMut() -> Result<Option<(String, u64, u64, bool)>>,
) -> Result<(usize, u128)> {
    let FreeAudit {
        regions,
        free_extents,
        free_bytes,
    } = allocator;
    let mut processed = BTreeSet::new();
    let mut row = next_extent()?;
    while let Some((disk, _offset, _length, _is_free)) = row.clone() {
        if !processed.insert(disk.clone()) {
            return Err(corrupt("managed region extents not grouped by member"));
        }
        let region = regions
            .get(&disk)
            .ok_or_else(|| corrupt("owned extent has no region"))?;
        for (start, end) in region.spans() {
            let mut cursor = start;
            while let Some((row_disk, offset, length, _is_free)) = row.clone() {
                if row_disk != disk || offset >= end {
                    break;
                }
                validate_range(region, FreeRange { offset, length })?;
                if offset != cursor || offset.checked_add(length).is_none_or(|next| next > end) {
                    return Err(corrupt(
                        "managed region gap, overlap or unmerged free interval",
                    ));
                }
                cursor = offset + length;
                row = next_extent()?;
            }
            if cursor != end {
                return Err(corrupt("managed region coverage mismatch"));
            }
        }
        if let Some((row_disk, _, _, _)) = &row {
            if row_disk == &disk {
                return Err(corrupt("managed region has extra ownership records"));
            }
        }
    }
    if processed.len() != regions.len() {
        return Err(corrupt("managed region coverage mismatch"));
    }
    Ok((free_extents, free_bytes))
}
