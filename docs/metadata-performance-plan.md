# Metadata performance recovery plan

Status: active; PR #383 must not be merged on the basis of correctness tests alone.

## Historical baseline (same host, Release, FUSE, three-run medians)

These archived measurements remain the minimum performance acceptance baseline for the current engine. They do not require maintaining the retired engine or rebuilding it in CI. The full-workload old-main measurements below also remain acceptance references for their corresponding workload.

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
- [x] P1: compact canonical Postcard binary hot records, binary node digest input, explicit positional stripe schema; cold management records retain bounded JSON and optional compression. Small records avoid LZ4; old development record format rejected (5b8c8f64).
- [ ] P1: deferred mounts move maintenance and capacity refresh to the background (2 s); refine reclamation budgets, capacity pressure reservation and synchronous-path costs.
- [ ] P1: sequential extent/data layout, payload batching, chunk size and fsync throughput tuning. Contiguous verified readback and bounded first-record seeks implemented; changing chunk size alone did not help. Deferred data flush/readback batching implemented; further measurement and optimization required.
- [ ] Qualification: bounded dirty memory, visible uncommitted reads, deletion/range ordering, quota/ENOSPC, sync boundaries, snapshots, kill/reopen before and after publication, degraded replica/allocator failure injection, real FUSE and CapOS QEMU, randomized workload, Clippy. Verify synchronous and default paths separately.
- [ ] Performance: restore at least the old default throughput on all four baseline metrics, for both the quick and full workloads, using three or more repetitions under matched host, workload, build, and durability conditions. Compare current-engine measurements with the recorded old-engine results; use dedicated local qualification for matched measurements and CI for current-engine comparisons against native filesystems, without building or benchmarking the retired engine in CI. Check cold/warm and fsync-separated workloads, scaling beyond 256 files, latency and memory. Do not weaken correctness to pass benchmarks.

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

### Phase 6: canonical encoding and ordered allocation hot paths (5b8c8f64)

The canonical record envelope now has schema version 2; the logical lifecycle key and node digest domains change with the binary schema. No older development image migration is provided. Authenticated physical COW pages, two retained roots, allocator/refcount invariants, quorum certificates and snapshot semantics are unchanged. Hot records use Postcard 1.1.3 positional encoding (including explicit stripe/extent option tags), with cold records in the separate JSON codec. Runtime range scans reuse authenticated decoded physical pages; offline audit/recovery continue to read actual devices. Single-record seeks bound the durable range by dirty candidates and merge local edits, pending edits and durable records without fetching a second result solely for pagination. Placement insertion checks the two nearest staged neighbors instead of scanning all staged extents, while independently checking durable/pending neighbors. Contiguous shard readback uses bounded 4 MiB buffers and retains byte-exact comparison and durability barriers.

Full local library suite: 322 passed, 11 ignored. Two additional tests for binary envelope rejection and three-layer ordered seeks passed. Clippy all targets/features with -D warnings and real FUSE kernel writeback/ordered ACL regression passed. The first full run exposed a cold member-observation serde omission; that record stays in the cold JSON codec, and the full rerun passed.

Same-host, Release, 3-run medians, explicit async on the test kernel:

| Chunk size | Write MiB/s | Read MiB/s | Create/s | Stat/s |
|---|---:|---:|---:|---:|
| 64 KiB (current default) | 24.49 | 2630.47 | 98.13 | 11972.39 |
| 256 KiB (old default) | 22.86 | 2602.00 | 94.68 | 10415.39 |
| 1 MiB | 23.48 | 2635.45 | 107.83 | 9325.64 |

Chunk size alone is not the sequential bottleneck; retain the 64 KiB default rather than increasing random-write amplification. The earlier preliminary auto/strict-fallback binary build (before first-record seek changes) achieved 23.63 MiB/s write, 2745.02 read, 26.71 create/s, 9976.51 stat/s. These are diagnostic, not final phase 6 numbers.

Microbenchmark with 256 KiB blocks, 16 MiB written in 1 MiB calls and one fsync: writeback accepted the writes in 0.027 s but fsync took 0.700 s; 15 daemon write transactions and only 2 certified generations. Direct I/O took 0.935 s to write and 0.006 s to fsync, 32 write transactions and 2 certified generations. Process physical readback was about 16 MiB on writeback. The remaining write bottleneck is not the number of certified metadata publications alone.

### Phase 7: deferred payload durability (d38edfec)

Deferred foreground edits now retain bounded expected shard bytes and flush/verify all staged data before certified metadata publication. Pressure threshold: 16 MiB of pending payload, in addition to the existing metadata thresholds; one already bounded compound transaction can cross the threshold before immediate drain. All writes complete before their reply, while the device durability barrier and exact byte readback are deferred. No independent data generation is published. Strict mounts and maintenance/relocation preserve immediate verification. Failure fences the writer before publishing a new root. A regression deliberately corrupts an acknowledged pending shard, checks fsync failure/fencing and reopens the old certified data.

All 325 non-ignored library tests passed (11 ignored); all-target/all-feature strict Clippy and real FUSE writeback/crash/ordered ACL regressions passed.

| Metric | Old main default | Phase 5 explicit async | Phase 7 explicit async | Phase 7 auto (strict fallback) |
|---|---:|---:|---:|---:|
| Sequential write (MiB/s) | 97.45 | 20.18 | 24.95 | 22.50 |
| Sequential read (MiB/s) | 2274.88 | 1366.47 | 2121.27 | 3464.99 |
| Small create (/s) | 419.25 | 37.56 | 129.08 | 26.72 |
| Small stat (/s) | 10481.03 | 4394.18 | 11745.50 | 9333.10 |

