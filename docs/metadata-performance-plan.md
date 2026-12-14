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

## Current implementation

The historical numbers above are comparison baselines, not measurements of
BlockTree. Current benchmarks use the sole production engine. Track actual
write/read amplification, cold and warm read performance, peak memory,
durability latency, space reclamation and topology behavior. Compare matched
layouts, hardware, cache state and durability policies. Historical phase
reports remain available in Git history.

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
