//! Append-only metadata segments. The logical address space and radix-map
//! geometry are fixed at genesis; only the backed prefix of logical pages
//! grows. Extensions do not move existing page numbers, roots, hashes or
//! allocator slots. Topology staging uses a separate virtual bank.
use super::*;
use crate::backend::{BackendCapabilities, BackendDeviceInfo, DeviceId};
use crate::storage::raw::paged_metadata::physical::AllocationMap;
use crate::types::DiskStatus;

const PAGE: u64 = 4096;
pub(super) const FLAG: u64 = REQUIRED_FEATURE_MANAGED_SEGMENTS;

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) struct SegmentLayout {
    pub disk_id: String,
    pub arena: Arena,
    pub map: RawRegion,
    pub max_pages: u64,
    pub segments: Vec<RawRegion>,
}
// Physical addresses remain below the virtual metadata namespace even
// after a device grows. Each virtual bank has independent map geometry.
const VIRTUAL_BASE: u64 = 1 << 62;
const BANK_STRIDE: u64 = 1 << 60;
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
fn address_pages(epoch: &epochs::Epoch, sb: &RawSuperblock) -> Result<u64> {
    SegmentLayout::address_capacity(sb)?
        .checked_add((physical_end(epoch, sb)? - genesis_end(sb)?) / PAGE)
        .ok_or_else(|| bad("member address capacity overflow"))
}
fn virtual_arena(disk: &str, bank: u8, pages: u64) -> Result<Arena> {
    let length = pages
        .checked_mul(PAGE)
        .and_then(|n| n.checked_add(AllocationMap::required_bytes(pages).ok()?))
        .filter(|n| *n <= BANK_STRIDE)
        .ok_or_else(|| bad("virtual arena capacity overflow"))?;
    if bank > 2 {
        return Err(bad("invalid virtual bank"));
    }
    Ok(Arena {
        disk_id: disk.into(),
        offset: VIRTUAL_BASE + u64::from(bank) * BANK_STRIDE,
        length,
    })
}

impl SegmentLayout {
    /// Provision the authenticated radix map for every page the member could
    /// physically back, not an arbitrary multiple of the starting segment.
    /// The reserved map is sparse on disk: formatting writes only live nodes.
    pub(super) fn provision(sb: &mut RawSuperblock) -> Result<()> {
        let pages = Self::address_capacity(sb)?;
        let map = AllocationMap::required_bytes(pages)?;
        let min_backed = sb.metadata.length.min(8 * 1024 * 1024);
        let required = map
            .checked_add(min_backed)
            .ok_or_else(|| bad("metadata reserve overflow"))?;
        if required > sb.metadata.length {
            let delta = required - sb.metadata.length;
            if sb.data.length <= delta + PAGE {
                return Err(bad("member too small for full-address allocator"));
            }
            sb.metadata.length = required;
            sb.allocator.offset = sb
                .allocator
                .offset
                .checked_add(delta)
                .ok_or_else(|| bad("allocator offset overflow"))?;
            sb.data.offset = sb
                .data
                .offset
                .checked_add(delta)
                .ok_or_else(|| bad("data offset overflow"))?;
            sb.data.length -= delta;
        }
        Ok(())
    }
    fn address_capacity(sb: &RawSuperblock) -> Result<u64> {
        sb.metadata
            .length
            .checked_add(sb.data.length)
            .map(|n| n / PAGE)
            .ok_or_else(|| bad("segment capacity overflow"))
    }
    pub(super) fn initial(sb: &RawSuperblock) -> Result<Self> {
        let max_pages = Self::address_capacity(sb)?;
        let map_len = AllocationMap::required_bytes(max_pages)?;
        let initial = sb
            .metadata
            .length
            .checked_sub(map_len)
            .filter(|n| *n >= 8 * PAGE)
            .ok_or_else(|| bad("initial metadata segment too small"))?;
        if genesis_end(sb)? > MAX_PHYSICAL_BYTES {
            return Err(bad("member exceeds physical address namespace"));
        }
        Ok(Self {
            disk_id: sb.disk_id.clone(),
            arena: virtual_arena(&sb.disk_id, 0, max_pages)?,
            map: RawRegion {
                offset: sb.metadata.offset + initial,
                length: map_len,
            },
            max_pages,
            segments: vec![RawRegion {
                offset: sb.metadata.offset,
                length: initial,
            }],
        })
    }
    pub(super) fn backed_bytes(&self) -> u64 {
        self.segments.iter().map(|s| s.length).sum()
    }
    fn bank(&self, base: &Self) -> Result<u8> {
        if self.disk_id != base.disk_id || self.arena.disk_id != base.disk_id {
            return Err(bad("invalid segmented virtual member"));
        }
        let offset = self
            .arena
            .offset
            .checked_sub(VIRTUAL_BASE)
            .ok_or_else(|| bad("invalid virtual bank"))?;
        if !offset.is_multiple_of(BANK_STRIDE) || offset / BANK_STRIDE > 2 {
            return Err(bad("invalid segmented virtual bank"));
        }
        let bank = (offset / BANK_STRIDE) as u8;
        if self.arena != virtual_arena(&self.disk_id, bank, self.max_pages)? {
            return Err(bad("invalid segmented arena geometry"));
        }
        Ok(bank)
    }

    fn validate(&self, base: &Self, max_pages: u64) -> Result<u8> {
        let bank = self.bank(base)?;
        if self.max_pages < base.max_pages
            || self.max_pages > max_pages
            || self.map.length != AllocationMap::required_bytes(self.max_pages)?
            || self.segments.is_empty()
            || bank == 0
                && (self.max_pages != base.max_pages
                    || self.map != base.map
                    || self.segments[0] != base.segments[0])
        {
            return Err(bad("invalid segment genesis geometry"));
        }
        let mut total = 0u64;
        for s in &self.segments {
            if s.length == 0
                || !s.length.is_multiple_of(PAGE)
                || !s.offset.is_multiple_of(PAGE)
                || s.offset.checked_add(s.length).is_none()
            {
                return Err(bad("invalid metadata segment geometry"));
            }
            total = total
                .checked_add(s.length)
                .ok_or_else(|| bad("segment size overflow"))?;
        }
        if total < 8 * PAGE
            || total > self.max_pages * PAGE
            || !self.map.offset.is_multiple_of(PAGE)
            || self.map.offset.checked_add(self.map.length).is_none()
        {
            return Err(bad("invalid segment capacity"));
        }
        Ok(bank)
    }

    fn reserve(region: &mut DataRegion, bytes: u64) -> Result<RawRegion> {
        // A small island at the physical end must not hide a usable
        // earlier span. The staged ledger still proves the chosen interval
        // is free before any metadata or vote is written.
        let start = region
            .spans()
            .filter_map(|(low, end)| {
                end.checked_sub(bytes)
                    .filter(|start| *start >= low && *start > region.start)
            })
            .last()
            .ok_or_else(|| bad("insufficient contiguous data span for metadata bank"))?;
        region.carve_extent(start, bytes)?;
        Ok(RawRegion {
            offset: start,
            length: bytes,
        })
    }

    fn extend_to(&mut self, region: &mut DataRegion, bytes: u64) -> Result<()> {
        if bytes > self.max_pages * PAGE || !bytes.is_multiple_of(PAGE) {
            return Err(bad("segment address capacity exhausted"));
        }
        if let Some(extra) = bytes.checked_sub(self.backed_bytes()).filter(|n| *n > 0) {
            self.segments.push(Self::reserve(region, extra)?);
        }
        Ok(())
    }

    fn staging_bank(
        base: &Self,
        bank: u8,
        pages: u64,
        region: &mut DataRegion,
        bytes: u64,
    ) -> Result<Self> {
        if bank == 0 || bytes < 8 * PAGE || bytes > pages * PAGE || !bytes.is_multiple_of(PAGE) {
            return Err(bad("invalid staging bank capacity"));
        }
        let arena = virtual_arena(&base.disk_id, bank, pages)?;
        let map = Self::reserve(region, AllocationMap::required_bytes(pages)?)?;
        let segment = Self::reserve(region, bytes)?;
        Ok(Self {
            disk_id: base.disk_id.clone(),
            arena,
            map,
            max_pages: pages,
            segments: vec![segment],
        })
    }

    /// Genesis metadata lives below the data region and remains reserved.
    /// All other inactive physical extents can return to the data ledger.
    fn release_inactive(&self, base: &Self, region: &mut DataRegion) -> Result<u64> {
        let genesis = self.bank(base)? == 0;
        let mut released = 0u64;
        for segment in self.segments.iter().skip(usize::from(genesis)) {
            region.reclaim_extent(segment.offset, segment.length)?;
            released = released
                .checked_add(segment.length)
                .ok_or_else(|| bad("reclaim overflow"))?;
        }
        if !genesis {
            region.reclaim_extent(self.map.offset, self.map.length)?;
            released = released
                .checked_add(self.map.length)
                .ok_or_else(|| bad("reclaim overflow"))?;
        }
        Ok(released)
    }
}