Three-run medians, same quick workload, current default 64 KiB. Stat has recovered in explicit async mode, while writes and creates remain below the old baseline. Phase 7 writeback profiling (256 KiB block size, 16 MiB) measured 0.019 s write submission plus 0.617 s fsync, daemon CPU 0.65 s, 12 foreground write transactions and 2 certified generations. This indicates CPU work still dominates despite data barrier batching. The test Xeon Gold 6138 has AVX2/AVX-512 but no SHA-NI. Native encoding currently repeats payload and plaintext SHA-256 in generation, placement validation, reconstruction and object validation; profile the individual stages and remove provably redundant computation while retaining independent content/placement verification. Also batch free-space allocations and reduce logical edit overhead; do not change default block size just to optimize sequential tests. Remaining capacity pressure, large topology, CapOS/QEMU and performance qualification stay open. Do not merge on these results alone.

### Phase 8: measured native checksum amplification (cc863dd3)

A temporary instrumented Release build of bb8a30ba, exercised by two 16 MiB
writes (writeback and direct, 256 KiB logical blocks), recorded 42 foreground
write transactions and 144 object preparations. The timings below are summed
across the writer thread and nested scopes overlap:

| Stage | Time (ms) |
|---|---:|
| Total write_many | 1296.12 |
| Decode and verify | 599.28 |
| Encode object | 403.13 |
| Prepare encoding | 199.39 |
| Free allocation (within prepare) | 3.94 |
| Placement indexing | 3.79 |
| Mapping tree | 3.48 |
| Namespace tree | 1.10 |

This is direct evidence that the remaining sequential bottleneck was data
codec/checksum CPU, not allocator or COW tree structure. The native construction
path now independently validates every encoded shard hash once, authenticates
decoded raw bytes/AEAD and compares exact source bytes without running recovery
on complete native shard sets or repeating the raw digest. The single plaintext,
uncompressed shard shares the raw digest; its independent payload checksum and
exact comparison remain. External encodings and degraded recovery retain their
full verifier. Address-independent physical pages reuse the identical logical
and physical digest after canonical validation; retained object edges cache
authenticated identity/length instead of repeatedly decoding placement records.

On the Xeon Gold 6138 (no SHA-NI), a Release microbenchmark of 128 MiB per
measurement showed Rust SHA-256 at 184.7–199.0 MiB/s versus ring at
332.6–356.5 MiB/s across 4 KiB–1 MiB inputs. The x86-64-only pinned ring 0.17.14
backend provides runtime optimized SHA-256; other architectures retain sha2.
Twelve boundary/large-message differential cases and a known SHA-256 vector
confirm identical digests. No format or checksum algorithm change. Cold
streaming hash paths retain sha2. Dependency locks for root, ztest and fuzz
were updated without unrelated version upgrades.

### Phase 9: independent native payload preparation (8438541a)

Pure native encoding and verification run on bounded scoped workers for
aligned blocks; only the canonical writer reserves IDs and allocates
authenticated extents and builds ownership/mapping edits. Workers never
publish roots or write payloads. All join before staging, errors discard the
unpublished edit. The first implementation spawned per-block threads and
did not improve the quick sequential workload. Follow-up grouped multiple
blocks per worker to reduce startup overhead; this also failed to improve
the workload. The production parallel preparation experiment is removed;
the new multi-block encrypted regression is retained. Added encrypted 2+1 parity,
compression, snapshot and deferred-write reopen regression.

| Metric | Old main | Phase 7 async | Phase 8 async | Phase 9 async |
|---|---:|---:|---:|---:|
| Sequential write (MiB/s) | 97.45 | 24.95 | 67.20 | 65.78 |
| Sequential read (MiB/s) | 2274.88 | 2121.27 | 1898.81 | 2179.96 |
| Small create (/s) | 419.25 | 129.08 | 128.57 | 135.84 |
| Small stat (/s) | 10481.03 | 11745.50 | 13146.36 | 13290.24 |

Three-run quick same-host Release medians, explicit async. Phase 8 auto
strict fallback: 60.39 / 2693.48 / 37.57 / 11352.10; phase 9 auto:
64.55 / 2819.55 / 36.92 / 11918.33 (same units). Phase 8 and 9 real FUSE
writeback/crash and ordered ACL regressions passed, 326 non-ignored library
tests passed, strict Clippy passed; the additional encrypted parallel
regression passed separately.

Instrumented phase-7 small-file decomposition (256 files): create and
close empty files took 0.712 s (~359/s); open/write 3200 bytes/close the
existing files took 1.458 s, with only 0.464 s within write_many. The next
small-file optimization should profile FUSE open/write/flush/release and
namespace cache invalidation rather than redesign the logical trees.

The grouped-worker trial (64 blocks, at most four scoped workers) achieved
60.22 / 2442.77 / 137.02 / 12518.32 in explicit async quick-test medians.
It did not justify retaining a more complex production path, so the serial
phase-8 implementation is the final selected code. The optimization plan
retains parallel codec work as an experimental opportunity only if a persistent
worker pool can demonstrate a reproducible gain on longer workloads. The
new encrypted multi-block snapshot/reopen regression is retained. No wire
format change or integrity relaxation was introduced by the selected changes.

### Phases 11–12: foreground request latency and immutable records (895d3ee6)

Deferred mounts no longer wait a fixed 500 us for a group of creates or
writes; already queued compatible requests are still merged. Strict mounts
retain the rendezvous window. CREATE returns the attributes of the exact
newly staged inode rather than rewalking the tree after publication. Read
traversals share authenticated immutable namespace bodies and independently
check the current ownership ledger. Mutations still copy and authenticate
new bodies. In the native uncompressed, unencrypted 1+0 layout, source and
shard hashes are identical: hash the source once, compare every byte of the
prepared shard against it, and retain independent post-write disk readback.
Healthy 1-data-shard reads reuse the verified shard hash only if the raw
and shard digests and exact sizes agree. All other layouts and external
encodings retain their full validation. No on-disk format changes.

