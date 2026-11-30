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

Default writable mounts use bounded asynchronous metadata submission when filesystem-wide sync is negotiated. On kernels that cannot forward syncfs, automatic mode is synchronous; explicit `-o async` opts into deferred publication with the documented syncfs limitation. Preserve explicit strict durability, O_SYNC/O_DSYNC, sync/dirsync, fsync/fsyncdir and syncfs semantics. Data and metadata must be ordered before certified root publication; acknowledged asynchronous edits may be lost on a crash before a durability boundary. A failed deferred publication must fence the writer and surface an error to subsequent operations/durability calls. Never expose a new certified root identity until publication succeeds. Configuration, snapshots, rollback, repair, audit and unmount require explicit consistent boundaries. Preserve ACL checks, quorum safety, allocator root retention and non-reuse of live extents. No old-format migration or parallel legacy engine.

## Work checklist

- [x] Restore bounded FUSE kernel writeback, decoded frontend caches, group writes/creates, healthy shard read fast path (earlier PR commits).
- [x] Batch body barriers and reclamation (8819980d).
- [x] Batch record and block-tree COW paths; eliminate intermediate block generations (be75d8ce).
- [x] Separate authenticated reference ledger from immutable node bodies (ea0d7a9a).
- [x] Same-host default and strict baseline; controlled microbenchmark.
- [x] P0: bounded dirty transaction overlay, merged point/range reads, separate visible revision, pending-generation allocation/retirement and delayed-error fencing (4e1afd86; targeted tests passed).
- [x] P0: integrate automatic async negotiation, timer/pressure batching, strict selection, file/directory barriers and control drains (4e1afd86, 3d84b1b1). Real FUSE crash tests passed for automatic fallback and explicit async fsyncdir; capable-kernel syncfs negotiation still needs qualification.
- [x] P0: cross-transaction authenticated planning caches (1024 metadata pages and 512 allocator pages per member, 16 MiB decoded logical nodes); retain raw audit/recovery verification; invalidate overwritten pages and changed logical keys (3d84b1b1). Global memory budget and larger topology stress remain follow-up work.
- [x] P0: eliminate unpublished intermediate nodes across pending foreground edits; preserve snapshot edges (4e1afd86). Further profiling of remaining COW amplification is needed.
- [ ] P0: positive POSIX dentry/attribute TTL and READDIRPLUS implemented (3d84b1b1); ordered ACL stays daemon-authoritative. Negative dentry caching, finer invalidation and remaining redundant stat/block-tree work are unfinished.
- [ ] P1: compact native binary encoding for hot records, avoid unconditional JSON/LZ4 and redundant digest computation; final schema only.
- [ ] P1: deferred mounts move maintenance and capacity refresh to the background (2 s); refine reclamation budgets, capacity pressure reservation and synchronous-path costs.
- [ ] P1: sequential extent/data layout, payload batching, chunk size and fsync throughput tuning.
- [ ] Qualification: bounded dirty memory, visible uncommitted reads, deletion/range ordering, quota/ENOSPC, sync boundaries, snapshots, kill/reopen before and after publication, degraded replica/allocator failure injection, real FUSE and CapOS QEMU, randomized workload, Clippy. Verify synchronous and default paths separately.
- [ ] Performance: same-runner comparison against exact main, three or more repetitions, cold/warm and fsync-separated workloads; restore at least old default throughput on the four baseline metrics, check scaling beyond 256 files and report latency/memory. Do not weaken correctness to pass benchmarks.

## Progress log

2026-12-01: baseline and root-cause analysis completed. Local worktree `argosfs-pr383-perf` contains initial uncommitted overlay implementation in paged_metadata/mod.rs and managed/filesystem.rs and managed/codec.rs; all-target/all-feature cargo check passed with unused-method warnings before mount wiring. Remote shell became unavailable before tests or commit. This prototype is not a completed/default async implementation. Resume from existing worktree, inspect git status, fetch/rebase before pushing; do not discard uncommitted changes. Continue all unchecked work and update this plan with concrete evidence, not just implementation claims.

