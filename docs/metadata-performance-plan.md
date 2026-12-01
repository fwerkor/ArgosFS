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
