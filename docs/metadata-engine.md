# Certified metadata engine

ArgosFS uses one authenticated, disk-resident segmented metadata format.
Host volumes use sparse backing files; raw and loop volumes use the same
engine directly. Older formats are rejected, not migrated. See
[architecture](architecture.md), [raw and loop backend](raw-backend.md)
and [CLI](cli.md) for deployment and configuration.

## Runtime model

Each view owns a namespace root and a block-mapping root. Immutable
authenticated nodes and independent incoming-reference ledgers form the
logical graph. Stable payload objects separate file mappings from
physical shard placement. Snapshots and clones share immutable roots;
writes replace affected paths. Relocation changes placement without
changing historical object identity.

The physical page catalog and allocation map use authenticated COW.
Publication orders payload flush/readback, metadata body verification,
root and quorum certificate barriers. Recovery validates certified
evidence, and ambiguous publication fences writers. Neither current nor
alternate recovery roots may be overwritten by a prepared transaction.
Retirement waits for the relevant recovery and reader boundaries.
Exhaustive audit reconstructs ownership and allocator indexes from disk.

Certified root election is separate from writable quorum recovery. A valid
root certificate proves the logical generation, not that every metadata
replica body or physical allocator is readable. Before a mutation, replicas
that cannot prepare are rebuilt from a verified writable peer through the
normal COW body, root and certificate barriers. Recovery validates the full
allocator map as well as the logical graph before choosing a writable source.
If the preserved quorum cannot be restored, the handle remains readable but
rejects new mutations with EROFS. Previously acknowledged deferred changes
remain visible and pending; sync returns an error rather than claiming those
changes are durable. A fresh open retries recovery once a healthy peer is
available, starting from the certified on-disk state.

Hot records use bounded canonical binary Postcard envelopes; cold
management records retain bounded JSON with optional compression.
Node descriptors bind the canonical content, identity and aggregate
bounds. Runtime caches do not replace independent device readback,
recovery or exhaustive audit. Unpublished exclusive logical nodes can
reuse their identifiers and unchanged outgoing references; certified or
shared nodes cannot.

## Persistent format evolution

The immutable member superblock and genesis catalog describe the bootstrap
geometry; their required bits identify the one supported segmented format.
Do not add optional filesystem features to this equality check. The
certified root instead contains independent compatible, read-only-compatible
and incompatible bitmaps, all bound to the quorum identity. Unknown COMPAT
bits are preserved; unknown RO_COMPAT bits reject writable opens; unknown
INCOMPAT bits reject both. A feature activation is a certified transaction,
not an edit to a raw header. Older implementations cannot elect an older
root merely because they do not understand the newest certified feature set.

Record envelopes retain their 12-byte header and per-record schema number.
Schema 2 is the frozen existing schema, including the positional Postcard
field and enum order. A revision of one record type must introduce its own
schema number, explicit old/new decoder and conversion; it must not change
unrelated records or silently reinterpret schema 2. The `record_schema`,
`decode_record_schema`, `encode_record_schema` and
`encode_binary_record_schema` APIs support mixed schema records. Persisted
structs and enum ordinals are wire contracts; incompatible additions must
use a new revision rather than changing existing positional fields. Authenticated
logical node descriptors must continue to verify against the exact original
canonical schema bytes. A future incompatible record revision must also be
fenced by a certified feature before writing it. This is an evolution contract,
not a migration from the removed pre-segmented engine.

The raw format version 2 establishes BLAKE3 as the bootstrap and default
content algorithm. Version 1 (SHA-256 bootstrap) is deliberately not supported.
The fixed bootstrap envelopes, radix allocator, and logical DAG descriptor
versions retain BLAKE3; their format/domain identifiers define the algorithms.
The COW page magic `ARGPG003` denotes BLAKE3, and an unprefixed canonical
64-digit object or shard digest denotes BLAKE3. Future algorithms get disjoint
page magics and digest tags. The default build contains only BLAKE3.

For exercising genuine algorithm evolution, the optional build capability
`sha256-checksums` supports the `SRGPG003` page magic and `sha256:` digest tag.
`argosfs managed set-digest-algorithm --algorithm sha256` (with the normal
storage selector) drains and certifies an algorithm preference under an
exclusive lease. All current metadata members must be available. Switching
back to `blake3` changes only the preference; capability bits remain set so
binaries lacking the alternate decoder fail closed. Existing pages and object
identities remain valid, including snapshot and retained-root references.
Relocation/compaction preserves each page's algorithm and logical hash; payload
relocation and rekey preserve each object's digest and encryption AAD. No hash
fallback is permitted. Deduplication may miss identical objects hashed with
different algorithms. Changing a fixed bootstrap algorithm would require a
separate future protocol revision; selecting a new content algorithm does not.

