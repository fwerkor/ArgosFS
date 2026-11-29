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
        let report = self.replace_missing_inner(vec![(disk.into(), path)])?;
        Ok((self, report))
    }
    pub(crate) fn replace_missing_mounted(
        &mut self,
        disk: &str,
        path: PathBuf,
    ) -> Result<ReplacementReport> {
        self.replace_missing_members_mounted(vec![(disk.into(), path)])
    }
    pub(crate) fn replace_missing_members_mounted(
        &mut self,
        replacements: Vec<(String, PathBuf)>,
    ) -> Result<ReplacementReport> {
        let result = self.replace_missing_inner(replacements);
        if result.is_err() {
            self.fs.fence_configuration();
        }
        result
    }
    /// Replace all missing logical slots in one joint epoch. Reconstruct
    /// every shard from the original surviving devices before publication.
    pub fn replace_missing_members(
        mut self,
        replacements: Vec<(String, PathBuf)>,
    ) -> Result<(Self, ReplacementReport)> {
        let report = self.replace_missing_inner(replacements)?;
        Ok((self, report))
    }
    fn replace_missing_inner(
        &mut self,
        replacements: Vec<(String, PathBuf)>,
    ) -> Result<ReplacementReport> {
        let segmented = !self.epoch.segments.is_empty();
        if self.fs.data_regions() != self.epoch.regions {
            return Err(bad(
                "complete pending metadata extension before replacement",
            ));
        }
        let missing = self
            .epoch
            .members
            .iter()
            .filter(|s| !self.available.contains(&s.disk_id))
            .map(|s| s.disk_id.clone())
            .collect::<BTreeSet<_>>();
        let ids = replacements
            .iter()
            .map(|(id, _)| id.clone())
            .collect::<BTreeSet<_>>();
        if missing.is_empty()
            || missing != ids
            || ids.len() != replacements.len()
            || self.available.len() <= self.epoch.members.len() / 2
        {
            return Err(bad(
                "replacement requires exactly the missing member set and an old majority",
            ));
        }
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
        let mut next = if segmented {
            let mut next = self.epoch.clone();
            next.number = next
                .number
                .checked_add(1)
                .ok_or_else(|| bad("replacement epoch exhausted"))?;
            next.previous = self.epoch.members.clone();
            next.source = Some(self.fs.metadata_identity());
            super::segmented::plan_stage(&self.epoch, &mut next, None)?;
            next
        } else {
            self.plan_growth_mode(size, true)?
        };
        let destination = match self.backend.backend_kind() {
            BackendKind::LoopBlock => FileBlockBackend::open_loop_exclusive(replacements)?,
            BackendKind::RawBlock => FileBlockBackend::open_raw_exclusive(replacements)?,
            _ => return Err(bad("unsupported replacement backend")),
        };
        let mut fresh = Vec::new();
        for sb in next
            .members
            .iter_mut()
            .filter(|sb| ids.contains(&sb.disk_id))
        {
            let capacity = destination.capacity(&sb.disk_id)?;
            if sb.backup_superblock_offset.checked_add(BACKUP_REGION_SIZE) != Some(capacity) {
                return Err(bad("replacement requires the same aligned device capacity"));
            }
            sb.device_uuid = Uuid::new_v4();
            fresh.push(sb.clone());
        }
        store::preflight_devices_empty(&destination, &fresh, false)?;
        next.replacements = ids.clone();
        epochs::encode(&next, &self.headers)?;
        // None of the new devices is admitted as a source. In particular,
        // rebuilding the first member cannot mask a second lost shard.
        let mut report = ReplacementReport::default();
        for disk in &ids {
            let r = self.fs.rebuild_missing_member(disk, &destination)?;
            report.objects = report
                .objects
                .checked_add(r.objects)
                .ok_or_else(|| bad("replacement count overflow"))?;
            report.bytes = report
                .bytes
                .checked_add(r.bytes)
                .ok_or_else(|| bad("replacement byte count overflow"))?;
            report.retired_extents_skipped = report
                .retired_extents_skipped
                .checked_add(r.retired_extents_skipped)
                .ok_or_else(|| bad("replacement count overflow"))?;
        }
        store::initialize_member_headers(&destination, &fresh)?;
        let catalog = encode_catalog(&self.headers)?;
        for sb in &fresh {
            epochs::initialize(&destination, sb)?;
            destination.write_at(&sb.disk_id, sb.allocator.offset, &catalog)?;
            destination.flush_device(&sb.disk_id)?;
        }
        let union = self.backend.join_claimed(&destination)?;
        let mut mappings = self.epoch.segments.clone();
        mappings.extend(next.segments.iter().cloned());
        let mut staged = self.fs.stage_replacement(
            next.active.clone(),
            &next.regions,
            super::segmented::wrap(Arc::new(union.clone()), &mappings),
        )?;
        epochs::publish(&union, &self.headers, &next)?;
        staged.replace_claimed_backend(super::segmented::wrap(
            Arc::new(union.clone()),
            &next.segments,
        ));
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
