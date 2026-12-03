# Raw and Loop Block Backend

ArgosFS supports three storage backends:

- `HostFsBackend`: compatibility and development mode. Shards are normal files
  under `.argosfs/devices/*/shards`.
- `LoopBlockBackend`: unprivileged block-semantics mode over fixed-size image
  files. Images are accessed only through `read_at`, `write_at`, `flush`, and
  capacity checks.
- `RawBlockBackend`: block-device mode for real devices or partitions. It uses
  the same raw layout as loop images and does not create ext4, XFS, btrfs, tar,
  sqlite, or a host directory tree inside the device.

## Layout

All multi-byte fields are explicitly little-endian. The current v1 layout is
4 KiB aligned:

```text
0                 protective header
4 KiB             primary superblock
64 KiB            device label
1 MiB             journal region
4 MiB             metadata region, two checkpoint slots
12 MiB            allocator region
16 MiB            data extent region
end - 1 MiB       backup superblock and backup label
```

Devices of at least 128 MiB use a larger layout: an 8 MiB journal and a
size-scaled metadata region. Legacy checkpoint pools reserve
`clamp(capacity / 64, 64 MiB, 1 GiB)` and split it into two checkpoint slots.
Paged pools store one authenticated COW page record per inode, directory
entry, extended attribute and block mapping, so their default reserve is
`clamp(capacity / 12, 8 MiB, 4 GiB)`; a 32 GiB member reserves about 2.7 GiB.
The lower bound leaves room for the second arena a topology change stages on
each member, which a 64 MiB floor could not do on a 128 MiB device. This
capacity-based allocation applies only when formatting a **new** pool.
`mkfs --arena-size SIZE` overrides it for a new paged pool; reserve roughly
6 KiB per inode plus headroom (4 GiB for 500k inodes, 6 GiB for margin).
A member added later inherits the current pool's arena size.
Existing devices retain the region descriptors stored in their superblocks;
mounting with a newer binary does not resize or move their metadata, journal,
or data regions. Existing pools with full metadata need an offline backup and
reformat to gain a larger metadata area. Do not rewrite superblock offsets in
place on a pool containing data. A paged arena keeps a small reclamation
reserve; if it still fills completely, writes fail with `ENOSPC` and the mount
stays writable so files can be deleted.

The superblock records magic, format version, minimum compatible version,
endianness marker, pool UUID, device UUID, logical disk id, `k/m`, chunk size,
generation, clean state, feature flags, region descriptors, checksum algorithm,
alignment, label, and backup-superblock offset. A SHA-256 checksum covers the
encoded superblock with the checksum field zeroed.

Scan and open read the primary superblock first. If it fails checksum, magic, or
version validation, ArgosFS reads the backup superblock from the end-reserved
region. Duplicate device UUIDs, duplicate disk ids, mixed pool UUIDs, and disk
generation conflicts are rejected instead of guessed around.

## Metadata and Journal

Loop/raw metadata is persisted inside the raw metadata region, not in
`.argosfs/meta.json`. Each checkpoint stores a fixed header, metadata length,
metadata generation, SHA-256 of the logical JSON metadata payload, and a
page-indexed checksum tree for the checkpoint body. The index records each raw
metadata page offset, length, and SHA-256 digest, and the header commits the
index root hash after the body pages have been flushed. Two slots are written on
every member device, and readers still accept legacy single-payload checkpoints
for existing images.

The raw journal region stores length-prefixed JSON transaction records with an
entry checksum and an internal record hash. Records normally carry metadata
deltas and a full snapshot when a validated delta base is unavailable. The
journal rolls over to a per-member checkpoint only when its space is exhausted,
so open can replay a newer committed state when checkpoint copies are stale.
Rw open marks member superblocks dirty. Clean unmount first commits pending
namespace/allocator transactions and any mandatory recovery checkpoint, then
marks a superblock quorum clean. When only crash-optional read/access statistics
have changed, it **does not** rewrite the two metadata slots or the journal:
the previously trusted durable hash remains authoritative. A pool counts as
cleanly unmounted when at least a metadata quorum of its members is clean, not only when every member is clean: a card
that failed during the unmount (or missed a later cleanup) can stay dirty
without forcing every future writable mount to replay or refuse the pool.

A member that is absent from an open scan is recorded as `Offline`. The
raw/loop CLI has no administrative mark-offline command, but callers of the
Rust API can explicitly isolate a member with `ArgosFs::mark_disk()`. Scan-
derived `Offline` members return to `Online` when their devices are visible
again, while explicitly isolated members remain `Offline` until marked
otherwise. This allows a USB reader that briefly dropped off the bus to
recover without silently undoing an administrator's isolation decision.

The explicit-isolation marker is backward-compatible with older metadata:
members without the marker are treated as scan-offline. An intentionally
isolated member marked by an older binary has no provenance recorded and
may therefore need to be re-isolated when upgrading.

