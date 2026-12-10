//! Offline joint-quorum reconfiguration under the union of local device
//! leases. The old data owners must be evacuated before removal; surviving
//! object and snapshot identities are transferred without re-encoding.
use super::epochs;
use super::*;

fn compaction_staging_bytes(backed: u64, free: u64) -> u64 {
    let reserve = crate::storage::raw::paged_metadata::reclaim_reserve_bytes(backed);
    backed
        .saturating_sub(free.saturating_mul(4096))
        .saturating_add(reserve)
        .saturating_add(4 * 1024 * 1024)
        .max(2 * 1024 * 1024)
}

impl ManagedPool {
    /// Add new devices and/or remove completely evacuated old members.
    /// The selected new layout applies to future object writes only.
    /// All current members and the new devices must be locally available.
    /// Any failure after staging requires reopening the supplied union.
    pub fn reconfigure(
        mut self,
        add: &[PathBuf],
        remove: &[String],
        k: u32,
        m: u32,
        metadata_bytes: Option<u64>,
    ) -> Result<Self> {
        self.reconfigure_inner(add, remove, k, m, metadata_bytes, false)?;
        Ok(self)
    }
    pub fn reconfigure_mounted(
        &mut self,
        add: &[PathBuf],
        remove: &[String],
        k: u32,
        m: u32,
        metadata_bytes: Option<u64>,
    ) -> Result<()> {
        self.reconfigure_inner(add, remove, k, m, metadata_bytes, false)
    }
    /// Compact the certified graph into a disjoint physical bank. Existing
    /// logical object and namespace identities are unchanged.
    pub fn compact_metadata(mut self) -> Result<Self> {
        self.compact_metadata_mounted()?;
        Ok(self)
    }
    pub fn compact_metadata_mounted(&mut self) -> Result<u64> {
        if self.uses_block_tree() {
            return self.reclaim_metadata_mounted();
        }
        if self.uses_ec_metadata() {
            if self.available.len() != self.epoch.members.len()
                || self.fs.data_regions() != self.epoch.regions
            {
                return Err(bad("compaction requires a complete stable pool"));
            }
            self.reconfigure_inner(&[], &[], self.epoch.k, self.epoch.m, Some(0), true)?;
            return self.reclaim_ec_metadata_mounted();
        }
        if self.available.len() != self.epoch.members.len()
            || self.fs.data_regions() != self.epoch.regions
        {
            return Err(bad("compaction requires a complete stable pool"));
        }
        self.fs.rotate()?;
        self.fs.sync()?;
        let free = self
            .fs
            .minimum_backed_free_pages()?
            .ok_or_else(|| bad("repair metadata allocators before compaction"))?;
        // The minimum free count is conservative across members. Include
        // both retained trees and reserve for the staged geometry edit.
        let backed = self
            .metadata_backed_bytes()
            .into_iter()
            .max()
            .ok_or_else(|| bad("missing metadata layout"))?;
        // Size the staging bank for the live graph plus the reclamation
        // reserve. The reserve grows with the arena (up to 32 MiB); a fixed
        // 4 MiB margin is not enough for a large namespace, and the committed
        // edit that publishes the staged bank then fails with ENOSPC even
        // though the copy itself succeeded.
        let needed = compaction_staging_bytes(backed, free);
        self.reconfigure_inner(&[], &[], self.epoch.k, self.epoch.m, Some(needed), true)?;
        self.reclaim_metadata_mounted()
    }
    pub(super) fn reconfigure_inner(
        &mut self,
        add: &[PathBuf],
        remove: &[String],
        k: u32,
        m: u32,
        metadata_bytes: Option<u64>,
        compact: bool,
    ) -> Result<()> {
        if self.uses_block_tree() {
            let _ = (metadata_bytes, compact);
            return self.reconfigure_block_tree_inner(add, remove, k, m);
        }
        if self.uses_ec_metadata() {
            return self.reconfigure_ec_inner(add, remove, k, m, metadata_bytes, compact, None);
        }
        if self.fs.data_regions() != self.epoch.regions {
            return Err(bad(
                "complete pending metadata extension before topology change",
            ));
        }
        if self.available.len() != self.epoch.members.len() {
            return Err(bad("topology change requires all current members"));
        }
        let removed = remove.iter().cloned().collect::<BTreeSet<_>>();
        if removed.len() != remove.len()
            || removed.iter().any(|id| !self.available.contains(id))
            || add.is_empty()
                && removed.is_empty()
                && k == self.epoch.k
                && m == self.epoch.m
                && metadata_bytes.is_none()
        {
            return Err(bad("invalid topology change set"));
        }
        let count = self.epoch.members.len() - removed.len() + add.len();
        if !(1..=LIMIT).contains(&count)
            || k == 0
            || k.checked_add(m).map(|n| n as usize) != Some(count)
        {
            return Err(bad("new layout must use every selected member"));
        }
        if !add.is_empty() || !remove.is_empty() || k != self.epoch.k || m != self.epoch.m {
            self.fs.check_layout_transition()?;
        }
        let mut next = self.epoch.clone();
        next.number = next
            .number
            .checked_add(1)
            .ok_or_else(|| bad("topology epoch exhausted"))?;
        next.previous = self.epoch.members.clone();
        next.replacements.clear();
        next.source = Some(self.fs.metadata_identity());
        next.members.retain(|sb| !removed.contains(&sb.disk_id));
        next.grown_ends.retain(|id, _| !removed.contains(id));
        next.k = k;
        next.m = m;
        let mut ids = Vec::new();
        for path in add {
            if next.next_disk_index > u64::from(u32::MAX) {
                return Err(bad("managed member ID space exhausted"));
            }
            ids.push((format!("disk-{:04}", next.next_disk_index), path.clone()));
            next.next_disk_index += 1;
        }
        let kind = self.backend.backend_kind();
        let added = if ids.is_empty() {
            None
        } else {
            Some(match kind {
                BackendKind::LoopBlock => FileBlockBackend::open_loop_exclusive(ids)?,
                BackendKind::Host => FileBlockBackend::open_host_exclusive(ids)?,
                BackendKind::RawBlock => FileBlockBackend::open_raw_exclusive(ids)?,
            })
        };
        let mut fresh = Vec::new();
        if let Some(added) = &added {
            for d in added.list_devices()? {
                let index = d
                    .device_id
                    .strip_prefix("disk-")
                    .and_then(|v| v.parse::<u32>().ok())
                    .ok_or_else(|| bad("invalid new member ID"))?;
                let mut sb = RawSuperblock::new(
                    self.pool_uuid,
                    Uuid::new_v4(),
                    d.device_id,
                    index,
                    k,
                    m,
                    self.fs.block_size(),
                    d.capacity,
                    self.headers[0].label.clone(),
                )?;
                sb.required_feature_flags = self.headers[0].required_feature_flags;
                super::segmented::provision_header(&mut sb)?;
                fresh.push(sb);
            }
            member_header::preflight_empty(added, &fresh, false)?;
        }
        next.members.extend(fresh.iter().cloned());
        next.members.sort_by(|a, b| a.disk_id.cmp(&b.disk_id));
        if compact {
            super::segmented::plan_stage_minimum(
                &self.epoch,
                &mut next,
                metadata_bytes.ok_or_else(|| bad("missing compaction budget"))?,
            )?;
        } else {
            super::segmented::plan_stage(&self.epoch, &mut next, metadata_bytes)?;
        }
        epochs::encode(&next, &self.headers)?;
        // Confirm removed devices have no live or retired ownership before
        // initializing any new device. The full audit runs again in staging.
        for usage in self.fs.capacity_usage()? {
            if removed.contains(&usage.disk_id) && usage.free != usage.capacity {
                return Err(bad("member must be fully evacuated before removal"));
            }
        }
        let union = if let Some(added) = &added {
            self.backend.join_claimed(added)?
        } else {
            self.backend.clone()
        };
        // All preflight refusals above leave the active configuration usable.
        // Once staging begins, retain the conservative reopen requirement
        // on errors, including an uncertain joint-epoch publication.
        let result = (|| {
            if let Some(added) = &added {
                let added_io = self.io.select(added);
                let catalog = encode_catalog(&self.headers)?;
                member_header::initialize_member_headers(&*added_io, &fresh)?;
                for sb in &fresh {
                    epochs::initialize(&*added_io, sb)?;
                    added_io.write_at(&sb.disk_id, sb.allocator.offset, &catalog)?;
                    added_io.flush_device(&sb.disk_id)?;
                }
            }
            let union_io = self.io.select(&union);
            let mut mappings = self.epoch.segments.clone();
            mappings.extend(next.segments.iter().cloned());
            let mut staged = self.fs.stage_configuration(
                next.active.clone(),
                &next.regions,
                Some(super::segmented::wrap(union_io.clone(), &mappings)),
            )?;
            epochs::publish(&*union_io, &self.headers, &next)?;
            let active = next
                .members
                .iter()
                .map(|s| s.disk_id.clone())
                .collect::<BTreeSet<_>>();
            let backend = union.subset_claimed(&active)?;
            staged.replace_claimed_backend(super::segmented::wrap(
                self.io.select(&backend),
                &next.segments,
            ));
            self.fs = staged;
            self.backend = backend;
            self.epoch = next;
            self.available = active.into_iter().collect();
            self.layout.data_shards = k as usize;
            self.layout.parity_shards = m as usize;
            self.layout.devices = self.available.clone();
            Ok(())
        })();
        if result.is_err() {
            self.fs.fence_configuration();
        }
        result
    }

