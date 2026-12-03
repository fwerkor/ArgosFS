# Metadata performance acceptance

The retired engine is not built in CI. Its recorded results remain the
minimum performance targets for the current implementation. See
[performance report](performance-report.md) for the active CI benchmark.

## Historical baselines

Same-host Release, one loop member, no compression, three-run medians.
Quick: 128 MiB image, 16 MiB sequential I/O with fsync, 256 small files.
Full: 512 MiB image, 128 MiB sequential I/O with fsync, 2048 small files.
The retired baseline is commit 1edbce23.

| Metric | Quick default | Quick strict | Full default |
|---|---:|---:|---:|
| Sequential write (MiB/s) | 97.45 | 80.15 | 136.51 |
| Sequential read (MiB/s) | 2274.88 | 1345.45 | 3225.26 |
| Small create (/s) | 419.25 | 53.02 | 378.28 |
| Small stat (/s) | 10481.03 | 6256.12 | 6299.18 |

## Retained implementation

Phase 23 (14b9be08), full workload, three alternating explicit-async
Release runs:

| Metric | Before | After |
|---|---:|---:|
| Sequential write (MiB/s) | 100.21 | 111.89 |
| Sequential read (MiB/s) | 3133.53 | 3863.44 |
| Small create (/s) | 389.60 | 382.17 |
| Small stat (/s) | 4966.26 | 4376.47 |

Historical full-default comparisons are not fresh interleaved measurements.
Sequential write and stat remain below the historical target. Read
throughput varies; immediate post-create stat is sensitive to kernel TTL
expiration. Automatic synchronous fallback must be qualified separately.
The phase 24–28 experimental runtime changes were discarded after failing
to improve the matched baseline. No format or integrity change is retained
from that experiment. Detailed phase measurements are preserved in Git
history at 14b9be08.

## Online topology transition regression

The #390 mounted namespace qualification adds a ninth member before copying
files. The staged configuration installed a freshly opened filesystem with
strict commits, full payload readback, and disabled runtime caches even though
the existing FUSE mount had negotiated deferred metadata. Preserve runtime
policy across the common staged configuration/replacement path, without
transferring cache contents or dirty work between physical generations.

Same-host Release, the #390 real FUSE workload with nine sparse image members
(4+5 erasure coding, zstd), base `17dc841e` versus the policy-preserving fix:

| Metric | Base | Fixed |
|---|---:|---:|
| 256-entry rsync (MB/s, decimal) | 0.273 | 3.393 |
| 2048-entry qualification | >400 s (timeout) | Passed |
| Remaining 1792-entry rsync (MB/s, decimal) | Not completed | 3.505 |

The fixed run completed checksum verification, compaction/reclaim, incremental
copy, audit, payload scrub and reopened checksum verification; peak mounted RSS
was 354 MB. These single-run image-backed results are not a qualification of
the raw-loop 333k-entry workload. The targeted regression tests both strict
and deferred modes and their write-verification/cache policy after replacement.

The subsequent full raw-loop run (#1294, `21aa9f97`) copied and verified
333,000 entries with a 15.31 GB unique payload. The 18,206-entry control
phase reached 15.68 MB/s; the remaining copy reached 12.72 MB/s. All nine
metadata replicas were certified, with zero create/write/sync errors before
compaction. The test stopped after about 25 minutes because an active
background scrub was incorrectly treated as incompatible with metadata-only
compaction. Membership/layout changes still require a completed maintenance
sweep, but relocating the metadata bank with unchanged member IDs preserves
its durable cursor and payload placements. Regression coverage includes
active scrub, rekey and evacuation across compaction, and rejection of
conflicting membership changes before staging without fencing the pool.

## Qualification

Measure comparable workloads, report actual mode and median of repeated
runs, and distinguish cold and warm metadata lookups. Include concurrent
writers, real devices, multiple/degraded members and strict durability.
The current performance report benchmarks only the checked-out engine
against native filesystems; it does not rebuild the retired engine.

The optional native FUSE io_uring transport remains opt-in: the KVM
comparison measured about 2x small-create improvement but 20–25% lower
direct-read throughput; classic read/writev is the default. The original
crash-test observation and subsequent successful repetitions are recorded
in the history. Full CapOS and large-scale topology/namespace qualification
remain separate gates. Do not infer that they passed from local smoke
tests or short throughput measurements.