## Deferred transactions

Writable mounts defer metadata publication by default, which is the bounded
group-commit model every mainstream local filesystem uses. An accepted
operation is immediately visible and coherent; durability is bounded by the
deferred worker, by `fsync`/`fdatasync`/`syncfs` where the kernel forwards it,
and by snapshot, topology/control and clean-unmount barriers. Strict durability
at format time (`--strict-durability`) or `-o sync`/`-o dirsync` certifies every
request synchronously instead.

Deferral does not depend on the kernel offering filesystem-wide sync.
`FUSE_HAS_SYNCFS` is only reported in telemetry: kernels hand it out solely to
servers holding `CAP_SYS_ADMIN` in the initial user namespace, so making the
policy conditional on it silently turned every request into a full
authenticated transaction (body, root and certificate barriers plus readback)
inside containers and initramfs. Without that capability, a process `sync()`
does not reach the daemon, so the bounds above rather than `sync()` are the
contract. Offline operations normally certify synchronously; tree import uses
bounded groups and a final sync.

The bounded overlay exposes accepted changes before certification.
Existing inode updates, ordinary file creates without ancestor quota
memberships, and append-only block mappings are held in typed worksets.
Directory point/cursor/ordinal queries include pending additions;
structural edits consume relevant worksets atomically. Each staged
mapping retains an object reference until canonical ownership is
established. Overwrite, truncate and range removal materialize pending
mappings first. Final net changes are materialized once per view at a
drain. Reference changes are checked and coalesced.

Data payloads are written before accepting the overlay. Expected bytes
remain available for independent verification before metadata
publication. The periodic worker and pressure thresholds bound dirty
state; sync, snapshot, topology/control barriers and unmount drain it.
Recoverable capacity rejection restores the accepted overlay; ambiguous
I/O or certification failure fences the writer. A crash can lose changes
not covered by a successful durability barrier.

### Parallel payload encoding

Per-block integrity hashing dominated a sequential write. The engine digests
payloads, metadata records, page identities and root certificates with BLAKE3,
which runs at multiple GiB/s per core here against roughly 300 MiB/s for the
SHA-256 it replaced on the same host; the digest width is still 32 bytes, so
page trailers, record envelopes and key material keep their layout. SHA-256 and
its assembly dependency are gone from the dependency graph. Raw format version 2
identifies the BLAKE3 format; SHA-256 format version 1 is incompatible and
rejected before digest verification. There is no in-place migration.

Encoding a block is pure with respect to the graph, so independent blocks are
encoded on a persistent worker pool and only extent allocation stays ordered.
The pool is created once rather than per batch, because a scoped thread per
group cost a stack reservation and a wakeup for every few blocks. The thread
that submits a batch also encodes from the same cursor instead of waiting:
waiting was a futex sleep lasting exactly as long as the batch, which measured
as the largest single item in a write. Completion is a counted barrier, so the
ordered pass cannot start on a slot that was never filled, and the wait is
bounded so a failed worker fences the write instead of stalling it.

The write queue gives the next request a short rendezvous window once a group
already holds enough data to be worth growing, so one writer's back-to-back
writes share one allocation pass instead of paying a transaction per FUSE
request. The window is the tolerated gap between arrivals, not a cap from the
first request, so a faster writer forms larger groups.

A group's size also follows the metadata space the pool reports rather than a
fixed request count or payload ceiling. Every publication pays the root and
certificate barriers, so a fixed quota certified a streaming write every few
MiB no matter how much room the pool had. The limits now stop a group at a
slice of the available pages, which keeps a roomy pool committing rarely and a
nearly exhausted one on the tight limits.

An encrypted pool binds the object ID into the AEAD nonce and associated data,
and IDs are assigned inside the ordered pass, so encrypted writes keep the
single-pass encoder rather than re-encrypting a second time. The on-disk
format, digests and verification levels are unchanged.

### Payload readback policy

Every staged shard is hashed when it is encoded and that digest is part of the
certified record, so a later read or scrub detects corruption regardless of
what was re-read at write time. What remains is how much of a fresh write is
read back from the device before the referencing metadata is published.
Deferred mounts by default do **not** read payloads back in the foreground.
Every member receiving staged payload must still complete its flush before
the referencing metadata is certified.
The digest remains certified, so a later read or scrub detects corruption;
moving the check out of the write path avoids a second pass over fresh data
inside the durability barrier. Autopilot verifies objects written since its
previous checkpoint after the mount goes idle. `ARGOSFS_VERIFY_WRITE_AFTER_MS`
sets that delay explicitly (0 disables the delayed check); USB mode defaults
it to one minute. The delayed check is bounded by the background I/O policy,
repairs recoverable damage onto the original placement, and retries an
unrepaired page using `ARGOSFS_VERIFY_WRITE_RETRIES` (default 3). Periodic
full scrub remains the exhaustive backstop.

