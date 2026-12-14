//! Ordered, authenticated offset and best-fit indexes. Both entries for
//! each free range are changed in the same canonical transaction.
use super::*;
use crate::types::PhysicalExtent;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(super) struct Range {
    pub offset: u64,
    pub length: u64,
}

fn prefix(disk: &str, tag: u8) -> Result<TypedKey> {
    let mut bytes = vec![tag];
    bytes.extend_from_slice(&disk_key_suffix(disk)?);
    TypedKey::new(FREE, &bytes)
}

fn offset_key(disk: &str, offset: u64) -> Result<TypedKey> {
    let mut bytes = prefix(disk, b'O')?.as_bytes().to_vec();
    bytes.extend_from_slice(&offset.to_be_bytes());
    TypedKey::from_bytes(bytes)
}

fn size_key(disk: &str, length: u64, offset: u64) -> Result<TypedKey> {
    let mut bytes = prefix(disk, b'S')?.as_bytes().to_vec();
    bytes.extend_from_slice(&length.to_be_bytes());
    bytes.extend_from_slice(&offset.to_be_bytes());
    TypedKey::from_bytes(bytes)
}

pub(super) fn range_keys(disk: &str, range: Range) -> Result<[TypedKey; 2]> {
    Ok([
        offset_key(disk, range.offset)?,
        size_key(disk, range.length, range.offset)?,
    ])
}

