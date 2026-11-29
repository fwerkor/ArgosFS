# ArgosFS Architecture

ArgosFS follows the layered design described in `deep-research-report.md` and is
implemented as a Rust core with a real FUSE frontend.

## Layers

- Backend layer: `StorageBackend` abstracts host, loop-image, and raw-block
  devices through `read_at`, `write_at`, `flush`, capacity, status, and
  capability queries. `HostFsBackend` keeps compatibility with path-backed
  shards. `LoopBlockBackend` and `RawBlockBackend` use the same raw format and
  never create ext4/XFS/btrfs, tar, sqlite, or a directory tree inside an image
  or block device.
- Metadata service: JSON metadata committed with copy-on-write replacement,
  triple metadata copies, hash-chained journal records with full metadata
  snapshots, replay on open, audit log, and point-in-time metadata snapshots.
- Inode-facing API types live in `metadata::inode_ops`, while `volume` owns the
  current orchestration path. This is the first split toward smaller inode and
  data-plane modules.
- Data plane: block compression, optional authenticated encryption,
  Reed-Solomon erasure coding, weighted placement, shard checksum verification,
  hard capacity enforcement, repair, and migration.
- Cache layer: process-local RAM LRU plus persistent L2 cache under the volume.
- Control plane: CLI operations for creation, reads/writes, health, rebalance,
  disk lifecycle, scrub/fsck, FUSE mounting, import/export, ACLs, encryption,
  I/O policy, Prometheus metrics, and benchmarks.
- Autopilot: observation-only disk probing, SMART refresh, periodic health
  scoring, persistent risk memory, confirmation/cooldown-gated failure
  response, disk draining, incremental scrub, budgeted rebalance, adaptive
  action scoring, latency feedback, and cache maintenance.

## Source Layout

- `src/volume/`: the public `ArgosFs` facade and current orchestration path.
- `src/model/`: serializable domain models, configs, reports, and metadata
  structs.
- `src/metadata/`: inode-facing API types, metadata paging helpers, and journal
  recovery/commit logic.
- `src/storage/`: host, loop, and raw block storage backends, raw format
  parsing, raw allocator state, and device scanning.
- `src/data/`: compression, encryption, erasure coding, cache, and advanced I/O
  helpers used by the data path.
- `src/frontend/`: FUSE, metrics, and rootfs-facing integration surfaces.
- `src/control/`: health probing and autopilot policy/planning logic.
- `src/security/`: ACL parsing and permission evaluation.
- `src/cli/`: command-line parsing and command dispatch.

The crate root keeps compatibility re-exports such as `crate::raw_store` and
`crate::fusefs` so this layout can evolve without forcing every internal caller
to move at once.

## Data Path

Writes split a file into logical stripes of up to `k * chunk_size` bytes. Each
stripe is compressed, encrypted when volume encryption is enabled, padded into
`k` equal data shards, encoded into `m` parity shards, checksummed, and placed
on distinct online disks. Placement excludes failed, draining, and
capacity-exhausted disks. Reads verify shard checksums, reconstruct
missing/corrupt shards when enough data remains, decrypt encrypted payloads,
verify the raw stripe checksum, update per-disk latency EWMA, and populate
RAM/L2 caches.

On host volumes, shard metadata uses `ShardLocation::HostPath` and the final
I/O is a normal file write below `.argosfs/devices/<disk>/shards`. On loop/raw
volumes, shard metadata uses `ShardLocation::RawExtent` with disk id, offset,
allocator-aligned length, and generation. The same compression, encryption,
checksum, erasure coding, scrub, repair, and read reconstruction code runs above
both location forms.

## Raw Metadata Flow

Loop/raw member devices contain a protective header, primary superblock, device
label, journal region, two-slot metadata checkpoint region, allocator region,
data extent region, and backup superblock/label. The superblock and label are
explicit little-endian binary structures with SHA-256 checksums and version
checks. If the primary superblock is corrupt, scan/open attempts the backup copy
at the end-reserved region.

Raw metadata stores the logical `Metadata` JSON payload inside the raw metadata
region as a page-indexed checkpoint tree. The checkpoint header records txid,
generation, payload length, payload checksum, page size, page count, index
length, and index root hash. Each index entry records a raw page extent and page
checksum, so recovery validates the header, index, every page, and the complete
payload before accepting a candidate. Raw journal entries are length-prefixed,
checksum-protected records carrying metadata snapshots for idempotent replay.
Rw open marks member superblocks dirty; an explicit `sync()` writes metadata
copies and marks them clean.

Raw `fsck` reports `orphan_extent_bytes` (allocated ranges below the
allocator high-water mark with no shard reference). On an unmounted pool,
`fsck --remove-orphans` or a full scrub can return those ranges on online
members to the free list, reporting `reclaimed_extent_bytes`. Overlapping
or malformed extents block reclamation; pending group-commit reclamations
are not treated as orphans. No device data is discarded or overwritten by
the free-list repair itself.

## Heterogeneous Disks