    /// EC topology/growth path: re-encode the one logical EC metadata tree
    /// into a fresh shard bank, publish the new geometry, then swap the live
    /// backend. `metadata_bytes` is additional *logical* arena bytes for EC
    /// (unlike the per-member staging minimum used by the segmented path).
    /// The old bank stays in `spare_segments` until reclamation.
    #[allow(clippy::too_many_arguments)] // topology, growth, and vote-reserve mode
    pub(super) fn reconfigure_ec_inner(
        &mut self,
        add: &[PathBuf],
        remove: &[String],
        k: u32,
        m: u32,
        metadata_bytes: Option<u64>,
        compact: bool,
        reserve_vote: Option<u64>,
    ) -> Result<()> {
        if self.fs.data_regions() != self.epoch.regions {
            return Err(bad(
                "complete pending metadata extension before topology change",
            ));
        }
        if self.available.len() != self.epoch.members.len() {
            return Err(bad("topology change requires all current members"));
        }
        let removed = remove.iter().cloned().collect::<BTreeSet<_>>();
        if removed.len() != remove.len()
            || removed.iter().any(|id| !self.available.contains(id))
            || add.is_empty()
                && removed.is_empty()
                && k == self.epoch.k
                && m == self.epoch.m
                && metadata_bytes.is_none()
                && reserve_vote.is_none()
        {
            return Err(bad("invalid topology change set"));
        }
        let count = self.epoch.members.len() - removed.len() + add.len();
        if !(1..=LIMIT).contains(&count)
            || k == 0
            || k.checked_add(m).map(|n| n as usize) != Some(count)
        {
            return Err(bad("new layout must use every selected member"));
        }
        if metadata_bytes.is_some_and(|bytes| !bytes.is_multiple_of(4096)) {
            return Err(bad("EC metadata growth must be 4 KiB aligned"));
        }
        // The raw block copy reads the committed arena, so flush any pending
        // metadata before the source backend is opened.
        self.fs.sync()?;
        if !add.is_empty() || !remove.is_empty() || k != self.epoch.k || m != self.epoch.m {
            self.fs.check_layout_transition()?;
        }
        let block_size = self.fs.block_size();
        let old_logical = super::ec_metadata::EcMetadataBackend::logical_len_for(
            &self.epoch,
            self.epoch.k as usize,
            block_size,
        )?;
        let desired = old_logical
            .checked_add(metadata_bytes.unwrap_or(0))
            .ok_or_else(|| bad("EC metadata growth overflow"))?
            .div_ceil(block_size)
            .saturating_mul(block_size);
        let paged_minimum = super::ec_metadata::EcMetadataBackend::span_bytes_for_logical(
            k as usize, block_size, desired,
        )
        .max(8 * 4096)
        .div_ceil(4096)
            * 4096;
        let raw_candidate = !compact && metadata_bytes.is_none();

        let mut next = self.epoch.clone();
        next.number = next
            .number
            .checked_add(1)
            .ok_or_else(|| bad("topology epoch exhausted"))?;
        next.previous = self.epoch.members.clone();
        next.replacements.clear();
        next.members.retain(|sb| !removed.contains(&sb.disk_id));
        next.grown_ends.retain(|id, _| !removed.contains(id));
        next.k = k;
        next.m = m;
        let kind = self.backend.backend_kind();
        let mut ids = Vec::new();
        for path in add {
            if next.next_disk_index > u64::from(u32::MAX) {
                return Err(bad("managed member ID space exhausted"));
            }
            ids.push((format!("disk-{:04}", next.next_disk_index), path.clone()));
            next.next_disk_index += 1;
        }
        let added = if ids.is_empty() {
            None
        } else {
            Some(match kind {
                BackendKind::LoopBlock => FileBlockBackend::open_loop_exclusive(ids)?,
                BackendKind::Host => FileBlockBackend::open_host_exclusive(ids)?,
                BackendKind::RawBlock => FileBlockBackend::open_raw_exclusive(ids)?,
            })
        };
        let mut fresh = Vec::new();
        if let Some(added) = &added {
            for d in added.list_devices()? {
                let index = d
                    .device_id
                    .strip_prefix("disk-")
                    .and_then(|v| v.parse::<u32>().ok())
                    .ok_or_else(|| bad("invalid new member ID"))?;
                let mut sb = RawSuperblock::new(
                    self.pool_uuid,
                    Uuid::new_v4(),
                    d.device_id,
                    index,
                    k,
                    m,
                    block_size,
                    d.capacity,
                    self.headers[0].label.clone(),
                )?;
                sb.required_feature_flags = self.headers[0].required_feature_flags;
                super::segmented::provision_header(&mut sb)?;
                fresh.push(sb);
            }
            member_header::preflight_empty(added, &fresh, false)?;
        }
        next.members.extend(fresh.iter().cloned());
        next.members.sort_by(|a, b| a.disk_id.cmp(&b.disk_id));
        // Same-length topology/reservation changes can copy the logical EC
        // blocks sequentially instead of rewriting the paged tree page by
        // page. Plan the target for exactly the old logical length; if the
        // reuse/rounding makes that impossible, fall back to the paged path.
        let mut raw_copy = false;
        if raw_candidate {
            let required = super::ec_metadata::EcMetadataBackend::span_bytes_for_logical(
                k as usize,
                block_size,
                old_logical,
            );
            let min_map = next.members.iter().try_fold(u64::MAX, |minimum, sb| {
                Ok::<_, ArgosError>(
                    minimum.min(super::segmented::SegmentLayout::initial(sb)?.map.length),
                )
            })?;
            let raw_minimum = required
                .saturating_sub(min_map)
                .max(8 * 4096)
                .div_ceil(4096)
                * 4096;
            let mut candidate = next.clone();
            super::segmented::plan_stage_minimum(&self.epoch, &mut candidate, raw_minimum)?;
            if super::ec_metadata::EcMetadataBackend::logical_len_for(
                &candidate, k as usize, block_size,
            )? == old_logical
            {
                next = candidate;
                raw_copy = true;
            }
        }
        if !raw_copy {
            // Plan a fresh shard bank large enough for the whole logical tree.
            // Its physical extent comes from free data space, so the old bank
            // remains intact until the new epoch is published.
            super::segmented::plan_stage_minimum(&self.epoch, &mut next, paged_minimum)?;
        }
        if let Some(bytes) = reserve_vote {
            super::segmented::plan_vote_storage(&mut next, bytes)?;
        }
        next.source = Some(self.fs.metadata_identity());
        epochs::encode(&next, &self.headers)?;
        for usage in self.fs.capacity_usage()? {
            if removed.contains(&usage.disk_id) && usage.free != usage.capacity {
                return Err(bad("member must be fully evacuated before removal"));
            }
        }
        let union = if let Some(added) = &added {
            self.backend.join_claimed(added)?
        } else {
            self.backend.clone()
        };
        let result = (|| {
            if let Some(added) = &added {
                let added_io = self.io.select(added);
                let catalog = encode_catalog(&self.headers)?;
                member_header::initialize_member_headers(&*added_io, &fresh)?;
                for sb in &fresh {
                    epochs::initialize(&*added_io, sb)?;
                    added_io.write_at(&sb.disk_id, sb.allocator.offset, &catalog)?;
                    added_io.flush_device(&sb.disk_id)?;
                }
            }
            let union_io = self.io.select(&union);
            let next_ids = next
                .members
                .iter()
                .map(|sb| sb.disk_id.clone())
                .collect::<BTreeSet<_>>();
            let target = Arc::new(super::ec_metadata::EcMetadataBackend::open(
                union_io.clone(),
                &next,
                &next_ids,
            )?);
            target.clear_headers()?;
            let arena = target.arena();
            let mut staged = if raw_copy {
                let source_ids = self
                    .epoch
                    .members
                    .iter()
                    .map(|sb| sb.disk_id.clone())
                    .collect::<BTreeSet<_>>();
                let source = super::ec_metadata::EcMetadataBackend::open(
                    self.io.select(&self.backend),
                    &self.epoch,
                    &source_ids,
                )?;
                source.copy_blocks_to(&target)?;
                self.fs
                    .stage_configuration_copied(vec![arena], &next.regions, target)?
            } else {
                self.fs
                    .stage_configuration_disjoint(vec![arena], &next.regions, target)?
            };
            epochs::publish(&*union_io, &self.headers, &next)?;
            let active = next
                .members
                .iter()
                .map(|sb| sb.disk_id.clone())
                .collect::<BTreeSet<_>>();
            let backend = union.subset_claimed(&active)?;
            staged.replace_claimed_backend(Arc::new(super::ec_metadata::EcMetadataBackend::open(
                self.io.select(&backend),
                &next,
                &active,
            )?));
            self.fs = staged;
            self.backend = backend;
            self.epoch = next;
            self.available = active.into_iter().collect();
            self.layout.data_shards = k as usize;
            self.layout.parity_shards = m as usize;
            self.layout.devices = self.available.clone();
            // The immediately previous shard bank stays as the spare until
            // the new epoch is certified. Release any older non-genesis spare
            // now so repeated growth does not accumulate reserved banks.
            // Compaction callers reclaim explicitly so they can report the
            // released bytes.
            if !compact {
                self.reclaim_ec_metadata_mounted()?;
            }
            Ok(())
        })();
        if result.is_err() {
            self.fs.fence_configuration();
        }
        result
    }

