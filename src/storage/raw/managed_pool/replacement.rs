//! Replace a missing physical member without changing the logical shard
//! slot. The old UUID remains fenced by an identity-bound joint epoch.
use super::epochs;
use super::*;
use crate::storage::raw::paged_metadata::objects::ReplacementReport;

impl ManagedPool {
    /// Exactly one missing member, with an old metadata majority and
    /// sufficient surviving shards for every current object. All surviving
    /// members remain leased. The replacement must be a blank device with
    /// the same usable geometry. Errors never authorize the new UUID.
    pub fn replace_missing(
        mut self,
        disk: &str,
        path: PathBuf,
    ) -> Result<(Self, ReplacementReport)> {
        let report = self.replace_missing_inner(disk, path)?;
        Ok((self, report))
    }
    pub(crate) fn replace_missing_mounted(
        &mut self,
        disk: &str,
        path: PathBuf,
    ) -> Result<ReplacementReport> {
        let result = self.replace_missing_inner(disk, path);
        if result.is_err() {
            self.fs.fence_configuration();
        }
        result
    }
    fn replace_missing_inner(&mut self, disk: &str, path: PathBuf) -> Result<ReplacementReport> {
        if self.available.len() + 1 != self.epoch.members.len()
            || self.available.len() <= self.epoch.members.len() / 2
            || self.available.iter().any(|id| id == disk)
        {
            return Err(bad(
                "replacement requires exactly one missing member and an old majority",
            ));
        }
        let old = self
            .epoch
            .members
            .iter()
            .find(|s| s.disk_id == disk)
            .cloned()
            .ok_or_else(|| bad("unknown missing member"))?;
        if self.fs.evacuation_progress()?.is_some_and(|p| !p.complete)
            || self.fs.scrub_progress()?.is_some_and(|p| !p.complete)
        {
            return Err(bad("finish or cancel maintenance before replacement"));
        }
        for (_, result) in self.fs.repair_metadata_members()? {
            result.map_err(ArgosError::Message)?;
        }
        self.fs.sync()?;
        self.fs.audit()?;
        let size = self
            .epoch
            .active
            .iter()
            .map(|a| a.length)
            .max()
            .ok_or_else(|| bad("missing arena"))?;
        let mut next = self.plan_growth_mode(size, true)?;
        let destination = match self.backend.backend_kind() {
            BackendKind::LoopBlock => {
                FileBlockBackend::open_loop_exclusive(vec![(disk.into(), path)])?
            }
            BackendKind::RawBlock => {
                FileBlockBackend::open_raw_exclusive(vec![(disk.into(), path)])?
            }
            _ => return Err(bad("unsupported replacement backend")),
        };
        let capacity = destination.capacity(&disk.to_string())?;
        if old.backup_superblock_offset.checked_add(BACKUP_REGION_SIZE) != Some(capacity) {
            return Err(bad("replacement requires the same aligned device capacity"));
        }
        let mut fresh = old.clone();
        fresh.device_uuid = Uuid::new_v4();
        store::preflight_devices_empty(&destination, std::slice::from_ref(&fresh), false)?;
        next.members
            .iter_mut()
            .find(|s| s.disk_id == disk)
            .unwrap()
            .device_uuid = fresh.device_uuid;
        next.replacement = Some(disk.into());
        next.validate(&self.headers)?;
        // Rebuild against the original authority. The replacement is not
        // part of the active backend and cannot be selected as a source.
        // Publish its identity only after all current shard bytes verify.
        let report = self.fs.rebuild_missing_member(disk, &destination)?;
        store::initialize_member_headers(&destination, std::slice::from_ref(&fresh))?;
        epochs::initialize(&destination, &fresh)?;
        destination.write_at(
            &fresh.disk_id,
            fresh.allocator.offset,
            &encode_catalog(&self.headers)?,
        )?;
        destination.flush_device(&fresh.disk_id)?;
        let union = self.backend.join_claimed(&destination)?;
        let staged = self.fs.stage_replacement(
            next.active.clone(),
            &next.regions,
            Arc::new(union.clone()),
        )?;
        epochs::publish(&union, &self.headers, &next)?;
        self.fs = staged;
        self.backend = union;
        self.epoch = next;
        self.available = self
            .epoch
            .members
            .iter()
            .map(|s| s.disk_id.clone())
            .collect();
        Ok(report)
    }
}
