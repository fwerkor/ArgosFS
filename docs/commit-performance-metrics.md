# Mounted commit telemetry

Use `argosfs mount-root ... --metrics-listen 127.0.0.1:9109`.
The mounted server exposes `/metrics`, `/commit-metrics` and an explicit
`/metrics/full` endpoint. `/metrics` and `/commit-metrics` are bounded; they
do not walk the namespace. `/metrics/full` additionally runs the exhaustive
namespace/tier audit and can hold the mount's read lock while it runs, so do
not use it for routine Prometheus scrapes.

The mount counters include write/create transactions, grouped requests,
transaction errors, sync requests/errors and the negotiated kernel-writeback
state. The standard scrape additionally reports the certified transaction ID,
metadata free pages, replica health, and member capacity and usage. The
explicit full scrape adds tier statistics where applicable. Counters reset
when the mount opens.

Use before/after counter deltas alongside wall time, mode, workload and
durability barriers. A foreground edit or grouped request is not necessarily
a new certified transaction: deferred mounts publish a bounded workset at
drain. Do not equate an accepted asynchronous write with a durable
certificate. See [metadata engine](metadata-engine.md) for the publication
contract and [performance report](performance-report.md) for CI workloads.

The current metric names and labels are defined in
`src/frontend/metrics.rs`. The removed checkpoint and journal phase
histograms are not exposed by the certified engine.