pub(super) fn validate_range(region: &DataRegion, range: Range) -> Result<()> {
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

fn checked_range(
    tx: &edit::Edit<'_>,
    region: &DataRegion,
    key: &TypedKey,
    bytes: &[u8],
) -> Result<Range> {
    let range: Range = decode_record(bytes)?;
    validate_range(region, range)?;
    let keys = range_keys(&region.disk_id, range)?;
    if !keys.contains(key) {
        return Err(corrupt("free index key/value mismatch"));
    }
    for key in keys {
        if tx.require::<Range>(key)? != range {
            return Err(corrupt("free indexes disagree"));
        }
    }
    Ok(range)
}

fn remove(tx: &mut edit::Edit<'_>, disk: &str, range: Range) -> Result<()> {
    for key in range_keys(disk, range)? {
        if tx.require::<Range>(key.clone())? != range {
            return Err(corrupt("free index removal mismatch"));
        }
        tx.remove(key);
    }
    Ok(())
}

fn insert(tx: &mut edit::Edit<'_>, region: &DataRegion, range: Range) -> Result<()> {
    validate_range(region, range)?;
    for key in range_keys(&region.disk_id, range)? {
        if tx.get::<Range>(key.clone())?.is_some() {
            return Err(corrupt("duplicate free interval"));
        }
        tx.put(key, &range)?;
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
    let block = region.block_size;
    let length = requested
        .checked_add(block - 1)
        .map(|n| n / block * block)
        .filter(|n| *n != 0)
        .ok_or_else(|| invalid("managed allocation size overflow"))?;
    {
        let usage: DataUsage = tx.require(usage_key(&region.disk_id)?)?;
        let reserve = block_tree_reclaim_reserve(usage.capacity);
        let available = usage.free.saturating_sub(reserve);
        if length > available {
            return Err(ArgosError::DiskFull {
                disk_id: region.disk_id.clone(),
                required: length,
                available,
            });
        }
    }
    let prefix = prefix(&region.disk_id, b'S')?;
    let start = Bound::Included(size_key(&region.disk_id, length, 0)?);
    let end = prefix
        .prefix_end()
        .map_or(Bound::Unbounded, Bound::Excluded);
    // Carve data from the START of the largest free extent so sequential data
    // writes stay contiguous at the low end of each disk and never jump into
    // small reclaimed metadata holes at the high end.
    let Some((key, bytes)) = tx.seek(start, end, ScanOrder::Descending)? else {
        return Err(ArgosError::DiskFull {
            disk_id: region.disk_id.clone(),
            required: length,
            available: 0,
        });
    };
    let range = checked_range(tx, region, &key, &bytes)?;
    if range.length < length {
        return Err(corrupt("best-fit index returned undersized range"));
    }
    remove(tx, &region.disk_id, range)?;
    if range.length > length {
        insert(
            tx,
            region,
            Range {
                offset: range.offset + length,
                length: range.length - length,
            },
        )?;
    }
    change_free(tx, region, length, false)?;
    Ok(PhysicalExtent {
        disk_id: region.disk_id.clone(),
        offset: range.offset,
        length,
        generation,
        flags: 0,
    })
}

pub(super) fn release_span(
    tx: &mut edit::Edit<'_>,
    region: &DataRegion,
    offset: u64,
    length: u64,
) -> Result<()> {
    let mut range = Range { offset, length };
    validate_range(region, range)?;
    let prefix = prefix(&region.disk_id, b'O')?;
    let target = offset_key(&region.disk_id, range.offset)?;
    let lower = Bound::Included(prefix.clone());
    let upper = prefix
        .prefix_end()
        .map_or(Bound::Unbounded, Bound::Excluded);
    if let Some((key, bytes)) = tx.seek(
        lower,
        Bound::Included(target.clone()),
        ScanOrder::Descending,
    )? {
        let left = checked_range(tx, region, &key, &bytes)?;
        let end = left.offset + left.length;
        if end > range.offset {
            return Err(corrupt("reclaim overlaps free predecessor"));
        }
        if end == range.offset {
            remove(tx, &region.disk_id, left)?;
            range.offset = left.offset;
            range.length = range
                .length
                .checked_add(left.length)
                .ok_or_else(|| corrupt("free merge overflow"))?;
        }
    }
    if let Some((key, bytes)) = tx.seek(Bound::Excluded(target), upper, ScanOrder::Ascending)? {
        let right = checked_range(tx, region, &key, &bytes)?;
        let end = range
            .offset
            .checked_add(range.length)
            .ok_or_else(|| corrupt("free range overflow"))?;
        if right.offset < end {
            return Err(corrupt("reclaim overlaps free successor"));
        }
        if right.offset == end {
            remove(tx, &region.disk_id, right)?;
            range.length = range
                .length
                .checked_add(right.length)
                .ok_or_else(|| corrupt("free merge overflow"))?;
        }
    }
    insert(tx, region, range)?;
    change_free(tx, region, length, true)
}

/// Decoded allocator metadata returned by the streaming free-space audit.
pub(in crate::storage::raw::paged_metadata::objects) struct FreeAudit {
    pub regions: BTreeMap<String, DataRegion>,
    pub free_extents: usize,
    pub free_bytes: u128,
}

fn free_key_part(disk: &str, length: u64, offset: u64) -> Result<Vec<u8>> {
    let mut out = disk_key_suffix(disk)?;
    out.extend_from_slice(&length.to_be_bytes());
    out.extend_from_slice(&offset.to_be_bytes());
    Ok(out)
}

/// Stream `REGION` and `FREE` records through a bounded external sort, verify
/// both free indexes agree, and hand each free extent to the shared partition
/// audit. No allocator record map is retained in memory.
pub(in crate::storage::raw::paged_metadata::objects) fn audit_free_indexes(
    tree: &TypedMetadata,
    mut push_free_extent: impl FnMut(&str, u64, u64) -> Result<()>,
) -> Result<FreeAudit> {
    use crate::storage::raw::paged_metadata::objects::audit::spool::{
        ExternalSorter, RecordCursor, SortedCursor,
    };

    let mut regions = BTreeMap::<String, DataRegion>::new();
    let mut usage = BTreeMap::<String, DataUsage>::new();
    let mut region_cursor = RecordCursor::domain(tree, REGION)?;
    while let Some((key, value)) = region_cursor.next()? {
        if key.as_bytes().get(2) == Some(&0xff) {
            let count: DataUsage = decode_record(&value)?;
            if usage_key(&count.disk_id)? != key
                || usage.insert(count.disk_id.clone(), count).is_some()
            {
                return Err(corrupt("managed usage index mismatch"));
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
    if usage.len() != regions.len() {
        return Err(corrupt("missing managed capacity counters"));
    }

    let mut free_sort = ExternalSorter::new();
    let mut free_totals = BTreeMap::<String, u64>::new();
    let mut free_extents = 0usize;
    let mut free_bytes = 0u128;
    let mut cursor = RecordCursor::domain(tree, FREE)?;
    while let Some((key, value)) = cursor.next()? {
        let suffix = &key.as_bytes()[2..];
        if suffix.len() < 3 {
            return Err(corrupt("truncated free range key"));
        }
        let tag = suffix[0];
        let len = u16::from_be_bytes(suffix[1..3].try_into().unwrap()) as usize;
        let id = std::str::from_utf8(
            suffix
                .get(3..3 + len)
                .ok_or_else(|| corrupt("truncated free member key"))?,
        )
        .map_err(|_| corrupt("invalid free member ID"))?;
        let range: Range = decode_record(&value)?;
        match tag {
            b'O' => {
                if offset_key(id, range.offset)? != key {
                    return Err(corrupt("free offset key mismatch"));
                }
                let region = regions
                    .get(id)
                    .ok_or_else(|| corrupt("free interval has no region"))?;
                validate_range(region, range)?;
                let total = free_totals.entry(id.to_owned()).or_default();
                *total = total
                    .checked_add(range.length)
                    .ok_or_else(|| corrupt("free byte overflow"))?;
                free_extents = free_extents
                    .checked_add(1)
                    .ok_or_else(|| corrupt("free extent count overflow"))?;
                free_bytes = free_bytes
                    .checked_add(u128::from(range.length))
                    .ok_or_else(|| corrupt("free byte overflow"))?;
                push_free_extent(id, range.offset, range.length)?;
                let mut row = free_key_part(id, range.length, range.offset)?;
                row.push(0);
                row.extend_from_slice(&range.offset.to_le_bytes());
                row.extend_from_slice(&range.length.to_le_bytes());
                free_sort.push(row)?;
            }
            b'S' => {
                if suffix.len() != 3 + len + 16 {
                    return Err(corrupt("truncated free range key"));
                }
                let rest = &suffix[3 + len..];
                let length = u64::from_be_bytes(rest[0..8].try_into().unwrap());
                let offset = u64::from_be_bytes(rest[8..16].try_into().unwrap());
                if size_key(id, length, offset)? != key {
                    return Err(corrupt("free size key mismatch"));
                }
                let mut row = suffix[1..].to_vec();
                row.push(1);
                row.extend_from_slice(&range.offset.to_le_bytes());
                row.extend_from_slice(&range.length.to_le_bytes());
                free_sort.push(row)?;
            }
            _ => return Err(corrupt("unexpected managed allocator domain")),
        }
    }
    let mut sorted = SortedCursor::new(free_sort.finish()?)?;
    while let Some(first) = sorted.peek().map(<[u8]>::to_vec) {
        if first.len() < 2 {
            return Err(corrupt("truncated free index audit row"));
        }
        let disk_len = u16::from_be_bytes(first[0..2].try_into().unwrap()) as usize;
        let key_len = 2 + disk_len + 16;
        if first.len() != key_len + 1 + 16 {
            return Err(corrupt("truncated free index audit row"));
        }
        let key = first[..key_len].to_vec();
        let mut expected = None;
        let mut actual = None;
        while let Some(entry) = sorted.peek() {
            if entry.len() != key_len + 1 + 16 || entry[..key_len] != key {
                break;
            }
            let entry = sorted.take()?.unwrap();
            let source = entry[key_len];
            let range = Range {
                offset: u64::from_le_bytes(entry[key_len + 1..key_len + 9].try_into().unwrap()),
                length: u64::from_le_bytes(entry[key_len + 9..key_len + 17].try_into().unwrap()),
            };
            let slot = match source {
                0 => &mut expected,
                1 => &mut actual,
                _ => return Err(corrupt("invalid free index audit source")),
            };
            if slot.replace(range).is_some() {
                return Err(corrupt("duplicate free interval index"));
            }
        }
        if expected.is_none() || actual.is_none() || expected != actual {
            return Err(corrupt("free extent dual-index mismatch"));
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
/// Extents arrive in sorted `(disk_key_suffix, offset, length, kind)` order
/// from the external sorter, so only one member's extents are live at once.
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
            let mut last_free = false;
            while let Some((row_disk, offset, length, is_free)) = row.clone() {
                if row_disk != disk || offset >= end {
                    break;
                }
                validate_range(region, Range { offset, length })?;
                if offset != cursor
                    || last_free && is_free
                    || offset.checked_add(length).is_none_or(|next| next > end)
                {
                    return Err(corrupt(
                        "managed region gap, overlap or unmerged free interval",
                    ));
                }
                cursor = offset + length;
                last_free = is_free;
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
