//! Object-table maintenance does not walk the live namespace or enumerate
//! snapshots. Each immutable object is visited once per sweep, including
//! objects that only have historical references.
use super::*;

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct ScrubFailure {
    pub object: u64,
    pub error: String,
}

#[derive(Debug, Default, Clone, Eq, PartialEq)]
pub struct ScrubPage {
    pub scanned: usize,
    pub damaged: usize,
    pub repaired: usize,
    pub rekeyed: usize,
    pub failures: Vec<ScrubFailure>,
    pub next: Option<u64>,
    pub more: bool,
}

/// One finite sweep, fenced at the allocation high-water mark at start.
/// A crash between repair and cursor publication repeats an idempotent
/// check. Counters count completed durable cursor pages, not attempts.
#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct ScrubProgress {
    pub end_id: u64,
    pub after: Option<u64>,
    pub scanned: u64,
    pub damaged: u64,
    pub repaired: u64,
    #[serde(default)]
    pub rekeyed: u64,
    #[serde(default)]
    pub rekey_epoch: Option<u64>,
    /// True when this sweep is regisering the pool's first key epoch and is
    /// therefore allowed to encounter not-yet-rewritten plaintext objects.
    #[serde(default)]
    pub converting: bool,
    pub failed: u64,
    pub complete: bool,
    /// Automatic maintenance stopped after exceeding a damage threshold.
    /// Explicit scrub steps may resume the sweep.
    #[serde(default)]
    pub halted: bool,
    /// Wall-clock completion time, in nanoseconds since the epoch. The
    /// periodic scrub schedule compares this against its interval; a sweep
    /// that never completed carries `None`.
    #[serde(default)]
    pub completed_at_ns: Option<u64>,
    pub repair_layout: Option<ObjectLayout>,
    /// Scheduled scrubs repair damage without changing the original geometry.
    #[serde(default)]
    pub repair_original: bool,
    pub last_error: Option<(u64, String)>,
    /// Metadata block scrub counters for ZFS-style `BlockTree` pools.
    #[serde(default)]
    pub meta_scanned: u64,
    #[serde(default)]
    pub meta_damaged: u64,
    #[serde(default)]
    pub meta_repaired: u64,
    #[serde(default)]
    pub meta_failed: u64,
    #[serde(default)]
    pub meta_complete: bool,
}
// At the default eight objects per second, five minutes groups about 2,400
// checks. Bound replay by object count too, independently of the I/O policy.
const ONLINE_SCRUB_CHECKPOINT_OBJECTS: u64 = 4096;
const ONLINE_SCRUB_CHECKPOINT_INTERVAL: std::time::Duration = std::time::Duration::from_secs(300);

/// Only clean, uncheckpointed progress is retained between scheduler ticks.
/// The durable cursor remains the authority after reopen or explicit steps.
pub(super) struct OnlineScrubCheckpoint {
    progress: ScrubProgress,
    durable_scanned: u64,
    since: Instant,
}

pub(in crate::storage::raw::paged_metadata::objects) fn scrub_key() -> TypedKey {
    key(LIFECYCLE, b"managed-scrub/v1")
}
impl ScrubProgress {
    pub(in crate::storage::raw::paged_metadata::objects) fn validate(
        &self,
        next_id: u64,
    ) -> Result<()> {
        if self.end_id >= next_id
            || self.after.is_some_and(|id| id == 0 || id > self.end_id)
            || self.damaged > self.scanned
            || self.repaired > self.damaged
            || self.failed > self.scanned
            || self.rekeyed > self.scanned
            || self
                .rekey_epoch
                .is_some_and(|epoch| epoch == 0 || self.repair_layout.is_none())
            || self.rekey_epoch.is_none() && self.rekeyed != 0
            || self.repair_original && self.repair_layout.is_some()
            || self
                .last_error
                .as_ref()
                .is_some_and(|(id, e)| *id == 0 || *id > self.end_id || e.len() > 4096)
        {
            return Err(corrupt("invalid persistent scrub progress"));
        }
        Ok(())
    }
}
impl ManagedObjectGraph {
    /// Ordered bounded object iteration via top-down pruned `NodeBody`
    /// traversal across all live and snapshot views. No separate `OBJECT`
    /// table or `PLACEMENT` reverse index is read.
    pub fn objects_page(&self, after: Option<u64>, budget: usize) -> Result<(Vec<Object>, bool)> {
        let (blocks, more) = self.graph.data_blocks_page(after, None, budget)?;
        Ok((blocks.into_iter().map(|db| db.to_object()).collect(), more))
    }