| Metric | Old main | Phase 8 async | Phase 11 async | Phase 12 async |
|---|---:|---:|---:|---:|
| Sequential write (MiB/s) | 97.45 | 67.20 | 67.24 | 84.66 |
| Sequential read (MiB/s) | 2274.88 | 1898.81 | 1784.11 | 2502.92 |
| Small create (/s) | 419.25 | 128.57 | 176.27 | 163.35 |
| Small stat (/s) | 10481.03 | 13146.36 | 12919.70 | 14975.81 |

Same-host quick three-run Release medians. Phase 12 auto strict fallback:
74.06 / 2383.69 / 35.01 / 13006.21. Separate 256-file decomposition:
empty-file create+close 0.362 s (~707/s), writing 3200 bytes to existing
files with open/close 0.874 s (~293/s); daemon CPU 1.09 s total. Compare
phase-7 instrumented 0.712 and 1.458 s. The remaining small-file gap is
not empty inode creation alone. The quick read/stat results vary and the
full workload still needs qualification. 327 tests passed, 11 ignored;
strict Clippy and real FUSE writeback/crash and ordered ACL tests passed.

### Phase 13: unpublished-node discard provenance (090c2a16)

The logical edit distinguishes IDs reserved in this edit from IDs reserved in
previous unpublished edits. Dropped local nodes need no base lookup. Dropped
previous pending nodes carry explicit discard provenance; publication checks
that they are live in the overlay and the corresponding change is a deletion.
Only these proven never-certified records bypass durable absence lookups.
Ordinary deletions retain the existing validation and certified retirement.
No allocator or wire-format change.

Quick same-host Release medians (3 explicit async runs): 78.19 / 2019.10 / 186.98 / 15938.95. Automatic strict fallback (3 runs): 69.51 / 2881.94 / 36.16 / 12709.85. Units are write/read MiB/s and create/stat files/s. The small-file and stat results improved over phase 12, but sequential write/read were lower in these short runs; retain the simpler proven discard path and verify with longer interleaved workloads. All 327 library tests passed (11 ignored), strict Clippy and real FUSE regressions passed.

Performance gate remains open: focus on small-file write and close handling, longer interleaved comparisons, and full CapOS/topology qualification.

### Phases 14–15: eliminate repeated canonical validation and reference rewrites

The authenticated logical node is serialized once for its domain-separated
digest and record envelope. Newly constructed nodes carry their verified
descriptors and decoded values through the local edit and visible overlay.
Successful certification retains the cache of exactly the published values;
failed publication fences the writer and clears the cache. Other mutations
invalidate changed keys. The bounded decoded cache is 16 MiB, and the local
edit cache has its own 16 MiB bound. Ledger reads retain descriptor identity
checks and reflect staged reference changes. Recovery, audit and device
readback still perform their independent verification.

Block and namespace incoming references are accumulated as typed net changes
within each edit. Each addition/removal retains checked arithmetic and
descriptor identity validation; zero-reference nodes still release or retire
their outgoing edges according to the existing certified lifecycle rules.
Net-zero count changes no longer serialize or rewrite a ledger. The last-edge
path reuses the verified ledger rather than retrieving it again. The x86-64
SHA-256 backend now also handles multipart logical-node hashing with the
same domain and input bytes. No record schema or disk format change.

| Metric | Old main | Phase 13 async | Phase 15 async | Phase 15 auto |
|---|---:|---:|---:|---:|
| Sequential write (MiB/s) | 97.45 | 78.19 | 87.31 | 71.33 |
| Sequential read (MiB/s) | 2274.88 | 2019.10 | 2352.83 | 2366.09 |
| Small create (/s) | 419.25 | 186.98 | 247.47 | 43.02 |
| Small stat (/s) | 10481.03 | 15938.95 | 24225.25 | 27016.55 |

Same-host quick Release, three runs per mode; auto uses the older-kernel
strict fallback. 327 nonignored library tests passed, plus two new focused
tests (net-zero ledger update and byte-equivalent canonical node encoding
and digest); the extended cache test proves no redecoding after publication.
Strict all-target/all-feature Clippy and actual FUSE writeback/crash and
ordered ACL tests passed. Performance gate remains open for small-file
combined creation/write/close, automatic strict fallback, longer interleaved
workloads, degraded topology and full CapOS qualification. Next prioritize
typed object reference-count accumulation, unchanged view/lifecycle record
reuse, and eliminating repeat data-layout checks that do not cross an
independent integrity boundary.

### Native Linux FUSE transport

The downstream fuser copy is replaced by the ArgosFS-specific native ABI
endpoint. The callback surface, metadata engine and durability policies
remain unchanged. Root mounts use the kernel syscall and ordinary users
use the system fusermount helper solely for descriptor acquisition. No
libfuse library is linked. The transport owns request bounds, capability
negotiation, atomic replies, session authorization, lifecycle and reader
threads. The full real FUSE and POSIX suites remain required; the SYNCFS
negotiation is exercised synthetically when the host kernel lacks support.
Exact sparse seek remains tested on the buffered mount policy, since Linux
does not flush dirty writeback pages before LSEEK. The separate real kernel
writeback regression remains mandatory.

### Phase 16: object edges and typed view/lifecycle reuse

Object incoming counts now accumulate as checked typed net changes in the
same logical edit; intermediate counts are visible to subsequent operations,
last-edge retirement remains immediate, and net-zero changes need not
rewrite the ownership record. Newly constructed object identity/length
pairs are seeded into the existing verified cache. Views and lifecycle
records reuse typed decoded values with normal per-key invalidation.
Unchanged lifecycle state is not materialized. Weighted tier placement
computes each member's deterministic score once instead of hashing within
sort comparisons; ordering and digest bytes are unchanged. Short aligned
writes at or beyond EOF borrow the source rather than allocate/copy a
partial block. No schema change or independent verification removed.