New loop/raw volumes created by the CLI use bounded group commit by default.
Ordinary buffered updates are accumulated in memory and persisted as one journal
transaction after either of these limits is reached:

- `--deferred-commit-interval-ms` (default `5000` milliseconds); or
- `--deferred-commit-max-transactions` (default `128` metadata transactions).

The FUSE mount owns the periodic timer, so an idle dirty filesystem cannot
remain uncommitted beyond the configured interval. A continuously busy
filesystem is also bounded by the transaction limit. `fsync`, `fdatasync`,
`O_SYNC`, `O_DSYNC`, explicit `ArgosFs::sync()`, and clean unmount bypass the
timer and synchronously commit the current group.

The default policy batches journal and data flushes together with metadata group
commit. `--defer-journal-flush`, `--defer-metadata-commit`, and
`--defer-data-flush` remain available for explicit legacy policy selection. Use
`--strict-durability` when per-transaction data and journal durability is
required. Existing volumes keep the policy stored in their metadata; opening an
older volume does not silently change its durability behavior.

Raw extents replaced or deleted inside an uncommitted group remain reserved.
ArgosFS releases them only at the same durability boundary that commits the new
metadata, preventing a later write from overwriting data still referenced by
the last durable checkpoint. A crash can therefore lose at most the configured
group window, while recovery continues to use checksum-valid, quorum-supported
metadata and journal records. Strict mode remains available as an explicit
compatibility and diagnostic mode.

## Optional incremental integrity upgrade for legacy pools

New raw/loop pools use the [paged metadata engine](persistent-metadata-tree.md)
by default. Existing pools retain their format; use `mkfs --legacy-metadata`
to create a pool using the original canonical metadata SHA-256. Legacy pools
can enable authenticated,
changed-record delta hashes on the normal deferred group-commit path using the
one-way `argosfs upgrade-integrity --pool-config FILE --offline-confirmed`
command. The upgrade requires **all active members** and an unmounted pool,
changes mandatory feature bits in both superblocks, and prevents older
ArgosFS binaries from mounting. The v2 change does not alter region offsets
or existing payload checksums. The upgraded journal can also compress individual
records, identified by a flag in the existing envelope. See
[`incremental-journal-delta.md`](incremental-journal-delta.md) for upgrade,
crash-recovery and downgrade precautions.

## Incremental framed checkpoints

After the explicit integrity upgrade, complete pools with at least 4,096
inodes can use the existing compressed-checkpoint wire format with independent
Zstd frames for stable 512-inode ID ranges. A copy-on-write cache retains frames
across metadata snapshots, and inode insertion, deletion or mutation invalidates
only the corresponding range. Header and optional member catalog are encoded
separately. Legal Zstd skippable padding aligns frames to metadata pages; modest
tail padding keeps the checkpoint index boundary stable for small changes.
Recovery still checks the existing full compressed and expanded hashes, plus
per-page digests, before interpreting the same JSON.

Sparse or capacity-constrained pools automatically retain the dense encoding.
A frame growing across a page boundary can shift following frames, so this is
not a constant-I/O checkpoint protocol: the compressed stream is assembled and
the expanded digest recomputed, and target pages are physically compared before
reuse. No existing checkpoint format or recovery anchor rule changes.

## Device I/O deadline

A failing USB card can leave a `pwrite` or `fsync` blocked for tens of
seconds per command.  Raw and loop I/O is therefore guarded per device: every
read, write and flush runs on a device worker with a deadline (default **10 000 ms**,
override with `ARGOSFS_IO_TIMEOUT_MS`, clamped to 100–120 000 ms).  A device
that misses the deadline is marked failed for the rest of the mount, later
operations fail immediately with `DeviceFailed`, and the quorum code records
the member as unavailable.  The pool keeps running on its remaining members
when the `k+m` layout still has redundancy; if it does not, writes are fenced
but reads remain available.  This keeps a sick card from holding the metadata
lock and freezing FUSE `lookup`/`statfs` while the block layer retries it.

A worker thread is reused per device and pending operations are bounded. A
request waiting too long to start, or exceeding the queue capacity, fails
transiently without marking a healthy member failed. A running I/O that times
out cannot safely be interrupted in the kernel: the member remains fenced,
but its outstanding write may finish later. Do not reintroduce a timed-out
member without verifying and recovering it against a valid metadata quorum.

The deadline is a per-operation upper bound, not a throughput target.  A very
slow but healthy card can be fenced if it cannot finish one read/write/flush
inside the deadline; raise `ARGOSFS_IO_TIMEOUT_MS` for such hardware.  The
default is deliberately much shorter than the Linux SCSI timeout so a failed
member is isolated quickly, and much longer than a normal SD-card operation.