`-o verify_write` requests deterministic foreground sampling: one extent in
sixteen, including the first extent of each device in a batch. The sampled
comparison flushes the member and requests eviction of sampled ranges before
reading them back, so dirty cached data cannot mask a failed write.
`-o verify_write=full` requests complete readback. Strict mounts always verify
every extent; offline handles also default to full verification. Offline
relocation, repair and re-encoding verify every extent.

## Mounted root monitoring and CapOS handoff

`mount-root --control-socket PATH` exposes owner-only `health`, `info` and
`audit` requests on both writable and read-only mounts. These use the existing
leased certified graph, never a second device open. Health checks the root
and authenticated capacity counters and refuses fenced state; audit checks the
full metadata graph and is explicitly invoked by an administrator. Neither
is a payload scrub. Root-monitor sockets refuse all mutations; unlike the
regular administration socket, their safety does not depend on the original
mountpoint remaining reachable after `switch_root`.

The CapOS initramfs creates `/run/argosfs-control/root.sock` before mounting,
checks that the root is actually mounted and contains executable `/sbin/init`,
and hands the socket to the new root with the `/run` tmpfs. Read-only,
degraded-read-only and recovery modes preserve their policy across the handoff.
The post-switch systemd verification, health and watchdog units query the
mount owner instead of attempting a conflicting exclusive open.

The boot sequence is `scan` (which already reads the authenticated
superblock), optional `replay-journal` and `fsck` when the scan reports the
pool unclean, `preflight-root`, then `mount-root` with the control socket.
On the segmented engine a clean scan makes replay a no-op that reports
`metadata_source: "certified-root"` and fsck a certified-graph audit. The
`--deferred-commit-*` tuning options no longer exist. Writable FUSE mounts
use automatic durability negotiation (see below). `reshape` is gone; membership changes use `managed reconfigure`
after `drain-device`.

The whole sequence is exercised by an integration test that formats a loop
pool, runs scan/replay/fsck/preflight, mounts the root in the foreground,
creates `/sbin/init`, queries health and audit over the control socket,
confirms the socket refuses mutations, unmounts and reopens the pool. A
complete QEMU boot and power-loss qualification remains a release gate.

## Production Prometheus monitoring

Both root and ordinary certified FUSE mounts accept `--metrics-listen` and
serve authenticated transaction, encryption, data capacity and backed metadata
free-page counters from the mounted engine. `/metrics` and `/commit-metrics`
are bounded and require no namespace scan or competing device lease. The
explicit `/metrics/full` endpoint adds the exhaustive tier accounting; it can
block writers while it runs and should not be a routine scrape target. The
standalone `prometheus pool.json` command holds the exclusive pool lease and is
intended for offline observation.
Fenced state returns HTTP 503. Accepted clients are bounded and drained
when the mounted server is dropped. Certified mounts also expose data-plane
byte counters and `total`/`prepare`/`body`/`root`/`certificate` commit-phase
timings; see [commit telemetry](commit-performance-metrics.md).

## Production key provisioning

Block selectors accept `--epoch-key-file EPOCH=PATH`, or a `key_files`
object in the selector JSON, e.g. `{"key_files":{"1":"key-file"}}`.
Config-relative paths resolve alongside image paths, duplicates fail, and
key material is read into zeroizing buffers. The metadata-only status query
reports registered and locked epoch IDs. Ordinary root preflight and mount
refuse encrypted pools until all registered epochs are unlocked; no historical
object can silently become unreadable due to missing key provisioning.
`enable-encryption ROOT --key-file PATH` supports a certified pool selector.
On an empty object graph it registers the first epoch. On a populated
plaintext pool it converts in place: the epoch is registered together with
the transaction that marks the boundary, and every object written before
that boundary is rewritten under the new epoch by the ordinary resumable
rekey sweep. `managed convert-plaintext` exposes the same conversion with an
explicit encoding layout, and `convert_with_layout` resumes an interrupted
sweep from its durable cursor instead of restarting. Mid-sweep the graph
legitimately contains both plaintext and ciphertext placements; the full
audit accepts a plaintext placement only when it was written before the
registration boundary, and the conversion flag on the sweep cursor keeps the
audit consistent while the sweep is in flight. Repeating `enable-encryption`
is refused; explicit rotation still uses `managed add-key-epoch`.

The conversion is content encryption, not a secure erase: plaintext bytes
remain on media until the old root and every retired placement have aged
out, and a plaintext object's digest stays visible in metadata.
CapOS can specify `ARGOSFS_ROOT_POOL_CONFIG` in the trusted initramfs
configuration; operators must provision the referenced key files separately.