| Metric | Old main | Phase 15 async | Phase 16 async | Phase 16 auto |
|---|---:|---:|---:|---:|
| Sequential write (MiB/s) | 97.45 | 87.31 | 85.20 | 76.90 |
| Sequential read (MiB/s) | 2274.88 | 2352.83 | 2430.51 | 2590.94 |
| Small create (/s) | 419.25 | 247.47 | 260.42 | 44.62 |
| Small stat (/s) | 10481.03 | 24225.25 | 23789.54 | 22873.33 |

Quick same-host Release three-run medians. Modest improvement in small
create/read; write/stat fluctuate slightly lower. Retain the reduced
record processing and bounded typed overlay. 330 library tests passed,
11 ignored, strict Clippy, real FUSE writeback/crash and ordered ACL passed.
New regression checks staged object counts and unchanged lifecycle omission.

### Interleaved full workload qualification

128 MiB sequential file, 2048 small files, 512 MiB loop image, single member,
no compression, same host and Release builds. Three alternating old main
(1edbce23) / phase 16 explicit async runs, medians:

| Metric | Old main | Phase 16 async |
|---|---:|---:|
| Sequential write (MiB/s) | 136.51 | 98.36 |
| Sequential read (MiB/s) | 3225.26 | 2968.29 |
| Small create (/s) | 378.28 | 197.77 |
| Small stat (/s) | 6299.18 | 4676.09 |

The large-directory workload exposes remaining scale-dependent overhead;
quick hot stat measurements do not generalize. The stat test follows
creation immediately, so differing creation durations and dentry TTL
expiration confound the cold/warm comparison. Read throughput also varies
substantially. Separate cold/warm directory and stat tests at matched
namespace sizes; profile physical COW planning, reclaim, reference deltas,
metadata capacity reservation and frontend cache behavior as directory
size grows. Keep correctness and strict durability qualification gates
open. Full CapOS/topology qualification is not complete.

The phase-16 benchmark binary and full local suite were built before the
concurrent native Linux FUSE transport merge (ebd2da3d). The engine changes
were rebased on that merge and pushed; the combined branch requires fresh
end-to-end Release qualification. Do not attribute these timings to the
new native transport.

### Phase 17–18: profile scaled workloads and reuse private COW nodes

Re-established the full-workload baseline at 5ccf8063 with native Linux
FUSE: 95.03 MiB/s sequential write, 3333.82 MiB/s read, 193.99 create/s,
4544.48 stat/s (three runs). Real FUSE writeback passed.

Temporary scoped timing probes in a separate worktree measured eight
successive groups of 256 create/write/close operations on a single
directory, followed by cold and warm lookup/stat. No probe is included
in the production source. Initial full metrics scrapes were identified
as a confound (they may traverse the namespace); repeated with the
lightweight /commit-metrics endpoint. The clean profiling run recorded
6145 foreground edits, 211 certified publications, 177186 namespace
body accesses (including the subsequent stat phases). Create rates for
successive groups were 299, 259, 240, 225, 222, 219, 205, 202 files/s.
Cold stat after expiry: 2982/s; immediate warm stat: 51082/s. This is
not a direct cold/warm comparison against old main.

| Instrumented scope | Calls | Cumulative seconds |
|---|---:|---:|
| write_many | 2048 | 2.1422 |
| foreground_overlay | 6145 | 1.9477 |
| create_inode | 2048 | 1.8940 |
| flush_pending | 214 | 1.5054 |
| namespace_tree (batch updates) | 4096 | 1.4948 |
| certificate_total | 211 | 0.8500 |
| physical COW prepare | 211 | 0.6295 |
| stat | 16392 | 0.4744 |
| physical allocator | 211 | 0.1182 |
| reclamation | 11 | 0.1212 |
| metadata headroom | 6156 | 0.0122 |

Scopes are nested and must not be summed as disjoint costs. At this
scale, maintenance and allocator checks do not dominate; simply
increasing the certification batch cannot close the gap. The extra
foreground edits beyond create and write still need exact request-level
attribution. Prioritize repeated logical namespace COW work, then
profile the attribute/update and frontend paths separately.

Phase 17 transfers exact unchanged child edges from a consumed,
exclusive, unpublished parent, rather than incrementing and releasing
the same references. Ownership changes for replaced children still use
the checked ledger. This alone reached 235.57 create/s, 4967.46 stat/s
and 92.83/3086.93 MiB/s write/read on the three-run full workload.

Phase 18 additionally reuses the identifier of the consumed private
node for its first replacement, including splits. Eligibility requires
the ID to be beyond the certified lifecycle cursor, a unique incoming
reference, and an incoming edge that the caller consumes. Shared or
certified nodes retain ordinary COW. The replacement body and descriptor
are staged together, with new incoming ownership established in the
same atomic edit. Old certified roots, snapshot references, and disk
readback remain unchanged. Sorted leaf merges move existing records
rather than rebuild a BTreeMap and clone every split chunk. This changes
neither the schema nor the certification format.

128 MiB / 2048 files, three alternating same-host Release baseline and
phase-18 runs, explicit async:

| Metric | Phase 17 baseline | Phase 18 |
|---|---:|---:|
| Sequential write (MiB/s) | 97.44 | 103.38 |
| Sequential read (MiB/s) | 3159.47 | 3828.01 |
| Small create (/s) | 200.41 | 252.19 |
| Small stat (/s) | 4504.11 | 4438.57 |