## Read-after-write verification

**Disabled by default**; enable on writable raw/loop mounts with
`ARGOSFS_VERIFY_WRITE_AFTER_MS` (10 ms–1 h; e.g. `60000`). The verifier records
each shard's physical extent and generation and schedules a delayed read. A
background worker flushes the member (also for deferred/bulk writes), requests
`POSIX_FADV_DONTNEED` for the aligned range, and checks its checksum. This
extra `fsync` can reduce throughput when the option is enabled. Cache eviction
is advisory, and removable media can still answer reads from internal cache:
a successful check is **not** a guarantee of power-loss durability.

Failed reads or mismatched checksums are retried after another delay. Set
`ARGOS_VERIFY_WRITE_RETRIES` (or `ARGOSFS_VERIFY_WRITE_RETRIES`, default 3,
range 0–10) for additional attempts. Before a failed member is quarantined,
ArgosFS checks that the original extent is still referenced by current
metadata. Deleting or rewriting a shard invalidates old checks so recycled
space cannot cause a false alarm. Once confirmed, a member is quarantined and
remaining data durability is validated; writes are fenced when required shards
would become unavailable. Scrub remains the recovery and repair path.

The queue holds up to 8192 pending verifications and drops oldest entries
under pressure. A normal mount teardown still discards unfinished entries rather
than blocking indefinitely. Offline `scrub` (including `--member`) and repairing
`fsck` now sync all repairs and drain the queue before printing their final report;
remaining checks and retries run immediately without the configured delay. This
can increase the command's finalization time. JSON and human-readable reports
include `write_verify_checks`, `write_verify_retries`, `write_verify_failures`
and `write_verify_skipped`. The latter also includes superseded extents, queue
overflow and unsupported eviction; it is not a checksum-error count. A successful
drain cannot recover previously dropped work. `verify_written_skipped()`
reports such unverified work; `verify_written_failures()` counts confirmed
final failures. Unsupported cache eviction counts as skipped, not a device
failure. All counters are runtime-only; the process log reports confirmed
failures. Long-running soak tests should monitor skipped counts and run scrub
periodically, particularly after unmount or heavy write bursts.

## USB mode and shard-read retries

A USB card or its bridge can occasionally return a corrupt block once and the
correct data on the next read.  ArgosFS can retry a shard whose length or
checksum does not match before treating it as damaged:

- `ARGOSFS_READ_RETRIES` (0–10, default 0) is the number of extra reads.
  A final mismatch is still reported as a checksum error, so scrub can repair
  it.  I/O errors are not retried here; the guarded backend has already
  fenced that device.
- The retry applies to full-shard reads, which is what scrub and normal
  whole-block reads use.  It does not hide persistent corruption.
- Scrub's report (JSON and the human summary) includes
  `shard_read_retries` (the number of additional read attempts after a
  checksum or size mismatch) and `shard_read_recovered` (the number of shards
  that eventually validated after at least one retry). A shard can require
  multiple attempts but count as only one recovered shard, so these counters
  need not match. Successful retries indicate that the first read did not
  match the expected data; they cannot establish whether the cause was a
  transient USB/controller problem, unreliable media, or another fault.

`ARGOSFS_USB=1` is a convenience profile for USB card jukeboxes.  It changes
the defaults of several options at once (an explicitly set option always
wins):

| option | normal default | `ARGOSFS_USB=1` |
|--------|----------------|-----------------|
| `ARGOSFS_IO_TIMEOUT_MS` | 10 000 | 120 000 |
| `ARGOSFS_READ_RETRIES` | 0 | 1 |
| `ARGOSFS_VERIFY_WRITE_AFTER_MS` | 0 (off) | 60 000 |
| `ARGOS_VERIFY_WRITE_RETRIES` | 3 | 3 |
| `ARGOSFS_OFFLINE_GRACE_MS` | 0 | 60 000 |

For example, to mount a raw pool with all USB-friendly defaults:

```sh
ARGOSFS_USB=1 argosfs mount-root --devices /dev/... --target /mnt --mode rw
```

The read-after-write verifier costs an extra flush per checked shard, so USB
mode is not a free speed-up; it trades some throughput for more tolerance of
transient card/controller errors.  Scrub still performs the full check and
repair.

## Unavailable members and self-healing

A shard whose member is `Offline` is unavailable because the member was absent
from the open scan.  The remaining shards reconstruct the block, and the
member may return on the next open, so `fsck`/scrub report such shards in
`missing_shards` without counting the file as damaged or rewriting it.
Ordinary reads do not self-heal it for the same reason.

A member that is `Failed` (present but failed) or `Removed` (explicitly
retired by the operator) is repaired by the normal scrub/self-heal path, as is
real damage (a checksum mismatch, a missing extent on an online member, an
invalid slot, ...).  `remove-device` already drains and rewrites the member
before marking it `Removed`.

