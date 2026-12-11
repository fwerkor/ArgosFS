//! Ordered, authenticated offset and best-fit indexes. Both entries for
//! each free range are changed in the same canonical transaction.
use super::*;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(super) struct Range {
    pub offset: u64,
    pub length: u64,
}

fn prefix(disk: &str, tag: u8) -> Result<TypedKey> {
    let disk = placement_prefix(disk)?;
    let mut bytes = vec![tag];
    bytes.extend_from_slice(&disk.as_bytes()[2..]);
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
    (capacity / 32).clamp(2 * 1024 * 1024, 32 * 1024 * 1024)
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
    if tx.tree.is_block_tree() {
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
    // On shared-allocator (--block-tree) pools, carve data from the START of
    // the largest free extent instead of best-fit so sequential data writes
    // stay contiguous at the low end of each disk and never jump into small
    // reclaimed metadata holes at the high end (which would scatter PLACEMENT
    // leaves and fragment FREE).
    let order = if tx.tree.is_block_tree() {
        ScanOrder::Descending
    } else {
        ScanOrder::Ascending
    };
    let Some((key, bytes)) = tx.seek(start, end, order)? else {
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

pub(super) fn release(
    tx: &mut edit::Edit<'_>,
    region: &DataRegion,
    extent: &PhysicalExtent,
) -> Result<()> {
    if extent.disk_id != region.disk_id {
        return Err(corrupt("free extent disk mismatch"));
    }
    let mut range = Range {
        offset: extent.offset,
        length: extent.length,
    };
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
    change_free(tx, region, extent.length, true)
}

/// Independent exhaustive partition audit. Check every byte of each region
/// belongs to exactly one free interval or current/retired physical owner.
pub(in crate::storage::raw::paged_metadata::objects) fn audit_free(
    tree: &TypedMetadata,
    records: &BTreeMap<TypedKey, Vec<u8>>,
    owners: &BTreeMap<TypedKey, PlacementOwner>,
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
    for owner in owners.values() {
        let region = regions
            .get(&owner.extent.disk_id)
            .ok_or_else(|| corrupt("owned extent has no region"))?;
        let range = Range {
            offset: owner.extent.offset,
            length: owner.extent.length,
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

// The current free ledger must own the entire tail before it can be used
// as a disjoint metadata staging arena. A staging-only edit removes it
// from the new data geometry; the old configuration stays untouched.
/// Largest contiguous free suffix of this member's data region.
pub(super) fn free_tail(tx: &edit::Edit<'_>, region: &DataRegion) -> Result<u64> {
    let lower = Bound::Included(offset_key(&region.disk_id, region.start)?);
    let upper = Bound::Excluded(offset_key(&region.disk_id, region.data_end())?);
    let Some((key, value)) = tx.seek(lower, upper, ScanOrder::Descending)? else {
        return Ok(0);
    };
    let range = checked_range(tx, region, &key, &value)?;
    Ok(
        if range.offset.checked_add(range.length) == Some(region.data_end()) {
            range.length
        } else {
            0
        },
    )
}

/// Largest free interval starting below `limit`, clipped to `limit`.
/// Walks the best-fit (length, offset) index from the largest downward and
/// stops after a bounded number of candidates, so a long free list cannot
/// turn a single metadata growth decision into a full scan.
pub(super) fn largest_run_below(
    tx: &edit::Edit<'_>,
    region: &DataRegion,
    limit: u64,
) -> Result<(u64, u64)> {
    const CANDIDATES: usize = 64;
    if limit <= region.start {
        return Ok((0, 0));
    }
    let prefix = prefix(&region.disk_id, b'S')?;
    let mut cursor = Bound::Included(prefix.clone());
    let upper = prefix
        .prefix_end()
        .map_or(Bound::Unbounded, Bound::Excluded);
    let mut best = (0u64, 0u64);
    for _ in 0..CANDIDATES {
        let Some((key, value)) = tx.seek(cursor, upper.clone(), ScanOrder::Descending)? else {
            break;
        };
        let range = checked_range(tx, region, &key, &value)?;
        let end = range.offset + range.length;
        if range.offset < limit && end > region.start {
            let clipped = end.min(limit) - range.offset;
            if clipped > best.1 {
                best = (range.offset, clipped);
            }
        }
        cursor = Bound::Excluded(key);
    }
    Ok(best)
}

pub(super) fn shrink_tail(
    tx: &mut edit::Edit<'_>,
    region: &DataRegion,
    new_end: u64,
) -> Result<()> {
    if new_end == region.end {
        return Ok(());
    }
    if new_end <= region.start || new_end > region.end || !new_end.is_multiple_of(region.block_size)
    {
        return Err(invalid("invalid metadata reserve boundary"));
    }
    let lower = Bound::Included(offset_key(&region.disk_id, region.start)?);
    let upper = Bound::Included(offset_key(&region.disk_id, new_end)?);
    let Some((key, value)) = tx.seek(lower, upper, ScanOrder::Descending)? else {
        return Err(invalid("metadata reserve requires a free data tail"));
    };
    let range = checked_range(tx, region, &key, &value)?;
    if range.offset > new_end || range.offset.checked_add(range.length) != Some(region.end) {
        return Err(invalid(
            "metadata reserve overlaps owned data or fragmentation",
        ));
    }
    remove(tx, &region.disk_id, range)?;
    let mut next = region.clone();
    next.end = new_end;
    if range.offset < new_end {
        insert(
            tx,
            &next,
            Range {
                offset: range.offset,
                length: new_end - range.offset,
            },
        )?;
    }
    let mut usage: DataUsage = tx.require(usage_key(&region.disk_id)?)?;
    let delta = region.end - new_end;
    usage.capacity = usage
        .capacity
        .checked_sub(delta)
        .ok_or_else(|| corrupt("reserve capacity underflow"))?;
    usage.free = usage
        .free
        .checked_sub(delta)
        .ok_or_else(|| corrupt("reserve free capacity underflow"))?;
    tx.put(usage_key(&region.disk_id)?, &usage)?;
    tx.put(region_key(&region.disk_id)?, &next)
}

/// Carve `[start, start+length)` out of one exactly-free interval. The
/// remainder on either side is re-inserted, so the metadata segment may sit
/// strictly inside the data region rather than only at its end.
pub(super) fn carve_interval(
    tx: &mut edit::Edit<'_>,
    region: &DataRegion,
    start: u64,
    length: u64,
) -> Result<()> {
    let end = start
        .checked_add(length)
        .ok_or_else(|| invalid("metadata reserve interval overflow"))?;
    if length == 0
        || !start.is_multiple_of(region.block_size)
        || !length.is_multiple_of(region.block_size)
        || start < region.start
        || end > region.data_end()
    {
        return Err(invalid("invalid metadata reserve interval"));
    }
    let prefix = prefix(&region.disk_id, b'O')?;
    // Predecessor-or-equal locates the free interval that must contain `start`.
    let Some((found, bytes)) = tx.seek(
        Bound::Included(prefix),
        Bound::Included(offset_key(&region.disk_id, start)?),
        ScanOrder::Descending,
    )?
    else {
        return Err(invalid(
            "metadata reserve requires an exactly free interval",
        ));
    };
    let range = checked_range(tx, region, &found, &bytes)?;
    let range_end = range
        .offset
        .checked_add(range.length)
        .ok_or_else(|| corrupt("free range overflow"))?;
    if range.offset > start || range_end < end {
        return Err(invalid(
            "metadata reserve requires an exactly free interval",
        ));
    }
    remove(tx, &region.disk_id, range)?;
    if range.offset < start {
        insert(
            tx,
            region,
            Range {
                offset: range.offset,
                length: start - range.offset,
            },
        )?;
    }
    if end < range_end {
        insert(
            tx,
            region,
            Range {
                offset: end,
                length: range_end - end,
            },
        )?;
    }
    let mut usage: DataUsage = tx.require(usage_key(&region.disk_id)?)?;
    usage.capacity = usage
        .capacity
        .checked_sub(length)
        .ok_or_else(|| corrupt("reserve capacity underflow"))?;
    usage.free = usage
        .free
        .checked_sub(length)
        .ok_or_else(|| corrupt("reserve free capacity underflow"))?;
    tx.put(usage_key(&region.disk_id)?, &usage)
}

/// Reserve a metadata interval anywhere in the data region. The resulting
/// `DataRegion` carries it as an extra disjoint span, so a later reclaim can
/// hand back precisely this range.
pub(super) fn reserve_tail_interval(
    tx: &mut edit::Edit<'_>,
    region: &DataRegion,
    start: u64,
    length: u64,
) -> Result<DataRegion> {
    carve_interval(tx, region, start, length)?;
    let mut next = region.clone();
    next.carve_extent(start, length)?;
    tx.put(region_key(&region.disk_id)?, &next)?;
    Ok(next)
}

pub(super) fn add_region(tx: &mut edit::Edit<'_>, region: &DataRegion) -> Result<()> {
    let capacity = region.capacity()?;
    if tx
        .get::<DataRegion>(region_key(&region.disk_id)?)?
        .is_some()
    {
        return Err(invalid("region already exists"));
    }
    tx.put(region_key(&region.disk_id)?, region)?;
    tx.put(
        usage_key(&region.disk_id)?,
        &DataUsage {
            disk_id: region.disk_id.clone(),
            capacity,
            free: capacity,
        },
    )?;
    for (start, end) in region.spans() {
        insert(
            tx,
            region,
            Range {
                offset: start,
                length: end - start,
            },
        )?;
    }
    Ok(())
}
pub(super) fn remove_region(tx: &mut edit::Edit<'_>, region: &DataRegion) -> Result<()> {
    let capacity = region.capacity()?;
    let usage: DataUsage = tx.require(usage_key(&region.disk_id)?)?;
    if usage.capacity != capacity || usage.free != capacity {
        return Err(invalid(
            "member must be completely evacuated before removal",
        ));
    }
    for (start, end) in region.spans() {
        remove(
            tx,
            &region.disk_id,
            Range {
                offset: start,
                length: end - start,
            },
        )?;
    }
    tx.remove(region_key(&region.disk_id)?);
    tx.remove(usage_key(&region.disk_id)?);
    Ok(())
}

/// Extend the data region into a retired metadata reservation. The caller
/// must stage this edit in a disjoint tree and publish a new configuration
/// before any allocation in the extension can reach the data plane.
/// Transform physical capacity in a staged, disjoint metadata bank.
/// Every removed byte must be free in the predecessor. Only newly
/// admitted bytes are added to the free indexes.
pub(super) fn transition_region(
    tx: &mut edit::Edit<'_>,
    old: &DataRegion,
    new: &DataRegion,
) -> Result<()> {
    old.validate_geometry()?;
    new.validate_geometry()?;
    if old.disk_id != new.disk_id || old.start != new.start || old.block_size != new.block_size {
        return Err(invalid("invalid staged data geometry"));
    }
    if old.additional == new.additional && old.end > new.end {
        return shrink_tail(tx, old, new.end);
    }
    let mut removals = Vec::new();
    for (start, end) in old.spans() {
        let mut cursor = start;
        for (a, b) in new.spans().filter(|(a, b)| *a < end && start < *b) {
            let a = a.max(start);
            let b = b.min(end);
            if cursor < a {
                removals.push((cursor, a - cursor));
            }
            cursor = b;
        }
        if cursor < end {
            removals.push((cursor, end - cursor));
        }
    }
    let mut common = old.clone();
    for (start, length) in removals {
        common = reserve_tail_interval(tx, &common, start, length)?;
    }
    grow_region(tx, &common, new)
}

pub(super) fn grow_region(
    tx: &mut edit::Edit<'_>,
    old: &DataRegion,
    new: &DataRegion,
) -> Result<()> {
    old.validate_geometry()?;
    new.validate_geometry()?;
    if !new.contains_region(old) {
        return Err(invalid("invalid reclaimed metadata geometry"));
    }
    let old_capacity = old.capacity()?;
    let new_capacity = new.capacity()?;
    if old == new {
        return Ok(());
    }
    let mut usage: DataUsage = tx.require(usage_key(&old.disk_id)?)?;
    if usage.capacity != old_capacity || usage.free > old_capacity {
        return Err(corrupt("invalid pre-reclaim capacity"));
    }
    usage.capacity = new_capacity;
    tx.put(usage_key(&old.disk_id)?, &usage)?;
    tx.put(region_key(&old.disk_id)?, new)?;
    // Only the set difference is released. Merging an island with the
    // primary span must never free its already-owned data again.
    let mut added = 0u64;
    for (start, end) in new.spans() {
        let mut cursor = start;
        for (a, b) in old.spans().filter(|(a, b)| *a < end && start < *b) {
            if cursor < a {
                release(
                    tx,
                    new,
                    &PhysicalExtent {
                        disk_id: new.disk_id.clone(),
                        offset: cursor,
                        length: a - cursor,
                        generation: 0,
                        flags: 0,
                    },
                )?;
                added += a - cursor;
            }
            cursor = b;
        }
        if cursor < end {
            release(
                tx,
                new,
                &PhysicalExtent {
                    disk_id: new.disk_id.clone(),
                    offset: cursor,
                    length: end - cursor,
                    generation: 0,
                    flags: 0,
                },
            )?;
            added += end - cursor;
        }
    }
    if added != new_capacity - old_capacity {
        return Err(corrupt("reclaimed extent accounting mismatch"));
    }
    Ok(())
}
