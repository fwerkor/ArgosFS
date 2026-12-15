//! Zero-rewrite joint-quorum reconfiguration under the union of local device
//! leases. Existing data and metadata blocks keep their self-describing
//! `BlockPtr` layouts; removed members must be fully evacuated before removal.
use super::epochs;
use super::*;

impl ManagedPool {
    /// Add new devices and/or remove completely evacuated old members.
    /// The selected new layout applies to future data and metadata writes only.
    /// All current members and the new devices must be locally available.
    /// Any failure after staging requires reopening the supplied union.
    pub fn reconfigure(
        mut self,
        add: &[PathBuf],
        remove: &[String],
        k: u32,
        m: u32,
    ) -> Result<Self> {
        self.reconfigure_mounted(add, remove, k, m)?;
        Ok(self)
    }

    pub fn reconfigure_mounted(
        &mut self,
        add: &[PathBuf],
        remove: &[String],
        k: u32,
        m: u32,
    ) -> Result<()> {
        if self.fs.data_regions() != self.epoch.regions {
            return Err(bad(
                "complete pending topology transition before reconfiguration",
            ));
        }
        if self.epoch.vdevs.len() != 1 {
            return Err(bad(
                "multi-vdev pool requires add-vdev/remove-vdev reconfiguration",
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
        next.vdevs = vec![Vdev {
            id: 0,
            data_shards: k,
            parity_shards: m,
            devices: next.members.iter().map(|sb| sb.disk_id.clone()).collect(),
        }];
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
            self.refresh_vdev_layouts()?;
            Ok(())
        })();
        if result.is_err() {
            self.fs.fence_configuration();
        }
        result
    }
}

impl ManagedPool {
    /// Add one new independent `k + m` vdev to a live complete pool. Existing
    /// blocks keep their self-describing layouts; new metadata and data blocks
    /// become eligible for weighted placement across all vdevs.
    pub fn add_vdev(mut self, paths: &[PathBuf], k: u32, m: u32) -> Result<Self> {
        self.add_vdev_mounted(paths, k, m)?;
        Ok(self)
    }

    pub fn add_vdev_mounted(&mut self, paths: &[PathBuf], k: u32, m: u32) -> Result<()> {
        if self.fs.data_regions() != self.epoch.regions {
            return Err(bad(
                "complete pending topology transition before adding a vdev",
            ));
        }
        if self.available.len() != self.epoch.members.len() {
            return Err(bad("adding a vdev requires all current members"));
        }
        if paths.is_empty()
            || k == 0
            || k.checked_add(m).map(|n| n as usize) != Some(paths.len())
            || self.epoch.members.len() + paths.len() > LIMIT
        {
            return Err(bad("new vdev must specify distinct k+m devices"));
        }
        self.fs.check_layout_transition()?;
        self.fs.sync()?;
        let mut next = self.epoch.clone();
        next.number = next
            .number
            .checked_add(1)
            .ok_or_else(|| bad("topology epoch exhausted"))?;
        next.previous = self.epoch.members.clone();
        next.replacements.clear();
        next.source = Some(self.fs.metadata_identity());
        let vdev_id = next.vdevs.iter().map(|v| v.id).max().unwrap_or(0) + 1;
        let mut ids = Vec::new();
        for path in paths {
            if next.next_disk_index > u64::from(u32::MAX) {
                return Err(bad("managed member ID space exhausted"));
            }
            ids.push((format!("disk-{:04}", next.next_disk_index), path.clone()));
            next.next_disk_index += 1;
        }
        let kind = self.backend.backend_kind();
        let added = match kind {
            BackendKind::LoopBlock => FileBlockBackend::open_loop_exclusive(ids)?,
            BackendKind::Host => FileBlockBackend::open_host_exclusive(ids)?,
            BackendKind::RawBlock => FileBlockBackend::open_raw_exclusive(ids)?,
        };
        let mut fresh = Vec::new();
        let mut add_regions = Vec::new();
        for d in added.list_devices()? {
            let index = d
                .device_id
                .strip_prefix("disk-")
                .and_then(|v| v.parse::<u32>().ok())
                .ok_or_else(|| bad("invalid new member ID"))?;
            let mut sb = super::RawSuperblock::new(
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
            sb.vdev_index = vdev_id;
            sb.required_feature_flags = self.headers[0].required_feature_flags;
            super::set_metadata_length(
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
        crate::storage::raw::member_header::preflight_empty(&added, &fresh, false)?;
        next.members.extend(fresh.iter().cloned());
        next.members.sort_by(|a, b| a.disk_id.cmp(&b.disk_id));
        let mut new_devices: Vec<String> = fresh.iter().map(|s| s.disk_id.clone()).collect();
        new_devices.sort();
        next.vdevs.push(super::Vdev {
            id: vdev_id,
            data_shards: k,
            parity_shards: m,
            devices: new_devices,
        });
        next.vdevs.sort_by_key(|v| v.id);
        next.active = next
            .members
            .iter()
            .map(|sb| super::Arena {
                disk_id: sb.disk_id.clone(),
                offset: sb.metadata.offset,
                length: sb.metadata.length,
            })
            .collect();
        let mut regions_by_id: BTreeMap<String, DataRegion> = self
            .epoch
            .regions
            .iter()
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
        super::epochs::encode(&next, &self.headers)?;
        let union = self.backend.join_claimed(&added)?;
        let result = (|| {
            let added_io = self.io.select(&added);
            let catalog = super::encode_catalog(&self.headers)?;
            crate::storage::raw::member_header::initialize_member_headers(&*added_io, &fresh)?;
            for sb in &fresh {
                super::epochs::initialize(&*added_io, sb)?;
                added_io.write_at(&sb.disk_id, sb.allocator.offset, &catalog)?;
                added_io.flush_device(&sb.disk_id)?;
            }
            let union_io = self.io.select(&union);
            let staged_root = self.fs.stage_block_tree_topology(
                &*union_io,
                next.number,
                &next.active,
                &add_regions,
                &[],
                &[],
            )?;
            super::epochs::publish(&*union_io, &self.headers, &next)?;
            let active = next
                .members
                .iter()
                .map(|sb| sb.disk_id.clone())
                .collect::<BTreeSet<_>>();
            let backend = union.subset_claimed(&active)?;
            let next_available: Vec<String> = active.into_iter().collect();
            let next_layout = self.layout.clone();
            self.fs.activate_block_tree_topology(
                self.io.select(&backend),
                next.number,
                next.root_arenas(),
                next.regions.clone(),
                staged_root,
                &next_layout,
            )?;
            self.backend = backend;
            self.epoch = next;
            self.available = next_available;
            self.refresh_vdev_layouts()?;
            Ok(())
        })();
        if result.is_err() {
            self.fs.fence_configuration();
        }
        result
    }
}
