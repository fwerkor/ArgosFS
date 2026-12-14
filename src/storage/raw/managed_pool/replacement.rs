//! Replace a missing or present physical member without changing the logical
//! shard slot. The old UUID remains fenced by an identity-bound joint epoch.
use super::epochs;
use super::*;
use crate::storage::raw::paged_metadata::objects::ReplacementReport;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SlotReplaceMode {
    Present,
    Missing,
}

impl ManagedPool {
    /// Preserve every member's logical slot and rebuild only the replacement
    /// device. The old device and all other members keep their geometry.
    pub fn replace_present(self, disk: &str, path: PathBuf) -> Result<(Self, ReplacementReport)> {
        self.replace_slot_members(vec![(disk.into(), path)], SlotReplaceMode::Present)
    }

    pub fn replace_present_members(
        self,
        replacements: Vec<(String, PathBuf)>,
    ) -> Result<(Self, ReplacementReport)> {
        self.replace_slot_members(replacements, SlotReplaceMode::Present)
    }

    /// Dispatch one physical card to the present or missing slot-preserving
    /// path. The caller does not need to know whether the old device is
    /// readable before starting the operation.
    pub fn replace_member(self, disk: &str, path: PathBuf) -> Result<(Self, ReplacementReport)> {
        let mode = if self.available.iter().any(|id| id == disk) {
            SlotReplaceMode::Present
        } else {
            SlotReplaceMode::Missing
        };
        self.replace_slot_members(vec![(disk.into(), path)], mode)
    }

    pub fn replace_missing(self, disk: &str, path: PathBuf) -> Result<(Self, ReplacementReport)> {
        self.replace_slot_members(vec![(disk.into(), path)], SlotReplaceMode::Missing)
    }

    /// Replace missing slots in place, reconstructing every metadata and data
    /// shard before publishing the joint epoch.
    pub fn replace_missing_members(
        self,
        replacements: Vec<(String, PathBuf)>,
    ) -> Result<(Self, ReplacementReport)> {
        self.replace_slot_members(replacements, SlotReplaceMode::Missing)
    }