    /// Relocate a whole native RS data block by stable object ID, even when
    /// only historical views reference it. Decode and validate before writing.
    pub fn reencode_object(&mut self, id: u64, layout: &ObjectLayout) -> Result<()> {
        let db = self
            .graph
            .find_data_block_by_object(id)?
            .ok_or_else(|| corrupt("invalid object maintenance ID"))?;
        let data = self.decode_data_block(&db, self.read_shards_ptr(&db.ptr, None)?, false)?;
        self.reencode_data_db(&db, &data, layout)
    }

    /// Scrub a bounded page of data blocks via top-down `BlockPtr` traversal.
    /// If `repair_layout` is supplied, recoverable damaged blocks are rewritten
    /// into that explicit layout. If `repair_original` is set, damaged shards
    /// on online members are repaired in-place (matching `BlockTree::scrub_metadata`)
    /// or re-encoded when needed.
    pub fn scrub_page(
        &mut self,
        after: Option<u64>,
        budget: usize,
        repair_layout: Option<&ObjectLayout>,
    ) -> Result<ScrubPage> {
        self.scrub_page_until(after, budget, repair_layout, None, None, false)
    }
    fn scrub_page_until(
        &mut self,
        after: Option<u64>,
        budget: usize,
        repair_layout: Option<&ObjectLayout>,
        end: Option<u64>,
        rekey_epoch: Option<u64>,
        repair_original: bool,
    ) -> Result<ScrubPage> {
        let (blocks, more) = self.graph.data_blocks_page(after, end, budget)?;
        let mut report = ScrubPage {
            more,
            ..Default::default()
        };
        for db in blocks {
            report.scanned += 1;
            report.next = Some(db.object);
            let ptr = &db.ptr;
            let rekey = rekey_epoch.is_some() && db.key_epoch() != rekey_epoch;
            let shards = self.read_shards_ptr(ptr, None)?;
            let damaged = shards.iter().any(Option::is_none);
            if damaged {
                report.damaged += 1;
            }
            match self.decode_data_block(&db, shards, rekey_epoch.is_some()) {
                Ok(data) => {
                    let repair = if let Some(layout) = repair_layout.filter(|_| damaged || rekey) {
                        let mut layout = layout.clone();
                        layout.tier = db.storage_class;
                        Some(layout)
                    } else if repair_original && damaged {
                        Some(ObjectLayout {
                            data_shards: usize::from(ptr.k),
                            parity_shards: usize::from(ptr.m),
                            devices: ptr.shards.iter().map(|s| s.disk_id.clone()).collect(),
                            compression: ptr.compression,
                            compression_level: 3,
                            tier: db.storage_class,
                        })
                    } else {
                        None
                    };
                    if let Some(layout) = repair {
                        let result = self.reencode_data_db(&db, &data, &layout);
                        match result {
                            Ok(()) => {
                                if damaged {
                                    report.repaired += 1;
                                }
                                if rekey {
                                    report.rekeyed += 1;
                                }
                            }
                            Err(err) => {
                                if self.graph.tree.fenced {
                                    return Err(err);
                                }
                                report.failures.push(ScrubFailure {
                                    object: db.object,
                                    error: err.to_string(),
                                });
                            }
                        }
                    }
                }
                Err(err) => report.failures.push(ScrubFailure {
                    object: db.object,
                    error: err.to_string(),
                }),
            }
        }
        Ok(report)
    }
    pub fn scrub_progress(&self) -> Result<Option<ScrubProgress>> {
        let progress: Option<ScrubProgress> = read(&self.graph.tree, scrub_key())?;
        if let Some(p) = &progress {
            p.validate(required::<Lifecycle>(&self.graph.tree, lifecycle_key())?.next_id)?;
        }
        Ok(progress)
    }
    /// Highest object ID ever allocated. New IDs are monotonic, so a verifier
    /// can remember this value and later re-read exactly the objects written
    /// after its last checkpoint.
    pub fn object_high_water(&self) -> Result<u64> {
        Ok(required::<Lifecycle>(&self.graph.tree, lifecycle_key())?
            .next_id
            .saturating_sub(1))
    }
    /// Verify, and repair when possible, the objects in `(after, end]`.
    /// This is the bounded background path used by Autopilot for payloads
    /// written since the previous checkpoint. It does not advance or replace
    /// the persistent scrub cursor; the caller owns that cursor.
    pub(crate) fn verify_recent_page(
        &mut self,
        after: Option<u64>,
        end: u64,
        budget: usize,
    ) -> Result<ScrubPage> {
        self.scrub_page_until(after, budget, None, Some(end), None, true)
    }
    pub fn start_scrub(&mut self, repair_layout: Option<ObjectLayout>) -> Result<ScrubProgress> {
        self.start_sweep(repair_layout, None)
    }
    /// Rekey all historical and current objects to the active epoch in a
    /// finite resumable sweep. Old keys remain registered; this operation
    /// never claims that an old recovery root has ceased to need them.
    pub fn start_rekey(&mut self, layout: ObjectLayout) -> Result<ScrubProgress> {
        self.start_rekey_mode(layout, false)
    }
    pub(super) fn start_rekey_mode(
        &mut self,
        layout: ObjectLayout,
        converting: bool,
    ) -> Result<ScrubProgress> {
        let epoch = self
            .active_key_epoch()?
            .ok_or_else(|| invalid("rekey requires an encrypted graph"))?;
        self.require_rekey_keys(epoch)?;
        self.start_sweep_mode(Some(layout), Some(epoch), converting, false)
    }
    fn start_sweep(
        &mut self,
        repair_layout: Option<ObjectLayout>,
        rekey_epoch: Option<u64>,
    ) -> Result<ScrubProgress> {
        self.start_sweep_mode(repair_layout, rekey_epoch, false, false)
    }
    pub(super) fn start_scrub_original(&mut self) -> Result<ScrubProgress> {
        self.start_sweep_mode(None, None, false, true)
    }
    fn start_sweep_mode(
        &mut self,
        repair_layout: Option<ObjectLayout>,
        rekey_epoch: Option<u64>,
        converting: bool,
        repair_original: bool,
    ) -> Result<ScrubProgress> {
        if self.scrub_progress()?.is_some_and(|p| !p.complete) {
            return Err(ArgosError::Conflict("scrub already active".into()));
        }
        if let Some(layout) = &repair_layout {
            let (encoding, _) = codec::encode(b"validate layout", layout)?;
            if layout
                .devices
                .iter()
                .any(|id| !self.regions.contains_key(id))
            {
                return Err(invalid("unknown repair device"));
            }
            self.ensure_layout_available(&encoding)?;
        }
        self.online_scrub = None;
        let mut tx = edit::Edit::new(&self.graph.tree)?;
        let state: Lifecycle = tx.require(lifecycle_key())?;
        let progress = ScrubProgress {
            end_id: state.next_id - 1,
            after: None,
            scanned: 0,
            damaged: 0,
            repaired: 0,
            rekeyed: 0,
            rekey_epoch,
            converting: converting && rekey_epoch.is_some(),
            failed: 0,
            complete: false,
            halted: false,
            completed_at_ns: None,
            repair_layout,
            repair_original,
            last_error: None,
            meta_scanned: 0,
            meta_damaged: 0,
            meta_repaired: 0,
            meta_failed: 0,
            meta_complete: false,
        };
        tx.put(scrub_key(), &progress)?;
        let changes = tx.finish()?;
        self.graph.tree.commit(&changes)?;
        Ok(progress)
    }
    pub fn scrub_step(&mut self, budget: usize) -> Result<(ScrubProgress, ScrubPage)> {
        self.scrub_step_with_limit(budget, None)
    }