## Direct administration of the certified namespace

Standard file-oriented commands accept a pool selector JSON file in place of
their directory operand. For example, given `pool.json` containing
`{"backend":"loop","images":["disk-0.img"],"pool":"example"}`, use
`argosfs put pool.json local-file /file`, `argosfs cat pool.json /file`, or
`argosfs snapshot pool.json saved`. The selector is resolved relative to
its own directory and the optional pool identity is checked. No temporary
mount or materialized inode table is needed.

This applies to put/get/cat/ls/stat/rm/mkdir/mknod/symlink/rename/chmod/truncate,
quota operations, POSIX and NFSv4 ACL commands, snapshot, health,
compact-journal and mount. The byte-oriented namespace path resolver follows
relative and absolute symlinks within the selected view, preserves dot-dot
semantics after symlink expansion, and bounds link traversal. File copies
stream bounded buffers; put commits individual writes (a failed copy can
leave partial content), and get refuses to overwrite existing host paths.
These are offline administrative commands requiring exclusive member access,
not a bypass path through a mounted FUSE namespace.

Host-directory volumes resolve through the same handle, so a `ROOT` operand
behaves identically to a pool selector JSON file for these commands.

## Certified maintenance entry points

`fsck`, `scrub`, `rebalance`, and `reshape` accept the pool selector as
a positional operand. Scrub resumes the persistent object cursor, covers
historical objects, reserves metadata headroom and reports uncorrected
objects as failure. Rebalance uses bounded object pages and preserves
snapshot references. The certified rebalance member selector skips objects
already present on that member; legacy path/inode/shard filters are rejected.

Offline `autopilot pool.json` reports certified capacity, tier usage and
health, resumes an active evacuation or scrub, starts an initial scrub,
applies the tier policy and performs bounded retirement collection. Observe
and dry-run modes do not execute maintenance actions; opening a pool can still
reconcile existing certified state. Degraded pools, locked payload keys and
policies requiring foreground-latency telemetry pause explicitly, because the
certified engine does not expose request latency yet and must not pretend a
latency pause was honoured.

Failure handling is policy driven. `failure_handling.evacuate_predicted_failure`
evacuates a member the backend reports as degraded, draining, failed, offline
or removed; a member that is already absent cannot be evacuated and is left to
explicit repair. The engine never invents SMART evidence it cannot read, so
`risk_threshold` only gates evidence the backend actually provides.

`scrub.interval_seconds` makes periodic scrub work: a completed sweep records
its completion time in the durable cursor, and the planner re-runs it only
when that timestamp is older than the interval. Without such a timestamp a
finished sweep is never treated as due again, because restarting it every
cycle would never converge.

`placement.hot_max_bytes`, `placement.cold_after_seconds` and
`placement.boot_critical_tier` drive per-file tier placement. Applying the
policy re-encodes each file's current objects with the new tier and records
the tier on the inode in the same certified transaction as the re-encoding;
files whose tier already matches are untouched. Boot-critical inodes keep
their configured tier even when idle and large. Tier accounting is part of
the exhaustive audit, so `autopilot` and `mount-root --metrics-listen` report
inode counts and logical bytes per tier from a single verified traversal.

## Ordered ACLs and privilege metadata

The namespace persists ordered NFSv4 ALLOW/DENY ACEs, numeric principals and
inheritance flags. Both single and compound creation inherit ACLs, and
snapshots retain their own ACL versions. The mandatory feature bit fences
older readers. The managed FUSE frontends check traversal lookups, opens,
directory opens, attributes, ACL and named attributes, creation, removal,
rename and hardlink destination permissions. Queued creates capture
supplementary groups before the request returns and check under the state
lock. A failed group lookup denies ACL-protected requests.

Linux has two authorization strategies over the same disk format. The default
mount negotiates native POSIX ACL support, which implicitly enables kernel
DAC. For authoritative ordered ACEs use `-o nfs4_acl` on `mount` or
`mount-root`, or `--nfs4-acl` on `managed mount` (including read-only
views). It negotiates no kernel POSIX ACL capability and rejects
`default_permissions` and `kernel_writeback`. The daemon still enforces
POSIX DAC and stored named POSIX ACLs for inodes without an NFSv4 ACL.
Linux does not expose native system.posix_acl_* xattrs in this mode;
administer those ACLs using the offline CLI. The default kernel POSIX ACL
mode remains available for standard setfacl/getfacl interoperability.
These are mount policies, not alternative metadata engines or disk formats.
Real cross-user tests exercise grants overriding mode 000, ordered denials
over mode 777, delegated WRITE_ACL, ordinary DAC, root DELETE denial and
read-only remount. This is not a claim that every NFSv4 protocol operation
or execute-only Linux VFS access pattern has been qualified.
File capabilities are validated before storing, only root may set them through
FUSE, and write/truncate/hole punching/ownership changes clear them in the
same transaction as the change.