Each disk stores a probed class, backing block device, rotational flag, capacity,
measured read/write throughput, read/write latency EWMA, tier, and weight.
ArgosFS discovers these values from sysfs/statvfs plus a small local benchmark.
When `smartctl` is installed and a backing device is known, `refresh-smart` and
autopilot import SMART/NVMe health counters into the risk model.
If sysfs exposes `device/numa_node`, ArgosFS records the node and gives a small
placement preference to disks local to the current CPU node when NUMA awareness
is enabled.

## ACL and Security

ArgosFS stores POSIX ACLs on inodes and exposes the standard Linux
`system.posix_acl_access` and `system.posix_acl_default` xattrs using the kernel
binary xattr format. It also exposes readable ArgosFS text aliases for CLI and
debugging workflows. Default directory ACLs are inherited by new children.
NFSv4 ACLs are stored as JSON ACE lists under `system.argosfs.nfs4_acl`.

The FUSE daemon evaluates NFSv4 ACLs first, then POSIX ACLs, then Unix mode
bits. Root (`uid 0`) bypasses checks. Permission failures return `EACCES`.

## Advanced I/O and Metrics

Shard I/O can run in buffered, `O_DIRECT`, or `io_uring` mode. Direct and
io_uring paths intentionally fall back to buffered I/O when alignment,
filesystem, or kernel policy prevents the requested path. Reads can use mmap
for zero-copy staging before returning data to the reconstruction pipeline.

The Prometheus exporter serves `/metrics` and reports volume transaction IDs,
file counts, encryption state, io_uring availability, disk capacity, disk usage,
risk scores, online status, and latency EWMA values.

## Autopilot Control Loop

The long-running `autopilot` service reopens the volume each interval so it does
not act on a stale in-memory metadata snapshot. Each run persists planner state
under `.argosfs/autopilot-state.json` and appends an audit record to
`.argosfs/autopilot.jsonl`.

The planner separates observation from action. Probe refreshes update discovered
device facts and latency samples without overwriting operator-selected tier or
weight. SMART counters and health reports feed a per-disk risk memory; risky
online disks must either cross a critical score or remain predicted-failing for
multiple runs before drain starts. Failed drain attempts enter cooldown instead
of retrying every service tick.

Maintenance is incremental. Scrub advances through a bounded file window.
For raw/loop pools the automatic capacity-balancing path selects the most
underfilled healthy online member relative to capacity in its own placement
tier. It skips degraded pools and quarantined or predicted-failing targets,
respects the existing background I/O policy, and copies verified encoded
shards directly without rewriting entire files. Each pass limits moved shards,
candidate files, and inspected blocks; the target and file/block cursors
persist across service ticks. A partially visited file resumes at its next
block; namespace changes are revisited on the next pass. A full scan with no
shard movement defers that member until other eligible targets have been
considered, so an unreachable capacity goal cannot starve the pool.
Host volumes retain the existing file-rewrite rebalance path.
The rebalance budget is adjusted by a utility EWMA. Manual `argosfs scrub`
and `argosfs rebalance` still keep their explicit full-volume behavior.

Metadata commits are serialized with an advisory transaction lock and checked
against the latest on-disk txid. A stale process receives a conflict error
instead of overwriting newer metadata.

## Crash Consistency

Every metadata transaction is written to `journal.jsonl` before metadata copies
are updated. A normal transaction record contains the transaction id, action
details, the previous record hash, the previous metadata hash, the new metadata
hash, and a metadata delta. Full metadata snapshots are written only as explicit
checkpoint records, including the initial `mkfs` checkpoint and periodic
checkpoints. The record itself is hashed with its `record_hash` field cleared,
forming a verifiable chain.

Metadata is then written to `meta.primary.json`, `meta.secondary.json`, and the
compatibility `meta.json`. On open, ArgosFS validates all copies, detects
double-write divergence or corrupt copies, chooses the newest valid generation,
replays a newer journal checkpoint plus subsequent valid deltas if present, and
rewrites the copies to a consistent state.

Crash injection is available through `ARGOSFS_CRASH_POINT`, with injection
points before/after journal append and after each metadata copy. The integration
suite covers replay after `after-journal`, corrupt metadata-copy repair, and bad
journal-tail detection.

Loop/raw volumes also expose injection points for `before-data-write`,
`after-data-write-before-flush`, `after-data-flush-before-journal-commit`,
`after-journal-commit-before-metadata-commit`,
`after-metadata-commit-before-superblock-update`, and `during-replay`.

## Failure Model

For a `k+m` layout, any `m` shard losses in one stripe can be recovered. Disk
failure is modeled as all shards on that disk becoming unavailable. The repair
path reconstructs missing shards and writes them to healthy replacement disks.
Rootfs preflight fails closed for degraded rw unless `degraded-rw` is explicitly
selected, rejects pools with more missing devices than parity, and requires
recovery or fsck before rw mount if raw journal audit reports invalid entries.

## Mounting

The FUSE frontend uses `fuser` and exposes inode-based Linux filesystem
operations. It supports the node types needed by a root filesystem: regular
files, directories, symlinks, hardlinks, character devices, block devices, FIFOs,
and sockets.

