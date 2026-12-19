//! Maintenance planner and executor over the certified pool.
use crate::{storage::raw::managed_pool::ManagedPool, AutopilotPolicy};
use anyhow::Result;
use serde_json::json;
use std::fs;

pub fn run(
    pool: &mut ManagedPool,
    policy: &AutopilotPolicy,
    dry_run: bool,
) -> Result<serde_json::Value> {
    use crate::control::autopilot::AutopilotMode;
    policy.validate()?;
    let scrub = pool.fs.scrub_progress()?;
    let evacuation = pool.fs.evacuation_progress()?;
    let locked = pool.fs.locked_key_epochs()?;
    let audit = pool.fs.audit()?;
    let mut pause = None;
    if matches!(policy.mode, AutopilotMode::Observe) {
        pause = Some("observe policy");
    } else if !pool.all_members_present() {
        pause = Some("incomplete pool");
    } else if !locked.is_empty() {
        pause = Some("payload keys are locked");
    } else if policy.background_io.pause_if_foreground_p99_ms.is_some()
        && !crate::control::autopilot::has_latency_telemetry()
    {
        pause = Some("requested latency pause needs certified-engine telemetry");
    } else if policy
        .background_io
        .pause_if_loadavg_gt
        .is_some_and(|limit| {
            fs::read_to_string("/proc/loadavg")
                .ok()
                .and_then(|s| s.split_whitespace().next()?.parse::<f64>().ok())
                .is_none_or(|load| load > limit)
        })
    {
        pause = Some("load average unavailable or over policy threshold");
    }
    // Health-triggered evacuation of a predicted-failing member. A missing
    // member cannot be evacuated (its data is already gone), so this only
    // applies to present members the health model flags.
    let health = pool.member_health()?;
    let degraded = health
        .iter()
        .any(|disk| disk.status != crate::types::DiskStatus::Online);
    // Do not attempt to evacuate another member from an incomplete pool;
    // its replacement must restore the certified voting set first.
    let failing =
        if pool.all_members_present() && (!policy.failure_handling.require_degraded || degraded) {
            health
                .iter()
                .find(|disk| {
                    pool.available.contains(&disk.id)
                        && (disk.status != crate::types::DiskStatus::Online
                            || disk.predicted_failure
                            || disk.risk_score >= policy.failure_handling.risk_threshold)
                })
                .map(|disk| disk.id.clone())
        } else {
            None
        };
    let budget = match policy.mode {
        AutopilotMode::Observe => 0,
        AutopilotMode::Safe => 1,
        AutopilotMode::Balanced => 8,
        AutopilotMode::Aggressive => 16,
    };
    // Scrub is due when the policy asks for it and either no sweep exists or
    // the last one finished longer ago than the configured interval.
    // A pool that has never been scrubbed gets one automatically. A finished
    // sweep is only repeated once its recorded completion time is older than
    // the configured interval; restarting every cycle would never converge.
    let scrub_due =
        |scrub: &Option<crate::storage::raw::paged_metadata::objects::ScrubProgress>| {
            let Some(progress) = scrub else {
                return true;
            };
            let Some(interval) = policy.scrub.interval_seconds else {
                return false;
            };
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
                .min(u64::MAX as u128) as u64;
            !progress.halted
                && progress.complete
                && progress.completed_at_ns.is_none_or(|done| {
                    now.saturating_sub(done) >= interval.saturating_mul(1_000_000_000)
                })
        };
    let planned = if pause.is_some() {
        "observe"
    } else if evacuation.as_ref().is_some_and(|p| !p.complete) {
        "resume-evacuation"
    } else if scrub.as_ref().is_some_and(|p| !p.complete && !p.halted) {
        "resume-scrub"
    } else if failing
        .as_ref()
        .is_some_and(|_| policy.failure_handling.evacuate_predicted_failure)
    {
        "start-evacuation"
    } else if scrub_due(&scrub) {
        "start-scrub"
    } else if policy.placement.boot_critical_tier.is_some()
        || policy.placement.cold_after_seconds.is_some()
        || policy.placement.hot_max_bytes.is_some()
        || !policy.paths.boot_critical.is_empty()
        || !policy.paths.cold_candidates.is_empty()
    {
        "apply-tier-policy"
    } else {
        "collect-retired"
    };
    let mut result = serde_json::Value::Null;
    if !dry_run && pause.is_none() {
        match planned {
            "resume-evacuation" => {
                result = json!(pool.fs.evacuation_step(budget)?);
            }
            "resume-scrub" => {
                result = json!(
                    pool.fs
                        .scrub_step_with_limit(budget, policy.scrub.max_damaged_per_page)?
                        .0
                );
            }
            "start-scrub" => {
                result = json!(pool.fs.start_scrub(Some(pool.layout.clone()))?);
            }
            "start-evacuation" => {
                let disk = failing
                    .as_deref()
                    .ok_or_else(|| anyhow::anyhow!("no failing member selected"))?;
                let layout = pool.evacuation_layout(disk)?;
                result = json!(pool.fs.start_evacuation(disk, layout)?);
            }
            "apply-tier-policy" => {
                let tier = crate::control::autopilot::TierPolicy {
                    policies: policy.placement.clone(),
                    paths: policy.paths.clone(),
                };
                result = json!(pool.fs.apply_tier_policy(&tier, &pool.layout)?);
            }
            "collect-retired" => {}
            _ => unreachable!(),
        }
        let deduplicated_bytes = if policy.deduplicate
            && !degraded
            && matches!(planned, "collect-retired" | "apply-tier-policy")
        {
            pool.fs.deduplicate_files(budget * 256)?
        } else {
            0
        };
        let collected = pool.fs.maintenance_step()?;
        pool.fs.sync()?;
        result = json!({"progress":result,"collected":collected,"deduplicated_logical_bytes":deduplicated_bytes});
    }
    // Telemetry after the cycle, so an executed migration is visible in the
    // same report instead of the state that only justified the decision.
    let after = if dry_run || pause.is_some() {
        audit.clone()
    } else {
        pool.fs.audit()?
    };
    let telemetry = json!({
        "tiers": after.tiers,
        "free_bytes": after.free_bytes,
        "owned_extents": after.owned_extents,
        "retired_placements": after.retired_placements,
        "failing_member": failing,
    });
    Ok(
        json!({"health":{"volume_uuid":pool.pool_uuid,"txid":pool.fs.txid(),"capacity":pool.fs.capacity_usage()?,"available_members":pool.available,"locked_key_epochs":locked,"disk_health":health},"telemetry":telemetry,"planner":{"adaptive_mode":policy.mode,"pause_reason":pause,"budget":budget},"decisions":[{"target":"object-graph","chosen_action":planned,"executed":!dry_run && pause.is_none()}],"result":result}),
    )
}