## Reclaiming unused metadata segments

`argosfs managed reclaim-metadata` and mounted control reclaim remove whole
unreferenced logical suffixes, even when physically interleaved with live
metadata. The data allocator tracks sorted, disjoint intervals and coalesces
adjacent spans; the certified epoch independently verifies exact physical
partition coverage across data, both metadata banks and allocator maps. The
authenticated radix allocator locates the highest referenced page in both
retained roots without a full scan. A durable intent precedes an epoch
publication. The allocator's data free index is enlarged only after the new
mapping is certified. A full-pool reopen completes a certified pending intent
before returning a writer. A degraded reopen never releases that space.
The operation retains at least 512 pages of metadata headroom. It can trim
all appended spare-bank segments, or release the entire secondary spare bank
when the genesis bank is active. The new free index receives only the set
difference between old and new data spans, so merging a reclaimed island into
the primary span cannot free previously allocated data again. Foreground
metadata growth still reserves from the primary contiguous free tail.

`argosfs managed compact-metadata` (also available through mounted control)
packs the certified graph into a disjoint bank, with a target sized from the
authenticated free-page count and staging headroom. The logical object IDs,
namespace roots and snapshot contents are unchanged. After publishing the
new configuration, reclaim returns eligible old-bank reservations. Switching
back into the genesis bank can release the secondary bank entirely. This is
a bounded-by-live-metadata maintenance operation, not foreground compaction.

Newly formatted members reserve a sparse radix map for the full physical
metadata/data address space, removing the prior sixteen-times-initial-size
ceiling. The format feature bit makes the geometry mandatory. The reserve
grows with device capacity (approximately 0.6% for the three-slot radix map),
with no need to write every radix slot at format time. Physical capacity,
the contiguous data boundary and the per-epoch segment count still bound
growth; compaction requires enough staging capacity.

## Append-only segmented metadata

All freshly formatted managed pools use a stable virtual metadata
address space. The member-local radix allocator has a fixed geometry
reserved at genesis, sized for up to sixteen times the original metadata
region (also bounded by device capacity). Only the backed prefix of
logical pages is eligible for allocation. Appended segments are taken
from contiguous free data tails and are translated to physical ranges,
including I/O spanning segment boundaries. Existing roots, page IDs,
allocator addresses and logical checksums are unchanged.

`managed extend-metadata --bytes N` and the corresponding mounted
control command first commit a bounded data-tail reservation in the
current tree, certify it on all members, and then publish a configuration
epoch with the appended segments. If publication is interrupted before
the configuration becomes authoritative, reopen recognizes the durable
reservation; retry with the same extension size. The reservation remains
unavailable to data allocation. No full-tree copy is performed. The
mounted control command briefly excludes foreground transactions while
reserving and publishing; no claim of lock-free growth is made.

The segment feature bit is mandatory. Extension currently requires all
members for extension, enough existing metadata headroom to commit the
reservation, and a contiguous free data tail. Joint-quorum member
addition, removal after evacuation, and replacement use a second,
disjoint virtual bank per retained member. Staging copies the logical
tree into the inactive bank; publication changes the active bank, and
the prior active bank remains reserved for reuse on the next topology
change. An ordinary extension never copies the tree. The epoch validates
the exact physical partition of both banks and their allocator maps,
including the reserved data tail. Pending extensions must be completed
before changing membership. Unused active tail segments can be reclaimed without relocation; full compaction remains open. Segment limits are 128 per member, the genesis allocator
maximum and the encoded epoch slot size.

## Managed joint-quorum topology changes

`managed reconfigure --offline-confirmed` adds blank devices and/or
removes completely evacuated members. Every current and added device is
held under its exclusive local lease throughout the switch. The genesis
catalog is copied to newly initialized members; their unique device UUID,
monotonically allocated disk ID and exact superblock identity are part
of the authenticated configuration descriptor. The descriptor includes
both old and new memberships and the new write layout. Old data objects
retain their original encodings and stable identity.

The staged tree transfers all namespace, snapshot, clone, allocation and
key records. It adds new empty-region free indexes, removes only fully
free/ownerless old regions, and certifies and audits the new graph. The
union receives the new votes before any certificate. Recovery counts
votes separately against the old and new identities; a new majority
alone is insufficient. After certification, the selected new quorum can
open without retired devices. A retired device is never included in the
new I/O backend. If neither configuration has a majority, recovery
requires the entire old/new union and an adjacent predecessor; the
staged tree is audited before reconciliation. Any ambiguous failure
requires reopening under local leases.