    pub(super) fn scrub_step_with_limit(
        &mut self,
        budget: usize,
        max_damaged: Option<u64>,
    ) -> Result<(ScrubProgress, ScrubPage)> {
        self.scrub_step_impl(budget, max_damaged, 1024, None)
    }

    /// Offline scrub uses the same batched traversal and certified commit as
    /// explicit steps, with an additional elapsed-time and damage checkpoint.
    pub(super) fn scrub_checkpointed(
        &mut self,
        page_budget: usize,
        max_pages: usize,
        max_elapsed: std::time::Duration,
    ) -> Result<ScrubProgress> {
        if max_pages == 0 || !(1..=1024).contains(&page_budget) {
            return Err(invalid("invalid scrub checkpoint budget"));
        }
        let budget = page_budget
            .checked_mul(max_pages)
            .ok_or_else(|| invalid("scrub checkpoint budget overflow"))?;
        let (progress, _) = self.scrub_step_impl(budget, None, page_budget, Some(max_elapsed))?;
        Ok(progress)
    }

    fn scrub_step_impl(
        &mut self,
        budget: usize,
        max_damaged: Option<u64>,
        page_limit: usize,
        checkpoint_interval: Option<std::time::Duration>,
    ) -> Result<(ScrubProgress, ScrubPage)> {
        // Explicit steps resume the durable cursor, never a speculative
        // online cursor. Clean pages may safely be checked again.
        self.online_scrub = None;
        let progress = self
            .scrub_progress()?
            .ok_or_else(|| ArgosError::NotFound("active scrub".into()))?;
        if progress.complete {
            return Ok((progress, ScrubPage::default()));
        }
        let (progress, page) = self.advance_scrub(
            progress,
            budget,
            max_damaged,
            page_limit,
            checkpoint_interval,
        )?;
        self.publish_scrub(&progress)?;
        Ok((progress, page))
    }