2026-12-01 continuation: local worktree now includes default writable FUSE mount deferred mode, bounded overlay (32 edits/2 MiB/8192 keys, pressure flush), 100 ms periodic worker, strict sync/dirsync mount mode, O_SYNC/O_DSYNC, fsync and fsyncdir, control/audit drain, unmount drain, separate visible revision and elimination of unpublished nodes across edits. Added a local fuser 0.18 downstream SYNCFS protocol patch (ABI 7.36 opcode 50, upstream advertised ABI 7.40 but omitted the request), with upstream license and path dependency. POSIX lookup/create TTL adjusted; ordered ACL stays uncached. Background maintenance and capacity refresh have moved off the async foreground path, initially at 400 ms intervals. All-target/all-feature cargo check passed (upstream fuser dead-code warnings). Three filtered deferred tests passed, including merged scan/order, certificate failure fencing/recovery, pending visibility, repeated partial writes, snapshot isolation and reopen. Terminal disconnected again before commit/push or release FUSE measurements; implementation remains in local uncommitted worktree, not verified on real FUSE, and checklist remains open. Next: finish crash-before-publication reopen assertion, verify real syncfs/fsyncdir/O_SYNC, inspect policy/allocator reserve/ACL invalidation and capacity behavior, run Clippy and targeted regression tests, build Release and compare baseline, then fetch/rebase and push. Continue caches, native encoding and sequential write optimization. Do not claim performance recovery without measurements.

2026-12-01 continuation (pushed 4e1afd86, 264e1c5d, 3d84b1b1): bounded overlay and planning caches implemented. Strict all-target/all-feature Clippy passed, as did four deferred unit tests, multiblock write/snapshot, quota and certified crash-boundary regressions. Release real FUSE kernel-writeback and ordered ACL tests passed, including separate crash/reopen tests after auto-mode syncfs and explicit-async fsyncdir. An earlier independent syncfs crash test exposed that merely implementing FUSE opcode 50 does not make ordinary Linux FUSE mounts receive it. Corrected policy to negotiate FUSE_HAS_SYNCFS and otherwise use synchronous certification unless explicitly mounted with `-o async`. The test host (Linux 7.0.0-28-generic) does not offer this capability. Explicit async still honors file/directory fsync, synchronous writes and clean unmount, but cannot promise that syncfs alone drains userspace on such a kernel. The capable-kernel negotiation path has not been exercised. Periodic publication is 500 ms with 32-edit/2 MiB/8192-key pressure limits.

### Phase 4–5 same-host Release results

All columns are three-run medians of the same quick FUSE workload. The automatic column uses the actual host kernel fallback, not asynchronous publication.

| Metric | main default | PR before this work | Phase 4 deferred | Phase 5 explicit async | Phase 5 auto (strict fallback) |
|---|---:|---:|---:|---:|---:|
| Sequential write (MiB/s) | 97.45 | 17.52 | 15.92 | 20.18 | 18.46 |
| Sequential read (MiB/s) | 2274.88 | 2386.55 | 1940.32 | 1366.47 | 2982.14 |
| Small create (/s) | 419.25 | 10.28 | 20.57 | 37.56 | 12.82 |
| Small stat (/s) | 10481.03 | 1175.09 | 320.86 | 4394.18 | 5004.31 |

Performance gate remains open. Explicit async improves create throughput about 3.65x and stat about 3.74x over ea0d7a9a, but both and sequential writes still lag main. Sequential reads vary substantially in the short workload; do not infer a stable regression or recovery from this alone. Next prioritize native binary hot-record encoding, reducing repeated tree/ledger work, dirty-capacity reservation, and data payload/extent batching. Run a longer workload and interleaved comparisons; complete degraded/topology and CapOS qualification.
