//! Offline joint-quorum reconfiguration under the union of local device
//! leases. The old data owners must be evacuated before removal; surviving
//! object and snapshot identities are transferred without re-encoding.
use super::epochs;
use super::*;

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
        self.reconfigure_inner(add, remove, k, m, metadata_bytes)?;
        Ok(self)
    }
    pub(crate) fn reconfigure_mounted(
        &mut self,
        add: &[PathBuf],
        remove: &[String],
        k: u32,
        m: u32,
        metadata_bytes: Option<u64>,
    ) -> Result<()> {
        let result = self.reconfigure_inner(add, remove, k, m, metadata_bytes);
        if result.is_err() {
            self.fs.fence_configuration();
        }
        result
    }
    fn reconfigure_inner(
        &mut self,
        add: &[PathBuf],
        remove: &[String],
        k: u32,
        m: u32,
        metadata_bytes: Option<u64>,
    ) -> Result<()> {
        let segmented = !self.epoch.segments.is_empty();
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
            || add.is_empty() && removed.is_empty()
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
        let size = metadata_bytes.unwrap_or(0).max(
            self.epoch
                .active
                .iter()
                .map(|a| a.length)
                .max()
                .unwrap_or(0),
        );
        if size < 4096 * 8 || !size.is_multiple_of(4096) {
            return Err(bad("metadata arena size must be page-aligned"));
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
        next.k = k;
        next.m = m;
        let mut ids = Vec::new();
        for path in add {
            if next.next_disk_index >= 10000 {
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
                BackendKind::RawBlock => FileBlockBackend::open_raw_exclusive(ids)?,
                _ => return Err(bad("invalid topology backend")),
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
                    65536,
                    d.capacity,
                    self.headers[0].label.clone(),
                )?;
                sb.required_feature_flags = self.headers[0].required_feature_flags;
                fresh.push(sb);
            }
            store::preflight_devices_empty(added, &fresh, false)?;
        }
        next.members.extend(fresh.iter().cloned());
        next.members.sort_by(|a, b| a.disk_id.cmp(&b.disk_id));
        if segmented {
            super::segmented::plan_stage(&self.epoch, &mut next, metadata_bytes)?;
        } else {
            next.active.clear();
            next.alternate.clear();
            next.regions.clear();
            let reserve = size
                .checked_mul(2)
                .ok_or_else(|| bad("metadata reserve overflow"))?;
            for sb in &next.members {
                let old = self.epoch.regions.iter().find(|r| r.disk_id == sb.disk_id);
                let mut region = old.cloned().unwrap_or(DataRegion {
                    disk_id: sb.disk_id.clone(),
                    start: sb.data.offset,
                    end: sb.data.offset + sb.data.length,
                    block_size: 4096,
                });
                if let Some(alternate) = self
                    .epoch
                    .alternate
                    .iter()
                    .find(|a| a.disk_id == sb.disk_id && a.length >= size)
                {
                    next.active.push(alternate.clone());
                    next.alternate.push(
                        self.epoch
                            .active
                            .iter()
                            .find(|a| a.disk_id == sb.disk_id)
                            .ok_or_else(|| bad("missing prior arena"))?
                            .clone(),
                    );
                } else {
                    let start = region
                        .end
                        .checked_sub(reserve)
                        .filter(|s| *s > region.start)
                        .ok_or_else(|| {
                            bad("insufficient contiguous data tail for topology staging")
                        })?;
                    next.active.push(Arena {
                        disk_id: sb.disk_id.clone(),
                        offset: start,
                        length: size,
                    });
                    next.alternate.push(Arena {
                        disk_id: sb.disk_id.clone(),
                        offset: start + size,
                        length: size,
                    });
                    region.end = start;
                }
                next.regions.push(region);
            }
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
        if let Some(added) = &added {
            let catalog = encode_catalog(&self.headers)?;
            store::initialize_member_headers(added, &fresh)?;
            for sb in &fresh {
                epochs::initialize(added, sb)?;
                added.write_at(&sb.disk_id, sb.allocator.offset, &catalog)?;
                added.flush_device(&sb.disk_id)?;
            }
        }
        let mut mappings = self.epoch.segments.clone();
        mappings.extend(next.segments.iter().cloned());
        let mut staged = self.fs.stage_configuration(
            next.active.clone(),
            &next.regions,
            Some(super::segmented::wrap(Arc::new(union.clone()), &mappings)),
        )?;
        epochs::publish(&union, &self.headers, &next)?;
        let active = next
            .members
            .iter()
            .map(|s| s.disk_id.clone())
            .collect::<BTreeSet<_>>();
        let backend = union.subset_claimed(&active)?;
        staged.replace_claimed_backend(super::segmented::wrap(
            Arc::new(backend.clone()),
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
    }
}
