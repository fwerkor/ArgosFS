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

/// Independent exhaustive partition audit. Check every byte of each region
/// belongs to exactly one free interval or current/retired physical owner.
pub(in crate::storage::raw::paged_metadata::objects) fn audit_free(
    tree: &TypedMetadata,
    records: &BTreeMap<TypedKey, Vec<u8>>,
    owned_extents: &[(String, u64, u64)],
) -> Result<(usize, u128)> {
    let mut regions = BTreeMap::<String, DataRegion>::new();
    let mut free = BTreeMap::<String, Vec<Range>>::new();
    let mut usage = BTreeMap::<String, DataUsage>::new();
    let mut expected = BTreeMap::<TypedKey, Range>::new();
    let mut actual = BTreeMap::<TypedKey, Range>::new();
    for (key, value) in records {
        if key.domain() == REGION && key.as_bytes().get(2) == Some(&0xff) {
            let count: DataUsage = decode_record(value)?;
            if usage_key(&count.disk_id)? != *key
                || usage.insert(count.disk_id.clone(), count).is_some()
            {
                return Err(corrupt("managed usage index mismatch"));
            }
        } else if key.domain() == REGION {
            let region: DataRegion = decode_record(value)?;
            if region_key(&region.disk_id)? != *key
                || regions.insert(region.disk_id.clone(), region).is_some()
            {
                return Err(corrupt("managed region index mismatch"));
            }
        } else if key.domain() == FREE {
            let range: Range = decode_record(value)?;
            actual.insert(key.clone(), range);
            let suffix = &key.as_bytes()[2..];
            if suffix.len() < 3 {
                return Err(corrupt("truncated free range key"));
            }
            let len = u16::from_be_bytes(suffix[1..3].try_into().unwrap()) as usize;
            let id = std::str::from_utf8(
                suffix
                    .get(3..3 + len)
                    .ok_or_else(|| corrupt("truncated free member key"))?,
            )
            .map_err(|_| corrupt("invalid free member ID"))?;
            if suffix[0] == b'O' {
                if offset_key(id, range.offset)? != *key {
                    return Err(corrupt("free offset key mismatch"));
                }
                free.entry(id.into()).or_default().push(range);
                for key in range_keys(id, range)? {
                    if expected.insert(key, range).is_some() {
                        return Err(corrupt("duplicate free interval index"));
                    }
                }
            }
        } else {
            return Err(corrupt("unexpected managed allocator domain"));
        }
    }
    validate_regions(tree, &regions.values().cloned().collect::<Vec<_>>(), true)?;
    if usage.len() != regions.len() {
        return Err(corrupt("missing managed capacity counters"));
    }
    for (id, region) in &regions {
        let count = usage
            .get(id)
            .ok_or_else(|| corrupt("missing managed capacity counter"))?;
        let free_total = free.get(id).into_iter().flatten().try_fold(0u64, |n, r| {
            n.checked_add(r.length)
                .ok_or_else(|| corrupt("free byte overflow"))
        })?;
        if count.capacity != region.capacity()?
            || count.free != free_total
            || count.free > count.capacity
        {
            return Err(corrupt("managed capacity audit mismatch"));
        }
    }
    if actual != expected {
        return Err(corrupt("free extent dual-index mismatch"));
    }
    let mut partition = BTreeMap::<String, Vec<(Range, bool)>>::new();
    let mut free_bytes = 0u128;
    for (id, ranges) in free {
        let region = regions
            .get(&id)
            .ok_or_else(|| corrupt("free interval has no region"))?;
        for range in ranges {
            validate_range(region, range)?;
            free_bytes += u128::from(range.length);
            partition.entry(id.clone()).or_default().push((range, true));
        }
    }
    for (disk_id, offset, length) in owned_extents {
        let region = regions
            .get(disk_id)
            .ok_or_else(|| corrupt("owned extent has no region"))?;
        let range = Range {
            offset: *offset,
            length: *length,
        };
        validate_range(region, range)?;
        partition
            .entry(region.disk_id.clone())
            .or_default()
            .push((range, false));
    }
    for extent in tree.metadata_owned_extents()? {
        let region = regions
            .get(&extent.disk_id)
            .ok_or_else(|| corrupt("metadata extent has no region"))?;
        let range = Range {
            offset: extent.offset,
            length: extent.length,
        };
        validate_range(region, range)?;
        partition
            .entry(region.disk_id.clone())
            .or_default()
            .push((range, false));
    }
    for (id, region) in regions {
        let mut ranges = partition.remove(&id).unwrap_or_default();
        ranges.sort_by_key(|(range, _)| range.offset);
        let mut ranges = ranges.into_iter().peekable();
        for (start, end) in region.spans() {
            let mut cursor = start;
            let mut last_free = false;
            while let Some((range, is_free)) = ranges.peek().copied() {
                if range.offset >= end {
                    break;
                }
                if range.offset != cursor
                    || last_free && is_free
                    || range
                        .offset
                        .checked_add(range.length)
                        .is_none_or(|n| n > end)
                {
                    return Err(corrupt(
                        "managed region gap, overlap or unmerged free interval",
                    ));
                }
                cursor = range.offset + range.length;
                last_free = is_free;
                ranges.next();
            }
            if cursor != end {
                return Err(corrupt("managed region coverage mismatch"));
            }
        }
        if ranges.next().is_some() {
            return Err(corrupt("managed region has extra ownership records"));
        }
    }
    Ok((expected.len() / 2, free_bytes))
}
