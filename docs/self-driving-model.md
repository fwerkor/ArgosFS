# Self-Driving Control Model

ArgosFS models autonomy as a bounded storage control loop:

```text
Observe -> Diagnose -> Plan -> Check Safety Invariants -> Act -> Verify -> Freeze or Downgrade
```

## Observations

- disk class, capacity source, backing filesystem identity, failure domain, and NUMA locality
- SMART parser type, last refresh time, observed SMART fields, and missing fields
- latency EWMA and observed throughput from foreground shard reads and writes
- capacity pressure from metadata-maintained shard byte counters
- inode workload score, storage tier, and boot-critical classification
- fsck, scrub, drain, and rebalance results

## Planner State

The autopilot stores persistent risk memory in `.argosfs/autopilot-state.json`.
Risk must be confirmed across runs unless it crosses the critical threshold.
Repeated failures move the planner into a reduced adaptive mode, which lowers
background work budgets.

## Policy

User intent is kept separate from observed device state. If
`.argosfs/autopilot-policy.json` exists, `argosfs autopilot ROOT` loads it before
planning; `--policy PATH` can point at an explicit JSON policy file. Invalid
policy values fail closed before any maintenance action runs.

Example:

```json
{
  "mode": "safe",
  "max_drains_per_day": 1,
  "allow_degraded_boot": true,
  "deduplicate": false,
  "background_io": {
    "max_read_mib_s": 50.0,
    "max_write_mib_s": 30.0,
    "target_foreground_p99_ms": 20.0,
    "pause_if_foreground_p99_ms": 80.0,
    "pause_if_loadavg_gt": 4.0
  },
  "placement": {
    "boot_critical_tier": "hot",
    "min_boot_copies": 2,
    "failure_domain_aware": true
  },
  "paths": {
    "boot_critical": ["/boot", "/etc", "/usr/lib/systemd", "/sbin", "/bin"],
    "cold_candidates": ["/var/cache", "/var/log/journal"]
  }
}
```

## Actions

- probe disks without applying capacity overrides
- refresh SMART counters when `smartctl -j` is available
- drain predicted-failure disks after safety checks
- run incremental scrub
- run policy-throttled scrub, drain, and rebalance under background I/O budgets
- verify every mutation batch with fsck

Background I/O controls apply per autopilot run. The planner combines configured
read/write MiB/s caps, observed foreground latency, optional load-average pause
thresholds, and the adaptive budget model to lower or pause scrub, drain, and
rebalance work. Each run records the chosen effective budget and pause reason in
`planner.background_io.throttle_decisions`, and the same JSON is appended to
`.argosfs/autopilot.jsonl`.

## Mounted Autopilot

Writable live-pool mounts include an idle maintenance worker. It reuses the
mount's exclusive pool and skips busy foreground write windows, pending
publication, fenced pools and locked keys. It never performs a full graph audit
as part of its periodic observation.

With no policy file, online defaults are safe mode, a 60-second observation
interval, a scrub every 30 days after completion, and background deduplication.
The first scrub and dedup sweep become eligible after the first observation.
Healthy scrubbed payloads are not rewritten; recoverable damage is repaired
using the object's existing device placement and redundancy. Scrub checkpoints
are persisted in the existing progress record. If a completed page exceeds
`scrub.max_damaged_per_page`, the same progress transaction records
`halted: true`. Neither online nor offline Autopilot resumes that sweep,
including after remount. After investigating the damage, explicitly run
`argosfs managed scrub-step` on the unmounted pool to resume an incomplete
sweep, or start a new scrub if the halted sweep completed. Explicit repair
or rekey requests keep their configured policy. The mounted Autopilot keeps clean
scrub progress in memory across bounded scheduler steps and checkpoints after
4,096 objects or five minutes at the next eligible scrub step, and immediately
after a damaged/failed page, a halt or completion. A restart or an explicit
step resumes the last certified cursor; only uncheckpointed clean work is
repeated. Rekey progress is still certified on every step.

Set `ARGOSFS_AUTOPILOT_POLICY` to an external JSON policy path, or use
`/etc/argosfs/autopilot-policy.json`. An explicit policy keeps its existing
field defaults (`scrub.interval_seconds: null` disables scheduled scrubs;
`deduplicate: false` disables new online dedup sweeps).
Set `mode: "observe"` to disable the discretionary worker. Invalid policy
files are reported and disable the worker rather than preventing root boot.