Creation improved 25.8% over the matched native-FUSE baseline; read
improved in these short samples but varies, and stat remains essentially
flat. The new full workload still trails the previous old-main medians
(136.51 MiB/s write, 378.28 create/s, 6299.18 stat/s). No claim of full
performance recovery. Full library suite passed (335 passed, 11 ignored);
additional regression verifies a private node ID is reused with no
lifecycle cursor growth until certification, and that the next edit
allocates a new ID. Strict Clippy and real FUSE writeback/crash and ACL
regressions passed. Next investigate the third foreground edit per small
file and cold directory lookup/attribute amplification; transfer private
ownership in the block-mapping path only after measuring it. CapOS and
broader qualification remain open.

### Native FUSE transport measurements

The native frontend encodes fixed-size entry, attr, open, create, write,
xattr-size and statfs responses in stack buffers. Authorized POSIX misses
use a five-second negative dentry TTL; the mount exclusively owns the
namespace, and ordinary VFS create/link/rename/unlink invalidate these
entries. Ordered ACL mode remains uncached; positive entry TTL is bounded
by both parent and child authorization policy. A real kernel fixture
observed one LOOKUP for 1,000 repeated missing-name stats. Compatibility
checks exercise create, rename, link, mkdir, symlink and removal after
cached misses.

Native invalidation notifications support attributes, data ranges and
individual names. Real mounted tests validate attribute refresh and
positive-entry invalidation. On Linux 7.0.0-28-generic, invalidating a
cached negative name after an out-of-band create returned ENOENT and did
not clear the miss. Do not treat this as success or enable negative caching
for externally mutable namespaces. Notifications must run outside engine
locks and request handlers because the kernel can synchronously write back.
No unconditional notification is added to the hot path.

FUSE_DEV_IOC_CLONE and ownership transfer of receive buffers for writes of
at least 256 KiB are available for experiments. The latter avoids the
transport-to-transaction payload copy, keeps compact allocations for small
writes, and bounds both retained and outstanding full-size buffers to 16.
At the limit it falls back to compact copying. These mechanisms are opt-in
via ARGOSFS_FUSE_CLONE_FD=1 and ARGOSFS_FUSE_REUSE_WRITE_BUFFERS=1.

Same candidate Release binary (source based on 5ccf8063), single-member
host volume, compression disabled, explicit async and direct I/O. Four
concurrent writers each wrote 96 MiB in 1 MiB calls, fsynced, then four
threads issued 40,000 repeated missing-name stats in total. Three
interleaved runs per mode, payload readback verified, medians:

| Transport | Write MiB/s | Missing stat/s |
|---|---:|---:|
| Shared fd, compact copy | 100.29 | 36454.32 |
| Cloned fd, compact copy | 94.81 | 35381.59 |
| Cloned fd, receive-buffer ownership transfer | 97.69 | 32836.87 |

The preliminary 64 MiB run also failed to show a reliable improvement
(101.62 / 98.34 / 94.52 MiB/s). No speedup is claimed for clone or buffer
reuse; default remains shared fd and compact copy. The final bounded-pool
and notification changes were made after these measurements. The native
transport does not claim kernel-to-userspace zero-copy: the receive-buffer
transfer avoids only an extra userspace copy. FUSE-over-io_uring is not
implemented by this change. The test host reports enable_uring=N;
the kernel's per-CPU registration and commit-and-fetch lifecycle needs
a separately qualified transport with a functional kernel capability.
Do not negotiate FUSE_OVER_IO_URING without such an implementation.

### Phase 19–20: attribute writeback attribution, private block COW and read locality

Rebased onto f048ae58, including the concurrent native FUSE transport work.
The initial three-run full-workload baseline was 96.86 / 3544.25 /
243.32 / 4127.58 (write/read MiB/s, create/stat files/s).

A temporary request trace on eight ordinary small files identified exactly
one WRITE followed by SETATTR with valid mask 0x460 (MTIME, FH, CTIME)
per file. Kernel mtime precedes userspace write completion. Discarding
the request or substituting the daemon's later timestamp would be a
semantic change. The existing timestamp semantics are preserved, but
the authenticated inode from the exclusive frontend guard is reused
instead of performing another pre-update stat; unchanged-size updates
return the resulting attributes directly. Size changes still recompute
allocation accounting. The trace was isolated from production sources.

Block mapping batches transfer exact unchanged child/object edges and
reuse exclusive, never-certified node IDs under the same lifecycle
and unique-ownership conditions as the namespace path. Replacement
objects establish new ownership before old references are released;
retired extents still use the existing delayed reclamation. Shared
and certified nodes remain COW. Sorted merges avoid rebuilding maps.

Bounded read locality hints remember namespace leaves per key class
and one block leaf. They are bound to the complete root descriptor
and visible revision, only enabled with the runtime cache, and never
admit local uncommitted edits. Leaf descriptors and current ownership
are verified on hits. Sector accounting uses a hinted leaf only when
the inode is strictly interior to its inode range, proving adjacent
leaves cannot hold any blocks of that inode. Boundary cases retain
full traversal; branch ranges are located by binary partition.
Recovery and audit do not use the new hints. No schema change.

Three alternating 128 MiB / 2048-file full Release runs per comparison,
explicit async, same host:

| Metric | Phase 19 baseline | Phase 19 candidate | Phase 20 baseline | Phase 20 candidate |
|---|---:|---:|---:|---:|
| Sequential write (MiB/s) | 100.57 | 96.39 | 101.51 | 101.80 |
| Sequential read (MiB/s) | 3389.92 | 3059.92 | 3095.57 | 3216.70 |
| Small create (/s) | 245.77 | 251.67 | 243.82 | 275.18 |
| Small stat (/s) | 3850.25 | 4126.83 | 4458.87 | 4275.40 |

