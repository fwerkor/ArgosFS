# Mounted commit telemetry

Use `argosfs mount-root ... --metrics-listen 127.0.0.1:9109`.
The mounted server exposes `/metrics` and a lightweight
`/commit-metrics` endpoint. Use the latter for foreground transaction
measurements without triggering full namespace/tier traversal.

The mount counters include write/create transactions, grouped requests,
transaction errors, sync requests/errors and the negotiated kernel-writeback
state. The full scrape additionally reports the certified transaction ID,
metadata free pages, replica health, member capacity and usage, and tier
statistics where applicable. Counters reset when the mount opens.

Use before/after counter deltas alongside wall time, mode, workload and
durability barriers. A foreground edit or grouped request is not necessarily
a new certified transaction: deferred mounts publish a bounded workset at
drain. Do not equate an accepted asynchronous write with a durable
certificate. See [metadata engine](metadata-engine.md) for the publication
contract and [performance report](performance-report.md) for CI workloads.

The current metric names and labels are defined in
`src/frontend/metrics.rs`. The removed checkpoint and journal phase
histograms are not exposed by the certified engine.