The existing evacuation API moves all live and snapshot-only object
placements, then waits for retirement GC. Removing a still-owned device
is rejected. The CLI supports single or combined changes, but requires all
old members accessible. Recovery when both a vote and its certificate are
damaged without matching evidence, retrying a partially initialized
blank-device addition, and dynamic metadata segment allocation remain
release gates. Obsolete format feature sets are rejected.

### Slot-preserving replacement

A single card of the same usable geometry can be replaced without a
topology change. `managed replace-device` keeps `k`, `m`, the logical disk
ID, every metadata arena offset and length, and the object graph unchanged.
It assigns a new device UUID, rebuilds that slot's data shards and complete
metadata replica on the blank device, and publishes one joint epoch. The
old UUID remains fenced by the predecessor record. Surviving members are
not re-staged, evacuated or moved into a `k+1` layout.

A present source shard is copied and verified; an unreadable or checksum-
failing shard is reconstructed from parity instead. Metadata is rebuilt
from the old replica when it is current, or from a verified peer if the old
device cannot supply a complete logical tree. The new member's allocator map
is rebuilt from the logical DAG rather than copied from another member,
whose pages are bound to a different disk ID. A replacement that requires
different capacities, `k`/`m`, or a new metadata bank is an explicit reshape,
not this fast path.

`managed replace-missing` uses the same slot-preserving primitive when the
replacement device matches the missing slot. The old configuration must
still have a metadata majority and every referenced shard must be
reconstructable; surviving members keep their existing banks. Mounted
administration continues to use the staged protocol for compatibility.

A damaged configuration vote is excluded from election. With an
independently selected quorum and all current devices present, a full
metadata audit precedes repair of the damaged slot. A damaged certificate
must have an intact matching vote to bound its epoch; simultaneous
unbounded damage fails closed. Tests exercise both cases and subsequent
configuration changes.

## Erasure-coded metadata (experimental)

A new pool can opt into pool-wide erasure-coded bulk metadata with
`--ec-metadata` (or `managed mkfs --ec-metadata`). The format is marked by
`REQUIRED_FEATURE_MANAGED_EC_METADATA`; older binaries reject it instead of
treating EC shards as a full replica.

The logical metadata arena differs from the v3 per-member replica model:

- there is one logical metadata tree for the pool;
- its 4 KiB pages remain the existing authenticated page format;
- consecutive pages are packed into one physical block whose size is the
  pool's data block size (64 KiB by default);
- each block is encoded with the same `RsCodec` and `k+m` geometry as data;
- one shard is stored on each member in the physical metadata region;
- the logical arena is fully addressed by its shard banks, so there is no
  append-only per-member metadata tail to grow or compact.

Each logical block has two shard banks and a generation number in the shard
header. A write goes to the alternate bank with the next generation, so a torn
or lost block write cannot destroy the previous generation that an older
retained root may still reference. A read selects the newest generation with
at least `k` verifiable shards and reconstructs the block when some members are
missing or a shard fails its digest. Every shard header carries the logical
block digest, its own shard digest, the pool UUID, block index, geometry and
generation. Unwritten blocks read as zeros; a non-zero block with no
reconstructible generation is an error, not a silent zero-fill.

Data reads and writes continue to use the existing object graph and data
layout. The physical members available for data are tracked separately from
the single logical metadata member, so a degraded EC pool still knows which
data shards are reachable.

Slot replacement works without re-encoding unrelated blocks. A present member
copies its metadata shard region and rebuilds its data shards in the existing
slot. A missing member scans the current metadata generations, reconstructs
each block from the surviving shards, and writes only that member's shard.
Initial limitations: `k`/`m` reshape, add/remove/compact and metadata extension
are rejected on EC pools. Metadata scrub/repair reporting is not yet split
into block-level counters; metadata reads reconstruct damaged blocks on
demand.

## Missing-member replacement

A scrub over a subset of the devices is not a replacement: each certified
object layout uses every configured member, so a degraded pool has no spare
placement to rebuild onto. Both `scrub` and `fsck --repair` therefore reject
a missing member before scanning and point at `replace-missing`. A plain
`fsck` can still audit metadata with a surviving quorum.

`managed replace-missing --degraded --offline-confirmed --disk ID
--replacement PATH` replaces exactly one missing member with a blank
device of the same aligned capacity while all surviving members are
exclusively leased. The old configuration must still have a majority.
The physical ownership index finds each current placement, including
historical-only objects. Native RS reconstructs exact encoded shard bytes,
checks every recovered shard against its authenticated checksum, writes
the missing slot and reads it back after flush. Encrypted objects do
not require plaintext keys for this operation. Retired extents remain
owned but are not reconstructed: no named view reads their data, and
they are released only after the ordinary retained-root GC barrier.