    /// Execute one scheduler-sized page. Do not certify clean progress on
    /// every tick; anomalies and completion are always published immediately.
    pub(super) fn online_scrub_step(
        &mut self,
        budget: usize,
        max_damaged: Option<u64>,
        now: Instant,
    ) -> Result<(ScrubProgress, ScrubPage)> {
        // Taking the pending cursor makes error paths replay from the last
        // certified checkpoint instead of accidentally publishing stale work.
        let mut pending = match self.online_scrub.take() {
            Some(pending) => pending,
            None => {
                let progress = self
                    .scrub_progress()?
                    .ok_or_else(|| ArgosError::NotFound("active scrub".into()))?;
                OnlineScrubCheckpoint {
                    durable_scanned: progress.scanned,
                    progress,
                    since: now,
                }
            }
        };
        if pending.progress.complete || pending.progress.halted {
            return Ok((pending.progress, ScrubPage::default()));
        }
        if !(1..=1024).contains(&budget) {
            return Err(invalid("online scrub budget must be 1..1024"));
        }
        let remaining = ONLINE_SCRUB_CHECKPOINT_OBJECTS
            .saturating_sub(pending.progress.scanned - pending.durable_scanned);
        let budget = budget.min(remaining as usize);
        let previous_meta_damage = (pending.progress.meta_damaged, pending.progress.meta_failed);
        let (progress, page) =
            self.advance_scrub(pending.progress, budget, max_damaged, 1024, None)?;
        let checkpoint = progress.complete
            || progress.halted
            || progress.rekey_epoch.is_some()
            || page.damaged != 0
            || !page.failures.is_empty()
            || previous_meta_damage != (progress.meta_damaged, progress.meta_failed)
            || progress.scanned - pending.durable_scanned >= ONLINE_SCRUB_CHECKPOINT_OBJECTS
            || now.saturating_duration_since(pending.since) >= ONLINE_SCRUB_CHECKPOINT_INTERVAL;
        if checkpoint {
            self.publish_scrub(&progress)?;
        } else {
            pending.progress = progress.clone();
            self.online_scrub = Some(pending);
        }
        Ok((progress, page))
    }