FUSE request readers dispatch potentially blocking operations to an independent
filesystem executor. Workers execute requests for the same inode in arrival
order while other inodes can progress concurrently. `statfs` reads a cached
snapshot directly on a request reader, including while all execution workers
are waiting for checkpoint I/O. Worker parallelism defaults to available CPUs
(bounded for small systems) and is independently configurable through
`ARGOSFS_FUSE_REQUEST_THREADS` and `ARGOSFS_FUSE_IO_WORKERS`; neither knob
replaces the separation between receiving requests and performing I/O.
Shutdown drains accepted filesystem operations before flushing metadata.

For CapOS rootfs, initramfs runs `scan`, optional `replay-journal`, optional
`fsck`, `preflight-root`, then `mount-root` at `/sysroot`, verifies an init
binary, and uses `switch_root`. The post-switch systemd assets provide health,
watchdog, and recovery hooks around the same CLI preflight/fsck path.

### Returning raw members to service

An offline rebuild may move a missing member's shards to surviving members.
When the original member returns online, Autopilot can refill it incrementally
as described above. To explicitly target a member, unmount other users of the
pool and run `argosfs rebalance --devices <comma-separated-members> --member <disk-id>`.
Use `--images` for a loop pool and `--max-shards N` for a bounded pass.
Use `--path /repository` to restrict the pass to a file or directory subtree,
`--min-inode` / `--max-inode` for an inclusive inode range, and `--prefer-data`
to select systematic data shards before eligible parity shards. The JSON report
separates data and parity moves. These filters do not override capacity, tier,
or failure-domain constraints.
This moves verified encoded shards onto the target without rewriting files,
changing encryption or duplicating a stripe on one member. Old extents are
reclaimed only by the durable metadata transaction. It balances by capacity
within a storage tier and does not reduce failure-domain diversity. A pass may
stop short of the average if no safe placement is available; scrub separately
to repair actual damage. The operation is deliberately not a mount side effect.


### Linux FUSE request negotiation

The mount requests parallel directory operations when advertised by the kernel.
READDIRPLUS is deliberately not negotiated: ordinary directory enumeration
requires read permission alone, and the current fuser reply API cannot
represent a names-only plus entry with a separate zero lookup node ID.
The request limits retain the default 1 MiB write and readahead
targets, 64 background requests and a 75% congestion threshold. Operators may
override the targets with `ARGOSFS_FUSE_MAX_WRITE` and
`ARGOSFS_FUSE_MAX_READAHEAD` (4096–1048576 bytes), or
`ARGOSFS_FUSE_MAX_BACKGROUND` (8–256). The negotiated limits remain bounded
by the kernel/library; invalid values use the defaults. These are mount-time
settings and do not affect the persistent format.

Buffered host shard I/O automatically tries io_uring for requests of at least
128 KiB; explicit `io-uring` also tries smaller requests. Both reuse a bounded
pool of drained rings across worker threads. Ring setup and READ/WRITE opcode
probing must succeed before submission. Set `ARGOSFS_DISABLE_IO_URING=1` at
process startup to use the ordinary buffered path instead. Completed I/O
errors are propagated rather than silently replaying an uncertain write.
Each successful host-file shard write still crosses its existing sync barrier.
This is not FUSE-over-io_uring: that requires a separate transport in the
FUSE library. Raw block backends do not yet use this host-path ring pool.

Linux kernel writeback caching is automatically negotiated for writable
buffered mounts that already select `default_permissions`. It requires an
exclusive authoritative mount and kernel support; unsupported kernels retain
userspace writeback. Mounts using daemon-only permission checks keep their
existing ACL semantics and userspace writeback; ArgosFS does not silently add
`default_permissions`. Use `-o no_kernel_writeback` to opt out or
`-o kernel_writeback` to explicitly request it on an eligible mount. The kernel may
perform partial-page reads on writable-only handles, so the VFS permission
check is mandatory. Kernel writeback retains the existing bounded ArgosFS
write staging and fsync durability barrier; repeated FLUSH requests report
errors without releasing handles. Linux does not drain dirty pages before
FUSE_LSEEK, so kernel-writeback mounts use the kernel's conservative
SEEK_DATA/SEEK_HOLE fallback (data through EOF). Precise sparse extent seeking
remains available with `no_kernel_writeback`. For regular files the kernel's
`default_permissions` setattr validation also authorizes timestamp requests;
writeback can encode UTIME_NOW as a concrete mtime.
Run `python3 tests/fuse_kernel_writeback.py --binary target/release/argosfs`
on a Linux FUSE-capable host for mounted cache and permission regressions.

For direct FUSE I/O, disjoint write ranges may run concurrently in the
mount request executor. Overlapping writes, reads, and metadata operations
retain ordered inode barriers; append and synchronous writes use the
exclusive path. Linux direct handles advertise parallel direct writes.
Use the existing persisted direct-I/O policy or the mount-only
`-o direct_io` option (also available for raw/loop mounts). Direct I/O
and kernel writeback are mutually exclusive mount modes.
