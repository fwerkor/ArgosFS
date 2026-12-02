//! Idle, bounded maintenance on the existing mount's exclusive pool handle.
//! No full audit, payload write, or generation rotation just to observe it.
use super::*;
use crate::control::autopilot::{AutopilotMode, AutopilotPolicy, TierPolicy};
use crate::storage::raw::paged_metadata::objects::{OnlineDedup, OnlineTier};
use std::time::Instant;

const OBSERVE_INTERVAL: Duration = Duration::from_secs(60);
const SWEEP_INTERVAL: Duration = Duration::from_secs(24 * 3600);
const SCRUB_INTERVAL: u64 = 30 * 24 * 3600;
const MIGRATION_BYTES_PER_DAY: u64 = 1024 * 1024 * 1024;
const MIN_TIER_AGE_NS: u64 = 24 * 3600 * 1_000_000_000;

pub(super) fn load_policy() -> Result<AutopilotPolicy> {
    if let Some(path) = std::env::var_os("ARGOSFS_AUTOPILOT_POLICY") {
        return AutopilotPolicy::load_json(Path::new(&path));
    }
    let path = Path::new("/etc/argosfs/autopilot-policy.json");
    Ok(
        AutopilotPolicy::load_optional_json(path)?.unwrap_or_else(|| {
            let mut policy = AutopilotPolicy::default();
            policy.scrub.interval_seconds = Some(SCRUB_INTERVAL);
            policy.deduplicate = true;
            policy
        }),
    )
}