Phase 20 improves full small-file throughput 12.9% in the matched
comparison; sequential results are effectively close and immediate
stat fluctuates lower. A separate single cold/warm comparison at
matched 2048-file directory size (six-second TTL expiration):
cold listing 54844 -> 74899/s, cold stat 2556 -> 2911/s, daemon CPU
0.61 -> 0.56 s for cold stat, immediate warm stat 46432 -> 49248/s.
Stat following listing 4615 -> 4528/s. The single cold pair is
exploratory rather than a statistically established gain.

339 library tests passed, 12 ignored, plus the focused 80-file
private block reuse / view-hint regression (snapshot, overwrite,
truncate, rename, reopen and full audit). Strict Clippy, real FUSE
writeback/crash and ordered ACL regressions passed. Full CapOS,
larger/degraded topology and old-main performance qualification
remain open. No claim of a major breakthrough this round. Further
work should investigate repeated namespace inode materialization
within timestamp-only edits, durable/visible cache generations and
physical COW costs on sustained, longer workloads rather than
discarding valid kernel timestamp requests.


### Native FUSE ring transport and batched lookup release

The optional ABI 7.42 FUSE-over-io_uring transport is implemented in
`src/frontend/fuse/uring.rs`. It preflights module enablement, CPU topology
and URING_CMD support, negotiates FUSE_OVER_IO_URING only after successful
preflight, and uses bounded REGISTER / COMMIT_AND_FETCH slots. The
classic device still carries lifecycle messages and notifications.
The shared reply guard and engine queues preserve the existing durability
policy. Startup incompatibility falls back before negotiation in opt-in
mode; a failure after negotiation terminates the mount rather than silently
switching protocols. Cancellation is drained before releasing registered
memory; an unrecoverable cancellation failure retains affected buffers for
safety until process exit. Required mode fails if no ring request is processed.

The default path now batches FORGET processing in groups of up to 128
references per engine lock acquisition. The existing mounted notification
test also verifies actual page-cache range invalidation.

New protocol tests cover SQE128 field encoding, ring request/reply layout,
CPU slot bounds and negotiation. Local kernel 7.0.0-28-generic has
enable_uring=N in a shared user namespace; no global parameter was changed.
The actual ring path is not yet qualified and is not enabled by default.
The existing Rust CI workflow provides the manual
full_native_fuse_uring input, which requires a capable hosted runner and
fails rather than counting classic fallback as a successful ring test.
This implementation does not negotiate newer kernel buffer pools or
kernel-to-userspace zero-copy. No ring throughput improvement is claimed.


### Final native FUSE transport qualification (Linux 7.0 KVM)

Removed the experimental cloned device descriptors and userspace receive-buffer
pool, including their configuration switches and tests, after the prior A/B
showed no stable gain. The classic reader reuses one receive buffer per
thread and passes a compact owned WRITE payload directly to the transaction
queue. This removes 199 net source lines without reducing default behavior.

A dedicated KVM guest with four vCPUs, 4 GiB RAM and Ubuntu Linux
7.0.0-44-generic (CONFIG_FUSE_IO_URING=y) enabled the module parameter only
inside the guest; the shared host remained unchanged. Required mode registered
eight slots and actually served ring requests. Release fixtures passed
precise attribute/dentry/page invalidation, readonly snapshot, open/unlink
and reopen, and dynamic topology with grouped creates/writes. Real Release
CLI writeback and ordered ACL tests passed. The first 12-cycle crash
recovery run passed. A subsequent run failed offline fsck at cycle 1
after a valid recovered payload; the prior test suppressed command stderr,
so the root cause cannot be attributed to either transport. Two additional
12-cycle runs per transport (48 cycles total) all passed, including the
snapshot oracle and final scrub. The failure remains a qualification
observation, not a confirmed fix. The crash test now prints command output
on failure without relaxing assertions.

Two same-binary A/B sessions in the guest, four workers, compression off,
explicit async/direct_io, 384 MiB writes plus fsync, 512 small creates
with one-byte payload, 384 MiB readback verified, three interleaved runs per
transport in each session. Median results:

| Session | Transport | Write MiB/s | Small creates/s | Read MiB/s |
|---|---|---:|---:|---:|
| 1 | read/writev | 146.60 | 392.82 | 707.52 |
| 1 | io_uring | 155.29 | 859.43 | 533.84 |
| 2 | read/writev | 153.31 | 447.94 | 694.39 |
| 2 | io_uring | 152.35 | 878.09 | 556.05 |

The small-file benefit is repeatable (1.96–2.19x); sequential write
differences are small and variable, and direct reads regress by 20–25%.
Keep io_uring opt-in, not the production default. These are isolated guest
transport comparisons, not a main-branch or physical-device benchmark.
No new kernel buffer-pool or passthrough mechanisms are planned absent
evidence from profiling. The full PR CI and complete CapOS qualification
remain separate release gates.

### FUSE closeout

The completed CI at cc69f171 passed Rust tests on both architectures,
mounted FUSE compatibility, mounted permissions, and both CapOS target
compiles. The pjdfstest subset (176 files, 8,381 assertions) exposed six
failures confined to chmod/12.t: Linux without HANDLE_KILLPRIV sends
SETATTR to remove set-id bits before a nonowner write. The POSIX
kernel-permissions path now allows only write-authorized removal of
existing set-id bits from a regular file, with no other attribute changes;
ordered ACL authorization and explicit chmod remain unchanged. The
mounted regression checks all three set-id combinations in buffered and
writeback modes and verifies unauthorized chmod is rejected. Local
writeback, ordered ACL, protocol tests and strict Clippy passed. The
newer CI Clippy as_chunks diagnostic was also fixed.