    /// Zero-rewrite ZFS-style topology change (add/remove/reshape) for
    /// `BlockTree` pools. Existing metadata blocks keep their self-describing
    /// `BlockPtr` layouts; only the `REGION`/`FREE` delta (~4 blocks) is
    /// written and certified under the new joint epoch!
    fn reconfigure_block_tree_inner(
        &mut self,
        add: &[PathBuf],
        remove: &[String],
        k: u32,
        m: u32,
    ) -> Result<()> {
        if self.fs.data_regions() != self.epoch.regions {
            return Err(bad(
                "complete pending metadata extension before topology change",
            ));
        }
        if self.available.len() != self.epoch.members.len() {
            return Err(bad("topology change requires all current members"));
        }
        let removed = remove.iter().cloned().collect::<BTreeSet<_>>();
        if removed.len() != remove.len()
            || removed.iter().any(|id| !self.available.contains(id))
            || (add.is_empty() && removed.is_empty() && k == self.epoch.k && m == self.epoch.m)
        {
            return Err(bad("invalid topology change set"));
        }
        let count = self.epoch.members.len() - removed.len() + add.len();
        if !(1..=LIMIT).contains(&count)
            || k == 0
            || k.checked_add(m).map(|n| n as usize) != Some(count)
        {
            return Err(bad("new layout must use every selected member"));
        }
        self.fs.check_layout_transition()?;
        self.fs.sync()?;
        // Confirm removed devices have zero owned data AND metadata extents.
        for usage in self.fs.capacity_usage()? {
            if removed.contains(&usage.disk_id) && usage.free != usage.capacity {
                return Err(bad("member must be fully evacuated before removal"));
            }
        }
        let mut next = self.epoch.clone();
        next.number = next
            .number
            .checked_add(1)
            .ok_or_else(|| bad("topology epoch exhausted"))?;
        next.previous = self.epoch.members.clone();
        next.replacements.clear();
        next.source = Some(self.fs.metadata_identity());
        let remove_regions: Vec<DataRegion> = next
            .regions
            .iter()
            .filter(|r| removed.contains(&r.disk_id))
            .cloned()
            .collect();
        next.members.retain(|sb| !removed.contains(&sb.disk_id));
        next.grown_ends.retain(|id, _| !removed.contains(id));
        next.k = k;
        next.m = m;
        let mut ids = Vec::new();
        for path in add {
            if next.next_disk_index > u64::from(u32::MAX) {
                return Err(bad("managed member ID space exhausted"));
            }
            ids.push((format!("disk-{:04}", next.next_disk_index), path.clone()));
            next.next_disk_index += 1;
        }
        let kind = self.backend.backend_kind();
        let added = if ids.is_empty() {
            None
        } else {
            Some(match kind {
                BackendKind::LoopBlock => FileBlockBackend::open_loop_exclusive(ids)?,
                BackendKind::Host => FileBlockBackend::open_host_exclusive(ids)?,
                BackendKind::RawBlock => FileBlockBackend::open_raw_exclusive(ids)?,
            })
        };
        let mut fresh = Vec::new();
        let mut add_regions = Vec::new();
        if let Some(added) = &added {
            for d in added.list_devices()? {
                let index = d
                    .device_id
                    .strip_prefix("disk-")
                    .and_then(|v| v.parse::<u32>().ok())
                    .ok_or_else(|| bad("invalid new member ID"))?;
                let mut sb = RawSuperblock::new(
                    self.pool_uuid,
                    Uuid::new_v4(),
                    d.device_id,
                    index,
                    k,
                    m,
                    self.fs.block_size(),
                    d.capacity,
                    self.headers[0].label.clone(),
                )?;
                sb.required_feature_flags = self.headers[0].required_feature_flags;
                set_metadata_length(
                    &mut sb,
                    crate::storage::raw::paged_metadata::block_tree::ROOT_RING_SIZE,
                )?;
                add_regions.push(DataRegion {
                    disk_id: sb.disk_id.clone(),
                    start: sb.data.offset,
                    end: sb.data.offset + sb.data.length,
                    block_size: 4096,
                    additional: Vec::new(),
                });
                fresh.push(sb);
            }
            member_header::preflight_empty(added, &fresh, false)?;
        }
        next.members.extend(fresh.iter().cloned());
        next.members.sort_by(|a, b| a.disk_id.cmp(&b.disk_id));
        next.segments.clear();
        next.spare_segments.clear();
        next.active = next
            .members
            .iter()
            .map(|sb| Arena {
                disk_id: sb.disk_id.clone(),
                offset: sb.metadata.offset,
                length: sb.metadata.length,
            })
            .collect();
        let mut regions_by_id: BTreeMap<String, DataRegion> = self
            .epoch
            .regions
            .iter()
            .filter(|r| !removed.contains(&r.disk_id))
            .map(|r| (r.disk_id.clone(), r.clone()))
            .collect();
        for r in &add_regions {
            regions_by_id.insert(r.disk_id.clone(), r.clone());
        }
        next.regions = next
            .members
            .iter()
            .map(|sb| {
                regions_by_id
                    .get(&sb.disk_id)
                    .cloned()
                    .ok_or_else(|| bad("missing next block-tree region"))
            })
            .collect::<Result<Vec<_>>>()?;
        epochs::encode(&next, &self.headers)?;
        let union = if let Some(added) = &added {
            self.backend.join_claimed(added)?
        } else {
            self.backend.clone()
        };
        let result = (|| {
            if let Some(added) = &added {
                let added_io = self.io.select(added);
                let catalog = encode_catalog(&self.headers)?;
                member_header::initialize_member_headers(&*added_io, &fresh)?;
                for sb in &fresh {
                    epochs::initialize(&*added_io, sb)?;
                    added_io.write_at(&sb.disk_id, sb.allocator.offset, &catalog)?;
                    added_io.flush_device(&sb.disk_id)?;
                }
            }
            let union_io = self.io.select(&union);
            let staged_root = self.fs.stage_block_tree_topology(
                &*union_io,
                next.number,
                &next.active,
                &add_regions,
                &remove_regions,
                &[],
            )?;
            epochs::publish(&*union_io, &self.headers, &next)?;
            let active = next
                .members
                .iter()
                .map(|sb| sb.disk_id.clone())
                .collect::<BTreeSet<_>>();
            let backend = union.subset_claimed(&active)?;
            let next_available: Vec<String> = active.into_iter().collect();
            let mut next_layout = self.layout.clone();
            next_layout.data_shards = k as usize;
            next_layout.parity_shards = m as usize;
            next_layout.devices = next_available.clone();
            self.fs.activate_block_tree_topology(
                self.io.select(&backend),
                next.number,
                next.active.clone(),
                next.regions.clone(),
                staged_root,
                &next_layout,
            )?;
            self.backend = backend;
            self.epoch = next;
            self.available = next_available;
            self.layout = next_layout;
            Ok(())
        })();
        if result.is_err() {
            self.fs.fence_configuration();
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::compaction_staging_bytes;

    #[test]
    fn compaction_staging_includes_reserve_and_publication_margin() {
        const MIB: u64 = 1024 * 1024;
        let backed = 3 * 1024 * MIB;
        let free = 128 * MIB / 4096;
        assert_eq!(
            compaction_staging_bytes(backed, free),
            backed - 128 * MIB + 32 * MIB + 4 * MIB
        );
        assert_eq!(compaction_staging_bytes(64 * MIB, 256), 68 * MIB);
    }
}