    fn advance_scrub(
        &mut self,
        mut progress: ScrubProgress,
        budget: usize,
        max_damaged: Option<u64>,
        page_limit: usize,
        checkpoint_interval: Option<std::time::Duration>,
    ) -> Result<(ScrubProgress, ScrubPage)> {
        if progress.complete {
            return Ok((progress, ScrubPage::default()));
        }
        if budget == 0 {
            return Err(invalid("scrub budget must be nonzero"));
        }
        let started = std::time::Instant::now();
        let previous_meta_damage = (progress.meta_damaged, progress.meta_failed);
        if let Some(epoch) = progress.rekey_epoch {
            self.require_rekey_keys(epoch)?;
        }
        if !progress.meta_complete {
            let meta =
                self.scrub_metadata(progress.repair_layout.as_ref(), progress.repair_original)?;
            progress.meta_scanned = progress
                .meta_scanned
                .checked_add(meta.scanned)
                .ok_or_else(|| corrupt("metadata scrub counter overflow"))?;
            progress.meta_damaged = progress
                .meta_damaged
                .checked_add(meta.damaged)
                .ok_or_else(|| corrupt("metadata scrub counter overflow"))?;
            progress.meta_repaired = progress
                .meta_repaired
                .checked_add(meta.repaired)
                .ok_or_else(|| corrupt("metadata scrub counter overflow"))?;
            progress.meta_failed = progress
                .meta_failed
                .checked_add(meta.failed)
                .ok_or_else(|| corrupt("metadata scrub counter overflow"))?;
            progress.meta_complete = true;
        }
        // `data_blocks_page` bounds each object page to 1024 objects.  A
        // larger scrub budget is processed as consecutive pages but publishes
        // only one certified progress checkpoint for the whole call.  Each
        // checkpoint rewrites metadata-tree nodes and (on aged pools) can
        // reclaim retired blocks, so committing per 1024 objects dominated
        // full-scrub wall time and grew its physical write volume to tens of
        // gigabytes.
        let mut combined = ScrubPage::default();
        let mut remaining = budget;
        let mut halted = false;
        loop {
            let page_budget = remaining.min(page_limit);
            let page = self.scrub_page_until(
                progress.after,
                page_budget,
                progress.repair_layout.as_ref(),
                Some(progress.end_id),
                progress.rekey_epoch,
                progress.repair_original,
            )?;
            combined.scanned = combined
                .scanned
                .checked_add(page.scanned)
                .ok_or_else(|| corrupt("scrub scanned counter overflow"))?;
            combined.damaged = combined
                .damaged
                .checked_add(page.damaged)
                .ok_or_else(|| corrupt("scrub damage counter overflow"))?;
            combined.repaired = combined
                .repaired
                .checked_add(page.repaired)
                .ok_or_else(|| corrupt("scrub repair counter overflow"))?;
            combined.rekeyed = combined
                .rekeyed
                .checked_add(page.rekeyed)
                .ok_or_else(|| corrupt("scrub rekey counter overflow"))?;
            let checkpoint_due = checkpoint_interval.is_some_and(|interval| {
                progress.rekey_epoch.is_some()
                    || page.damaged != 0
                    || !page.failures.is_empty()
                    || previous_meta_damage != (progress.meta_damaged, progress.meta_failed)
                    || started.elapsed() >= interval
            });
            combined.failures.extend(page.failures);
            if page.next.is_some() {
                combined.next = page.next;
            }
            combined.more = page.more;
            progress.after = combined.next.or(progress.after);
            if max_damaged.is_some_and(|max| page.damaged as u64 > max) {
                halted = true;
                break;
            }
            if !page.more || checkpoint_due {
                break;
            }
            let scanned = page.scanned;
            if scanned == 0 {
                break;
            }
            remaining = remaining.saturating_sub(scanned);
            if remaining == 0 {
                break;
            }
        }
        progress.scanned = progress
            .scanned
            .checked_add(combined.scanned as u64)
            .ok_or_else(|| corrupt("scrub counter overflow"))?;
        progress.damaged = progress
            .damaged
            .checked_add(combined.damaged as u64)
            .ok_or_else(|| corrupt("scrub counter overflow"))?;
        progress.repaired = progress
            .repaired
            .checked_add(combined.repaired as u64)
            .ok_or_else(|| corrupt("scrub counter overflow"))?;
        progress.rekeyed = progress
            .rekeyed
            .checked_add(combined.rekeyed as u64)
            .ok_or_else(|| corrupt("rekey counter overflow"))?;
        progress.failed = progress
            .failed
            .checked_add(combined.failures.len() as u64)
            .ok_or_else(|| corrupt("scrub counter overflow"))?;
        progress.complete = !combined.more;
        progress.halted = halted;
        if progress.complete && progress.completed_at_ns.is_none() {
            progress.completed_at_ns = Some(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos()
                    .min(u64::MAX as u128) as u64,
            );
        }
        if let Some(failure) = combined.failures.last() {
            let error = failure.error.chars().take(1024).collect();
            progress.last_error = Some((failure.object, error));
        }
        Ok((progress, combined))
    }

