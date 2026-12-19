//! Idle, bounded maintenance on the existing mount's exclusive pool handle.
//! No full audit, payload write, or generation rotation just to observe it.
use super::*;
use crate::control::autopilot::{AutopilotMode, AutopilotPolicy, TierPolicy};
use crate::storage::raw::paged_metadata::objects::{OnlineDedup, OnlineTier};
use crate::storage::raw::paged_metadata::BackgroundVerifyKind;
use crate::util::{
    configured_verify_write_after_ms, configured_verify_write_retries, DEFAULT_VERIFY_WRITE_RETRIES,
};
use std::time::Instant;

const OBSERVE_INTERVAL: Duration = Duration::from_secs(60);
const SWEEP_INTERVAL: Duration = Duration::from_secs(24 * 3600);
const SCRUB_INTERVAL: u64 = 30 * 24 * 3600;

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
    smart: Option<super::smart::Worker>,
}
impl Worker {
    pub(super) fn start(
        state: Arc<RwLock<State>>,
        policy: AutopilotPolicy,
    ) -> std::io::Result<Self> {
        let smart = policy
            .smart_refresh_interval_seconds
            .map(|seconds| super::smart::Worker::start(state.clone(), Duration::from_secs(seconds)))
            .transpose()?;
        // Capture the initial checkpoint before returning from mount init,
        // not on the first asynchronous tick after foreground writes.
        let mut scheduler = Scheduler::new(policy);
        {
            let s = state.read();
            scheduler.last_activity = s.activity;
            scheduler.last_read_activity =
                s.read_activity.load(std::sync::atomic::Ordering::Relaxed);
            if let (Some(verify), MountedFilesystem::Pool(pool)) =
                (&mut scheduler.recent_verify, &s.fs)
            {
                verify.cursor = Some(pool.fs.object_high_water().map_err(std::io::Error::other)?);
            }
        }
        let (stop, receiver) = mpsc::channel();
        let worker = thread::Builder::new()
            .name("argosfs-autopilot".into())
            .spawn(move || {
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
            smart,
        })
    }
    pub(super) fn shutdown(&mut self) {
        self.stop.take();
        if let Some(mut smart) = self.smart.take() {
            smart.shutdown();
        }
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

/// Passive kernel counters: no benchmark, SMART command or payload I/O.
#[derive(Default)]
struct MigrationPace {
    devices: BTreeMap<std::path::PathBuf, (Instant, u64)>,
    headroom: f64,
    credit: f64,
}

impl MigrationPace {
    fn observe(
        &mut self,
        pool: &ManagedPool,
        health: &[crate::types::HealthDiskReport],
        now: Instant,
    ) -> Result<()> {
        use std::os::unix::fs::{FileTypeExt, MetadataExt};
        let total: f64 = health.iter().map(|d| d.capacity_bytes as f64).sum();
        let free: f64 = health.iter().map(|d| d.available_bytes as f64).sum();
        // Only use measured wear when the SMART field is known and current.
        let remaining = health
            .iter()
            .filter(|d| {
                !d.smart_stale
                    && d.health
                        .smart_fields_observed
                        .iter()
                        .any(|f| f == "wear_percent")
            })
            .map(|d| (1.0 - d.health.wear_percent / 100.0).clamp(0.0, 1.0))
            .fold(1.0, f64::min);
        self.headroom = if total > 0.0 {
            (free / total).clamp(0.0, 1.0) * remaining
        } else {
            0.0
        };
        let mut devices = BTreeMap::new();
        for member in pool.member_devices()? {
            let Ok(meta) = std::fs::metadata(&member.path) else {
                continue;
            };
            let dev = if meta.file_type().is_block_device() {
                meta.rdev()
            } else {
                meta.dev()
            };
            let path = std::path::PathBuf::from(format!(
                "/sys/dev/block/{}:{}",
                libc::major(dev),
                libc::minor(dev)
            ));
            // For partitions use the containing drive's utilization.
            let path = std::fs::canonicalize(path).ok().map(|p| {
                if p.join("partition").exists() {
                    p.parent().unwrap_or(&p).to_owned()
                } else {
                    p
                }
            });
            if let Some(path) = path.map(|p| p.join("stat")) {
                if let Some(previous) = self.devices.get(&path) {
                    devices.insert(path, *previous);
                } else if let Some(busy) = Self::busy_ms(&path) {
                    devices.insert(path, (now, busy));
                }
            }
        }
        self.devices = devices;
        Ok(())
    }

    fn busy_ms(path: &Path) -> Option<u64> {
        std::fs::read_to_string(path)
            .ok()?
            .split_whitespace()
            .nth(9)?
            .parse()
            .ok()
    }

    fn idle_fraction(&mut self, now: Instant) -> f64 {
        let mut idle: f64 = 1.0;
        for (path, (previous, busy)) in &mut self.devices {
            if let Some(current) = Self::busy_ms(path) {
                let elapsed = now.saturating_duration_since(*previous).as_secs_f64() * 1000.0;
                if elapsed > 0.0 && current >= *busy {
                    idle = idle.min((1.0 - (current - *busy) as f64 / elapsed).clamp(0.0, 1.0));
                }
                *previous = now;
                *busy = current;
            }
        }
        idle
    }

    fn accrue(&mut self, idle: f64) -> bool {
        // At most one object of credit; a long idle period cannot create a
        // burst of queued relocation work when foreground I/O returns.
        if self.headroom <= 0.0 || idle <= 0.0 {
            self.spent();
            return false;
        }
        self.credit = (self.credit + self.headroom * idle).min(1.0);
        self.credit >= 1.0
    }

    fn spent(&mut self) {
        self.credit = 0.0;
    }
}

/// Shared payload credits across all background tasks. Fractional credit
/// accumulates at the configured rate and is capped at one bounded batch.
struct IoCredits {
    at: Instant,
    read: f64,
    write: f64,
}
impl IoCredits {
    fn new(at: Instant) -> Self {
        Self {
            at,
            read: 0.0,
            write: 0.0,
        }
    }
    fn accrue(
        &mut self,
        now: Instant,
        policy: &crate::control::autopilot::BackgroundIoPolicy,
        cap: f64,
    ) {
        let elapsed = now.saturating_duration_since(self.at).as_secs_f64();
        self.at = now;
        let update = |credit: f64, rate: Option<f64>| {
            rate.map_or(cap, |rate| (credit + rate * 1048576.0 * elapsed).min(cap))
        };
        self.read = update(self.read, policy.max_read_mib_s);
        self.write = update(self.write, policy.max_write_mib_s);
    }
    fn budget(&self, base: usize, cost: f64, writes: bool) -> usize {
        // Rewriting reads old shards and then fully reads back new shards.
        let read = (self.read / (cost * if writes { 2.0 } else { 1.0 })) as usize;
        let write = if writes {
            (self.write / cost) as usize
        } else {
            base
        };
        base.min(read).min(write)
    }
    fn charge(&mut self, count: usize, cost: f64, writes: bool) {
        let bytes = count as f64 * cost;
        self.read = (self.read - bytes * if writes { 2.0 } else { 1.0 }).max(0.0);
        if writes {
            self.write = (self.write - bytes).max(0.0);
        }
    }
}

/// Delayed readback of objects written since the verifier's checkpoint.
/// Foreground writes no longer read payloads back; this bounded sweep moves
/// the check to idle time and repairs recoverable damage using the original
/// placement. It is intentionally in-memory: a remount starts from the
/// current high-water mark and the periodic full scrub remains the durable
/// backstop.
struct RecentVerify {
    delay: Duration,
    retries: u32,
    cursor: Option<u64>,
    target: Option<u64>,
    due: Option<Instant>,
    attempts: u32,
}

impl RecentVerify {
    fn new(delay_ms: u64, retries: u32) -> Option<Self> {
        (delay_ms != 0).then(|| Self {
            delay: Duration::from_millis(delay_ms),
            retries,
            cursor: None,
            target: None,
            due: None,
            attempts: 0,
        })
    }

    fn defer(&mut self, now: Instant) {
        self.due = Some(now + self.delay);
    }

    fn ready(&self, now: Instant) -> bool {
        self.target.is_some() && self.due.is_none_or(|due| now >= due)
    }

    fn scrub_completed(&mut self, end_id: u64, now: Instant) {
        // A persisted completed scrub is observed repeatedly. It must not
        // cancel a scheduled or active sweep of objects created after it.
        if self.cursor.is_some_and(|cursor| cursor >= end_id) {
            return;
        }
        self.cursor = Some(end_id);
        self.attempts = 0;
        if self.target.is_some_and(|target| target <= end_id) {
            self.target = None;
            self.due = self.due.or(Some(now));
        }
    }

    /// Return true if the same page should be retried. The final page is
    /// subject to the same retry policy as all preceding pages.
    fn finish_page(&mut self, failed: bool, more: bool, next: Option<u64>, now: Instant) -> bool {
        if failed && self.attempts < self.retries {
            self.attempts += 1;
            self.defer(now);
            return true;
        }
        self.attempts = 0;
        if more {
            self.cursor = next.or(self.cursor);
            self.due = None;
        } else {
            self.cursor = self.target.take().or(self.cursor);
            // Writes may have arrived while a previous target was active.
            // Recheck the high-water mark rather than forgetting that work.
            self.due = Some(now);
        }
        false
    }
}

struct Scheduler {
    policy: AutopilotPolicy,
    io: IoCredits,
    next_observation: Instant,
    retry_after: Instant,
    next_dedup: Instant,
    next_tier: Instant,
    last_activity: u64,
    last_read_activity: u64,
    dedup_activity: Option<u64>,
    dedup: Option<OnlineDedup>,
    tier: Option<OnlineTier>,
    scrub_active: bool,
    recent_verify: Option<RecentVerify>,
    evacuation_active: bool,
    healthy: bool,
    paused: bool,
    migration_bytes: u64,
    migration_pace: MigrationPace,
    budget_day: u64,
    alternate: bool,
    round: u8,
    last_evacuation_day: Option<u64>,
}
impl Scheduler {
    fn new(policy: AutopilotPolicy) -> Self {
        let now = Instant::now();
        let verify_after_ms = configured_verify_write_after_ms();
        Self {
            policy,
            io: IoCredits::new(now),
            next_observation: now + OBSERVE_INTERVAL,
            retry_after: now,
            next_dedup: now + OBSERVE_INTERVAL,
            next_tier: now + OBSERVE_INTERVAL,
            last_activity: 0,
            last_read_activity: 0,
            dedup_activity: None,
            dedup: None,
            tier: None,
            scrub_active: false,
            recent_verify: RecentVerify::new(
                verify_after_ms,
                if verify_after_ms == 0 {
                    DEFAULT_VERIFY_WRITE_RETRIES
                } else {
                    configured_verify_write_retries()
                },
            ),
            evacuation_active: false,
            healthy: false,
            paused: false,
            migration_bytes: 0,
            migration_pace: MigrationPace::default(),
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

    fn batch_limit(&self) -> usize {
        match self.policy.mode {
            AutopilotMode::Observe => 0,
            AutopilotMode::Safe => 8,
            AutopilotMode::Balanced => 32,
            AutopilotMode::Aggressive => 64,
        }
    }

    /// Read one bounded page of objects written since the last checkpoint.
    /// A page with still-unrepaired damage is retried after the configured
    /// delay before the cursor advances, so a transient USB error does not
    /// leave a gap in the delayed verification.
    fn recent_verify_step(
        &mut self,
        pool: &mut ManagedPool,
        now: Instant,
        budget: usize,
        cost: f64,
    ) -> Result<()> {
        let Some(verify) = &mut self.recent_verify else {
            return Ok(());
        };
        let Some(target) = verify.target else {
            return Ok(());
        };
        let previous = verify.cursor;
        self.io.charge(budget, cost, false);
        let page = pool.fs.verify_recent_page(previous, target, budget)?;
        let metrics = pool.fs.performance_metrics();
        metrics.add_background_verify(BackgroundVerifyKind::Checked, page.scanned);
        metrics.add_background_verify(BackgroundVerifyKind::Damaged, page.damaged);
        metrics.add_background_verify(BackgroundVerifyKind::Repaired, page.repaired);
        let unrepaired = page.damaged.saturating_sub(page.repaired) as u64;
        let failed = !page.failures.is_empty() || unrepaired != 0;
        let retrying = verify.finish_page(failed, page.more, page.next, now);
        if retrying {
            eprintln!(
                "argosfs autopilot: recent write verification retrying {unrepaired} damaged object(s)"
            );
        } else if failed {
            eprintln!(
                "argosfs autopilot: recent write verification left {unrepaired} damaged object(s); the full scrub remains the backstop"
            );
        }
        Ok(())
    }

    fn tick(&mut self, state: &mut State, now: Instant) -> Result<()> {
        if now < self.retry_after || matches!(self.policy.mode, AutopilotMode::Observe) {
            return Ok(());
        }
        let activity = state.activity;
        let read_activity = state
            .read_activity
            .load(std::sync::atomic::Ordering::Relaxed);
        let busy = activity != self.last_activity
            || read_activity != self.last_read_activity
            || state.fs.has_pending_metadata();
        self.last_activity = activity;
        self.last_read_activity = read_activity;
        if busy {
            if let Some(verify) = &mut self.recent_verify {
                if verify.cursor.is_none() {
                    if let MountedFilesystem::Pool(pool) = &state.fs {
                        verify.cursor = Some(pool.fs.object_high_water()?);
                    }
                }
                verify.defer(now);
            }
            self.migration_pace.spent();
            // Keep samples current so a later idle interval does not average
            // away an earlier foreground burst.
            self.migration_pace.idle_fraction(now);
            return Ok(());
        }
        let MountedFilesystem::Pool(pool) = &mut state.fs else {
            return Ok(());
        };
        if let Some(verify) = &mut self.recent_verify {
            if verify.cursor.is_none() {
                verify.cursor = Some(pool.fs.object_high_water()?);
            }
        }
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
            if self.tier_enabled() {
                self.migration_pace.observe(pool, &health, now)?;
            }
            self.healthy = pool.all_members_present()
                && health
                    .iter()
                    .all(|disk| disk.status == crate::types::DiskStatus::Online);
            let evacuation = pool.fs.evacuation_progress()?;
            let scrub = pool.fs.scrub_progress()?;
            self.evacuation_active = evacuation.as_ref().is_some_and(|p| !p.complete);
            self.scrub_active = scrub.as_ref().is_some_and(|p| !p.complete && !p.halted);
            if let Some(progress) = scrub.as_ref().filter(|p| p.complete && !p.halted) {
                if let Some(verify) = &mut self.recent_verify {
                    // The full sweep already covered everything up to its
                    // start high-water mark; do not re-read it immediately.
                    verify.scrub_completed(progress.end_id, now);
                }
            }
            if !self.paused
                && !self.evacuation_active
                && evacuation.is_none()
                && self.policy.failure_handling.evacuate_predicted_failure
                && self.policy.max_drains_per_day != 0
                && self.last_evacuation_day != Some(day)
                && pool.all_members_present()
                && (!self.policy.failure_handling.require_degraded || !self.healthy)
            {
                if let Some(disk) = health.iter().find(|disk| {
                    pool.available.contains(&disk.id)
                        && (disk.predicted_failure
                            || disk.risk_score >= self.policy.failure_handling.risk_threshold)
                }) {
                    let layout = pool.evacuation_layout(&disk.id)?;
                    pool.fs.start_evacuation(&disk.id, layout.clone())?;
                    state.layout = layout;
                    self.evacuation_active = true;
                    self.last_evacuation_day = Some(day);
                }
            }
            if !self.paused
                && !self.evacuation_active
                && !self.scrub_active
                && scrub.as_ref().is_none_or(|p| !p.halted)
                && self.healthy
                && self.policy.scrub.interval_seconds.is_some_and(|seconds| {
                    scrub.as_ref().is_none_or(|p| {
                        p.completed_at_ns.is_none_or(|done| {
                            unix_ns.saturating_sub(done) >= seconds.saturating_mul(1_000_000_000)
                        })
                    })
                })
                && self.policy.background_io.max_read_mib_s != Some(0.0)
            {
                // Healthy payloads are never rewritten. Repair recoverable
                // damage only, preserving the object's original placement.
                if self.policy.background_io.max_write_mib_s != Some(0.0) {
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
        let base = self.batch_limit();
        let cost = pool
            .fs
            .block_size()
            .saturating_add(4096)
            .saturating_mul(pool.layout.devices.len() as u64)
            .max(1);
        let daily_cost = cost.saturating_mul(2);
        let cost = cost as f64;
        self.io
            .accrue(now, &self.policy.background_io, cost * 2.0 * base as f64);
        let read_budget = self.io.budget(base, cost, false);
        let write_budget = self.io.budget(base, cost, true);
        let tier_budget = self
            .policy
            .background_io
            .max_migration_bytes_per_day
            .is_none_or(|limit| self.migration_bytes.saturating_add(daily_cost) <= limit);
        if let Some(verify) = &mut self.recent_verify {
            if verify.target.is_none() && verify.due.is_some_and(|due| now >= due) {
                let high = pool.fs.object_high_water()?;
                if high > verify.cursor.unwrap_or(0) {
                    verify.target = Some(high);
                } else {
                    verify.due = None;
                }
            }
        }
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
        let tier_ready = if self.tier.is_some()
            && self.healthy
            && tier_budget
            && write_budget != 0
            && !self.evacuation_active
        {
            let idle = self.migration_pace.idle_fraction(now);
            self.migration_pace.accrue(idle)
        } else {
            false
        };
        self.round = (self.round + 1) % 3;
        let discretionary = self.healthy
            && ((self.dedup.is_some() && read_budget != 0) || (self.tier.is_some() && tier_ready));
        if self.evacuation_active {
            if write_budget != 0 {
                self.io.charge(1, cost, true);
                self.evacuation_active = !pool.fs.evacuation_step(1)?.complete;
            }
        } else if self.scrub_active && (self.round != 0 || !discretionary) {
            let Some(progress) = pool.fs.scrub_progress()? else {
                self.scrub_active = false;
                return Ok(());
            };
            if progress.halted || progress.complete {
                self.scrub_active = false;
                if progress.complete {
                    if let Some(verify) = &mut self.recent_verify {
                        verify.scrub_completed(progress.end_id, now);
                    }
                }
                return Ok(());
            }
            if progress.repair_original && !self.healthy {
                // A repair_original scrub requires every original member to be
                // online; pause stepping it while degraded so it does not spam
                // failed repair attempts against an offline member.
                return Ok(());
            }
            let repairs = progress.repair_layout.is_some() || progress.repair_original;
            let budget = if repairs { write_budget } else { read_budget };
            if budget != 0 {
                self.io.charge(budget, cost, repairs);
                let (progress, page) = pool.fs.online_scrub_step(
                    budget,
                    self.policy.scrub.max_damaged_per_page,
                    now,
                )?;
                self.scrub_active = !progress.complete && !progress.halted;
                if progress.complete && !progress.halted {
                    if let Some(verify) = &mut self.recent_verify {
                        verify.scrub_completed(progress.end_id, now);
                    }
                }
                if progress.halted {
                    eprintln!("argosfs autopilot: scrub stopped after exceeding damage threshold; explicit scrub step required to resume");
                }
                if !page.failures.is_empty() {
                    eprintln!(
                        "argosfs autopilot: scrub found {} unreadable objects",
                        page.failures.len()
                    );
                }
            }
        } else if self.recent_verify.as_ref().is_some_and(|v| v.ready(now)) && read_budget != 0 {
            self.recent_verify_step(pool, now, read_budget, cost)?;
        } else if discretionary {
            // Alternate independent discretionary sweeps so neither starves.
            self.alternate = !self.alternate;
            if read_budget != 0
                && self.dedup.is_some()
                && (self.alternate || self.tier.is_none() || !tier_ready)
            {
                self.io.charge(read_budget, cost, false);
                let (done, _) = pool
                    .fs
                    .online_dedup_step(self.dedup.as_mut().unwrap(), read_budget)?;
                if done {
                    self.dedup = None;
                    self.next_dedup = now + SWEEP_INTERVAL;
                }
            } else if tier_ready {
                if let Some(tier) = &mut self.tier {
                    let policy = TierPolicy {
                        policies: self.policy.placement.clone(),
                        paths: self.policy.paths.clone(),
                    };
                    self.io.charge(1, cost, true);
                    let (done, bytes) =
                        pool.fs
                            .online_tier_step(tier, &policy, &pool.layout, unix_ns)?;
                    // Charge an upper bound on physical payload writes,
                    // including shard padding and encryption overhead.
                    if bytes != 0 {
                        self.migration_bytes = self.migration_bytes.saturating_add(daily_cost);
                        self.migration_pace.spent();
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
    fn recent_verify_waits_for_the_delay_and_a_completed_scrub_supersedes_it() {
        let now = Instant::now();
        let mut verify = RecentVerify::new(60_000, 3).unwrap();
        assert!(!verify.ready(now));
        verify.cursor = Some(4);
        verify.defer(now);
        verify.target = Some(8);
        assert!(!verify.ready(now));
        assert!(verify.ready(now + Duration::from_secs(60)));
        verify.scrub_completed(12, now);
        assert_eq!(verify.cursor, Some(12));
        assert!(verify.target.is_none());
        assert!(!verify.ready(now + Duration::from_secs(60)));
        assert!(RecentVerify::new(0, 3).is_none());
    }

    #[test]
    fn completed_scrub_preserves_verification_of_newer_objects() {
        let now = Instant::now();
        let mut verify = RecentVerify::new(60_000, 3).unwrap();
        verify.cursor = Some(4);
        verify.defer(now);
        let due = verify.due;
        // The periodic observation of an old scrub must not cancel the timer.
        verify.scrub_completed(4, now);
        assert_eq!(verify.due, due);
        verify.target = Some(12);
        verify.scrub_completed(8, now);
        assert_eq!(verify.cursor, Some(8));
        assert_eq!(verify.target, Some(12));
        assert_eq!(verify.due, due);
        // Repeated observations of that same completed scrub are no-ops.
        verify.attempts = 1;
        verify.scrub_completed(8, now);
        assert_eq!(verify.attempts, 1);
        assert_eq!(verify.target, Some(12));
    }

    #[test]
    fn recent_verify_retries_final_page_and_rechecks_high_water() {
        let now = Instant::now();
        let mut verify = RecentVerify::new(60_000, 3).unwrap();
        verify.cursor = Some(4);
        verify.target = Some(8);
        for attempt in 1..=3 {
            assert!(verify.finish_page(true, false, Some(8), now));
            assert_eq!(verify.attempts, attempt);
            assert_eq!(verify.cursor, Some(4));
            assert_eq!(verify.target, Some(8));
            assert!(!verify.ready(now));
            assert!(verify.ready(now + Duration::from_secs(60)));
        }
        assert!(!verify.finish_page(true, false, Some(8), now));
        assert_eq!(verify.cursor, Some(8));
        assert!(verify.target.is_none());
        assert_eq!(verify.attempts, 0);
        // The scheduler must look again for writes beyond the finished target.
        assert_eq!(verify.due, Some(now));
    }

    #[test]
    fn low_rate_scheduled_scrub_starts_with_repair_and_eventually_advances() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("member.img");
        std::fs::File::create(&path)
            .unwrap()
            .set_len(96 * 1024 * 1024)
            .unwrap();
        let pool =
            ManagedPool::format(BackendKind::LoopBlock, &[path], 1, 0, "slow-scrub").unwrap();
        let layout = pool.layout.clone();
        let mount = ManagedWritable::new_inner(
            MountedFilesystem::Pool(Box::new(pool)),
            "live".into(),
            layout,
        )
        .unwrap();
        let mut policy = AutopilotPolicy::default();
        policy.scrub.interval_seconds = Some(SCRUB_INTERVAL);
        policy.background_io.max_read_mib_s = Some(0.01);
        policy.background_io.max_write_mib_s = Some(0.01);
        let mut scheduler = Scheduler::new(policy);
        let now = Instant::now() + OBSERVE_INTERVAL;
        scheduler.io = IoCredits::new(now);
        let mut state = mount.state.write();
        scheduler.tick(&mut state, now).unwrap();
        let progress = state.fs.scrub_progress().unwrap().unwrap();
        assert!(progress.repair_original);
        assert!(!progress.complete);
        for second in 1..60 {
            scheduler
                .tick(&mut state, now + Duration::from_secs(second))
                .unwrap();
            if state.fs.scrub_progress().unwrap().unwrap().complete {
                break;
            }
        }
        assert!(state.fs.scrub_progress().unwrap().unwrap().complete);
    }

    #[test]
    fn degraded_mount_pauses_active_repair_original_scrub() {
        let dir = tempfile::tempdir().unwrap();
        let paths: Vec<_> = (0..3)
            .map(|i| {
                let path = dir.path().join(format!("m{i}.img"));
                std::fs::File::create(&path)
                    .unwrap()
                    .set_len(64 * 1024 * 1024)
                    .unwrap();
                path
            })
            .collect();
        let mut pool = ManagedPool::format_with_block_size(
            BackendKind::LoopBlock,
            &paths,
            2,
            1,
            "degraded-scrub-pause",
            65536,
        )
        .unwrap();
        let ino = pool
            .fs
            .create("live", 1, b"data.bin", NamespaceKind::File, 0o644, 0, 0)
            .unwrap();
        pool.fs
            .write_at("live", ino, 0, &vec![0x5a; 16384], &pool.layout)
            .unwrap();
        pool.fs.sync().unwrap();
        // Start a repair_original scrub while healthy (as Autopilot does),
        // leaving it incomplete before a member goes offline.
        let started = pool.fs.start_scrub_original().unwrap();
        assert!(started.repair_original && !started.complete);
        drop(pool);

        let degraded = ManagedPool::open(BackendKind::LoopBlock, &paths[..2], true).unwrap();
        let mut layout = degraded.layout.clone();
        layout.data_shards = 2;
        layout.parity_shards = 0;
        layout.devices = degraded.available.clone();
        let mount = ManagedWritable::new_inner(
            MountedFilesystem::Pool(Box::new(degraded)),
            "live".into(),
            layout,
        )
        .unwrap();
        let mut policy = AutopilotPolicy::default();
        policy.scrub.interval_seconds = Some(SCRUB_INTERVAL);
        policy.background_io.max_read_mib_s = Some(10.0);
        policy.background_io.max_write_mib_s = Some(10.0);
        let mut scheduler = Scheduler::new(policy);
        let now = Instant::now() + OBSERVE_INTERVAL;
        scheduler.io = IoCredits::new(now);
        let mut state = mount.state.write();
        for second in 0..10 {
            scheduler
                .tick(&mut state, now + Duration::from_secs(second))
                .unwrap();
        }
        let progress = state.fs.scrub_progress().unwrap().unwrap();
        assert!(!progress.complete);
        assert!(!progress.halted);
        assert_eq!(progress.damaged, 0);
        assert_eq!(progress.failed, 0);
        assert_eq!(progress.scanned, 0);
    }

    #[test]
    fn fractional_payload_credits_account_for_repair_readback() {
        use crate::control::autopilot::BackgroundIoPolicy;
        let start = Instant::now();
        let policy = BackgroundIoPolicy {
            max_read_mib_s: Some(0.125),
            max_write_mib_s: Some(0.125),
            ..Default::default()
        };
        let mut io = IoCredits::new(start);
        let cost = 256.0 * 1024.0;
        let cap = cost * 16.0;
        for second in 1..=3 {
            io.accrue(start + Duration::from_secs(second), &policy, cap);
            assert_eq!(io.budget(8, cost, true), 0);
        }
        io.accrue(start + Duration::from_secs(4), &policy, cap);
        assert_eq!(io.budget(8, cost, true), 1);
        assert_eq!(io.budget(8, cost, false), 2);
        io.charge(1, cost, true);
        assert_eq!(io.budget(8, cost, true), 0);
        assert_eq!(io.budget(8, cost, false), 0);
        assert_eq!(io.read, 0.0);
        assert_eq!(io.write, cost);
        io.accrue(start + Duration::from_secs(6), &policy, cap);
        assert_eq!(io.budget(8, cost, false), 1);
        io.charge(1, cost, false);
        assert_eq!(io.budget(8, cost, true), 0);
        let zero = BackgroundIoPolicy {
            max_read_mib_s: Some(0.0),
            max_write_mib_s: Some(0.0),
            ..Default::default()
        };
        let mut io = IoCredits::new(start);
        io.accrue(start + Duration::from_secs(10000), &zero, cap);
        assert_eq!(io.budget(8, cost, false), 0);
        assert_eq!(io.budget(8, cost, true), 0);
    }

    #[test]
    fn automatic_evacuation_updates_foreground_layout_and_survives_remount() {
        let dir = tempfile::tempdir().unwrap();
        let paths: Vec<_> = (0..3)
            .map(|i| {
                let path = dir.path().join(format!("{i}.img"));
                std::fs::File::create(&path)
                    .unwrap()
                    .set_len(96 * 1024 * 1024)
                    .unwrap();
                path
            })
            .collect();
        let mut pool = ManagedPool::format(BackendKind::LoopBlock, &paths, 2, 1, "evac").unwrap();
        let layout = pool.layout.clone();
        let disk = layout.devices[0].clone();
        let ino = pool
            .fs
            .create("live", 1, b"before", NamespaceKind::File, 0o600, 0, 0)
            .unwrap();
        pool.fs
            .write_at("live", ino, 0, b"before", &layout)
            .unwrap();
        pool.fs.sync().unwrap();
        pool.set_member_health(&disk, |h| h.smart_status_failed = true)
            .unwrap();
        let mount = ManagedWritable::new_inner(
            MountedFilesystem::Pool(Box::new(pool)),
            "live".into(),
            layout.clone(),
        )
        .unwrap();
        let mut policy = AutopilotPolicy::default();
        policy.failure_handling.evacuate_predicted_failure = true;
        policy.failure_handling.risk_threshold = 1.0;
        let mut scheduler = Scheduler::new(policy);
        let mut state = mount.state.write();
        let now = Instant::now() + OBSERVE_INTERVAL;
        scheduler.tick(&mut state, now).unwrap();
        assert!(!state.layout.devices.contains(&disk));
        let current = state.layout.clone();
        assert_eq!(current.parity_shards, layout.parity_shards);
        state
            .fs
            .write_at("live", ino, 65536, b"during", &current)
            .unwrap();
        for i in 1..64 {
            scheduler
                .tick(&mut state, now + Duration::from_secs(i))
                .unwrap();
            if state.fs.evacuation_progress().unwrap().unwrap().complete {
                break;
            }
        }
        assert!(state.fs.evacuation_progress().unwrap().unwrap().complete);
        state
            .fs
            .write_at("live", ino, 131072, b"after", &current)
            .unwrap();
        state.fs.sync().unwrap();
        drop(state);
        drop(mount);
        let pool = ManagedPool::open(BackendKind::LoopBlock, &paths, false).unwrap();
        let remount = ManagedWritable::new_inner(
            MountedFilesystem::Pool(Box::new(pool)),
            "live".into(),
            layout,
        )
        .unwrap();
        let mut state = remount.state.write();
        assert_eq!(state.layout, current);
        state
            .fs
            .write_at("live", ino, 196608, b"reopened", &current)
            .unwrap();
        assert_eq!(state.fs.read_at("live", ino, 65536, 6).unwrap(), b"during");
        state.fs.audit().unwrap();
    }

    #[test]
    fn adaptive_migration_credit_follows_capacity_wear_and_disk_activity() {
        let dir = tempfile::tempdir().unwrap();
        let stat = dir.path().join("stat");
        let write_stat =
            |busy| std::fs::write(&stat, format!("0 0 0 0 0 0 0 0 0 {busy} 0")).unwrap();
        let now = Instant::now();
        write_stat(0);
        let mut pace = MigrationPace {
            headroom: 0.5,
            devices: BTreeMap::from([(stat.clone(), (now, 0))]),
            ..Default::default()
        };
        write_stat(1000);
        let idle = pace.idle_fraction(now + Duration::from_secs(1));
        assert_eq!(idle, 0.0);
        assert!(!pace.accrue(idle));
        write_stat(1500);
        let idle = pace.idle_fraction(now + Duration::from_secs(2));
        assert_eq!(idle, 0.5);
        assert!(!pace.accrue(idle));
        assert_eq!(pace.credit, 0.25);
        assert!(!pace.accrue(1.0));
        assert!(pace.accrue(1.0));
        assert_eq!(pace.credit, 1.0);
        pace.spent();
        assert!(!pace.accrue(1.0));
        pace.headroom = 0.0;
        assert!(!pace.accrue(1.0));
        assert_eq!(pace.credit, 0.0);
        assert!(AutopilotPolicy::default()
            .background_io
            .max_migration_bytes_per_day
            .is_none());
        let policy: AutopilotPolicy =
            serde_json::from_str(r#"{"background_io":{"max_migration_bytes_per_day":0}}"#).unwrap();
        assert_eq!(policy.background_io.max_migration_bytes_per_day, Some(0));
    }

    #[test]
    fn mounted_autopilot_counts_members_across_vdevs() {
        use crate::frontend::rootfs::{report_pool, RootMountMode};
        let dir = tempfile::tempdir().unwrap();
        let paths = (0..6)
            .map(|i| {
                let p = dir.path().join(format!("{i}.img"));
                std::fs::File::create(&p)
                    .unwrap()
                    .set_len(64 * 1024 * 1024)
                    .unwrap();
                p
            })
            .collect::<Vec<_>>();
        let pool = ManagedPool::format_vdevs(
            BackendKind::LoopBlock,
            &[(paths[..3].to_vec(), 2, 1), (paths[3..].to_vec(), 2, 1)],
            "review",
        )
        .unwrap();
        drop(pool);
        for n in [5, 4, 6] {
            let p = ManagedPool::open(BackendKind::LoopBlock, &paths[..n], true).unwrap();
            let r = report_pool(&p, RootMountMode::ReadWrite, true);
            assert_eq!(r.total_devices, 6);
            assert_eq!(r.available_devices, n);
            assert_eq!(r.missing_devices, 6 - n);
            assert_eq!(r.degraded, n != 6);
            assert_eq!(r.ok, n == 6);
            assert_eq!(r.can_mount_readwrite, n == 6);
            assert_eq!(r.can_mount_readonly, n >= 5);
            assert_eq!(p.member_health().unwrap().len(), 6);
        }
        let pool = ManagedPool::open(BackendKind::LoopBlock, &paths, false).unwrap();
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
    }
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
    fn mounted_autopilot_scrub_batches_clean_ticks_without_writing_progress() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("member.img");
        std::fs::File::create(&path)
            .unwrap()
            .set_len(96 * 1024 * 1024)
            .unwrap();
        let mut pool =
            ManagedPool::format(BackendKind::LoopBlock, &[path], 1, 0, "batched-scrub").unwrap();
        let layout = pool.layout.clone();
        let ino = pool
            .fs
            .create(
                "live",
                1,
                b"data",
                crate::storage::raw::paged_metadata::objects::NamespaceKind::File,
                0o600,
                0,
                0,
            )
            .unwrap();
        for i in 0..20 {
            pool.fs
                .write_at("live", ino, i * 65536, &[i as u8; 32], &layout)
                .unwrap();
        }
        pool.fs.sync().unwrap();
        let initial = pool.fs.start_scrub_original().unwrap();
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
        scheduler
            .tick(&mut state, now + Duration::from_secs(1))
            .unwrap();
        assert_eq!(state.fs.txid(), txid);
        assert_eq!(state.fs.scrub_progress().unwrap(), Some(initial));
        scheduler
            .tick(&mut state, now + Duration::from_secs(2))
            .unwrap();
        let done = state.fs.scrub_progress().unwrap().unwrap();
        assert!(done.complete);
        assert_eq!(done.scanned, 20);
        assert_eq!(state.fs.txid(), txid + 1);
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
                .online_tier_step(&mut sweep, &policy, &layout, u64::MAX)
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
                .online_tier_step(&mut sweep, &policy, &layout, u64::MAX)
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
                .online_tier_step(&mut sweep, &policy, &layout, u64::MAX)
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