A new device UUID replaces the missing physical identity while retaining
the logical disk ID and geometry. When the replacement fits the missing
slot, the offline command preserves every existing arena and rebuilds only
that slot's metadata replica from a verified peer; surviving members are
not re-staged. The joint epoch is then certified by the surviving old
voters and all new voters. The failed identity does not count as a vote.
A returned old disk is not a current member; supplying both physical
devices for the same logical ID is rejected explicitly. The predecessor
transaction ID and root hash are stored in every new epoch. Recovery of an
incomplete joint vote must verify that the old authoritative tree has not
advanced before finishing publication. No current data is overwritten on
surviving devices.

The operation needs enough redundancy to reconstruct every live or
historical current placement, and sufficient contiguous free metadata
reserve (or an existing alternate arena). A failed reconstruction
never publishes the new configuration. A partially written replacement
device is not automatically reused after failure; the operator must
provide fresh blank devices. `replace-members --member ID=PATH --member ID=PATH` replaces all missing slots in a single joint epoch, using only the surviving original devices as data sources. Every missing slot must have a new blank same-capacity device, the survivors must retain an old metadata majority, and every referenced object must be reconstructable. The rebuild count counts recovered shard placements (a multi-member object can be counted more than once).

## Mounted configuration administration

A writable managed mount can expose a local administration socket:

```sh
mkdir -m 700 /run/user/$(id -u)/argosfs-control
argosfs managed mount --images a.img,b.img,c.img --write \
  --control-socket /run/user/$(id -u)/argosfs-control/pool.sock /mnt/pool
argosfs managed control --socket /run/user/$(id -u)/argosfs-control/pool.sock \
  extend-metadata --bytes 33554432
```

Control commands include info, snapshot, extend-metadata, reconfigure,
start-evacuation, evacuation-step, cancel-evacuation and replace-missing.
Use a separate terminal for control commands. The server retains the
pool envelope and local device leases. Configuration operations acquire
the existing request-state lock, so foreground requests pause during
the full graph transfer and joint configuration publication. Existing
inode IDs, open handles and lookup counts survive; the mount is not
unmounted or recreated. Evacuation steps are individually bounded and
new foreground writes immediately use the selected non-target layout.
A topology failure conservatively fences the mounted writer, even when
the error occurred before publication; unmount/reopen resolves authority.
Control sockets require an owner-only directory, a 0600 socket, bounded
frames and Linux same-UID peer credentials. They are opt-in and never
listen on a network. Use device/image paths outside the managed mount.

This is mounted, quiesced reconfiguration, not nonblocking incremental
metadata segmentation. Large pool transfers can stall foreground I/O.
A real FUSE test holds an open handle across growth, member addition,
evacuation and removal, then writes and audits a reopened pool.

## Sparse allocation accounting and extent operations

Authenticated Block descriptors now include aggregate mapped logical bytes
and mapped 512-byte sectors, independently recomputed during graph audit.
A file's sector count skips whole same-inode subtrees and visits only
boundary branches. FUSE reports that count in st_blocks rather than
rounding the entire logical file size. This measures mapped plaintext
allocation (including zero-filled parts of a mapped window), not physical
compressed/erasure-coded storage attributable to shared objects.

Both read-only and writable mounts implement SEEK_DATA and SEEK_HOLE
against the selected view. A dense same-inode subtree is skipped using
its authenticated extent bounds and mapped-byte count. EOF is ENXIO
for a seek starting at or after EOF. Writable mounts implement
FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE. Whole covered 64 KiB windows
are removed by one range detach; at most two boundary windows are
rewritten, preserving unaffected bytes and inode size. Interior zeros
within a mapped boundary window may still count as data. Snapshot roots
retain original objects until their ordinary retirement barriers expire.
Other fallocate modes remain unsupported.

Unit tests cover multiple block leaves, sparse offsets, truncate,
snapshots, reopen, and failed
boundary writes. The real mounted configuration test additionally checks
kernel st_blocks, lseek, and fallocate calls. Obsolete format feature sets are rejected.

## Real namespace scale workload

`create_empty_files` accepts up to 128 empty regular files per certified
transaction. Sorted updates merge into touched namespace leaves and
branches once; parent timestamps, inherited POSIX ACLs and zero-byte
quota membership records are published together. Duplicate names fail
the complete batch. Intermediate namespace nodes allocated and discarded
within a transaction are released directly, without pinning a nonexistent
historical root. Only previously published roots require deferred GC.