    fn publish_scrub(&mut self, progress: &ScrubProgress) -> Result<()> {
        let mut tx = edit::Edit::new(&self.graph.tree)?;
        tx.put(scrub_key(), progress)?;
        let changes = tx.finish()?;
        self.graph.tree.commit(&changes)?;
        Ok(())
    }
}

/// A persistent allocation exclusion and directed member evacuation.
/// Completion proves there are no current or retired data owners on the
/// member; it does not remove its metadata vote or change topology.
#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct EvacuationProgress {
    pub disk: String,
    pub layout: ObjectLayout,
    pub after: Option<u64>,
    pub migrated: u64,
    pub scanned: bool,
    pub complete: bool,
}
pub(in crate::storage::raw::paged_metadata::objects) fn evacuation_key() -> TypedKey {
    key(LIFECYCLE, b"managed-evacuation/v1")
}
impl EvacuationProgress {
    pub(in crate::storage::raw::paged_metadata::objects) fn validate(&self) -> Result<()> {
        if self.disk.is_empty()
            || self.layout.devices.contains(&self.disk)
            || (self.complete && !self.scanned)
        {
            return Err(corrupt("invalid member evacuation progress"));
        }
        Ok(())
    }
}
impl ManagedObjectGraph {
    pub fn evacuation_progress(&self) -> Result<Option<EvacuationProgress>> {
        let progress: Option<EvacuationProgress> = read(&self.graph.tree, evacuation_key())?;
        if let Some(p) = &progress {
            p.validate()?;
        }
        Ok(progress)
    }
    pub fn start_evacuation(
        &mut self,
        disk: &str,
        layout: ObjectLayout,
    ) -> Result<EvacuationProgress> {
        if self.evacuation_progress()?.is_some() {
            return Err(ArgosError::Conflict(
                "member evacuation already configured".into(),
            ));
        }
        if !self.regions.contains_key(disk)
            || layout
                .devices
                .iter()
                .any(|id| !self.regions.contains_key(id) || id == disk)
        {
            return Err(invalid(
                "evacuation layout must exclude the target and use configured devices",
            ));
        }
        let (encoding, _) = codec::encode(b"validate layout", &layout)?;
        self.ensure_layout_available(&encoding)?;
        self.set_metadata_write_layout(&layout)?;
        let progress = EvacuationProgress {
            disk: disk.into(),
            layout,
            after: None,
            migrated: 0,
            scanned: false,
            complete: false,
        };
        let mut tx = edit::Edit::new(&self.graph.tree)?;
        tx.put(evacuation_key(), &progress)?;
        let changes = tx.finish()?;
        self.graph.tree.commit(&changes)?;
        Ok(progress)
    }
    pub fn evacuation_step(&mut self, budget: usize) -> Result<EvacuationProgress> {
        if !(1..=64).contains(&budget) {
            return Err(invalid("evacuation budget must be 1..64"));
        }
        let mut p = self
            .evacuation_progress()?
            .ok_or_else(|| ArgosError::NotFound("member evacuation".into()))?;
        if p.complete {
            return Ok(p);
        }
        if !p.scanned {
            let (blocks, more) = self.graph.data_blocks_page(p.after, None, budget)?;
            let mut requests = Vec::new();
            for db in blocks {
                p.after = Some(db.object);
                if db.ptr.uses_disk(&p.disk) {
                    let mut object_layout = p.layout.clone();
                    object_layout.tier = db.storage_class;
                    requests.push((db, object_layout));
                }
            }
            let migrated = self.reencode_objects(&requests)?;
            p.migrated = p
                .migrated
                .checked_add(migrated as u64)
                .ok_or_else(|| corrupt("evacuation counter overflow"))?;
            p.scanned = !more;
        }
        if p.scanned {
            self.evacuate_metadata_from_member(&p.disk, &p.layout)?;
            if self.can_collect_placements() {
                self.rotate()?;
                self.collect_retired_batch()?;
            }
            let data_empty = !self.graph.has_data_on_disk(&p.disk)?;
            let meta_empty = self
                .capacity_usage()?
                .into_iter()
                .find(|u| u.disk_id == p.disk)
                .is_some_and(|u| u.free == u.capacity);
            p.complete = data_empty && meta_empty;
        }
        let mut tx = edit::Edit::new(&self.graph.tree)?;
        tx.put(evacuation_key(), &p)?;
        let changes = tx.finish()?;
        self.graph.tree.commit(&changes)?;
        Ok(p)
    }
    /// Cancel an active plain scrub cursor (e.g. an Autopilot background scrub
    /// interrupted by a member failure). Refuses to cancel an active rekey or
    /// plaintext-conversion sweep.
    pub fn cancel_scrub(&mut self) -> Result<()> {
        let Some(p) = self.scrub_progress()? else {
            return Ok(());
        };
        if !p.complete && (p.converting || p.rekey_epoch.is_some()) {
            return Err(ArgosError::Conflict(
                "cannot cancel an active rekey or plaintext-conversion sweep".into(),
            ));
        }
        self.online_scrub = None;
        let mut tx = edit::Edit::new(&self.graph.tree)?;
        tx.remove(scrub_key());
        let changes = tx.finish()?;
        self.graph.tree.commit(&changes)?;
        Ok(())
    }
    /// Explicitly allow allocations on this member again. Existing moved
    /// objects are not moved back; any pending retired space remains owned.
    pub fn cancel_evacuation(&mut self) -> Result<()> {
        if self.evacuation_progress()?.is_none() {
            return Ok(());
        }
        let mut tx = edit::Edit::new(&self.graph.tree)?;
        tx.remove(evacuation_key());
        let changes = tx.finish()?;
        self.graph.tree.commit(&changes)?;
        Ok(())
    }
}
