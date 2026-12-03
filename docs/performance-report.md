# Performance report

The `Performance report` GitHub Actions workflow compares the loop-backed
ArgosFS FUSE frontend with ext4, XFS, Btrfs, F2FS, and OpenZFS on the same
Ubuntu runner. It also measures a regular directory on the runner filesystem.

| Scenario | Backing storage | Setup |
| --- | --- | --- |
| `argosfs-loop-default` | Image file | ArgosFS default group-commit policy, FUSE frontend |
| `ext4-loop` | Image file | Linux ext4 mounted as a loop device |
| `xfs-loop` | Image file (at least 384 MiB) | Linux XFS mounted as a loop device |
| `btrfs-loop` | Image file | Linux Btrfs mounted as a loop device |
| `f2fs-loop` | Image file | Linux F2FS mounted as a loop device |
| `zfs-pool` | Single file vdev | OpenZFS pool, `compression=off`, `ashift=12` |
| `host-directory` | Runner's filesystem | Regular directory, no loop image |

## Topology matrix

Quick CI covers the single-device baseline plus two-device stripe and mirror.
The weekly scheduled **Performance report** workflow and manual full runs add
the remaining groups below. Each multi-device member is a fresh sparse 1 GiB
image. The four-disk two-copy group is not equivalent to ArgosFS 2+2 parity.

| Group | ArgosFS | OpenZFS | Btrfs | bcachefs | ext4/XFS + md |
|---|---|---|---|---|---|
| Single | 1+0 | Single | Single | 1 copy | Native single |
| 2 devices, no redundancy | 2+0 | Stripe | RAID0 | 1 copy | RAID0 |
| 2 devices, one loss | 1+1 | Mirror | RAID1 | 2 copies | RAID1 |
| 4 devices, no redundancy | 4+0 | Stripe | RAID0 | 1 copy | RAID0 |
| 4 devices, any three losses | 1+3 | Mirror | RAID1C4 | 4 copies | RAID1 |
| 4 devices, two copies | — | Two mirrors | RAID10 | 2 copies | RAID10 |
| 4 devices, one loss | 3+1 | RAIDZ1 | RAID5 | — | RAID5 |
| 4 devices, two losses | 2+2 | RAIDZ2 | RAID6 | — | RAID6 |
| 6 devices, two losses | 4+2 | RAIDZ2 | RAID6 | — | RAID6 |

The replication/allocation policy of bcachefs is not fixed striping. Its
experimental erasure coding is not used as a production-equivalent baseline.
Btrfs RAID5/6 uses RAID1/RAID1C3 metadata, respectively. Parity modes are
benchmarked for performance only; this is not a claim of equal crash safety.
All devices share the runner's underlying storage.

The benchmark preserves the historical four metrics: sequential write
(including final fsync), warm sequential read, small-file create and stat.
It also measures buffered 4 KiB random write/read IOPS (queue depth 1,
final fsync on writes), concurrent small-file creation with four workers,
and small-file deletion. Neither small-file phase fsyncs every file.
Quick runs use 16 MiB and 256 small files, full runs use 128 MiB and 2048.
Scenario order rotates between repetitions.

PRs and main use quick with three repetitions; the independent Sunday
scheduled workflow uses full with five. Only the checked-out ArgosFS
revision is benchmarked. The retained historical acceptance baseline is
assessed separately (see [metadata performance plan](metadata-performance-plan.md)).

## Report and artifacts

The Actions summary starts with an ArgosFS overview, followed by one table
per protection class. Absolute rates and same-topology ext4/md ratios are
shown together; unavailable baselines produce no ratio. Additional metrics
and sample variability are collapsible. Missing/failed/skipped samples
remain visible, including partially completed runs.

- `rootfs-perf.jsonl`: requested matrix, all samples, failures and skips.
- `performance-summary.csv`: topology, baseline, medians, ratios and CV.
  Legacy `vs_ext4` columns are populated only for single-device results.
- `performance-report.md`: readable GitHub job summary.
- `environment.txt`: runner, kernel and filesystem tool versions.