`ARGOSFS_OFFLINE_GRACE_MS` sets how long an `Offline` member is given to
return before scrub rebuilds its shards; `0` disables the grace.  `ARGOSFS_USB=1`
defaults it to 60,000 ms (one minute), so a reader that is briefly
power-cycled or reset can come back before the pool is rewritten.  Without
USB mode the default is 0, which preserves the old immediate-repair behavior.

This keeps a pool with one temporarily missing card readable without rewriting
every file that is read, while a genuinely failed or retired card still
restores redundancy automatically.

If a USB member disappears *during* a mount, a fatal I/O error can quarantine it
before the next open scan changes its state to `Offline`. The same grace period
applies to its quarantined shards for reads and scrub, which still report them
as missing. Quarantined devices require a new open scan to be considered for
reuse after reconnection.

## Data Extents

Host shards use `ShardLocation::HostPath`. Loop/raw shards use
`ShardLocation::RawExtent { disk_id, offset, length, generation }`. The extent
length is allocator-aligned; the logical shard size and checksum still cover
only the actual encoded shard bytes.

## Safety

Raw mkfs refuses existing ArgosFS signatures or common filesystem/partition
signatures unless `--force` is explicit. `scan` and `inspect-device` are
readonly. `fsck` is readonly unless repair flags are passed. Recovery mounts are
readonly by default.

Transaction audit reports include per-member raw journal status and a majority
quorum flag. This makes partial fanout, unreadable member journals, and member
tail corruption visible to preflight tooling instead of hiding them behind only
the aggregate invalid-entry count.

`fsck --repair` and `replay-journal` reset a journal that contains no valid
records newer than the durable metadata checkpoint. Such a tail is stale: the
checkpoint already holds the newest recoverable state, so leaving the invalid
entry behind would only make later writable mounts fail preflight forever. A
newer replayable journal snapshot is still replayed and is never discarded by
this cleanup. Each affected member must have its own durable copy of the
selected checkpoint before its journal can be reset; a successful quorum
checkpoint alone is insufficient. Cleanup continues on other eligible members
when one fails, but reports the unresolved members as an error. `fsck` without
`--repair` remains read-only.

Crash injection for loop/raw can be driven with `ARGOSFS_CRASH_POINT` using
`before-data-write`, `after-data-write-before-flush`,
`after-data-flush-before-journal-commit`,
`after-journal-commit-before-metadata-commit`,
`after-metadata-commit-before-superblock-update`, or `during-replay`.

### Bounded member I/O batches

Aligned multi-stripe appends group a member's reserved shard writes into
ordered batches of at most 64 ranges and 4 MiB (a larger individual shard
retains its original single-operation path). The existing independent member
workers run concurrently. On Linux, consecutive physical ranges are combined
with positioned vectored writes; gaps and overlaps retain their original
order. A batch is one guarded I/O operation, and the member's existing
durability flush still precedes metadata publication. Partial completion or
an error never publishes the reservation. The entire outstanding batch is
treated as in-flight if a member times out, and that member remains fenced.

Full and partial raw shard reads transfer ownership of the bounded read
buffer into the deadline worker and return that same allocation on success.
This avoids a second allocation and a userspace payload copy without allowing
a timed-out operation to retain a borrowed caller buffer.

These changes apply to the existing raw/loop backend, require no new on-disk
features, and do not depend on FUSE-over-io_uring.

The default buffered policy and the explicit `io-uring` policy automatically
try io_uring for fragmented, ordered and nonoverlapping raw append batches,
using up to 64 simultaneous positioned writes on a ring reused by the member's deadline worker. Contiguous runs
retain the cheaper vectored write path; overlapping, oversized, unsupported
or out-of-order batches retain the ordered fallback. Ring initialization
or WRITE opcode probe failure falls back before any writes are issued.
Set `ARGOSFS_DISABLE_IO_URING=1` at process startup to disable ring acceleration. Completion failures are
reported, and ambiguous submission failures fence the member rather than
replaying potentially outstanding operations. All completions must be
observed before the existing member flush and metadata publication.

Strict-durability raw/loop pools additionally admit full-stripe overwrites
within an existing non-inline file to the parallel COW reservation lane.
Logical publication remains ordered, and each writer replaces only its own
range. The allocator replays the exact reserved extent, even when an earlier
successful overwrite freed unrelated ranges; a failed earlier reservation
still invalidates subsequent stripe tickets. Partial-stripe operations,
extension, mixed-layout boundary crossings, encryption and deferred commits
retain the ordinary serialization path.

Select the raw/loop I/O policy using the existing command with a pool
selector, e.g. `argosfs set-io-mode --images a.img,b.img,c.img --mode io-uring`.
The existing host-volume positional syntax remains supported.
