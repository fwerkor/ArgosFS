# Metadata performance recovery plan

Status: active; PR #383 must not be merged on the basis of correctness tests alone.

## Baseline (same host, Release, FUSE, three-run medians)

| Metric | main 1edbce23 default | main strict | PR ea0d7a9a |
|---|---:|---:|---:|
| Sequential write (MiB/s) | 97.45 | 80.15 | 17.52 |
| Sequential read (MiB/s) | 2274.88 | 1345.45 | 2386.55 |
| Small create (/s) | 419.25 | 53.02 | 10.28 |
| Small stat (/s) | 10481.03 | 6256.12 | 1175.09 |

Quick workload: 128 MiB loop image, one member, no compression, 16 MiB sequential I/O with fsync, 256 small files. Compare identical workloads and separately measure strict vs default policies. These samples were sequential, not interleaved. Late 32-file microbenchmark: 3.2 KiB create/write took 110.19 ms (102.81 ms daemon CPU), 1073 read syscalls and 4280 KiB process read bytes per file; old default 3.54 ms, 3.44 ms CPU, 30 read calls and 12.2 KiB. Process read bytes include FUSE IPC and cached reads, not physical media reads. tmpfs and commit phase instrumentation show CPU/COW planning is dominant.

## Design and acceptance

Default writable mounts must use bounded asynchronous metadata submission. Preserve explicit strict durability, O_SYNC/O_DSYNC, sync/dirsync, fsync/fsyncdir and syncfs semantics. Data and metadata must be ordered before certified root publication; acknowledged asynchronous edits may be lost on a crash before a durability boundary. A failed deferred publication must fence the writer and surface an error to subsequent operations/durability calls. Never expose a new certified root identity until publication succeeds. Configuration, snapshots, rollback, repair, audit and unmount require explicit consistent boundaries. Preserve ACL checks, quorum safety, allocator root retention and non-reuse of live extents. No old-format migration or parallel legacy engine.

## Work checklist

- [x] Restore bounded FUSE kernel writeback, decoded frontend caches, group writes/creates, healthy shard read fast path (earlier PR commits).
- [x] Batch body barriers and reclamation (8819980d).
- [x] Batch record and block-tree COW paths; eliminate intermediate block generations (be75d8ce).
- [x] Separate authenticated reference ledger from immutable node bodies (ea0d7a9a).
- [x] Same-host default and strict baseline; controlled microbenchmark.
- [ ] P0: bounded dirty transaction overlay, merged point/range reads, visible revision separate from durable identity, pending-generation allocation/retirement, delayed-error fencing. Initial local prototype compiled, not pushed or validated; do not mark complete.
- [ ] P0: integrate async by default into writable mounts; timer/pressure batching, strict policy selection, all durability barriers and control transactions; document failure behavior and verify data ordering.
- [ ] P0: cross-transaction authenticated physical/allocator page and decoded logical-node caches with bounded memory; retain raw verification for audit/recovery and invalidate safely on device/topology changes.
- [ ] P0: reduce logical reference and COW amplification across multiple foreground edits; avoid retaining unpublished intermediate nodes; preserve snapshot edges.
- [ ] P0: safe positive and negative FUSE dentry caching with ordered ACL semantics, targeted invalidation and readdir fast path; remove unnecessary stat/block-tree work.
- [ ] P1: compact native binary encoding for hot records, avoid unconditional JSON/LZ4 and redundant digest computation; final schema only.
- [ ] P1: budgeted background reclamation and capacity refresh; no foreground rotation merely because an operation count advances.
- [ ] P1: sequential extent/data layout, payload batching, chunk size and fsync throughput tuning.
- [ ] Qualification: bounded dirty memory, visible uncommitted reads, deletion/range ordering, quota/ENOSPC, sync boundaries, snapshots, kill/reopen before and after publication, degraded replica/allocator failure injection, real FUSE and CapOS QEMU, randomized workload, Clippy. Verify synchronous and default paths separately.
- [ ] Performance: same-runner comparison against exact main, three or more repetitions, cold/warm and fsync-separated workloads; restore at least old default throughput on the four baseline metrics, check scaling beyond 256 files and report latency/memory. Do not weaken correctness to pass benchmarks.

## Progress log

2026-12-01: baseline and root-cause analysis completed. Local worktree `argosfs-pr383-perf` contains initial uncommitted overlay implementation in paged_metadata/mod.rs and managed/filesystem.rs and managed/codec.rs; all-target/all-feature cargo check passed with unused-method warnings before mount wiring. Remote shell became unavailable before tests or commit. This prototype is not a completed/default async implementation. Resume from existing worktree, inspect git status, fetch/rebase before pushing; do not discard uncommitted changes. Continue all unchecked work and update this plan with concrete evidence, not just implementation claims.
