//! Physical capacity geometry validation, online member growth, and deferred
//! metadata/data space reclamation for the unified `BlockTree` storage engine.
use super::*;

const PAGE: u64 = 4096;
const MAX_PHYSICAL_BYTES: u64 = 1 << 59;

fn genesis_end(sb: &RawSuperblock) -> Result<u64> {
    sb.backup_superblock_offset
        .checked_add(BACKUP_REGION_SIZE)
        .ok_or_else(|| bad("genesis capacity overflow"))
}

fn physical_end(epoch: &epochs::Epoch, sb: &RawSuperblock) -> Result<u64> {
    let base = genesis_end(sb)?;
    let end = epoch.grown_ends.get(&sb.disk_id).copied().unwrap_or(base);
    if end < base || end > MAX_PHYSICAL_BYTES || !end.is_multiple_of(PAGE) {
        return Err(bad("invalid certified physical capacity"));
    }
    Ok(end)
}

pub(super) fn validate_physical_capacity(
    epoch: &epochs::Epoch,
    backend: &dyn StorageBackend,
) -> Result<()> {
    for device in backend.list_devices()? {
        let sb = epoch
            .members
            .iter()
            .find(|sb| sb.disk_id == device.device_id)
            .ok_or_else(|| bad("unknown member in active backend"))?;
        if device.capacity < physical_end(epoch, sb)? {
            return Err(bad("certified member capacity is no longer available"));
        }
    }
    Ok(())
}

pub(super) fn admitted_capacity(epoch: &epochs::Epoch, sb: &RawSuperblock) -> Result<u64> {
    physical_end(epoch, sb)
}

pub(super) fn validate(epoch: &epochs::Epoch, _headers: &[RawSuperblock]) -> Result<()> {
    let headers = &epoch.members;
    if epoch
        .grown_ends
        .keys()
        .any(|id| !headers.iter().any(|sb| &sb.disk_id == id))
        || epoch.active.len() != headers.len()
        || epoch.regions.len() != headers.len()
    {
        return Err(bad("block-tree epoch geometry mismatch"));
    }
    for (sb, (arena, region)) in headers.iter().zip(epoch.active.iter().zip(&epoch.regions)) {
        if arena.disk_id != sb.disk_id
            || arena.offset != sb.metadata.offset
            || arena.length != sb.metadata.length
            || arena.length < crate::storage::raw::paged_metadata::block_tree::ROOT_RING_SIZE
        {
            return Err(bad("invalid block-tree root ring arena"));
        }
        let original_data_end = sb
            .data
            .offset
            .checked_add(sb.data.length)
            .ok_or_else(|| bad("data end overflow"))?;
        let original_end = genesis_end(sb)?;
        let admitted_end = physical_end(epoch, sb)?;
        let data_end = if admitted_end == original_end {
            original_data_end
        } else {
            admitted_end
        };
        region.validate_geometry()?;
        if region.disk_id != sb.disk_id
            || region.start != sb.data.offset
            || region.block_size != PAGE
            || region.spans().any(|(_, end)| end > data_end)
        {
            return Err(bad("invalid block-tree shared data region"));
        }
        let mut extents: Vec<RawRegion> = region
            .spans()
            .map(|(start, end)| RawRegion {
                offset: start,
                length: end - start,
            })
            .collect();
        extents.sort_by_key(|r| r.offset);
        let mut cursor = sb.data.offset;
        for extent in extents {
            if cursor == original_data_end && admitted_end > original_end {
                cursor = original_end;
            }
            let end = extent
                .offset
                .checked_add(extent.length)
                .ok_or_else(|| bad("block-tree region overflow"))?;
            if extent.offset != cursor
                || cursor < original_data_end && end > original_data_end
                || end > data_end
            {
                return Err(bad("block-tree physical partition mismatch"));
            }
            cursor = end;
        }
        if cursor != data_end {
            return Err(bad("unaccounted block-tree capacity"));
        }
    }
    Ok(())
}

impl ManagedPool {
    /// Reclaim all eligible retired data and metadata blocks after advancing
    /// the recovery-root barrier.
    pub fn reclaim_metadata(mut self) -> Result<Self> {
        self.reclaim_metadata_mounted()?;
        Ok(self)
    }

    pub fn reclaim_metadata_mounted(&mut self) -> Result<u64> {
        if self.available.len() != self.epoch.members.len() {
            return Err(bad("reclaim requires a complete pool"));
        }
        let mut total = self.fs.collect_all()? as u64;
        let horizon = self.fs.txid();
        self.fs.rotate()?;
        self.fs.sync()?;
        loop {
            let done = self.fs.collect_placements_with_meta_horizon(128, horizon)?;
            if done == 0 {
                break;
            }
            total = total.saturating_add(done as u64);
        }
        Ok(total)
    }

    /// Admit growth on already exclusively claimed members. Genesis headers
    /// remain unchanged; the newly available tail is added to each member's
    /// shared `DataRegion` under a certified joint epoch.
    pub fn grow_members(mut self) -> Result<Self> {
        self.grow_members_mounted()?;
        Ok(self)
    }

    pub fn grow_members_mounted(&mut self) -> Result<u64> {
        if self.available.len() != self.epoch.members.len()
            || self.fs.data_regions() != self.epoch.regions
        {
            return Err(bad("member growth requires complete stable pool"));
        }
        let backend = self.backend.refresh_claimed_capacities()?;
        let mut next = self.epoch.clone();
        let mut added = 0u64;
        let mut grow_pairs = Vec::new();
        for (sb, region) in next.members.iter().zip(next.regions.iter_mut()) {
            let old_end = physical_end(&self.epoch, sb)?;
            let new_end = backend.capacity(&sb.disk_id)? / PAGE * PAGE;
            if new_end < old_end || new_end > MAX_PHYSICAL_BYTES {
                return Err(bad("invalid physical capacity growth"));
            }
            if new_end > old_end {
                let old_region = region.clone();
                let grown = region.grow_extents(&[(old_end, new_end)])?;
                grown.validate_geometry()?;
                added = added
                    .checked_add(new_end - old_end)
                    .ok_or_else(|| bad("growth total overflow"))?;
                next.grown_ends.insert(sb.disk_id.clone(), new_end);
                *region = grown.clone();
                grow_pairs.push((old_region, grown));
            }
        }
        if added == 0 {
            return Ok(0);
        }
        next.number = next
            .number
            .checked_add(1)
            .ok_or_else(|| bad("growth epoch exhausted"))?;
        next.previous = self.epoch.members.clone();
        next.replacements.clear();
        next.source = Some(self.fs.metadata_identity());
        epochs::encode(&next, &self.headers)?;
        let union_io = self.io.select(&backend);
        let staged_root = self.fs.stage_block_tree_topology(
            &*union_io,
            next.number,
            &next.active,
            &[],
            &[],
            &grow_pairs,
        )?;
        epochs::publish(&*union_io, &self.headers, &next)?;
        self.fs.activate_block_tree_topology(
            union_io,
            next.number,
            next.root_arenas(),
            next.regions.clone(),
            staged_root,
            &self.layout,
        )?;
        self.backend = backend;
        self.epoch = next;
        self.refresh_vdev_layouts()?;
        Ok(added)
    }
}
