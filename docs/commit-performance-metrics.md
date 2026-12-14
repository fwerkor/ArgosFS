# Mounted commit telemetry

Use `argosfs mount-root ... --metrics-listen 127.0.0.1:9109`, or
`argosfs managed mount --write --metrics-listen 127.0.0.1:9109 ...` for a
managed view. The mounted server exposes `/metrics`, `/commit-metrics` and an
explicit `/metrics/full` endpoint. `/metrics` and `/commit-metrics` are
bounded; they do not walk the namespace. `/metrics/full` additionally runs the
exhaustive namespace/tier audit and can hold the mount's read lock while it
runs, so do not use it for routine Prometheus scrapes.

The mount counters include write/create transactions, grouped requests,
transaction errors, sync requests/errors and the negotiated kernel-writeback
state. The standard scrape additionally reports the certified transaction ID,
root certification health and member capacity and usage. The
explicit full scrape adds tier statistics where applicable. Counters reset
when the mount opens.

The certified engine also exports data-plane byte counters, labelled by
accounting stage:

- `range_accepted`: successful caller range bytes
- `range_aligned_append`: caller bytes taking the aligned/full-block fast path
- `range_rewrite_input`: caller bytes taking the read-modify-write path
- `shard_payload_written`: physical shard payload bytes written

The last counter covers all data-plane writers, including repair, evacuation
and relocation. Use `shard_payload_written / range_accepted` as the physical
payload amplification ratio only over an isolated foreground run; metadata
and allocator I/O are intentionally excluded.

`argosfs_metadata_body_pages_total{kind="logical"|"allocator"}` reports metadata body accounting in 4 KiB units. BlockTree records staged
logical block sizes rounded up to 4 KiB under `logical`; shared allocation
records are part of that tree. This is not a physical shard-write byte counter.
Compare with `body` duration and measured device I/O when investigating metadata
write amplification.

`argosfs_background_verify_objects_total{result="checked"|"damaged"|"repaired"}`
counts objects examined by the delayed Autopilot payload verifier and the
recoverable damage it repaired. These counters stay at zero when
`ARGOSFS_VERIFY_WRITE_AFTER_MS` is disabled (the non-USB default).

Certified metadata commits expose `argosfs_commit_phase_duration_seconds_*`
for phases `total`, `prepare`, `body`, `root`, `certificate`, `deferred_drain`,
`materialize`, `payload` and `payload_verify`. The `total` phase spans a
successful certified metadata transaction; the member-facing phases cover
prepare/encode, body write, root publication and the certificate barrier.
`deferred_drain` wraps a background drain of the deferred overlay;
`materialize` covers turning the pending inode workset into a tree edit;
`payload` covers writing staged shard buffers; and `payload_verify` covers the
drain payload durability barrier and optional readback check. Non-strict
mounts default to background payload verification, so `payload_verify`
includes the required flush but no foreground readback; `-o verify_write`
or strict/offline paths restore readback.
Phase observations are wall-clock and are not additive across nested scopes.
They are not histograms.

Use before/after counter deltas alongside wall time, mode, workload and
durability barriers. A foreground edit or grouped request is not necessarily
a new certified transaction: deferred mounts publish a bounded workset at
drain. Do not equate an accepted asynchronous write with a durable
certificate. See [metadata engine](metadata-engine.md) for the publication
contract and [performance report](performance-report.md) for CI workloads.

The current metric names and labels are defined in
`src/frontend/metrics.rs` and `src/storage/raw/paged_metadata/metrics.rs`.