Extended process-crash testing reproduced the earlier offline fsck
failure on the *classic* transport: the selected quorum had a valid
payload but disk-0002 had no current certified root. This is the
interrupted replica-publication case already covered by the certified
engine's repair semantics, not evidence of a torn acknowledged payload.
Offline fsck deliberately reports stale replicas. The mounted crash
oracle now recognizes only the two explicit member-local interrupted
publication diagnostics, exercises ordinary writable reopen and fsync,
and requires a subsequent exhaustive fsck and identical payload.
Unexpected audit errors still fail; no automatic repair is added to
read-only fsck and the historical-view and scrub assertions remain.

The isolated Linux 7.0 KVM guest completed 144 crash cycles (three
seeds, 24 cycles per seed per transport) using the cc69f171 Release
binary and the strengthened oracle, including actual stale replica
recoveries. Both classic and required ring modes completed every
run. The set-id change and the minor lint fix were checked separately
with the updated local debug build. Full post-change GitHub CI and
CapOS QEMU remain release gates. The native transport is frozen; do
not add further speculative transport optimizations.

### Phase 21: typed inode workset, delayed logical COW materialization

The previous deferred implementation still constructed canonical namespace
nodes on each WRITE/SETATTR. The new bounded typed workset retains the final
existing regular-file inode for each (view, inode) until the transaction is
frozen. Read-after-write resolves the visible typed value first. Attribute
updates and compound writes share the workset; strict mode retains immediate
canonical publication and batched namespace updates. Directory creation,
deletion, mapping/ownership changes, quota accounting and recovery continue
to use the existing canonical edit machinery.

Existing-key replacement does not change namespace ordering or rank.
Canonical namespace mutations consume any superseded workset value in the
same atomic foreground edit. At every drain (fsync, explicit flush, pressure,
periodic worker, snapshot or topology barrier), group the final inode
replacements by view and build the authenticated namespace tree once. Only
then flush/verify payloads and publish the certified physical COW transaction.
Materialization failure fences the writer, just like data verification or
certificate failure. A direct commit rejects undrained inode work. The
workset is bounded by 1024 entries and an estimated 2 MiB of typed storage
plus one bounded foreground edit; existing pending record/payload budgets
and 32-edit threshold remain. No schema or durability policy change.

The focused root/cursor regression verifies nine successive timestamp
edits leave the canonical root and allocation cursor unchanged, produce
no encoded record changes, and expose the latest inode. Draining creates
one new leaf and its old-root retirement record. A second regression covers
write/SETATTR, snapshot visibility, rename, unlink, sync, reopen and audit.
The existing deferred corruption/fencing and namespace recovery tests pass.

Latest native FUSE baseline cc69f171, identical full workload (128 MiB
sequential and 2048 files), three alternating Release runs, explicit async:

| Metric | Baseline | Typed workset |
|---|---:|---:|
| Sequential write (MiB/s) | 97.30 | 107.32 |
| Sequential read (MiB/s) | 3175.95 | 3479.63 |
| Small create (/s) | 262.44 | 350.29 |
| Small stat (/s) | 4460.27 | 4895.39 |

Small-file rates per pair: 262.44 -> 377.78, 258.30 -> 350.29,
263.22 -> 287.60. Median +33.5%; all three pairs improved, but the third
pair indicates substantial variance. Historical old-main full median
378.28/s is a reference, not a new interleaved old-main comparison.
An initial comparison was invalid because two worktrees sharing Cargo's
target directory reused the same release binary. It is excluded; the
accepted baseline and candidate have distinct verified SHA-256 digests
(c2bbd7d3 and 9ec4807a prefixes). Real FUSE writeback/crash and ordered ACL
regressions passed on the verified candidate. 341 library tests passed,
12 ignored, plus two focused regressions. Strict Clippy passed.

Remaining architecture work (do not treat this phase as completion):
* Generalize delayed materialization to directory and block-mapping edits
  only with exact read-your-writes range/rank/ownership semantics. Measure
  whether creation and mapping materialization still dominate after this
  inode workset; avoid a second canonical namespace representation.
* Separate immutable payload preparation and device I/O from the frontend
  global State writer lock. Use bounded, versioned reservations with
  per-inode ordering and topology/key-epoch revalidation; a single ordered
  publisher must establish ownership and certify only completed verified
  reservations. Unpublished failed jobs must never expose or reuse extents.
  This is not implemented by spawning threads under the existing lock.
* Add object-scoped cache invalidation; distinguish namespace and mapping
  generations. Keep cold reads authenticated, including repair/reopen.
* Independently measure write/readback bytes, CPU, and device barrier time
  on real disks and multiple members. Mandatory readback remains enabled;
  no durability or safety reduction is authorized by these benchmarks.
* Repeat matched old-main/candidate long workloads, concurrency, strict
  fallback, fault injection, CapOS and multi-member qualification before
  merging PR383.

Phase 21 was rebased onto bc13c3af, retaining the concurrent kernel-authorized
set-id removal fix and FUSE qualification notes. The combined source passed
strict Clippy; the Release benchmark predates these concurrent frontend
changes and must not be described as a fresh qualification of the combined tip.

### Phase 22: typed CREATE workset and visible directory rank

The deferred inode workset is extended to ordinary regular-file CREATE
without ancestor quota memberships. Newly allocated inode IDs, the typed
new inode, parent attributes and the directory entry are staged atomically;
no canonical namespace nodes are constructed on the CREATE hot path.
Subsequent WRITE and SETATTR update the same typed inode. Point lookup
consults the workset before the canonical root. Directory cursor pagination
merges bounded sorted additions with canonical results. Ordinal pagination
translates the visible offset using the canonical insertion ranks of the
pending additions; pending entries and existing entries retain exact name
ordering, including across leaf splits. Structural operations materialize
the visible pending creations in the same private edit before ordinary
canonical mutations. Quota-member changes and strict mode retain existing
canonical semantics. The tier classifier drains the workset before its
canonical namespace traversal.