The worker attempts bounded steps once per second while idle. A separate
SMART worker discovers physical backing devices and automatically refreshes
their health at mount startup and every six hours thereafter. Set
`smart_refresh_interval_seconds` to another positive interval or `null`
to disable automatic SMART collection. Physical disks backing multiple
members are queried once per sweep; unsupported devices, absent smartctl,
and standby disks are skipped without treating their counters as fresh.
Non-NVMe probes request standby/power-check skipping via smartctl; support
for avoiding wakeups depends on the drive and transport. No data benchmark
or SMART self-test is started. External probes run outside the transaction
lock, and valid updates are published together in a metadata transaction.
For CapOS early-root mounts, the SMART thread follows PID 1's new root
after handoff, without changing the filesystem daemon's root.
Safe, balanced and aggressive modes process up to 8, 32 and 64 objects in
a step. All online tasks share read/write byte credits accumulated over
elapsed time, capped at a bounded batch. Positive rates below one object's
cost accumulate until an operation can proceed; zero disables the
corresponding payload traffic. Repair and relocation reserve both the
source read and full verification readback as well as replacement writes.
These are conservative payload estimates, not a hard limit on metadata I/O
or instantaneous device throughput. Automatic evacuation installs its
allocation layout in the mount immediately and retains it on remount until
the persistent evacuation exclusion is removed. The foreground p99 pause option remains unavailable until certified-engine latency
telemetry is implemented, and is treated as a pause. Mandatory reclamation
and foreground publication retain their separate durability paths.

Online dedup walks the live inode index in pages of at most 64 entries,
groups candidates by size, tier, boot policy and first mapped digest, and
verifies corresponding objects before sharing. Its volatile candidate index
is capped at 65,536 entries. A sweep can miss candidates outside the bounded
index or with a different first mapped block; explicit offline dedup remains
available. Subsequent online sweeps require foreground activity and at least
24 hours since completion. They can share matching blocks even if another
block of a candidate changed between steps, without changing file contents.

Discretionary tier migration is opt-in via placement policy and requires
configured device tiers. Cold demotion uses the configured inactivity
interval, while hot admission has a relative 10% size hysteresis band.
Boot-critical policy bypasses that admission band. A candidate must improve
the fraction of shards placed on its target tier, preserve existing parity
count, and leave free capacity on destination members. Shared objects and
label-only changes are skipped.

Migration pacing is adaptive: remaining pool capacity fraction, current
reported SMART endurance (when available), and passive Linux block-device
busy-time samples determine how quickly a single relocation credit accrues.
The worker consumes at most one credit per step, does not accumulate bursts,
and yields to foreground writes. Missing disk counters fall back to mount
activity and available health/capacity observations. SMART values come from the most recently completed automatic or manual
refresh; stale or unavailable wear readings are not used. There is no default
daily byte ceiling or universal minimum file age. Operators can optionally
set `background_io.max_migration_bytes_per_day` (estimated physical payload
bytes per UTC day; omitted means unlimited) and existing read/write rate
limits. The optional ceiling and scheduler cursors are volatile and reset
on remount. Explicit evacuation and repair are exempt from that discretionary
ceiling. No periodic capacity-driven bulk rebalance is started by default.

## Background deduplication

For an unmounted pool, set `"deduplicate": true` to enable whole-file deduplication in an explicit Autopilot run.
The maintenance pass groups regular files by size and storage class, compares
their existing authenticated logical SHA-256 object digests, and verifies
retained payloads before changing mappings. Sparse files with different mapped
representations are not treated as identical candidates. Independently owned
inodes, permissions, timestamps, quotas and snapshots remain unchanged.
Incompatible redundancy, device placement or encryption epochs are not merged.

The normal write path maintains no deduplication index. The candidate scan
visits live inode metadata and mapped objects only for equal-size groups.
Safe, balanced and aggressive modes limit mapping replacements to 256, 2048
and 4096 blocks per run respectively. Scrub, evacuation and pause conditions
take priority. Reported `deduplicated_logical_bytes` counts mappings shared,
not immediately reclaimed physical bytes: historical roots may retain objects
until ordinary reclamation. A conflicting tier migration splits a shared object
only when its live owners require different placements.

## Explain Mode

`argosfs autopilot ROOT --dry-run --explain --json` emits decision records with
observations, candidate actions, rejected actions, safety checks, and expected
utility. The output also includes the active policy and background I/O throttle
decisions. Dry-run mode does not mutate metadata, shards, the journal, or
autopilot state.