```sh
ARGOSFS_MANAGED_NAMESPACE_FILES=10000 cargo test --locked --test managed_pool managed_large_actual_namespace_cold_open_and_snapshot -- --ignored --nocapture
```

This creates actual inode and directory records in a managed loop-image
pool, then checks snapshot creation, reopen, directory rank seek,
rename isolation and the complete allocator audit. The count can be
configured up to one million; the upper bound is a workload parameter,
not an assertion that million-file qualification has passed.

## Stable object payload encryption and key epochs

The native managed RS codec supports optional payload encryption. Enable
it on an empty managed graph, then register successive passphrase-derived
key epochs. The replicated registry records only Argon2id parameters and
the authenticated key check; runtime keys are supplied through
`unlock_epoch` and are not serialized. The active epoch governs all new
native objects and re-encodings. External plaintext payload entry points
are refused in encrypted mode.

Compression precedes XChaCha20-Poly1305 encryption, followed by native
RS coding. The AEAD associated data binds the pool UUID, stable object ID,
key epoch, logical size, compression codec and content digest, independent
of the view and physical placement. Every encryption uses a fresh nonce.
The encoded-length field includes the authentication tag in encrypted
mode. Reads authenticate the reconstructed ciphertext before bounded
decompression and content verification. The object ID is allocated before
encoding, in the same canonical transaction as its mapping and placement.
Writes, partial truncation, scrub and evacuation use the same native codec.

Key rotation creates a new active epoch without discarding old ones.
A persistent finite rekey sweep can rewrite intact as well as damaged
objects (including historical-only objects) using the new epoch and an
explicit layout. It requires unlocking every registered epoch, and blocks
further rotation while the sweep is active. A restarted sweep requires
unlocking again. Completion/counters are not proof of secure key removal:
old keys remain registered (bounded to 32 epochs) and retired placements
may still need recovery protection. A complete retained-root key removal
protocol, key wrapping/revocation, locked-memory/explicit key zeroization,
and production key provisioning remain release gates.

This is payload encryption only. Names, metadata, logical sizes and
plaintext content digests remain visible; enabling encryption on an
empty previously used graph does not securely erase old media. Metadata
Merkle integrity is not a keyed authentication of the entire pool
against a malicious disk writer.

## Degraded object operations and resumable maintenance

The managed engine has an explicit degraded open mode. The replicated
region catalog retains geometry and usage counters for absent members,
while present members are validated against their physical arenas.
Metadata commits still require the configured majority. Native RS reads
can reconstruct missing shards, and a write or relocation must explicitly
select available current-root members (no implicit redundancy downgrade).
Physical retirement GC continues to require every configured member and
the retained-root barrier; logical GC can proceed without freeing those
extents. The local exclusive-loop open accepts a subset of images but
requires the complete configured arena set. It is not a raw-device or
cross-host fencing protocol.

Scrub traverses the ordered stable object table, including historical-only
objects, rather than the live namespace. Each bounded page checks the
encoding and shard/content digests and optionally re-encodes recoverable
damage into an explicit layout. Persistent scrub state records a finite
allocation high-water mark, cursor, counters and last error. Reopen
resumes the sweep; objects created after the sweep began are deferred to
the next sweep. A repair committed before a lost cursor publication may
be checked again; counters describe completed cursor pages, not attempts.
Budgets bound object records, not elapsed time or bytes per second.

Directed evacuation persists an allocation exclusion before scanning the
target member's reverse placement index. Current placements are migrated
by object ID, retired revisions are skipped, and the cursor survives
reopen. Completion requires the target to have no remaining current or
retired data owners. Allocation exclusion remains until explicitly
cancelled. This is data evacuation, not a joint-quorum membership removal
or physical device replacement. Relocation currently re-encodes and
rewrites the whole object and needs spare capacity. Evacuation is now
scheduled by the autopilot under `failure_handling`; membership removal still
requires the explicit joint-quorum `managed reconfigure`.

Tests cover a four-member pool with one absent device, degraded writes
using a healthy explicit layout, scrub repair of a snapshot-only object,
returning metadata member repair, retained-root retirement, finite
persistent scrub resume, and persistent member evacuation with live and
historical data.

## Qualification

Run the current mounted-FUSE, namespace, topology, recovery, fault
injection and CapOS suites described in [testing](testing.md). The
large mounted namespace regression for issue #390 uses
`scripts/qualification/large_mounted_namespace.py`. Rust CI runs only
the 2,048-entry regression; the full 333k-entry, 4+4-to-nine-member
workload remains available for standalone qualification.
Full-size slow-device, crash and capacity qualification must report
actual results, not infer success from small fixtures.
See [performance acceptance](metadata-performance-plan.md) for the
retained targets and known gaps. Historical design notes and experimental
measurements remain available in the repository history (through 14b9be08).