The workset's existing inode budget remains; new entries are independently
bounded at 1024 records or estimated 512 KiB, with one bounded edit allowed
to cross the threshold before draining. No durable schema, certification,
payload verification or recovery changes. The pending entry map stores
only additions; local None denotes consumption by the canonical edit,
not a visible deletion. A successful certification drains both typed maps.
The regression covers 100 interleaved existing and staged names across
several pagination sizes, duplicate creation rejection, write/read,
rename, unlink, snapshot isolation, sync, reopen and full audit.

Same-host full workload (128 MiB sequential, 2048 small files), three
alternating Release runs, explicit async, baseline 7e1f2211:

| Metric | Baseline | Phase 22 |
|---|---:|---:|
| Sequential write (MiB/s) | 100.09 | 103.54 |
| Sequential read (MiB/s) | 3030.46 | 2928.79 |
| Small create (/s) | 292.22 | 439.10 |
| Small stat (/s) | 5051.64 | 4648.65 |

The three create pairs were 331.78 -> 403.18, 289.40 -> 439.10,
292.22 -> 467.44. Median +50.3%, all three improved; all candidate
runs also exceed the historical old-main full create median (378.28/s).
That historical comparison is not a freshly interleaved old-main
benchmark. Sequential write is modestly improved, read and immediate
stat regress in these samples; cold/warm effects and variation still
require qualification. Baseline and candidate release SHA-256 prefixes
701fc4c9 and ab8696da were independently verified. 343 library tests
passed (12 ignored), plus the new directory regression. Strict Clippy
and real FUSE writeback and ordered ACL regressions passed. Keep the
performance gate open for strict fallback, concurrent/real-device
throughput, and broader fault/CapOS qualification.

Next high-leverage work: block mapping typed deltas require exact
point/range accounting and ownership of staged objects, including
overwrite, truncate, clone, snapshot and failure paths. Do not defer
references without reserving the staged object's lifetime. The data
pipeline remains locked to the ordered writer; device I/O outside the
lock requires versioned extent reservations and failure fencing, not
merely extra encoder threads. Neither change is implemented in this
phase. Reprofile the post-CREATE-workset hot path before choosing them.

Phase 22 was rebased onto 1df1c86d, which includes concurrent recoverable
metadata ENOSPC handling and segmented capacity changes. Pending directory
entries are included in conservative pressure estimates and both the
foreground and materialization undo records; a known pre-publication
capacity rejection restores the accepted names and their byte accounting.
The combined source passes 349 library tests (12 ignored) and strict
Clippy, including the added typed entry undo test. The performance figures
and real FUSE tests above precede the concurrent capacity changes; a fresh
combined-tip Release comparison remains necessary.

### Phase 23: append mapping workset and owned payload buffers

Extend the typed deferred workset to append-only block mappings. Eligibility
requires every written block start to be at or beyond the inode's pre-write
EOF; distinct compound-write inodes retain this condition independently.
Every new mapping owns an explicit temporary object reference. The object,
placement and allocator records participate in the ordinary deferred edit.
The logical block tree is constructed at the drain, in one sorted update
per view. Canonical leaves acquire references before temporary ownership is
released; net reference changes cancel. Overwrites, range removal,
truncation and other canonical block mutations first materialize the
pending mappings in the same private edit. No extent is released early.

Point resolution and read-after-write consult the staged mapping.
Allocated-sector accounting adds the disjoint staged ranges; SEEK_DATA
and SEEK_HOLE merge canonical and staged append ranges. Snapshots and
control operations retain their existing drain barriers. Capacity pressure
includes mapping work (bounded at 4096 entries), and the recoverable ENOSPC
undo records restore pending mappings together with their object records
and payloads. Strict mode uses the original immediate canonical path.
No on-disk schema change.

Foreground encoded shard buffers now move directly into the deferred
verification batch instead of being copied after device writes. Offline
and borrowed-buffer callers retain the existing synchronous write/readback
path. Independent byte-for-byte verification, payload write ordering and
fencing remain unchanged.

Same-host explicit-async full workload, 128 MiB sequential / 2048 files,
three alternating Release runs against 5c9bea8e:

| Metric | Baseline | Phase 23 |
|---|---:|---:|
| Sequential write (MiB/s) | 100.21 | 111.89 |
| Sequential read (MiB/s) | 3133.53 | 3863.44 |
| Small create (/s) | 389.60 | 382.17 |
| Small stat (/s) | 4966.26 | 4376.47 |

Sequential write pairs: 100.21 -> 105.12, 98.89 -> 112.14,
104.85 -> 111.89; median +11.7%. Read measurements vary substantially.
Create median -1.9%, stat -11.9%; do not claim universal improvement.
Retain the write-path improvements and investigate separate cold stat
and cache expiry, including pending-map overhead, before final
qualification. Baseline and candidate Release SHA-256 prefixes 2c5accd0
and e08eac39 verified. Full final library suite: 350 passed, 12 ignored.
Strict Clippy, actual FUSE writeback/crash and ordered ACL passed.
Focused regression covers staged append reads, sector/seek accounting,
overwrite, hole punch, truncation, snapshot, sync, reopen, audit and
capacity-undo mapping restoration.

The append-only workset is intentionally narrower than general
overwrite/range deltas. The global frontend write lock still covers
allocation, encoding and device writes; independently versioned extent
reservations, ordered completion and revalidation remain necessary for
safe pipeline decoupling. Do not confuse the owned-buffer optimization
with parallel write execution. Before expanding the workset, reprofile
the pressure-triggered publication, object allocation and native
device readback costs. Multi-member, strict-mode and CapOS qualification,
longer concurrency workloads and a freshly interleaved old-main
comparison remain open.