pub(super) fn provision_header(sb: &mut RawSuperblock) -> Result<()> {
    SegmentLayout::provision(sb)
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

pub(super) fn initial(headers: &[RawSuperblock]) -> Result<Vec<SegmentLayout>> {
    headers.iter().map(SegmentLayout::initial).collect()
}
pub(super) fn validate(epoch: &epochs::Epoch, _headers: &[RawSuperblock]) -> Result<()> {
    let headers = &epoch.members;
    if block_tree_enabled(headers) {
        return validate_block_tree(epoch);
    }
    if epoch
        .grown_ends
        .keys()
        .any(|id| !headers.iter().any(|sb| &sb.disk_id == id))
        || epoch.segments.len() != headers.len()
        || epoch.active.len() != headers.len()
        || epoch.regions.len() != headers.len()
        || epoch.spare_segments.len() > headers.len()
        || epoch
            .spare_segments
            .windows(2)
            .any(|w| w[0].disk_id >= w[1].disk_id)
        || epoch
            .spare_segments
            .iter()
            .any(|s| !headers.iter().any(|h| h.disk_id == s.disk_id))
    {
        return Err(bad("segmented membership geometry mismatch"));
    }
    for (id, reserves) in &epoch.vote_reserves {
        let current = headers.iter().find(|sb| &sb.disk_id == id);
        let sb = current
            .or_else(|| epoch.previous.iter().find(|sb| &sb.disk_id == id))
            .ok_or_else(|| bad("unknown configuration reservation member"))?;
        let limit = if current.is_some() {
            physical_end(epoch, sb)?
        } else {
            MAX_PHYSICAL_BYTES
        };
        let backup = genesis_end(sb)?;
        let mut extents = Vec::new();
        for r in reserves.iter().flatten() {
            let end = r
                .offset
                .checked_add(r.length)
                .ok_or_else(|| bad("configuration reservation overflow"))?;
            if r.length < 1024 * 1024
                || !r.length.is_multiple_of(PAGE)
                || !r.offset.is_multiple_of(PAGE)
                || r.offset < sb.data.offset
                || end > limit
                || r.offset < backup && end > sb.backup_superblock_offset
            {
                return Err(bad("invalid configuration reservation"));
            }
            extents.push((r.offset, end));
        }
        extents.sort_unstable();
        if extents.is_empty() || extents.windows(2).any(|w| w[0].1 > w[1].0) {
            return Err(bad("overlapping or empty configuration reservations"));
        }
    }
    for (((sb, layout), arena), region) in headers
        .iter()
        .zip(&epoch.segments)
        .zip(&epoch.active)
        .zip(&epoch.regions)
    {
        let base = SegmentLayout::initial(sb)?;
        let pages = address_pages(epoch, sb)?;
        let active_bank = layout.validate(&base, pages)?;
        if &layout.arena != arena || layout.max_pages != pages {
            return Err(bad("segmented logical arena changed"));
        }
        let spare = epoch
            .spare_segments
            .iter()
            .find(|s| s.disk_id == sb.disk_id);
        if let Some(spare) = spare {
            if spare.validate(&base, pages)? == active_bank {
                return Err(bad("duplicate segmented bank"));
            }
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
        // A staged EC reclaim may return the genesis metadata area to data,
        // lowering the data region start from `sb.data.offset` to
        // `sb.metadata.offset`. The physical partition check below proves that
        // the old bank is really gone; do not accept any other start.
        let reclaimed_genesis = region.start == sb.metadata.offset;
        if region.disk_id != sb.disk_id
            || (region.start != sb.data.offset && !reclaimed_genesis)
            || region.block_size != PAGE
            || region.spans().any(|(_, end)| end > data_end)
        {
            return Err(bad("invalid segment/data boundary"));
        }
        // Validate the physical partition independently of logical segment
        // order: both banks, their maps and all data spans must account for
        // every usable byte exactly once. The fixed intervening allocator
        // and catalog area is never eligible for either allocation domain.
        let metadata_end = sb
            .metadata
            .offset
            .checked_add(sb.metadata.length)
            .ok_or_else(|| bad("metadata end overflow"))?;
        let mut extents = Vec::new();
        for bank in std::iter::once(layout).chain(spare) {
            extents.extend(bank.segments.iter().copied());
            extents.push(bank.map);
        }
        if active_bank != 0
            && spare.is_none_or(|other| other.arena.offset != base.arena.offset)
            && !reclaimed_genesis
        {
            extents.extend(base.segments.iter().copied());
            extents.push(base.map);
        }
        if let Some(reserves) = epoch.vote_reserves.get(&sb.disk_id) {
            extents.extend(reserves.iter().flatten().copied());
        }
        extents.extend(region.spans().map(|(start, end)| RawRegion {
            offset: start,
            length: end - start,
        }));
        extents.sort_by_key(|r| r.offset);
        let mut cursor = sb.metadata.offset;
        for extent in extents {
            if cursor == metadata_end {
                cursor = sb.data.offset;
            }
            if cursor == original_data_end && admitted_end > original_end {
                cursor = original_end;
            }
            let end = extent
                .offset
                .checked_add(extent.length)
                .ok_or_else(|| bad("segment overflow"))?;
            if extent.offset != cursor
                || cursor < metadata_end && end > metadata_end
                || cursor < original_data_end && end > original_data_end
                || end > data_end
            {
                return Err(bad("segmented physical partition mismatch"));
            }
            cursor = end;
        }
        if cursor != data_end {
            return Err(bad("unaccounted metadata reserve"));
        }
    }
    Ok(())
}

fn validate_block_tree(epoch: &epochs::Epoch) -> Result<()> {
    let headers = &epoch.members;
    if epoch
        .grown_ends
        .keys()
        .any(|id| !headers.iter().any(|sb| &sb.disk_id == id))
        || !epoch.segments.is_empty()
        || !epoch.spare_segments.is_empty()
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
        if let Some(reserves) = epoch.vote_reserves.get(&sb.disk_id) {
            extents.extend(reserves.iter().flatten().copied());
        }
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

/// Stage a new membership in disjoint virtual and physical banks. Keep
/// the predecessor bank reserved for the next configuration transition.
/// Foreground extensions never copy the active graph.
pub(super) fn plan_stage(
    old: &epochs::Epoch,
    next: &mut epochs::Epoch,
    bytes: Option<u64>,
) -> Result<()> {
    let minimum = bytes.unwrap_or(0).max(
        old.segments
            .iter()
            .map(SegmentLayout::backed_bytes)
            .max()
            .unwrap_or(0),
    );
    plan_stage_minimum(old, next, minimum)
}
pub(super) fn plan_stage_minimum(
    old: &epochs::Epoch,
    next: &mut epochs::Epoch,
    minimum: u64,
) -> Result<()> {
    if minimum < 8 * PAGE || !minimum.is_multiple_of(PAGE) {
        return Err(bad("invalid segmented staging size"));
    }
    next.segments.clear();
    next.spare_segments.clear();
    next.active.clear();
    next.regions.clear();
    for sb in &next.members {
        let base = SegmentLayout::initial(sb)?;
        let mut region = old
            .regions
            .iter()
            .find(|r| r.disk_id == sb.disk_id)
            .cloned()
            .unwrap_or(DataRegion {
                disk_id: sb.disk_id.clone(),
                start: sb.data.offset,
                end: sb.data.offset + sb.data.length,
                block_size: PAGE,
                additional: Vec::new(),
            });
        let old_end = physical_end(old, sb)?;
        let new_end = physical_end(next, sb)?;
        let pages = address_pages(next, sb)?;
        if new_end < old_end {
            return Err(bad("cannot shrink certified member"));
        }
        if new_end > old_end {
            region.reclaim_extent(old_end, new_end - old_end)?;
        }
        // A staged EC reclaim may have returned the genesis metadata bank to
        // data space. In that case `base` is no longer a reserved metadata
        // bank and must not be reused as an active bank without carving it
        // back out of the data region.
        let genesis_reclaimed = region.start < sb.data.offset;
        let mut target = if let Some(active) = old.segments.iter().find(|s| s.disk_id == sb.disk_id)
        {
            next.spare_segments.push(active.clone());
            let active_bank = active.bank(&base)?;
            let spare = old.spare_segments.iter().find(|s| s.disk_id == sb.disk_id);
            let spare_is_genesis = spare.is_some_and(|spare| matches!(spare.bank(&base), Ok(0)));
            if let Some(spare) = spare
                .filter(|s| s.max_pages == pages)
                .filter(|_| !(genesis_reclaimed && spare_is_genesis))
            {
                spare.clone()
            } else {
                if let Some(spare) = spare.filter(|_| !(genesis_reclaimed && spare_is_genesis)) {
                    spare.release_inactive(&base, &mut region)?;
                }
                if active_bank != 0 && pages == base.max_pages && !genesis_reclaimed {
                    base
                } else {
                    let bank = if active_bank == 1 { 2 } else { 1 };
                    SegmentLayout::staging_bank(&base, bank, pages, &mut region, minimum)?
                }
            }
        } else {
            base
        };
        target.extend_to(&mut region, minimum)?;
        next.active.push(target.arena.clone());
        next.segments.push(target);
        next.regions.push(region);
    }
    plan_vote_storage(next, 0)
}

/// Reserve the inactive parity's external descriptor when its canonical
/// encoding outgrows the inline slot. Only staged geometry may allocate
/// or replace the descriptor extent. The active parity stays untouched.
pub(super) fn plan_vote_storage(next: &mut epochs::Epoch, requested: u64) -> Result<()> {
    let ids = next
        .members
        .iter()
        .chain(&next.previous)
        .map(|sb| sb.disk_id.clone())
        .collect::<BTreeSet<_>>();
    next.vote_reserves.retain(|id, _| ids.contains(id));
    let slot = (next.number % 2) as usize;
    loop {
        let needed = epochs::encoded_len(next)?.max(requested);
        if epochs::can_store(next, needed)
            && next
                .members
                .iter()
                .all(|sb| epochs::slot_capacity(next, &sb.disk_id, slot) >= needed)
        {
            return Ok(());
        }
        let capacity = needed
            .checked_mul(2)
            .and_then(|n| n.checked_add(PAGE - 1))
            .map(|n| n / PAGE * PAGE)
            .ok_or_else(|| bad("configuration reserve overflow"))?;
        let mut changed = false;
        for region in &mut next.regions {
            let old = next
                .vote_reserves
                .get(&region.disk_id)
                .and_then(|r| r[slot]);
            if old.map_or(1024 * 1024, |r| r.length) >= needed {
                continue;
            }
            if let Some(old) = old {
                region.reclaim_extent(old.offset, old.length)?;
            }
            let reserve = SegmentLayout::reserve(region, capacity)?;
            next.vote_reserves
                .entry(region.disk_id.clone())
                .or_default()[slot] = Some(reserve);
            changed = true;
        }
        if !changed {
            return Err(bad(
                "reserve configuration capacity on all current members before removing a voter",
            ));
        }
    }
}

struct Backend {
    inner: Arc<dyn StorageBackend>,
    layouts: BTreeMap<String, Vec<SegmentLayout>>,
}
impl Backend {
    // Translate only the virtual metadata range; ordinary data/header I/O
    // retains its exact physical offset. Split at segment boundaries.
    fn ranges(&self, id: &DeviceId, offset: u64, length: u64) -> Result<Vec<(u64, u64)>> {
        let layouts = self
            .layouts
            .get(id)
            .ok_or_else(|| bad("unknown segmented member"))?;
        let end = offset
            .checked_add(length)
            .ok_or_else(|| bad("I/O overflow"))?;
        let Some(l) = layouts
            .iter()
            .find(|l| offset >= l.arena.offset && end <= l.arena.offset + l.arena.length)
        else {
            // Never classify a partial virtual access as physical I/O.
            // Check virtual mappings first even when a device was enlarged.
            if layouts
                .iter()
                .any(|l| offset < l.arena.offset + l.arena.length && end > l.arena.offset)
                || end > self.inner.capacity(id)?
            {
                return Err(bad("I/O outside segmented address space"));
            }
            return Ok(vec![(offset, length)]);
        };
        let mut logical = offset - l.arena.offset;
        let mut remain = length;
        let mut result = Vec::new();
        let limit = l.max_pages * PAGE;
        for s in &l.segments {
            if logical >= limit {
                break;
            }
            if logical >= s.length {
                logical -= s.length;
                continue;
            }
            let n = remain.min(s.length - logical);
            result.push((s.offset + logical, n));
            remain -= n;
            logical = 0;
            if remain == 0 {
                return Ok(result);
            }
        }
        // The map is not adjacent to the backed prefix unless every
        // virtual page is backed. Reject the unbacked gap before I/O.
        let map_start = l.arena.offset + limit;
        let at = end - remain;
        if at < map_start {
            return Err(bad("unbacked metadata page"));
        }
        result.push((l.map.offset + at - map_start, remain));
        Ok(result)
    }
}
impl StorageBackend for Backend {
    fn backend_kind(&self) -> BackendKind {
        self.inner.backend_kind()
    }
    fn list_devices(&self) -> Result<Vec<BackendDeviceInfo>> {
        self.inner.list_devices()
    }
    fn read_at(&self, id: &DeviceId, offset: u64, buf: &mut [u8]) -> Result<()> {
        let mut done = 0;
        for (at, n) in self.ranges(id, offset, buf.len() as u64)? {
            let n = n as usize;
            self.inner.read_at(id, at, &mut buf[done..done + n])?;
            done += n;
        }
        Ok(())
    }
    fn write_at(&self, id: &DeviceId, offset: u64, bytes: &[u8]) -> Result<()> {
        let mut done = 0;
        for (at, n) in self.ranges(id, offset, bytes.len() as u64)? {
            let n = n as usize;
            self.inner.write_at(id, at, &bytes[done..done + n])?;
            done += n;
        }
        Ok(())
    }
    fn write_batch(&self, id: &DeviceId, writes: &[(u64, &[u8])]) -> Result<()> {
        let mut mapped = Vec::new();
        for (offset, bytes) in writes {
            let mut done = 0;
            for (at, n) in self.ranges(id, *offset, bytes.len() as u64)? {
                let n = n as usize;
                mapped.push((at, &bytes[done..done + n]));
                done += n;
            }
        }
        self.inner.write_batch(id, &mapped)
    }
    fn write_shard_batch(&self, id: &DeviceId, writes: &[(u64, &[u8])]) -> Result<()> {
        self.inner.write_shard_batch(id, writes)
    }
    fn read_shard_at(&self, id: &DeviceId, offset: u64, buf: &mut [u8]) -> Result<()> {
        self.inner.read_shard_at(id, offset, buf)
    }
    fn flush_device(&self, id: &DeviceId) -> Result<()> {
        self.inner.flush_device(id)
    }
    fn flush_all(&self) -> Result<()> {
        self.inner.flush_all()
    }
    fn capacity(&self, id: &DeviceId) -> Result<u64> {
        let physical = self.inner.capacity(id)?;
        Ok(self
            .layouts
            .get(id)
            .into_iter()
            .flatten()
            .map(|l| l.arena.offset + l.arena.length)
            .max()
            .unwrap_or(physical))
    }
    fn device_status(&self, id: &DeviceId) -> Result<DiskStatus> {
        self.inner.device_status(id)
    }
    fn capabilities(&self) -> BackendCapabilities {
        self.inner.capabilities()
    }
    fn metadata_page_limit(&self, id: &DeviceId, allocator_offset: u64) -> Option<u64> {
        self.layouts
            .get(id)?
            .iter()
            .find(|l| l.arena.offset + l.max_pages * PAGE == allocator_offset)
            .map(|l| l.backed_bytes() / PAGE)
    }
    fn drop_cache(&self, id: &DeviceId, offset: u64, length: u64) -> Result<()> {
        for (at, n) in self.ranges(id, offset, length)? {
            self.inner.drop_cache(id, at, n)?;
        }
        Ok(())
    }
}
pub(super) fn wrap(
    inner: Arc<dyn StorageBackend>,
    layouts: &[SegmentLayout],
) -> Arc<dyn StorageBackend> {
    if layouts.is_empty() {
        return inner;
    }
    let mut by_member = BTreeMap::<String, Vec<SegmentLayout>>::new();
    for layout in layouts {
        by_member
            .entry(layout.disk_id.clone())
            .or_default()
            .push(layout.clone());
    }
    Arc::new(Backend {
        inner,
        layouts: by_member,
    })
}

impl ManagedPool {
    pub fn metadata_segment_counts(&self) -> Vec<usize> {
        self.epoch
            .segments
            .iter()
            .map(|layout| layout.segments.len())
            .collect()
    }

    pub fn metadata_backed_bytes(&self) -> Vec<u64> {
        self.epoch
            .segments
            .iter()
            .map(SegmentLayout::backed_bytes)
            .collect()
    }
    pub fn metadata_address_bytes(&self) -> Vec<u64> {
        self.epoch
            .segments
            .iter()
            .map(|l| l.max_pages * PAGE)
            .collect()
    }
    /// Grow before foreground metadata transactions run out of COW reserve.
    /// A missing or fragmented data tail is not itself a fencing condition.
    /// An ambiguous reserve/publication failure still fences the handle.
    pub fn ensure_metadata_headroom(&mut self, pages: u64) -> Result<bool> {
        // A deferred group is admitted against the current geometry. Its
        // publication must finish before reclamation or segment expansion.
        if self.fs.has_pending_metadata() {
            return Ok(false);
        }
        if self.uses_block_tree() {
            // Shared block allocation draws metadata blocks dynamically from
            // the pool's unified DataRegion free space; no arena growth needed.
            return Ok(false);
        }
        if self.uses_ec_metadata() {
            if self.available.len() != self.epoch.members.len() {
                return Ok(false);
            }
            if self.fs.data_regions() != self.epoch.regions {
                return Err(bad("invalid pending EC metadata transition"));
            }
            let Some(free) = self.fs.minimum_growth_free_pages()? else {
                return Ok(false);
            };
            if free >= pages {
                return Ok(false);
            }
            let block_size = self.fs.block_size();
            let wanted = pages
                .saturating_sub(free)
                .saturating_mul(PAGE)
                .max(2 * 1024 * 1024)
                .div_ceil(block_size)
                .saturating_mul(block_size);
            self.extend_metadata_mounted(wanted)?;
            return Ok(true);
        }
        if self.available.len() != self.epoch.members.len() {
            return Ok(false);
        }
        let actual = self.fs.data_regions();
        if actual != self.epoch.regions {
            let intervals = self
                .fs
                .pending_segment_intervals(&self.epoch.regions)?
                .ok_or_else(|| bad("invalid pending metadata extension"))?;
            let bytes = intervals
                .first()
                .map(|(_, _, n)| *n)
                .filter(|n| *n > 0 && intervals.iter().all(|(_, _, length)| length == n))
                .ok_or_else(|| bad("inconsistent pending metadata extension"))?;
            self.extend_metadata_mounted(bytes)?;
            return Ok(true);
        }
        let Some(free) = self.fs.minimum_growth_free_pages()? else {
            return Ok(false);
        };
        if free >= pages {
            return Ok(false);
        }
        // Reclaim eligible retired roots before spending more data space on
        // metadata segments. Waiting until all data capacity has been taken
        // leaves too little staging space even for reclamation transactions.
        if !self.fs.has_pending_metadata() {
            for _ in 0..4 {
                match self.fs.maintenance_step() {
                    Ok(0) | Err(ArgosError::DiskFull { .. }) => break,
                    Ok(_) => {}
                    Err(error) => return Err(error),
                }
                if self
                    .fs
                    .minimum_growth_free_pages()?
                    .is_some_and(|n| n >= pages)
                {
                    return Ok(false);
                }
            }
        }
        let max_append = self
            .epoch
            .segments
            .iter()
            .map(|l| l.max_pages * PAGE - l.backed_bytes())
            .min()
            .unwrap_or(0)
            .min(self.fs.minimum_free_data_tail()?);
        let wanted = self
            .epoch
            .segments
            .iter()
            .map(SegmentLayout::backed_bytes)
            .min()
            .unwrap_or(0)
            .max(pages.saturating_mul(PAGE))
            .max(2 * 1024 * 1024);
        let bytes = wanted.min(max_append) / PAGE * PAGE;
        if bytes == 0 {
            return Ok(false);
        }
        self.extend_metadata_mounted(bytes)?;
        Ok(true)
    }

    /// Release unreferenced logical suffixes and inactive-bank reservations,
    /// including physical intervals interleaved with retained metadata.
    pub fn reclaim_metadata(mut self) -> Result<Self> {
        self.reclaim_metadata_mounted()?;
        Ok(self)
    }
    pub fn reclaim_metadata_mounted(&mut self) -> Result<u64> {
        if self.uses_block_tree() {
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
            return Ok(total);
        }
        if self.uses_ec_metadata() {
            return self.reclaim_ec_metadata_mounted();
        }
        if self.available.len() != self.epoch.members.len()
            || self.fs.data_regions() != self.epoch.regions
        {
            return Err(bad(
                "reclaim requires a complete pool without a pending transition",
            ));
        }
        // Refresh the retained root pair before deciding what can be freed.
        self.fs.rotate()?;
        self.fs.sync()?;
        let highest = self.fs.highest_referenced_pages()?;
        let mut next = self.epoch.clone();
        let mut released = 0u64;
        let mut drop_spares = BTreeSet::new();
        for (layout, region) in next.segments.iter_mut().zip(&mut next.regions) {
            let used = (highest[&layout.disk_id] + 1) * PAGE;
            let sb = next
                .members
                .iter()
                .find(|sb| sb.disk_id == layout.disk_id)
                .ok_or_else(|| bad("missing member header"))?;
            let base = SegmentLayout::initial(sb)?;
            // Only a logical suffix of the active bank can be removed: the
            // remaining virtual-to-physical translation must be identical.
            // Its physical position no longer needs to border the data tail.
            while layout.segments.len() > 1 {
                let last = *layout.segments.last().unwrap();
                if layout.backed_bytes() - last.length < used.saturating_add(512 * PAGE) {
                    break;
                }
                layout.segments.pop();
                region.reclaim_extent(last.offset, last.length)?;
                released = released
                    .checked_add(last.length)
                    .ok_or_else(|| bad("reclaim total overflow"))?;
            }
            if let Some(other) = next
                .spare_segments
                .iter_mut()
                .find(|s| s.disk_id == layout.disk_id)
            {
                released = released
                    .checked_add(other.release_inactive(&base, region)?)
                    .ok_or_else(|| bad("reclaim total overflow"))?;
                // Preserve the genesis descriptor as a reusable small bank.
                // Its reserved bytes are never admitted to the data ledger.
                if other.bank(&base)? == 0 {
                    *other = base;
                } else {
                    drop_spares.insert(layout.disk_id.clone());
                }
            }
        }
        next.spare_segments
            .retain(|s| !drop_spares.contains(&s.disk_id));
        // Every released extent was explicitly removed from a metadata
        // mapping and added to the data geometry above. Existing data spans
        // are not unclaimed metadata; a no-op must not publish an identical
        // reclaim intent. Partition validation rejects real holes.
        if released == 0 {
            return Ok(0);
        }
        next.number = next
            .number
            .checked_add(1)
            .ok_or_else(|| bad("reclaim epoch exhausted"))?;
        next.previous = next.members.clone();
        next.vote_reserves
            .retain(|id, _| next.members.iter().any(|sb| &sb.disk_id == id));
        next.replacements.clear();
        next.source = Some((u64::MAX, [u8::MAX; 32]));
        let needed = epochs::encoded_len(&next)?;
        if !epochs::can_store(&next, needed) {
            self.reserve_configuration_mounted(needed)?;
            return self.reclaim_metadata_mounted();
        }
        epochs::encode(&next, &self.headers)?;
        // Intent is persisted under the old geometry, then prove that
        // the intent transaction itself did not allocate a released page.
        self.fs
            .prepare_segment_reclaim(next.number, &next.regions)?;
        let highest = self.fs.highest_referenced_pages()?;
        if next
            .segments
            .iter()
            .any(|l| (highest[&l.disk_id] + 1) * PAGE > l.backed_bytes())
        {
            return Ok(0);
        }
        next.source = Some(self.fs.metadata_identity());
        let result = (|| {
            epochs::publish(&*self.io.select(&self.backend), &self.headers, &next)?;
            self.fs
                .replace_claimed_backend(wrap(self.io.select(&self.backend), &next.segments));
            self.fs
                .complete_segment_reclaim(next.number, &next.regions)?;
            self.epoch = next;
            Ok(released)
        })();
        if result.is_err() {
            self.fs.fence_configuration();
        }
        result
    }

    /// Release previous EC shard banks after a staged re-encode. The spare
    /// bank may be the genesis bank or a bank carved from the data tail; both
    /// are returned to data space by growing the region, including downward
    /// over the genesis metadata area.
    pub fn reclaim_ec_metadata_mounted(&mut self) -> Result<u64> {
        if self.available.len() != self.epoch.members.len()
            || self.fs.data_regions() != self.epoch.regions
        {
            return Err(bad(
                "reclaim requires a complete pool without a pending transition",
            ));
        }
        self.fs.sync()?;
        let mut next = self.epoch.clone();
        let mut released = 0u64;
        let mut regions = Vec::with_capacity(next.regions.len());
        for (layout, region) in next.segments.iter().zip(&next.regions) {
            let mut extents = Vec::new();
            for spare in next
                .spare_segments
                .iter()
                .filter(|spare| spare.disk_id == layout.disk_id)
            {
                for segment in &spare.segments {
                    if segment.length != 0 {
                        extents.push((segment.offset, segment.offset + segment.length));
                    }
                }
                if spare.map.length != 0 {
                    extents.push((spare.map.offset, spare.map.offset + spare.map.length));
                }
            }
            if extents.is_empty() {
                regions.push(region.clone());
                continue;
            }
            let grown = region.grow_extents(&extents)?;
            released = released
                .checked_add(
                    grown
                        .capacity()?
                        .checked_sub(region.capacity()?)
                        .ok_or_else(|| bad("reclaimed region shrank"))?,
                )
                .ok_or_else(|| bad("reclaim total overflow"))?;
            regions.push(grown);
        }
        if released == 0 {
            return Ok(0);
        }
        next.regions = regions;
        next.spare_segments.clear();
        next.number = next
            .number
            .checked_add(1)
            .ok_or_else(|| bad("reclaim epoch exhausted"))?;
        next.previous = next.members.clone();
        next.vote_reserves
            .retain(|id, _| next.members.iter().any(|sb| &sb.disk_id == id));
        next.replacements.clear();
        next.source = Some((u64::MAX, [u8::MAX; 32]));
        let needed = epochs::encoded_len(&next)?;
        if !epochs::can_store(&next, needed) {
            self.reserve_configuration_mounted(needed)?;
            return self.reclaim_ec_metadata_mounted();
        }
        epochs::encode(&next, &self.headers)?;
        self.fs
            .prepare_segment_reclaim(next.number, &next.regions)?;
        next.source = Some(self.fs.metadata_identity());
        let result = (|| {
            epochs::publish(&*self.io.select(&self.backend), &self.headers, &next)?;
            self.fs
                .complete_segment_reclaim(next.number, &next.regions)?;
            self.epoch = next;
            Ok(released)
        })();
        if result.is_err() {
            self.fs.fence_configuration();
        }
        result
    }

    /// Pre-reserve both configuration parity payloads. The space is taken
    /// from the certified data ledger using a disjoint staged metadata bank.
    /// This is also used automatically when a foreground extension needs
    /// a descriptor larger than its current reserved payload.
    pub fn reserve_configuration(mut self, bytes: u64) -> Result<Self> {
        self.reserve_configuration_mounted(bytes)?;
        Ok(self)
    }
    pub fn reserve_configuration_mounted(&mut self, bytes: u64) -> Result<()> {
        if self.uses_ec_metadata() {
            if bytes == 0 || !bytes.is_multiple_of(PAGE) {
                return Err(bad(
                    "EC configuration reserve must be a positive 4 KiB multiple",
                ));
            }
            if self.available.len() != self.epoch.members.len()
                || self.fs.data_regions() != self.epoch.regions
            {
                return Err(bad(
                    "configuration reservation requires complete stable pool",
                ));
            }
            for _ in 0..4 {
                if self.epoch.members.iter().all(|sb| {
                    (0..2)
                        .all(|slot| epochs::slot_capacity(&self.epoch, &sb.disk_id, slot) >= bytes)
                }) {
                    return Ok(());
                }
                self.reconfigure_ec_inner(
                    &[],
                    &[],
                    self.epoch.k,
                    self.epoch.m,
                    None,
                    true,
                    Some(bytes),
                )?;
            }
            if self.epoch.members.iter().all(|sb| {
                (0..2).all(|slot| epochs::slot_capacity(&self.epoch, &sb.disk_id, slot) >= bytes)
            }) {
                // The reservation is already certified; reclaiming the older
                // staging bank is best-effort housekeeping.
                let _ = self.reclaim_ec_metadata_mounted();
                return Ok(());
            }
            return Err(bad("configuration payload reservation did not converge"));
        }
        if self.available.len() != self.epoch.members.len()
            || self.fs.data_regions() != self.epoch.regions
        {
            return Err(bad(
                "configuration reservation requires complete stable pool",
            ));
        }
        for _ in 0..2 {
            if self.epoch.members.iter().all(|sb| {
                (0..2).all(|slot| epochs::slot_capacity(&self.epoch, &sb.disk_id, slot) >= bytes)
            }) {
                return Ok(());
            }
            let mut next = self.epoch.clone();
            next.number = next
                .number
                .checked_add(1)
                .ok_or_else(|| bad("configuration epoch exhausted"))?;
            next.previous = self.epoch.members.clone();
            next.replacements.clear();
            next.source = Some(self.fs.metadata_identity());
            plan_stage(&self.epoch, &mut next, None)?;
            plan_vote_storage(&mut next, bytes)?;
            epochs::encode(&next, &self.headers)?;
            let result = (|| {
                let io = self.io.select(&self.backend);
                let mut mappings = self.epoch.segments.clone();
                mappings.extend(next.segments.iter().cloned());
                let mut staged = self.fs.stage_configuration(
                    next.active.clone(),
                    &next.regions,
                    Some(wrap(io.clone(), &mappings)),
                )?;
                epochs::publish(&*io, &self.headers, &next)?;
                staged.replace_claimed_backend(wrap(io, &next.segments));
                self.fs = staged;
                self.epoch = next;
                Ok(())
            })();
            if let Err(err) = result {
                self.fs.fence_configuration();
                return Err(err);
            }
        }
        if self.epoch.members.iter().all(|sb| {
            (0..2).all(|slot| epochs::slot_capacity(&self.epoch, &sb.disk_id, slot) >= bytes)
        }) {
            Ok(())
        } else {
            Err(bad("configuration payload reservation did not converge"))
        }
    }

    /// Admit growth on already exclusively claimed members. The old
    /// header identities, backup region, payload offsets and active
    /// metadata bank remain unchanged until a joint quorum certifies the
    /// staged root and its enlarged allocator geometry.
    fn grow_members_block_tree(&mut self) -> Result<u64> {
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
            next.active.clone(),
            next.regions.clone(),
            staged_root,
            &self.layout,
        )?;
        self.backend = backend;
        self.epoch = next;
        Ok(added)
    }

    pub fn grow_members(mut self) -> Result<Self> {
        self.grow_members_mounted()?;
        Ok(self)
    }
    pub fn grow_members_mounted(&mut self) -> Result<u64> {
        if self.uses_block_tree() {
            return self.grow_members_block_tree();
        }
        if self.uses_ec_metadata() {
            return self.grow_members_ec();
        }
        if self.available.len() != self.epoch.members.len()
            || self.fs.data_regions() != self.epoch.regions
        {
            return Err(bad("member growth requires complete stable pool"));
        }
        let backend = self.backend.refresh_claimed_capacities()?;
        let mut next = self.epoch.clone();
        let mut added = 0u64;
        for sb in &next.members {
            let old = physical_end(&self.epoch, sb)?;
            let new = backend.capacity(&sb.disk_id)? / PAGE * PAGE;
            if new < old || new > MAX_PHYSICAL_BYTES {
                return Err(bad("invalid physical capacity growth"));
            }
            if new > old {
                added = added
                    .checked_add(new - old)
                    .ok_or_else(|| bad("growth total overflow"))?;
                next.grown_ends.insert(sb.disk_id.clone(), new);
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
        plan_stage(&self.epoch, &mut next, None)?;
        epochs::encode(&next, &self.headers)?;
        let result = (|| {
            let union_io = self.io.select(&backend);
            let mut mappings = self.epoch.segments.clone();
            mappings.extend(next.segments.iter().cloned());
            let mut staged = self.fs.stage_configuration(
                next.active.clone(),
                &next.regions,
                Some(wrap(union_io.clone(), &mappings)),
            )?;
            epochs::publish(&*union_io, &self.headers, &next)?;
            staged.replace_claimed_backend(wrap(union_io, &next.segments));
            self.fs = staged;
            self.backend = backend;
            self.epoch = next;
            Ok(added)
        })();
        if result.is_err() {
            self.fs.fence_configuration();
        }
        result
    }

    /// EC member growth: admit the larger device capacity, stage a fresh
    /// shard bank, and let the old bank return to data after publication.
    fn grow_members_ec(&mut self) -> Result<u64> {
        if self.available.len() != self.epoch.members.len()
            || self.fs.data_regions() != self.epoch.regions
        {
            return Err(bad("member growth requires complete stable pool"));
        }
        self.fs.sync()?;
        let backend = self.backend.refresh_claimed_capacities()?;
        let mut next = self.epoch.clone();
        let mut added = 0u64;
        for sb in &next.members {
            let old = physical_end(&self.epoch, sb)?;
            let new = backend.capacity(&sb.disk_id)? / PAGE * PAGE;
            if new < old || new > MAX_PHYSICAL_BYTES {
                return Err(bad("invalid physical capacity growth"));
            }
            if new > old {
                added = added
                    .checked_add(new - old)
                    .ok_or_else(|| bad("growth total overflow"))?;
                next.grown_ends.insert(sb.disk_id.clone(), new);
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
        let block_size = self.fs.block_size();
        let old_logical = super::ec_metadata::EcMetadataBackend::logical_len_for(
            &self.epoch,
            self.epoch.k as usize,
            block_size,
        )?;
        let minimum = super::ec_metadata::EcMetadataBackend::span_bytes_for_logical(
            self.epoch.k as usize,
            block_size,
            old_logical,
        )
        .max(8 * PAGE)
        .div_ceil(PAGE)
            * PAGE;
        let required = super::ec_metadata::EcMetadataBackend::span_bytes_for_logical(
            self.epoch.k as usize,
            block_size,
            old_logical,
        );
        let min_map = next.members.iter().try_fold(u64::MAX, |minimum, sb| {
            Ok::<_, ArgosError>(minimum.min(SegmentLayout::initial(sb)?.map.length))
        })?;
        let raw_minimum = required
            .saturating_sub(min_map)
            .max(8 * PAGE)
            .div_ceil(PAGE)
            * PAGE;
        let mut raw_copy = false;
        let mut candidate = next.clone();
        plan_stage_minimum(&self.epoch, &mut candidate, raw_minimum)?;
        if super::ec_metadata::EcMetadataBackend::logical_len_for(
            &candidate,
            self.epoch.k as usize,
            block_size,
        )? == old_logical
        {
            next = candidate;
            raw_copy = true;
        } else {
            plan_stage_minimum(&self.epoch, &mut next, minimum)?;
        }
        epochs::encode(&next, &self.headers)?;
        let result = (|| {
            let io = self.io.select(&backend);
            let next_ids = next
                .members
                .iter()
                .map(|sb| sb.disk_id.clone())
                .collect::<BTreeSet<_>>();
            let target = Arc::new(super::ec_metadata::EcMetadataBackend::open(
                io.clone(),
                &next,
                &next_ids,
            )?);
            target.clear_headers()?;
            let arena = target.arena();
            let staged = if raw_copy {
                let old_ids = self
                    .epoch
                    .members
                    .iter()
                    .map(|sb| sb.disk_id.clone())
                    .collect::<BTreeSet<_>>();
                let source = super::ec_metadata::EcMetadataBackend::open(
                    self.io.select(&backend),
                    &self.epoch,
                    &old_ids,
                )?;
                source.copy_blocks_to(&target)?;
                self.fs
                    .stage_configuration_copied(vec![arena], &next.regions, target)?
            } else {
                self.fs
                    .stage_configuration_disjoint(vec![arena], &next.regions, target)?
            };
            epochs::publish(&*io, &self.headers, &next)?;
            self.fs = staged;
            self.backend = backend;
            self.epoch = next;
            self.reclaim_ec_metadata_mounted()?;
            Ok(added)
        })();
        if result.is_err() {
            self.fs.fence_configuration();
        }
        result
    }

    pub fn extend_metadata(mut self, bytes: u64) -> Result<Self> {
        self.extend_metadata_mounted(bytes)?;
        Ok(self)
    }
    pub fn extend_metadata_mounted(&mut self, bytes: u64) -> Result<()> {
        if self.uses_block_tree() {
            // Shared-allocation block-tree pools already allocate metadata
            // dynamically from the full shared pool space.
            let _ = bytes;
            return Ok(());
        }
        if self.uses_ec_metadata() {
            if bytes == 0 || !bytes.is_multiple_of(PAGE) {
                return Err(bad("EC metadata growth must be a positive 4 KiB multiple"));
            }
            return self.reconfigure_inner(
                &[],
                &[],
                self.epoch.k,
                self.epoch.m,
                Some(bytes),
                false,
            );
        }
        let result = self.extend_inner(bytes);
        if result.is_err() {
            self.fs.fence_configuration();
        }
        result
    }
    fn extend_inner(&mut self, bytes: u64) -> Result<()> {
        if self.uses_ec_metadata() {
            return Err(bad(
                "EC metadata must grow through the staged EC re-encode path",
            ));
        }
        if self.epoch.segments.is_empty()
            || self.available.len() != self.epoch.members.len()
            || bytes == 0
            || !bytes.is_multiple_of(PAGE)
        {
            return Err(bad(
                "segment extension requires complete segmented pool and aligned size",
            ));
        }
        let current = self.fs.data_regions();
        let mut next = self.epoch.clone();
        next.number = next
            .number
            .checked_add(1)
            .ok_or_else(|| bad("segment epoch exhausted"))?;
        next.previous = next.members.clone();
        next.vote_reserves
            .retain(|id, _| next.members.iter().any(|sb| &sb.disk_id == id));
        next.replacements.clear();
        // A pending extension always wins over a fresh allocation: the
        // reservation is already under a durable intent, and re-planning
        // would leak the old reserve. Keep the approved geometry and finish
        // publication instead.
        if current != self.epoch.regions {
            let intervals = self
                .fs
                .pending_segment_intervals(&self.epoch.regions)?
                .ok_or_else(|| bad("missing pending metadata extension intent"))?;
            for (layout, (disk, start, length)) in next.segments.iter_mut().zip(&intervals) {
                if layout.disk_id != *disk
                    || layout
                        .backed_bytes()
                        .checked_add(*length)
                        .is_none_or(|n| n > layout.max_pages * PAGE)
                {
                    return Err(bad("segment address capacity exhausted"));
                }
                layout.segments.push(RawRegion {
                    offset: *start,
                    length: *length,
                });
            }
            // The graph already holds the carved geometry; the published epoch
            // must describe the same hole, so carve it here as well.
            for (region, (disk, start, length)) in next.regions.iter_mut().zip(&intervals) {
                if region.disk_id != *disk {
                    return Err(bad("pending extension member mismatch"));
                }
                region.carve_extent(*start, *length)?;
            }
            next.source = Some(self.fs.metadata_identity());
            epochs::publish(&*self.io.select(&self.backend), &self.headers, &next)?;
            self.fs
                .replace_claimed_backend(wrap(self.io.select(&self.backend), &next.segments));
            self.epoch = next;
            return Ok(());
        }
        // Choose an aligned free interval per member. The tail is preferred;
        // a larger pool may instead grow into a smaller interval that is not
        // adjacent to the data end, as long as the ledger owns it exactly.
        let planned = self.fs.plan_metadata_intervals(bytes)?;
        for (layout, region) in next.segments.iter_mut().zip(&next.regions) {
            let (start, length) = planned[&region.disk_id];
            if length != bytes {
                return Err(bad("insufficient free metadata reserve interval"));
            }
            if start <= region.start
                || layout
                    .backed_bytes()
                    .checked_add(length)
                    .is_none_or(|n| n > layout.max_pages * PAGE)
            {
                return Err(bad("segment address capacity exhausted"));
            }
            layout.segments.push(RawRegion {
                offset: start,
                length,
            });
        }
        // Convert the planned intervals into the certified descriptor before
        // anything is reserved, so a mismatched geometry fails closed here.
        for (region, (start, length)) in next.regions.iter_mut().zip(planned.values()) {
            region.carve_extent(*start, *length)?;
        }
        // Bound serialized vote size before committing the reservation.
        next.source = Some((u64::MAX, [u8::MAX; 32]));
        let needed = epochs::encoded_len(&next)?;
        if !epochs::can_store(&next, needed) {
            self.reserve_configuration_mounted(needed)?;
            return self.extend_inner(bytes);
        }
        epochs::encode(&next, &self.headers)?;
        // Reserve space in the old geometry, certified on every member. No new
        // segment is mapped yet, so even an interrupted reservation cannot
        // overwrite data or alter any existing metadata pointer.
        self.fs.reserve_metadata_intervals(&planned)?;
        self.fs.sync()?;
        next.source = Some(self.fs.metadata_identity());
        epochs::publish(&*self.io.select(&self.backend), &self.headers, &next)?;
        self.fs
            .replace_claimed_backend(wrap(self.io.select(&self.backend), &next.segments));
        self.epoch = next;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::raw::paged_metadata::objects::NamespaceKind;
    fn fixture() -> (tempfile::TempDir, Vec<PathBuf>, ManagedPool) {
        let dir = tempfile::tempdir().unwrap();
        let paths = (0..3)
            .map(|i| {
                let p = dir.path().join(format!("{i}.img"));
                std::fs::File::create(&p)
                    .unwrap()
                    .set_len(96 * 1024 * 1024)
                    .unwrap();
                p
            })
            .collect::<Vec<_>>();
        let pool = ManagedPool::format(BackendKind::LoopBlock, &paths, 2, 1, "segments").unwrap();
        (dir, paths, pool)
    }
    #[test]
    fn full_member_address_space_does_not_depend_on_initial_segment() {
        for capacity in [
            96 * 1024 * 1024,
            65 * 1024 * 1024 * 1024u64,
            16 * 1024 * 1024 * 1024 * 1024u64,
        ] {
            let mut sb = RawSuperblock::new(
                Uuid::new_v4(),
                Uuid::new_v4(),
                "disk-0000".into(),
                0,
                1,
                0,
                65536,
                capacity,
                "capacity".into(),
            )
            .unwrap();
            let bytes = sb.metadata.length + sb.data.length;
            provision_header(&mut sb).unwrap();
            let layout = SegmentLayout::initial(&sb).unwrap();
            assert_eq!(layout.max_pages * PAGE, bytes);
            assert_eq!(
                layout.map.length,
                AllocationMap::required_bytes(layout.max_pages).unwrap()
            );
            assert!(layout.backed_bytes() >= 8 * PAGE);
            assert_eq!(sb.metadata.offset + sb.metadata.length, sb.allocator.offset);
            assert_eq!(sb.allocator.offset + sb.allocator.length, sb.data.offset);
            assert_eq!(sb.data.offset + sb.data.length, sb.backup_superblock_offset);
            sb.validate_device_capacity(capacity).unwrap();
        }
    }
    #[test]
    fn compact_during_scrub_preserves_cursor_and_rejects_layout_change_without_fencing() {
        let (dir, paths, mut pool) = fixture();
        let extra = dir.path().join("extra.img");
        std::fs::File::create(&extra)
            .unwrap()
            .set_len(96 * 1024 * 1024)
            .unwrap();
        let ids: Vec<_> = (0..4)
            .map(|i| {
                let id = pool
                    .fs
                    .create(
                        "live",
                        1,
                        format!("file-{i}").as_bytes(),
                        NamespaceKind::File,
                        0o600,
                        0,
                        0,
                    )
                    .unwrap();
                pool.fs
                    .write_at("live", id, 0, &[i; 64], &pool.layout)
                    .unwrap();
                id
            })
            .collect();
        pool.fs.start_scrub_original().unwrap();
        let (progress, _) = pool.fs.scrub_step(1).unwrap();
        assert!(!progress.complete);
        let before = pool.metadata_epoch();
        let error = pool
            .reconfigure_mounted(std::slice::from_ref(&extra), &[], 2, 2, None)
            .unwrap_err();
        assert!(matches!(error, crate::error::ArgosError::Conflict(_)));
        assert!(!pool.fs.configuration_fenced());
        assert_eq!(pool.metadata_epoch(), before);
        assert_eq!(pool.fs.scrub_progress().unwrap(), Some(progress.clone()));
        pool.compact_metadata_mounted().unwrap();
        pool.reclaim_metadata_mounted().unwrap();
        assert!(!pool.fs.configuration_fenced());
        assert_eq!(pool.fs.scrub_progress().unwrap(), Some(progress.clone()));
        pool.fs.audit().unwrap();
        drop(pool);
        let mut pool = ManagedPool::open(BackendKind::LoopBlock, &paths, false).unwrap();
        assert_eq!(pool.fs.scrub_progress().unwrap(), Some(progress));
        let (done, _) = pool.fs.scrub_step(16).unwrap();
        assert!(done.complete);
        assert_eq!(done.failed, 0);
        for (i, id) in ids.into_iter().enumerate() {
            assert_eq!(
                pool.fs.read_at("live", id, 0, 64).unwrap(),
                vec![i as u8; 64]
            );
        }
        pool.reconfigure_mounted(&[extra], &[], 2, 2, None).unwrap();
        pool.fs.audit().unwrap();
    }

    #[test]
    fn compact_during_rekey_preserves_keys_and_cursor() {
        let (_dir, paths, mut pool) = fixture();
        pool.fs.enable_encryption("old-test-key").unwrap();
        let ids: Vec<_> = (0..3)
            .map(|i| {
                let id = pool
                    .fs
                    .create(
                        "live",
                        1,
                        format!("encrypted-{i}").as_bytes(),
                        NamespaceKind::File,
                        0o600,
                        0,
                        0,
                    )
                    .unwrap();
                pool.fs
                    .write_at("live", id, 0, &[i; 128], &pool.layout)
                    .unwrap();
                id
            })
            .collect();
        pool.fs.add_key_epoch("new-test-key").unwrap();
        pool.fs.start_rekey(pool.layout.clone()).unwrap();
        let (progress, _) = pool.fs.scrub_step(1).unwrap();
        assert!(!progress.complete);
        pool.compact_metadata_mounted().unwrap();
        assert_eq!(pool.fs.scrub_progress().unwrap(), Some(progress.clone()));
        assert!(pool.fs.locked_key_epochs().unwrap().is_empty());
        for (i, id) in ids.iter().enumerate() {
            assert_eq!(
                pool.fs.read_at("live", *id, 0, 128).unwrap(),
                vec![i as u8; 128]
            );
        }
        drop(pool);
        let mut pool = ManagedPool::open(BackendKind::LoopBlock, &paths, false).unwrap();
        pool.fs.unlock_epoch(1, "old-test-key").unwrap();
        pool.fs.unlock_epoch(2, "new-test-key").unwrap();
        assert_eq!(pool.fs.scrub_progress().unwrap(), Some(progress));
        let (done, _) = pool.fs.scrub_step(16).unwrap();
        assert!(done.complete);
        assert_eq!(done.failed, 0);
        assert_eq!(done.rekeyed, 3);
        pool.fs.audit().unwrap();
    }

    #[test]
    fn compact_during_evacuation_preserves_allocation_exclusion() {
        let (_dir, _paths, mut pool) = fixture();
        let id = pool
            .fs
            .create("live", 1, b"file", NamespaceKind::File, 0o600, 0, 0)
            .unwrap();
        pool.fs
            .write_at("live", id, 0, b"before", &pool.layout)
            .unwrap();
        let disk = pool.layout.devices[0].clone();
        let mut layout = pool.layout.clone();
        layout.devices.retain(|id| id != &disk);
        layout.data_shards = 1;
        layout.parity_shards = 1;
        let progress = pool.fs.start_evacuation(&disk, layout).unwrap();
        pool.compact_metadata_mounted().unwrap();
        assert_eq!(pool.fs.evacuation_progress().unwrap(), Some(progress));
        assert!(!pool.fs.configuration_fenced());
        for _ in 0..128 {
            if pool.fs.evacuation_step(16).unwrap().complete {
                break;
            }
        }
        assert!(pool.fs.evacuation_progress().unwrap().unwrap().complete);
        assert_eq!(pool.fs.read_at("live", id, 0, 6).unwrap(), b"before");
        pool.fs.audit().unwrap();
    }

    #[test]
    fn staged_topology_preserves_mounted_runtime_policy() {
        use crate::storage::raw::paged_metadata::objects::WriteVerification;
        for deferred in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let paths: Vec<_> = (0..4)
                .map(|i| {
                    let path = dir.path().join(format!("policy-{i}.img"));
                    std::fs::File::create(&path)
                        .unwrap()
                        .set_len(512 * 1024 * 1024)
                        .unwrap();
                    path
                })
                .collect();
            let mut pool =
                ManagedPool::format(BackendKind::LoopBlock, &paths[..3], 2, 1, "policy").unwrap();
            let verification = if deferred {
                WriteVerification::Sampled(7)
            } else {
                WriteVerification::Full
            };
            pool.fs.set_metadata_cache_budget(2 * 1024 * 1024);
            pool.fs.set_write_verification(verification);
            pool.fs.set_deferred_metadata(deferred).unwrap();
            pool.fs.set_runtime_metadata_cache(true);
            pool.reconfigure_mounted(&paths[3..], &[], 2, 2, None)
                .unwrap();
            assert_eq!(pool.fs.deferred_metadata(), deferred);
            assert_eq!(pool.fs.write_verification(), verification);
            assert_eq!(pool.fs.metadata_cache_info().budget_bytes, 2 * 1024 * 1024);
            let before = pool.fs.txid();
            let id = pool
                .fs
                .create("live", 1, b"file", NamespaceKind::File, 0o600, 0, 0)
                .unwrap();
            pool.fs
                .write_at("live", id, 0, b"after topology", &pool.layout)
                .unwrap();
            assert_eq!(pool.fs.txid(), before + if deferred { 0 } else { 2 });
            assert_eq!(pool.fs.has_pending_metadata(), deferred);
            pool.fs.sync().unwrap();
            assert!(!pool.fs.has_pending_metadata());
            assert_eq!(
                pool.fs.read_at("live", id, 0, 14).unwrap(),
                b"after topology"
            );
            pool.fs.audit().unwrap();
            drop(pool);
            let pool = ManagedPool::open(BackendKind::LoopBlock, &paths, false).unwrap();
            assert_eq!(
                pool.fs.read_at("live", id, 0, 14).unwrap(),
                b"after topology"
            );
            pool.fs.audit().unwrap();
        }
    }

    #[test]
    fn large_virtual_arena_compacts_after_adding_member() {
        let dir = tempfile::tempdir().unwrap();
        let paths: Vec<_> = (0..4)
            .map(|i| {
                let path = dir.path().join(format!("member-{i}.img"));
                std::fs::File::create(&path)
                    .unwrap()
                    .set_len(2 * 1024 * 1024 * 1024)
                    .unwrap();
                path
            })
            .collect();
        let mut pool =
            ManagedPool::format(BackendKind::LoopBlock, &paths[..3], 2, 1, "large-address")
                .unwrap();
        let id = pool
            .fs
            .create("live", 1, b"file", NamespaceKind::File, 0o600, 0, 0)
            .unwrap();
        pool.fs
            .write_at("live", id, 0, b"before", &pool.layout)
            .unwrap();
        pool.reconfigure_mounted(&paths[3..], &[], 2, 2, None)
            .unwrap();
        pool.fs
            .write_at("live", id, 0, b"after!", &pool.layout)
            .unwrap();
        for _ in 0..2 {
            pool.compact_metadata_mounted().unwrap();
            let epoch = pool.metadata_epoch();
            assert_eq!(pool.reclaim_metadata_mounted().unwrap(), 0);
            assert_eq!(pool.metadata_epoch(), epoch);
            pool.fs.audit().unwrap();
            assert_eq!(pool.fs.read_at("live", id, 0, 6).unwrap(), b"after!");
        }
        drop(pool);
        let pool = ManagedPool::open(BackendKind::LoopBlock, &paths, false).unwrap();
        pool.fs.audit().unwrap();
        assert_eq!(pool.fs.read_at("live", id, 0, 6).unwrap(), b"after!");
    }

    #[test]
    fn compaction_and_reclaim_preserve_snapshot_graph_and_release_spare() {
        let (_dir, paths, mut pool) = fixture();
        let id = pool
            .fs
            .create("live", 1, b"file", NamespaceKind::File, 0o600, 0, 0)
            .unwrap();
        pool.fs
            .write_at("live", id, 0, b"original", &pool.layout)
            .unwrap();
        pool.fs.fork_view("live", "saved", false).unwrap();
        pool.fs
            .write_at("live", id, 0, b"updated!", &pool.layout)
            .unwrap();
        let initial = pool.metadata_backed_bytes();
        pool = pool.extend_metadata(2 * 1024 * 1024).unwrap();
        let mut pool = pool.compact_metadata().unwrap();
        assert!(!pool.epoch.spare_segments.is_empty());
        assert_eq!(pool.fs.read_at("saved", id, 0, 8).unwrap(), b"original");
        assert_eq!(pool.fs.read_at("live", id, 0, 8).unwrap(), b"updated!");
        pool.compact_metadata_mounted().unwrap();
        assert!(pool.epoch.spare_segments.is_empty());
        assert_eq!(pool.metadata_backed_bytes(), initial);
        pool.fs.audit().unwrap();
        drop(pool);
        let pool = ManagedPool::open(BackendKind::LoopBlock, &paths, false).unwrap();
        assert!(pool.epoch.spare_segments.is_empty());
        assert_eq!(pool.fs.read_at("saved", id, 0, 8).unwrap(), b"original");
        assert_eq!(pool.fs.read_at("live", id, 0, 8).unwrap(), b"updated!");
        pool.fs.audit().unwrap();
    }
    #[test]
    fn reclaim_unused_segments_returns_capacity_without_relocating_roots() {
        let (_dir, paths, mut pool) = fixture();
        let original = pool.metadata_backed_bytes();
        let usage = pool.fs.capacity_usage().unwrap();
        let id = pool
            .fs
            .create("live", 1, b"file", NamespaceKind::File, 0o600, 0, 0)
            .unwrap();
        pool.fs
            .write_at("live", id, 0, b"history", &pool.layout)
            .unwrap();
        pool.fs.fork_view("live", "saved", false).unwrap();
        let mut pool = pool.extend_metadata(2 * 1024 * 1024).unwrap();
        assert_eq!(
            pool.metadata_backed_bytes()[0],
            original[0] + 2 * 1024 * 1024
        );
        assert_eq!(
            pool.reclaim_metadata_mounted().unwrap(),
            3 * 2 * 1024 * 1024
        );
        assert_eq!(pool.metadata_backed_bytes(), original);
        assert_eq!(
            pool.fs
                .capacity_usage()
                .unwrap()
                .iter()
                .map(|u| u.capacity)
                .collect::<Vec<_>>(),
            usage.iter().map(|u| u.capacity).collect::<Vec<_>>()
        );
        assert_eq!(pool.fs.read_at("saved", id, 0, 16).unwrap(), b"history");
        pool.fs.audit().unwrap();
        drop(pool);
        let pool = ManagedPool::open(BackendKind::LoopBlock, &paths, false).unwrap();
        assert_eq!(pool.metadata_backed_bytes(), original);
        assert_eq!(pool.fs.read_at("saved", id, 0, 16).unwrap(), b"history");
        pool.fs.audit().unwrap();
    }
    #[test]
    fn interleaved_reclaim_reuses_islands_and_merges_without_double_free() {
        let (_dir, paths, mut pool) = fixture();
        let bytes = 2 * 1024 * 1024;
        pool = pool.extend_metadata(bytes).unwrap();
        let old_suffix = pool.epoch.segments[0].segments[1];
        // Switch banks: the old suffix now sits physically beyond the
        // secondary map and its live pages, separated from the data tail.
        pool = pool.reconfigure(&[], &[], 2, 1, Some(bytes)).unwrap();
        let capacity = pool.fs.capacity_usage().unwrap();
        let tail = pool.epoch.regions[0].end;
        assert!(old_suffix.offset > tail);
        assert_eq!(pool.reclaim_metadata_mounted().unwrap(), bytes * 3);
        assert_eq!(pool.epoch.regions[0].end, tail);
        assert_eq!(
            pool.epoch.regions[0].additional,
            vec![(old_suffix.offset, old_suffix.offset + bytes)]
        );
        assert_eq!(
            pool.fs.capacity_usage().unwrap()[0].capacity,
            capacity[0].capacity + bytes
        );
        let id = pool
            .fs
            .create("live", 1, b"island", NamespaceKind::File, 0o600, 0, 0)
            .unwrap();
        pool.fs
            .write_at("live", id, 0, b"reused data", &pool.layout)
            .unwrap();
        let (objects, _) = pool.fs.objects_page(None, 8).unwrap();
        use crate::types::ShardLocation;
        assert!(objects.iter().flat_map(|o| &o.placement.encoding.shards).any(|s| matches!(&s.location, Some(ShardLocation::RawExtent(e)) if e.disk_id == "disk-0000" && e.offset >= old_suffix.offset && e.offset < old_suffix.offset + bytes)));
        pool.fs.fork_view("live", "saved", false).unwrap();
        pool.fs.audit().unwrap();
        drop(pool);
        let pool = ManagedPool::open(BackendKind::LoopBlock, &paths, false).unwrap();
        assert_eq!(pool.fs.read_at("saved", id, 0, 32).unwrap(), b"reused data");
        // Return to the genesis bank and release the intervening secondary
        // bank. The new primary interval includes the existing island.
        let pool = pool.compact_metadata().unwrap();
        assert!(pool.epoch.regions.iter().all(|r| r.additional.is_empty()));
        assert_eq!(pool.fs.read_at("live", id, 0, 32).unwrap(), b"reused data");
        pool.fs.audit().unwrap();
        drop(pool);
        let pool = ManagedPool::open(BackendKind::LoopBlock, &paths, false).unwrap();
        pool.fs.audit().unwrap();
        assert_eq!(pool.fs.read_at("saved", id, 0, 32).unwrap(), b"reused data");
    }
    #[test]
    fn interleaved_reclaim_recovers_after_epoch_publication() {
        let (_dir, paths, pool) = fixture();
        let bytes = 2 * 1024 * 1024;
        let pool = pool.extend_metadata(bytes).unwrap();
        let mut pool = pool.reconfigure(&[], &[], 2, 1, Some(bytes)).unwrap();
        let old_capacity = pool.fs.capacity_usage().unwrap();
        let mut next = pool.epoch.clone();
        next.number += 1;
        next.previous = next.members.clone();
        for (spare, region) in next.spare_segments.iter_mut().zip(&mut next.regions) {
            let suffix = spare.segments.pop().unwrap();
            assert!(suffix.offset > region.end);
            region.reclaim_extent(suffix.offset, suffix.length).unwrap();
        }
        pool.fs
            .prepare_segment_reclaim(next.number, &next.regions)
            .unwrap();
        // Until the certified epoch is published, the islands are not data.
        assert_eq!(pool.fs.capacity_usage().unwrap(), old_capacity);
        next.source = Some(pool.fs.metadata_identity());
        epochs::publish(&pool.backend, &pool.headers, &next).unwrap();
        drop(pool);
        // A degraded open cannot finalize the free-index transition.
        let degraded = ManagedPool::open(BackendKind::LoopBlock, &paths[1..], true).unwrap();
        assert_eq!(degraded.fs.capacity_usage().unwrap(), old_capacity);
        drop(degraded);
        let pool = ManagedPool::open(BackendKind::LoopBlock, &paths, false).unwrap();
        assert_eq!(pool.fs.data_regions(), next.regions);
        assert_eq!(
            pool.fs.capacity_usage().unwrap()[0].capacity,
            old_capacity[0].capacity + bytes
        );
        pool.fs.audit().unwrap();
    }
    #[test]
    fn reclaim_certified_epoch_recovers_before_free_index_publication() {
        let (_dir, paths, pool) = fixture();
        let original = pool.metadata_backed_bytes();
        let mut pool = pool.extend_metadata(2 * 1024 * 1024).unwrap();
        let mut next = pool.epoch.clone();
        next.number += 1;
        next.previous = next.members.clone();
        for (l, r) in next.segments.iter_mut().zip(&mut next.regions) {
            let last = l.segments.pop().unwrap();
            assert_eq!(last.offset, r.end);
            r.end += last.length;
        }
        pool.fs
            .prepare_segment_reclaim(next.number, &next.regions)
            .unwrap();
        let highest = pool.fs.highest_referenced_pages().unwrap();
        assert!(next
            .segments
            .iter()
            .all(|l| (highest[&l.disk_id] + 1) * PAGE <= l.backed_bytes()));
        next.source = Some(pool.fs.metadata_identity());
        epochs::publish(&pool.backend, &pool.headers, &next).unwrap();
        // Power loss after configuration publication, before free-index update.
        drop(pool);
        let pool = ManagedPool::open(BackendKind::LoopBlock, &paths, false).unwrap();
        assert_eq!(pool.metadata_backed_bytes(), original);
        assert_eq!(pool.fs.data_regions(), next.regions);
        pool.fs.audit().unwrap();
    }
    #[test]
    fn automatic_headroom_grows_and_preserves_existing_addresses() {
        let (_dir, paths, mut pool) = fixture();
        let original = pool.metadata_arenas().to_vec();
        let before = pool.metadata_backed_bytes();
        let free = pool.fs.minimum_growth_free_pages().unwrap().unwrap();
        assert!(pool.fs.minimum_backed_free_pages().unwrap().unwrap() > free);
        assert!(!pool.ensure_metadata_headroom(free).unwrap());
        let id = pool
            .fs
            .create("live", 1, b"data", NamespaceKind::File, 0o600, 0, 0)
            .unwrap();
        pool.fs
            .write_at("live", id, 0, b"data", &pool.layout)
            .unwrap();
        assert!(pool.ensure_metadata_headroom(free + 1).unwrap());
        assert_eq!(pool.metadata_arenas(), original);
        assert!(pool.metadata_backed_bytes()[0] > before[0]);
        assert_eq!(pool.fs.read_at("live", id, 0, 4).unwrap(), b"data");
        assert!(pool.fs.minimum_growth_free_pages().unwrap().unwrap() > free);
        drop(pool);
        let pool = ManagedPool::open(BackendKind::LoopBlock, &paths, false).unwrap();
        assert_eq!(pool.metadata_arenas(), original);
        assert_eq!(pool.fs.read_at("live", id, 0, 4).unwrap(), b"data");
        pool.fs.audit().unwrap();
    }
    #[test]
    fn allocation_uses_appended_segment_without_moving_old_pages() {
        use crate::storage::raw::paged_metadata::{TypedChanges, TypedKey};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("metadata.img");
        let capacity = 96 * 1024 * 1024;
        std::fs::File::create(&path)
            .unwrap()
            .set_len(capacity)
            .unwrap();
        let uuid = Uuid::new_v4();
        let sb = RawSuperblock::new(
            uuid,
            Uuid::new_v4(),
            "disk-0000".into(),
            0,
            1,
            0,
            65536,
            capacity,
            "segments".into(),
        )
        .unwrap();
        let backend = Arc::new(
            FileBlockBackend::open_loop_exclusive(vec![(sb.disk_id.clone(), path)]).unwrap(),
        );
        let initial = SegmentLayout::initial(&sb).unwrap();
        let arena = initial.arena.clone();
        let mut tree = TypedMetadata::format(
            wrap(backend.clone(), std::slice::from_ref(&initial)),
            *uuid.as_bytes(),
            vec![arena.clone()],
        )
        .unwrap();
        let old = TypedKey::new(1, b"old").unwrap();
        tree.commit(&TypedChanges::from([(
            old.clone(),
            Some(b"old value".to_vec()),
        )]))
        .unwrap();
        drop(tree);
        let mut extended = initial.clone();
        let mut region = DataRegion {
            disk_id: sb.disk_id.clone(),
            start: sb.data.offset,
            end: sb.data.offset + sb.data.length,
            block_size: PAGE,
            additional: Vec::new(),
        };
        extended
            .extend_to(&mut region, initial.backed_bytes() + 4 * 1024 * 1024)
            .unwrap();
        let mapping = wrap(backend.clone(), std::slice::from_ref(&extended));
        let mut tree =
            TypedMetadata::open(mapping.clone(), *uuid.as_bytes(), vec![arena.clone()]).unwrap();
        let key = TypedKey::new(1, b"large").unwrap();
        // The payload alone exceeds the entire initial backed prefix, so
        // successful publication must allocate from the appended segment.
        let value = vec![0xa5; initial.backed_bytes() as usize];
        tree.commit(&TypedChanges::from([(key.clone(), Some(value.clone()))]))
            .unwrap();
        let segment = extended.segments[1];
        let mut bytes = vec![0; segment.length as usize];
        backend
            .read_at(&sb.disk_id, segment.offset, &mut bytes)
            .unwrap();
        assert!(bytes.iter().any(|b| *b != 0), "new segment never used");
        assert_eq!(extended.segments[0], initial.segments[0]);
        assert!(tree.audit_allocators().values().all(Result::is_ok));
        drop(tree);
        let tree = TypedMetadata::open(mapping, *uuid.as_bytes(), vec![arena]).unwrap();
        assert_eq!(tree.get(old).unwrap().unwrap(), b"old value");
        assert_eq!(tree.get(key).unwrap().unwrap(), value);
        assert!(tree.audit_allocators().values().all(Result::is_ok));
    }
    #[test]
    fn segmented_topology_reuses_disjoint_banks_and_preserves_history() {
        let (dir, mut paths, mut pool) = fixture();
        let id = pool
            .fs
            .create("live", 1, b"file", NamespaceKind::File, 0o600, 0, 0)
            .unwrap();
        pool.fs
            .write_at("live", id, 0, b"historic", &pool.layout)
            .unwrap();
        pool.fs.fork_view("live", "saved", false).unwrap();
        let bytes = 2 * 1024 * 1024;
        let pool = pool.extend_metadata(bytes).unwrap();
        let original = pool.epoch.segments.clone();
        let extra = dir.path().join("extra.img");
        std::fs::File::create(&extra)
            .unwrap()
            .set_len(96 * 1024 * 1024)
            .unwrap();
        let mut pool = pool
            .reconfigure(std::slice::from_ref(&extra), &[], 3, 1, None)
            .unwrap();
        paths.push(extra);
        assert_eq!(pool.epoch.spare_segments, original);
        assert_ne!(pool.epoch.segments[0].arena, original[0].arena);
        pool.fs
            .write_at("live", id, 0, b"modified", &pool.layout)
            .unwrap();
        let pool = pool.extend_metadata(bytes).unwrap();
        pool.fs.audit().unwrap();
        drop(pool);
        let mut pool = ManagedPool::open(BackendKind::LoopBlock, &paths, false).unwrap();
        assert_eq!(pool.fs.read_at("saved", id, 0, 100).unwrap(), b"historic");
        assert_eq!(pool.fs.read_at("live", id, 0, 100).unwrap(), b"modified");
        // Remove an added member after evacuating all live and retired
        // placements; the next epoch must reuse the original virtual bank.
        let disk = "disk-0003".to_string();
        let mut layout = pool.layout.clone();
        layout.devices.retain(|d| d != &disk);
        layout.data_shards = 2;
        pool.fs.start_evacuation(&disk, layout).unwrap();
        for _ in 0..32 {
            pool.fs.evacuation_step(64).unwrap();
            pool.fs.rotate().unwrap();
            pool.fs.collect_nodes(128).unwrap();
            pool.fs.collect_placements(32).unwrap();
            if pool.fs.evacuation_progress().unwrap().unwrap().complete {
                break;
            }
        }
        assert!(pool.fs.evacuation_progress().unwrap().unwrap().complete);
        let pool = pool.reconfigure(&[], &[disk], 2, 1, None).unwrap();
        assert_eq!(pool.epoch.segments[0].arena, original[0].arena);
        pool.fs.audit().unwrap();
        drop(pool);
        let pool = ManagedPool::open(BackendKind::LoopBlock, &paths, false).unwrap();
        assert_eq!(pool.fs.read_at("saved", id, 0, 100).unwrap(), b"historic");
        assert_eq!(pool.fs.read_at("live", id, 0, 100).unwrap(), b"modified");
        pool.fs.audit().unwrap();
    }
    #[test]
    fn segmented_replacement_and_extension_preserve_history() {
        let (dir, paths, mut pool) = fixture();
        let id = pool
            .fs
            .create("live", 1, b"file", NamespaceKind::File, 0o600, 0, 0)
            .unwrap();
        pool.fs
            .write_at("live", id, 0, b"historic", &pool.layout)
            .unwrap();
        pool.fs.fork_view("live", "saved", false).unwrap();
        let pool = pool.extend_metadata(2 * 1024 * 1024).unwrap();
        drop(pool);
        let replacement = dir.path().join("replacement.img");
        std::fs::File::create(&replacement)
            .unwrap()
            .set_len(96 * 1024 * 1024)
            .unwrap();
        let pool = ManagedPool::open(BackendKind::LoopBlock, &paths[1..], true).unwrap();
        let (pool, report) = pool
            .replace_missing_members(vec![("disk-0000".into(), replacement.clone())])
            .unwrap();
        assert!(report.objects > 0);
        let mut pool = pool.extend_metadata(2 * 1024 * 1024).unwrap();
        pool.fs
            .write_at("live", id, 0, b"modified", &pool.layout)
            .unwrap();
        pool.fs.audit().unwrap();
        drop(pool);
        let mut active = paths[1..].to_vec();
        active.push(replacement);
        let pool = ManagedPool::open(BackendKind::LoopBlock, &active, false).unwrap();
        assert_eq!(pool.fs.read_at("saved", id, 0, 100).unwrap(), b"historic");
        assert_eq!(pool.fs.read_at("live", id, 0, 100).unwrap(), b"modified");
        pool.fs.audit().unwrap();
    }
    #[test]
    fn middle_interval_extension_grows_metadata_and_reclaims_exactly() {
        let (_dir, paths, mut pool) = fixture();
        let before = pool.metadata_backed_bytes();
        let bytes = 1024 * 1024;
        // Carve the segment out of the middle of each member's pristine data
        // span, leaving a free island on both sides. This is the geometry the
        // tail-only design could not represent at all.
        let regions = pool.fs.data_regions();
        let middle = regions[0].start + (regions[0].end - regions[0].start) / 2;
        let middle = middle - middle % 4096;
        let mut planned = std::collections::BTreeMap::new();
        for region in &regions {
            planned.insert(
                region.disk_id.clone(),
                if region.disk_id == regions[0].disk_id {
                    (middle, bytes)
                } else {
                    (region.data_end() - bytes, bytes)
                },
            );
        }
        let grown = pool.fs.reserve_metadata_intervals(&planned).unwrap();
        let carved = grown
            .iter()
            .find(|r| r.disk_id == regions[0].disk_id)
            .unwrap()
            .clone();
        assert_eq!(
            carved.additional,
            vec![(middle + bytes, regions[0].data_end())]
        );
        assert_eq!(carved.data_end(), regions[0].data_end());
        pool.fs.audit().unwrap();
        // Publishing the reservation must reuse the exact durable intervals
        // rather than re-deriving them from the data tail.
        pool = pool.extend_metadata(bytes).unwrap();
        assert_eq!(
            pool.metadata_backed_bytes(),
            before.iter().map(|n| n + bytes).collect::<Vec<_>>()
        );
        let id = pool
            .fs
            .create("live", 1, b"file", NamespaceKind::File, 0o600, 0, 0)
            .unwrap();
        pool.fs
            .write_at("live", id, 0, b"payload", &pool.layout)
            .unwrap();
        pool.fs.audit().unwrap();
        // Reclaim must return the physical island, not just a logical suffix.
        let pool = pool.reclaim_metadata().unwrap();
        assert_eq!(pool.metadata_backed_bytes(), before);
        pool.fs.audit().unwrap();
        drop(pool);
        let pool = ManagedPool::open(BackendKind::LoopBlock, &paths, false).unwrap();
        assert_eq!(pool.fs.read_at("live", id, 0, 100).unwrap(), b"payload");
        pool.fs.audit().unwrap();
    }

    #[test]
    fn interior_free_run_is_selected_when_no_single_tail_fits() {
        let (_dir, _paths, pool) = fixture();
        let regions = pool.fs.data_regions();
        let span = regions[0].end - regions[0].start;
        // With the whole data region still free, every member offers one run
        // and the planner must return exactly one aligned interval.
        let planned = pool.fs.plan_metadata_intervals(4096).unwrap();
        for region in &regions {
            let (start, length) = planned[&region.disk_id];
            assert_eq!(length, 4096);
            assert!(start >= region.start && start + length <= region.data_end());
            assert!(start.is_multiple_of(4096));
        }
        assert!(span > 4096);
    }

    #[test]
    fn repeated_middle_extension_keeps_every_span_contiguous_and_reclaimable() {
        let (_dir, paths, mut pool) = fixture();
        let before = pool.metadata_backed_bytes();
        let bytes = 512 * 1024;
        for round in 0..3u64 {
            let regions = pool.fs.data_regions();
            let run = pool.fs.largest_free_run_below(u64::MAX).unwrap();
            let mut planned = std::collections::BTreeMap::new();
            for region in &regions {
                // Alternate between the tail and a genuine interior hole, so a
                // planning bug that assumed "the tail is the highest span"
                // would show up on the very next round.
                let (offset, length) = run[&region.disk_id];
                let start = if round % 2 == 0 {
                    offset + length - bytes
                } else {
                    region.data_end() - bytes
                };
                planned.insert(region.disk_id.clone(), (start, bytes));
            }
            pool.fs.reserve_metadata_intervals(&planned).unwrap();
            pool = pool.extend_metadata(bytes).unwrap();
            for region in pool.fs.data_regions() {
                // Every span must stay ordered and non-touching; a bad planner
                // would either overlap a hole or emit an empty span.
                region.validate_geometry().unwrap();
                assert!(region.capacity().unwrap() > 0);
            }
            pool.fs.audit().unwrap();
            let id = pool
                .fs
                .create(
                    "live",
                    1,
                    format!("r{round}").as_bytes(),
                    NamespaceKind::File,
                    0o600,
                    0,
                    0,
                )
                .unwrap();
            pool.fs
                .write_at(
                    "live",
                    id,
                    0,
                    format!("round {round}").as_bytes(),
                    &pool.layout,
                )
                .unwrap();
            pool.fs.audit().unwrap();
        }
        let pool = pool.reclaim_metadata().unwrap();
        assert_eq!(pool.metadata_backed_bytes(), before);
        pool.fs.audit().unwrap();
        drop(pool);
        let pool = ManagedPool::open(BackendKind::LoopBlock, &paths, false).unwrap();
        for round in 0..3u64 {
            let id = pool
                .fs
                .resolve_path("live", format!("/r{round}").as_bytes(), false)
                .unwrap();
            assert_eq!(
                pool.fs.read_at("live", id, 0, 32).unwrap(),
                format!("round {round}").into_bytes()
            );
        }
        pool.fs.audit().unwrap();
    }

    #[test]
    fn append_preserves_arena_identity_and_recovers_reserved_tail() {
        let (_dir, paths, mut pool) = fixture();
        let id = pool
            .fs
            .create("live", 1, b"file", NamespaceKind::File, 0o600, 0, 0)
            .unwrap();
        pool.fs
            .write_at("live", id, 0, b"before", &pool.layout)
            .unwrap();
        pool.fs.fork_view("live", "saved", false).unwrap();
        let before = pool.metadata_backed_bytes();
        let arenas = pool.metadata_arenas().to_vec();
        let bytes = 2 * 1024 * 1024;
        let mut reserved = pool.fs.data_regions();
        for r in &mut reserved {
            r.end -= bytes;
        }
        pool.fs.reserve_segment_tail(&reserved).unwrap();
        pool.fs.sync().unwrap();
        let reserved_identity = pool.fs.metadata_identity();
        drop(pool);
        let pool = ManagedPool::open(BackendKind::LoopBlock, &paths, false).unwrap();
        assert_eq!(pool.fs.metadata_identity(), reserved_identity);
        assert_eq!(pool.metadata_backed_bytes(), before);
        let mut pool = pool.extend_metadata(bytes).unwrap();
        assert_eq!(pool.metadata_epoch(), 1);
        assert_eq!(pool.metadata_arenas(), arenas);
        assert_eq!(pool.fs.metadata_identity(), reserved_identity);
        assert_eq!(
            pool.metadata_backed_bytes(),
            before.iter().map(|n| n + bytes).collect::<Vec<_>>()
        );
        pool.fs
            .write_at("live", id, 0, b"after!", &pool.layout)
            .unwrap();
        pool.fs.audit().unwrap();
        drop(pool);
        let pool = ManagedPool::open(BackendKind::LoopBlock, &paths, false).unwrap();
        assert_eq!(pool.fs.read_at("live", id, 0, 100).unwrap(), b"after!");
        assert_eq!(pool.fs.read_at("saved", id, 0, 100).unwrap(), b"before");
        pool.fs.audit().unwrap();
    }
}