pub(super) struct Worker {
    stop: Option<mpsc::Sender<()>>,
    worker: Option<thread::JoinHandle<()>>,
}
impl Worker {
    pub(super) fn start(
        state: Arc<RwLock<State>>,
        policy: AutopilotPolicy,
    ) -> std::io::Result<Self> {
        let (stop, receiver) = mpsc::channel();
        let worker = thread::Builder::new()
            .name("argosfs-autopilot".into())
            .spawn(move || {
                let mut scheduler = Scheduler::new(policy);
                while matches!(
                    receiver.recv_timeout(Duration::from_secs(1)),
                    Err(mpsc::RecvTimeoutError::Timeout)
                ) {
                    let Some(mut s) = state.try_write() else {
                        continue;
                    };
                    if s.shutting_down || s.fs.configuration_fenced() {
                        continue;
                    }
                    if let Err(e) = scheduler.tick(&mut s, Instant::now()) {
                        eprintln!("argosfs autopilot: {e}");
                        scheduler.retry_after = Instant::now() + OBSERVE_INTERVAL;
                    }
                }
            })?;
        Ok(Self {
            stop: Some(stop),
            worker: Some(worker),
        })
    }
    pub(super) fn shutdown(&mut self) {
        self.stop.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct Scheduler {
    policy: AutopilotPolicy,
    next_observation: Instant,
    retry_after: Instant,
    next_dedup: Instant,
    next_tier: Instant,
    last_activity: u64,
    dedup_activity: Option<u64>,
    dedup: Option<OnlineDedup>,
    tier: Option<OnlineTier>,
    scrub_active: bool,
    evacuation_active: bool,
    healthy: bool,
    paused: bool,
    migration_bytes: u64,
    budget_day: u64,
    alternate: bool,
    round: u8,
    last_evacuation_day: Option<u64>,
}
impl Scheduler {
    fn new(policy: AutopilotPolicy) -> Self {
        let now = Instant::now();
        Self {
            policy,
            next_observation: now + OBSERVE_INTERVAL,
            retry_after: now,
            next_dedup: now + OBSERVE_INTERVAL,
            next_tier: now + OBSERVE_INTERVAL,
            last_activity: 0,
            dedup_activity: None,
            dedup: None,
            tier: None,
            scrub_active: false,
            evacuation_active: false,
            healthy: false,
            paused: false,
            migration_bytes: 0,
            budget_day: 0,
            alternate: false,
            round: 0,
            last_evacuation_day: None,
        }
    }

    fn load_paused(&self) -> bool {
        self.policy
            .background_io
            .pause_if_foreground_p99_ms
            .is_some()
            || self
                .policy
                .background_io
                .pause_if_loadavg_gt
                .is_some_and(|limit| {
                    std::fs::read_to_string("/proc/loadavg")
                        .ok()
                        .and_then(|s| s.split_whitespace().next()?.parse::<f64>().ok())
                        .is_none_or(|load| load > limit)
                })
    }

    fn tier_enabled(&self) -> bool {
        let p = &self.policy.placement;
        p.boot_critical_tier.is_some()
            || p.cold_after_seconds.is_some()
            || p.hot_max_bytes.is_some()
    }

    /// Bound the estimated physical payload traffic per one-second tick.
    /// Metadata I/O is not included in this coarse limit.
    fn budget(&self, block: u64, members: usize, writes: bool) -> usize {
        let base = match self.policy.mode {
            AutopilotMode::Observe => 0,
            AutopilotMode::Safe => 8,
            AutopilotMode::Balanced => 32,
            AutopilotMode::Aggressive => 64,
        };
        let per_object = block
            .saturating_add(4096)
            .saturating_mul(members as u64)
            .max(1);
        let read = self
            .policy
            .background_io
            .max_read_mib_s
            .map_or(base, |rate| (rate * 1048576.0 / per_object as f64) as usize);
        let write = if writes {
            self.policy
                .background_io
                .max_write_mib_s
                .map_or(base, |rate| (rate * 1048576.0 / per_object as f64) as usize)
        } else {
            base
        };
        base.min(read).min(write)
    }

    fn tick(&mut self, state: &mut State, now: Instant) -> Result<()> {
        if now < self.retry_after || matches!(self.policy.mode, AutopilotMode::Observe) {
            return Ok(());
        }
        let activity = state.activity;
        let busy = activity != self.last_activity || state.fs.has_pending_metadata();
        self.last_activity = activity;
        if busy {
            return Ok(());
        }
        let MountedFilesystem::Pool(pool) = &mut state.fs else {
            return Ok(());
        };
        let unix_ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
            .min(u64::MAX as u128) as u64;
        let day = unix_ns / (24 * 3600 * 1_000_000_000);
        if self.budget_day != day {
            self.budget_day = day;
            self.migration_bytes = 0;
        }
        let observed = now >= self.next_observation;
        let before = pool.fs.txid();
        if observed {
            self.next_observation = now + OBSERVE_INTERVAL;
            self.paused = self.load_paused() || !pool.fs.locked_key_epochs()?.is_empty();
            let health = pool.member_health()?;
            self.healthy = pool.available.len() == pool.layout.devices.len()
                && health
                    .iter()
                    .all(|disk| disk.status == crate::types::DiskStatus::Online);
            let evacuation = pool.fs.evacuation_progress()?;
            let scrub = pool.fs.scrub_progress()?;
            self.evacuation_active = evacuation.as_ref().is_some_and(|p| !p.complete);
            self.scrub_active = scrub.as_ref().is_some_and(|p| !p.complete);
            if !self.paused
                && !self.evacuation_active
                && evacuation.is_none()
                && self.policy.failure_handling.evacuate_predicted_failure
                && self.policy.max_drains_per_day != 0
                && self.last_evacuation_day != Some(day)
                && pool.available.len() == pool.layout.devices.len()
                && (!self.policy.failure_handling.require_degraded || !self.healthy)
            {
                if let Some(disk) = health.iter().find(|disk| {
                    pool.available.contains(&disk.id)
                        && (disk.predicted_failure
                            || disk.risk_score >= self.policy.failure_handling.risk_threshold)
                }) {
                    let layout = pool.evacuation_layout(&disk.id)?;
                    pool.ensure_metadata_headroom(512)?;
                    pool.fs.start_evacuation(&disk.id, layout)?;
                    self.evacuation_active = true;
                    self.last_evacuation_day = Some(day);
                }
            }
            if !self.paused
                && !self.evacuation_active
                && !self.scrub_active
                && self.healthy
                && self.policy.scrub.interval_seconds.is_some_and(|seconds| {
                    scrub.as_ref().is_none_or(|p| {
                        p.completed_at_ns.is_none_or(|done| {
                            unix_ns.saturating_sub(done) >= seconds.saturating_mul(1_000_000_000)
                        })
                    })
                })
                && self.budget(pool.fs.block_size(), pool.layout.devices.len(), false) != 0
            {
                pool.ensure_metadata_headroom(512)?;
                // Healthy payloads are never rewritten. Repair recoverable
                // damage only, preserving the object's original placement.
                if self.budget(pool.fs.block_size(), pool.layout.devices.len(), true) != 0 {
                    pool.fs.start_scrub_original()?;
                } else {
                    pool.fs.start_scrub(None)?;
                }
                self.scrub_active = true;
            }
        }
        if self.paused {
            return Ok(());
        }
        let read_budget = self.budget(pool.fs.block_size(), pool.layout.devices.len(), false);
        let write_budget = self.budget(pool.fs.block_size(), pool.layout.devices.len(), true);
        let daily_cost = pool
            .fs
            .block_size()
            .saturating_add(4096)
            .saturating_mul(pool.layout.devices.len() as u64)
            .saturating_mul(2);
        let tier_budget =
            self.migration_bytes.saturating_add(daily_cost) <= MIGRATION_BYTES_PER_DAY;
        if self.healthy && !self.evacuation_active {
            if self.policy.deduplicate
                && self.dedup.is_none()
                && now >= self.next_dedup
                && self.dedup_activity != Some(activity)
            {
                self.dedup = Some(OnlineDedup::default());
                self.dedup_activity = Some(activity);
            }
            if self.tier_enabled() && self.tier.is_none() && now >= self.next_tier && tier_budget {
                self.tier = Some(OnlineTier::default());
            }
        }
        self.round = (self.round + 1) % 3;
        let discretionary = self.healthy
            && ((self.dedup.is_some() && read_budget != 0)
                || (self.tier.is_some() && write_budget != 0 && tier_budget));
        if self.evacuation_active {
            if write_budget != 0 {
                pool.ensure_metadata_headroom(512)?;
                self.evacuation_active = !pool.fs.evacuation_step(1)?.complete;
            }
        } else if self.scrub_active && (self.round != 0 || !discretionary) {
            let Some(progress) = pool.fs.scrub_progress()? else {
                self.scrub_active = false;
                return Ok(());
            };
            let budget = if progress.repair_layout.is_some() || progress.repair_original {
                write_budget
            } else {
                read_budget
            };
            if budget != 0 {
                pool.ensure_metadata_headroom(512)?;
                let (progress, page) = pool.fs.scrub_step(budget)?;
                self.scrub_active = !progress.complete;
                if self
                    .policy
                    .scrub
                    .max_damaged_per_page
                    .is_some_and(|max| page.damaged as u64 > max)
                {
                    self.retry_after = now + OBSERVE_INTERVAL;
                    eprintln!("argosfs autopilot: scrub damage threshold exceeded; backing off");
                }
                if !page.failures.is_empty() {
                    eprintln!(
                        "argosfs autopilot: scrub found {} unreadable objects",
                        page.failures.len()
                    );
                }
            }
        } else if discretionary {
            // Alternate independent discretionary sweeps so neither starves.
            self.alternate = !self.alternate;
            if read_budget != 0
                && self.dedup.is_some()
                && (self.alternate || self.tier.is_none() || write_budget == 0 || !tier_budget)
            {
                pool.ensure_metadata_headroom(512)?;
                let (done, _) = pool
                    .fs
                    .online_dedup_step(self.dedup.as_mut().unwrap(), read_budget)?;
                if done {
                    self.dedup = None;
                    self.next_dedup = now + SWEEP_INTERVAL;
                }
            } else if write_budget != 0 && tier_budget {
                if let Some(tier) = &mut self.tier {
                    let policy = TierPolicy {
                        policies: self.policy.placement.clone(),
                        paths: self.policy.paths.clone(),
                    };
                    pool.ensure_metadata_headroom(512)?;
                    let (done, bytes) = pool.fs.online_tier_step(
                        tier,
                        &policy,
                        &pool.layout,
                        unix_ns,
                        MIN_TIER_AGE_NS,
                    )?;
                    // Charge an upper bound on physical payload writes,
                    // including shard padding and encryption overhead.
                    if bytes != 0 {
                        self.migration_bytes = self.migration_bytes.saturating_add(daily_cost);
                    }
                    if done {
                        self.tier = None;
                        self.next_tier = now + SWEEP_INTERVAL;
                    }
                }
            }
        }
        // Strict mounts have no deferred maintenance worker. Reclaim only
        // existing retirement records; an idle pool does not rotate roots.
        if !pool.fs.deferred_metadata() && (observed || pool.fs.txid() != before) {
            pool.fs.maintenance_step()?;
        }
        if observed || pool.fs.txid() != before {
            state.refresh_statfs()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::BackendKind;

    #[test]
    fn mounted_autopilot_idle_does_not_publish_and_busy_mount_yields() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("member.img");
        std::fs::File::create(&path)
            .unwrap()
            .set_len(96 * 1024 * 1024)
            .unwrap();
        let pool = ManagedPool::format(BackendKind::LoopBlock, &[path], 1, 0, "autopilot").unwrap();
        let layout = pool.layout.clone();
        let mount = ManagedWritable::new_inner(
            MountedFilesystem::Pool(Box::new(pool)),
            "live".into(),
            layout,
        )
        .unwrap();
        let mut state = mount.state.write();
        state.fs.set_deferred_metadata(true).unwrap();
        state.fs.sync().unwrap();
        let mut scheduler = Scheduler::new(AutopilotPolicy::default());
        let now = Instant::now() + OBSERVE_INTERVAL;
        let txid = state.fs.txid();
        scheduler.tick(&mut state, now).unwrap();
        assert_eq!(state.fs.txid(), txid);
        assert!(scheduler.healthy);
        scheduler.policy.scrub.interval_seconds = Some(SCRUB_INTERVAL);
        scheduler.next_observation = now;
        state.activity += 1;
        scheduler.tick(&mut state, now).unwrap();
        assert!(state.fs.scrub_progress().unwrap().is_none());
        scheduler
            .tick(&mut state, now + Duration::from_secs(1))
            .unwrap();
        assert!(state.fs.scrub_progress().unwrap().unwrap().complete);
        let txid = state.fs.txid();
        scheduler
            .tick(&mut state, now + Duration::from_secs(2))
            .unwrap();
        assert_eq!(state.fs.txid(), txid);
    }
    #[test]
    fn online_tier_requires_real_placement_and_is_not_repeated() {
        use crate::control::autopilot::PlacementPolicy;
        use crate::types::StorageTier;
        let dir = tempfile::tempdir().unwrap();
        let paths: Vec<_> = (0..3)
            .map(|i| {
                let p = dir.path().join(format!("{i}.img"));
                std::fs::File::create(&p)
                    .unwrap()
                    .set_len(96 * 1024 * 1024)
                    .unwrap();
                p
            })
            .collect();
        let mut pool = ManagedPool::format(BackendKind::LoopBlock, &paths, 2, 1, "tier").unwrap();
        let layout = pool.layout.clone();
        let ino = pool
            .fs
            .create("live", 1, b"file", NamespaceKind::File, 0o600, 0, 0)
            .unwrap();
        pool.fs
            .write_at("live", ino, 0, b"payload", &layout)
            .unwrap();
        pool.fs.sync().unwrap();
        let original = pool
            .fs
            .file_object("live", ino, 0)
            .unwrap()
            .unwrap()
            .placement;
        let policy = TierPolicy {
            policies: PlacementPolicy {
                hot_max_bytes: Some(100),
                ..Default::default()
            },
            paths: Default::default(),
        };
        // No hot hardware: no rewrite even with a hot-file policy.
        let mut sweep = OnlineTier::default();
        assert_eq!(
            pool.fs
                .online_tier_step(&mut sweep, &policy, &layout, u64::MAX, 0)
                .unwrap(),
            (true, 0)
        );
        assert_eq!(
            pool.fs
                .file_object("live", ino, 0)
                .unwrap()
                .unwrap()
                .placement,
            original
        );
        pool.set_member_placement(&layout.devices[0], Some(StorageTier::Hot), None)
            .unwrap();
        for _ in 0..64 {
            if pool.fs.maintenance_step().unwrap() == 0 {
                break;
            }
        }
        let mut sweep = OnlineTier::default();
        let mut bytes = 0;
        for _ in 0..16 {
            let (done, moved) = pool
                .fs
                .online_tier_step(&mut sweep, &policy, &layout, u64::MAX, 0)
                .unwrap();
            bytes += moved;
            if done {
                break;
            }
        }
        assert_eq!(bytes, 7);
        let changed = pool
            .fs
            .file_object("live", ino, 0)
            .unwrap()
            .unwrap()
            .placement;
        assert_ne!(original.encoding.layout_id, changed.encoding.layout_id);
        assert_eq!(
            pool.fs.stat("live", ino).unwrap().storage_class,
            StorageTier::Hot
        );
        let mut sweep = OnlineTier::default();
        for _ in 0..16 {
            let (done, moved) = pool
                .fs
                .online_tier_step(&mut sweep, &policy, &layout, u64::MAX, 0)
                .unwrap();
            assert_eq!(moved, 0);
            if done {
                break;
            }
        }
        assert_eq!(
            pool.fs
                .file_object("live", ino, 0)
                .unwrap()
                .unwrap()
                .placement,
            changed
        );
        assert_eq!(pool.fs.read_at("live", ino, 0, 7).unwrap(), b"payload");
        pool.fs.audit().unwrap();
    }
}