## Requirements and interpretation

Mount privileges, loop devices, FUSE and filesystem tools are required.
OpenZFS, bcachefs and md RAID may be skipped only when their tools or
kernel support are missing; failures after setup is attempted remain
failures. ArgosFS and the native single-device/Btrfs cases are required.
Use `--strict-support` with `--require-all` to require every default case.
For targeted runs use `--scenarios` and optionally `--optional-scenarios`.

The loop-backed comparisons measure software overhead, not real physical
multi-disk scaling. FUSE and native drivers differ in caching, COW,
journaling and durability. This is diagnostic, not a performance gate.
Fixed physical hardware is needed for regression gating and true scaling,
degraded operation and rebuild throughput.

Run locally on a disposable test host with the relevant tools and kernel modules:

```bash
cargo build --release
python3 scripts/experiments/run_rootfs_perf.py --mode full --iterations 3 \
  --require-all --strict-support --output target/rootfs-perf/rootfs-perf.jsonl
python3 scripts/experiments/render_rootfs_perf_report.py \
  target/rootfs-perf/rootfs-perf.jsonl \
  --markdown target/rootfs-perf/performance-report.md \
  --csv target/rootfs-perf/performance-summary.csv --commit "$(git rev-parse HEAD)"
```

Use a fresh work directory and root or passwordless sudo. The script formats
only newly created images and their own loop devices, and destroys only its
uniquely named pools/arrays.

### Fair cold ArgosFS / ZFS reads

Do not label an ArgosFS restart with a populated persistent L2 as a cold
read. Keep these four measurements distinct: empty persistent L2 with
admission enabled, L2 disabled, populated persistent L2 with OS page cache
dropped, and immediate fully warm reread. For ZFS cold, export/import the
test pool (and ensure its ARC/L2ARC is empty) before dropping the OS page
cache. Use only disposable test pools when dropping caches or exporting
pools. Record logical bytes, member reads/writes, cache counters, pool
geometry, commit ID and verification exit status alongside wall time.

Use `scripts/experiments/run_cold_read_comparison.py` to alternate A/B and
B/A on the same host and day. The JSON configuration contains a `cases`
array with two objects, one per filesystem, e.g.:

```json
{
  "cases": [
    {
      "filesystem": "argosfs",
      "cache_state": "cleared-l2",
      "prepare": [["/path/to/prepare-argosfs-cold-test"]],
      "verify": ["borg", "check", "--verify-data", "/test/argosfs/repo"],
      "cleanup": [["/path/to/cleanup-argosfs-test"]]
    },
    {
      "filesystem": "zfs",
      "cache_state": "empty-arc",
      "prepare": [["/path/to/prepare-zfs-cold-test"]],
      "verify": ["borg", "check", "--verify-data", "/test/zfs/repo"],
      "cleanup": [["/path/to/cleanup-zfs-test"]]
    }
  ]
}
```

The operator-provided preparation hooks must perform the actual cache reset
and mount operations and exit nonzero if they cannot establish the stated
cache conditions. For ArgosFS, use a dedicated fresh `ARGOSFS_BLOCK_CACHE_DIR`
for the test daemon, clear its test L2 before mounting and drop the OS page
cache before verification. Never clear an active production cache. For ZFS,
verify ARC/L2ARC emptiness after export/import; disable persistent L2ARC
for the comparison or explicitly clear it. Keep matched repository content,
cache sizes and drive state fixed between rounds. The driver cannot itself
certify the cache state on arbitrary storage hosts.

Run:

```sh
python3 scripts/experiments/run_cold_read_comparison.py cold-config.json results.jsonl --rounds 4
```

The output contains each preparation and verification command, cache-state
label, round, elapsed verification time and exit status. Preparation and
cleanup time is excluded. A failed hook or verification aborts the comparison
instead of silently adding a successful sample. Record device and cache
counters in the host-specific hook or verification wrapper, outside the timed
path wherever possible. Report all valid runs and their spread; do not
compare a populated L2 to an empty ARC.