    fn replace_slot_members(
        mut self,
        replacements: Vec<(String, PathBuf)>,
        mode: SlotReplaceMode,
    ) -> Result<(Self, ReplacementReport)> {
        // An active plain background scrub (e.g. started by Autopilot before a
        // member failed) must not deadlock slot-preserving member replacement:
        // slot replacement preserves member IDs, offsets, and layouts. Active
        // rekey, plaintext-conversion, and evacuation sweeps remain blocked.
        if self
            .fs
            .scrub_progress()?
            .is_some_and(|p| !p.complete && !p.converting && p.rekey_epoch.is_none())
        {
            self.fs.cancel_scrub()?;
        }
        self.fs.check_layout_transition()?;
        if self.fs.data_regions() != self.epoch.regions {
            return Err(bad(
                "complete pending topology transition before replacement",
            ));
        }
        let ids = replacements
            .iter()
            .map(|(id, _)| id.clone())
            .collect::<BTreeSet<_>>();
        if ids.is_empty()
            || ids.len() != replacements.len()
            || ids
                .iter()
                .any(|id| !self.epoch.members.iter().any(|sb| &sb.disk_id == id))
        {
            return Err(bad("replacement names an unknown member"));
        }
        let present = ids
            .iter()
            .filter(|id| self.available.contains(id))
            .cloned()
            .collect::<BTreeSet<_>>();
        match mode {
            SlotReplaceMode::Present => {
                if present != ids || self.available.len() != self.epoch.members.len() {
                    return Err(bad(
                        "present-member replacement requires every current member",
                    ));
                }
            }
            SlotReplaceMode::Missing => {
                let missing = self
                    .epoch
                    .members
                    .iter()
                    .filter(|s| !self.available.contains(&s.disk_id))
                    .map(|s| s.disk_id.clone())
                    .collect::<BTreeSet<_>>();
                if !present.is_empty()
                    || missing != ids
                    || self.available.len() <= self.epoch.members.len() / 2
                {
                    return Err(bad(
                        "replacement requires exactly the missing member set and an old majority",
                    ));
                }
            }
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
        let kind = self.backend.backend_kind();
        let destination = match kind {
            BackendKind::LoopBlock => FileBlockBackend::open_loop_exclusive(replacements.clone())?,
            BackendKind::Host => FileBlockBackend::open_host_exclusive(replacements.clone())?,
            BackendKind::RawBlock => FileBlockBackend::open_raw_exclusive(replacements.clone())?,
        };
        let mut next = self.epoch.clone();
        next.number = next
            .number
            .checked_add(1)
            .ok_or_else(|| bad("replacement epoch exhausted"))?;
        next.previous = self.epoch.members.clone();
        next.source = Some(self.fs.metadata_identity());
        let mut fresh = Vec::new();
        for sb in next
            .members
            .iter_mut()
            .filter(|sb| ids.contains(&sb.disk_id))
        {
            let capacity = destination.capacity(&sb.disk_id)?;
            if capacity < super::geometry::admitted_capacity(&self.epoch, sb)? {
                return Err(bad(
                    "replacement must fit the complete certified member capacity",
                ));
            }
            sb.device_uuid = Uuid::new_v4();
            fresh.push(sb.clone());
        }
        next.replacements = ids.clone();
        member_header::preflight_empty(&destination, &fresh, false)?;
        epochs::encode(&next, &self.headers)?;
        if self.io.is_decorated() {
            self.fs
                .pin_replacement_source(Arc::new(self.backend.clone()));
        }
        let destination_io = self.io.select(&destination);
        let catalog = encode_catalog(&self.headers)?;
        member_header::initialize_member_headers(&*destination_io, &fresh)?;
        for sb in &fresh {
            epochs::initialize(&*destination_io, sb)?;
            destination_io.write_at(&sb.disk_id, sb.allocator.offset, &catalog)?;
            destination_io.flush_device(&sb.disk_id)?;
        }
        let mut report = ReplacementReport::default();
        for id in &ids {
            let arena = next
                .active
                .iter()
                .find(|arena| &arena.disk_id == id)
                .cloned()
                .ok_or_else(|| bad("replacement block-tree root ring is missing"))?;
            let meta_report = self.fs.rebuild_member_metadata_shards(
                id,
                arena,
                &*destination_io,
                mode == SlotReplaceMode::Present,
            )?;
            report.bytes = report
                .bytes
                .checked_add(meta_report.bytes)
                .ok_or_else(|| bad("replacement byte count overflow"))?;
            let r = match mode {
                SlotReplaceMode::Present => self.fs.copy_member_shards(id, &*destination_io)?,
                SlotReplaceMode::Missing => self.fs.rebuild_missing_member(id, &*destination_io)?,
            };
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
        let union = self.backend.with_claimed_replacements(&destination)?;
        let union_io = self.io.select(&union);
        epochs::publish(&*union_io, &self.headers, &next)?;
        let mut paths = self
            .backend
            .list_devices()?
            .into_iter()
            .map(|device| (device.device_id, device.path))
            .collect::<BTreeMap<_, _>>();
        for (id, path) in &replacements {
            paths.insert(id.clone(), path.clone());
        }
        let ordered = next
            .members
            .iter()
            .map(|sb| {
                paths
                    .get(&sb.disk_id)
                    .cloned()
                    .ok_or_else(|| bad("replacement device path is missing"))
            })
            .collect::<Result<Vec<_>>>()?;
        drop(union_io);
        drop(union);
        drop(destination_io);
        drop(destination);
        self.io.release(&self.backend)?;
        drop(self);
        let pool = ManagedPool::open(kind, &ordered, false)?;
        Ok((pool, report))
    }
}

#[cfg(test)]
mod slot_replacement_tests {
    use super::*;
    use crate::storage::raw::paged_metadata::objects::NamespaceKind;

    fn fixture() -> (tempfile::TempDir, Vec<PathBuf>, ManagedPool) {
        let dir = tempfile::tempdir().unwrap();
        let paths = (0..3)
            .map(|i| {
                let path = dir.path().join(format!("{i}.img"));
                std::fs::File::create(&path)
                    .unwrap()
                    .set_len(96 * 1024 * 1024)
                    .unwrap();
                path
            })
            .collect::<Vec<_>>();
        let pool =
            ManagedPool::format(BackendKind::LoopBlock, &paths, 2, 1, "slot-replace").unwrap();
        (dir, paths, pool)
    }

    fn seed(pool: &mut ManagedPool) -> u64 {
        let id = pool
            .fs
            .create("live", 1, b"file", NamespaceKind::File, 0o600, 0, 0)
            .unwrap();
        pool.fs
            .write_at("live", id, 0, b"historic", &pool.layout)
            .unwrap();
        pool.fs.fork_view("live", "saved", false).unwrap();
        pool.fs
            .write_at("live", id, 0, b"current!", &pool.layout)
            .unwrap();
        id
    }

    #[test]
    fn present_slot_replacement_preserves_layout_and_history() {
        let (dir, paths, mut pool) = fixture();
        let id = seed(&mut pool);
        let old_regions = pool.epoch.regions.clone();
        let old_uuid = pool.epoch.members[0].device_uuid;
        let replacement = dir.path().join("replacement.img");
        std::fs::File::create(&replacement)
            .unwrap()
            .set_len(96 * 1024 * 1024)
            .unwrap();
        let (pool, report) = pool
            .replace_present("disk-0000", replacement.clone())
            .unwrap();
        assert!(report.objects > 0);
        assert_eq!(pool.epoch.members.len(), 3);
        assert_eq!(pool.epoch.k, 2);
        assert_eq!(pool.epoch.m, 1);
        assert_eq!(pool.epoch.regions, old_regions);
        assert_eq!(pool.available.len(), 3);
        assert_ne!(pool.epoch.members[0].device_uuid, old_uuid);
        assert_eq!(pool.epoch.members[0].disk_id, "disk-0000");
        assert_eq!(pool.fs.read_at("live", id, 0, 100).unwrap(), b"current!");
        assert_eq!(pool.fs.read_at("saved", id, 0, 100).unwrap(), b"historic");
        pool.fs.audit().unwrap();
        drop(pool);
        let mut active = vec![replacement, paths[1].clone(), paths[2].clone()];
        let pool = ManagedPool::open(BackendKind::LoopBlock, &active, false).unwrap();
        assert_eq!(pool.fs.read_at("live", id, 0, 100).unwrap(), b"current!");
        assert_eq!(pool.fs.read_at("saved", id, 0, 100).unwrap(), b"historic");
        pool.fs.audit().unwrap();
        // The retired incarnation is never reopened as a second writer.
        assert!(ManagedPool::open(BackendKind::LoopBlock, &paths, false).is_err());
        active.clear();
    }

    #[test]
    fn missing_slot_replacement_preserves_layout_and_history() {
        let (dir, paths, mut pool) = fixture();
        let id = seed(&mut pool);
        let old_regions = pool.epoch.regions.clone();
        drop(pool);
        let pool = ManagedPool::open(BackendKind::LoopBlock, &paths[1..], true).unwrap();
        let replacement = dir.path().join("replacement.img");
        std::fs::File::create(&replacement)
            .unwrap()
            .set_len(96 * 1024 * 1024)
            .unwrap();
        let (pool, report) = pool
            .replace_missing("disk-0000", replacement.clone())
            .unwrap();
        assert!(report.objects > 0);
        assert_eq!(pool.epoch.regions, old_regions);
        assert_eq!(pool.fs.read_at("live", id, 0, 100).unwrap(), b"current!");
        assert_eq!(pool.fs.read_at("saved", id, 0, 100).unwrap(), b"historic");
        pool.fs.audit().unwrap();
    }

    #[test]
    fn present_slot_replacement_rejects_a_smaller_device_before_writing() {
        let (dir, paths, mut pool) = fixture();
        let id = seed(&mut pool);
        let replacement = dir.path().join("small.img");
        std::fs::File::create(&replacement)
            .unwrap()
            .set_len(80 * 1024 * 1024)
            .unwrap();
        assert!(pool.replace_present("disk-0000", replacement).is_err());
        let pool = ManagedPool::open(BackendKind::LoopBlock, &paths, false).unwrap();
        assert_eq!(pool.fs.read_at("live", id, 0, 100).unwrap(), b"current!");
        pool.fs.audit().unwrap();
    }
}

#[cfg(test)]
mod slot_replacement_fault_tests {
    use super::*;
    use crate::storage::raw::paged_metadata::objects::NamespaceKind;
    use std::io::{Seek, SeekFrom, Write};

    #[test]
    fn present_slot_replacement_reconstructs_unreadable_source_shards() {
        let dir = tempfile::tempdir().unwrap();
        let paths = (0..3)
            .map(|i| {
                let path = dir.path().join(format!("{i}.img"));
                std::fs::File::create(&path)
                    .unwrap()
                    .set_len(96 * 1024 * 1024)
                    .unwrap();
                path
            })
            .collect::<Vec<_>>();
        let mut pool =
            ManagedPool::format(BackendKind::LoopBlock, &paths, 2, 1, "slot-fault").unwrap();
        let id = pool
            .fs
            .create("live", 1, b"file", NamespaceKind::File, 0o600, 0, 0)
            .unwrap();
        pool.fs
            .write_at("live", id, 0, b"survives!", &pool.layout)
            .unwrap();
        let spans = pool.epoch.regions[0].spans().collect::<Vec<_>>();
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .open(&paths[0])
            .unwrap();
        let zeros = vec![0u8; 1024 * 1024];
        for (start, end) in spans {
            let mut cursor = start;
            while cursor < end {
                let len = (end - cursor).min(zeros.len() as u64) as usize;
                file.seek(SeekFrom::Start(cursor)).unwrap();
                file.write_all(&zeros[..len]).unwrap();
                cursor += len as u64;
            }
        }
        file.sync_all().unwrap();
        drop(file);
        let replacement = dir.path().join("replacement.img");
        std::fs::File::create(&replacement)
            .unwrap()
            .set_len(96 * 1024 * 1024)
            .unwrap();
        let (pool, report) = pool.replace_present("disk-0000", replacement).unwrap();
        assert!(report.objects > 0);
        assert!(report.bytes > 0);
        assert_eq!(pool.fs.read_at("live", id, 0, 100).unwrap(), b"survives!");
        pool.fs.audit().unwrap();
    }
}
