# Metadata V3 development: disk-resident authenticated engine

**Development-only wire format. Do not use this engine to format or upgrade a
production pool.** The raw/loop CLI still creates the existing numeric paged
format. An internal test-only loop constructor sets the experimental V3
incompatible feature bit; the normal open and commit paths can exercise it.
No user-facing V3 mkfs or upgrade is provided. Do not freeze the format until
the remaining qualification gates pass.

## Final-format snapshot architecture

The required on-disk ownership model is specified in
[Metadata V3: durable snapshots and shared data](metadata-v3-snapshots.md).
It is a format release gate even for pools with no snapshots: immutable
namespace root sets, typed graph edges, stable data object IDs with current
placement indirection, a replicated logical ownership ledger separate from
member-local page counts, and certified bounded retirement/GC must be
implemented together. The legacy JSON snapshot command is only a metadata
export. The typed physical DAG and a transitional extent-pin implementation now
exercise native snapshots. The final logical ownership model is not yet
implemented; the current experimental wire format must not be frozen.

## Canonical logical object ownership engine

The `paged_metadata::objects::ObjectGraph` engine implements the final
architecture's replica-neutral Block ownership model independently of the
materialized volume adapter. It is not a new production format or mkfs path.

- A monotonic durable ID allocator assigns object, logical node, view and
  retirement IDs. Immutable logical Block nodes use authenticated child
  descriptors, ordered nonoverlapping ranges and bounded fanout (32).
  A single canonical edit produces the changes before member-local page
  planning. Splits and path copies update object and node incoming counts;
  shared roots contribute only one additional root edge. Empty branches
  are removed; occupancy rebalancing and packed bulk import remain open.
- Object records separate immutable length/digest from a versioned encoding
  and physical placement. All Block views resolve through the same current
  object table. Relocation requires the caller's staged-data decoder and
  checks the decoded content digest and size; overlapping physical ownership
  and stale placement revisions are rejected. The ordered member placement
  index includes both current and retired extents.
- Named immutable and writable Block views share a root without traversing
  its mappings. Clones can diverge; Block-root rollback changes only the
  selected writable root, not the durable ID counter or placement table.
  The namespace-owning wrapper below extends this to paired roots.
- Removing a view or displacing a root transfers its reference into a
  certified retirement record. GC processes at most 128 queued edges per
  transaction (each has at most 32 child/object references); work resumes
  from the persistent ordered queue after reopening. An edge is ineligible
  until the predecessor recovery root has rotated. Zero object ownership
  and placement replacement enqueue the old encoding; its physical extent
  ownership is retained. The original unmanaged engine never publishes raw free space; the managed variant described below implements certified free-space publication.
- An explicit exhaustive audit independently reconstructs node and object
  counts and placement indexes from all published and retired roots and
  verifies member-local allocator state. Normal open reads the lifecycle
  marker and live root, not all object records.

The isolated engine uses the design's object domains 17–21 and 23 plus an
ordered placement index in domain 12. The existing experimental root
feature bit remains unchanged: the materialized volume adapter rejects
these domains rather than interpreting an incompatible Block mapping.
Do not enable the final bit 3 yet. The managed variant owns reservations and consumes retired placements; before
volume integration, the process-level reader/recovery barrier must also be enforced; encryption/key
registry and stable object AAD still require integration. The namespace wrapper below adds paired roots but not the full production inode contract.
The current raw encoding descriptor reuses FileBlock encoding fields.
The logical-node GC budget is a record/edge bound, not a measured
wall-clock or physical-I/O limit.

## Managed object data allocator and native encoding

The isolated canonical engine now also supports `ManagedObjectGraph`, a
managed data path using the same certified metadata transaction as the
logical object graph. The previous externally allocated graph API refuses
managed arenas. No production superblock flag or CLI creation path has
been added.

- Each member has a validated, aligned, nonoverlapping data region. Two
  authenticated ordered free indexes (offset and length/offset, domain 9)
  support best-fit allocation, split and predecessor/successor coalescing.
  The transaction overlay merges bounded seeks with pending edits. Ordinary
  allocation does not materialize the entire free list. The region geometry
  is in domain 8. The full audit independently verifies both indexes and
  exact coverage by free/current/retired extents.
- A write or relocation reserves addresses in the canonical transaction
  overlay, validates all mappings, writes the staged data, flushes each
  destination and verifies the readback before publishing ownership and
  allocation changes. Failed preflight does not write data; data I/O
  failure fences the handle. Each allocation has a durable unique
  generation when committed. A failed certificate acknowledgement is
  resolved by reopening; there is no separate free-space commit.
- Bounded physical placement GC removes the retirement record, exact
  reverse-index owner and both free-index entries atomically. All current
  members must certify the selected root; every retained member root must
  be at or beyond the placement's retirement generation before reclaim.
  A stale repaired member's older alternate root can delay reclamation.
  Actual addresses can then be reused without aliasing the earlier
  generation. Rust borrowing serializes same-handle reads and reclamation.
- Native Reed-Solomon encoding uses the repository codec with authenticated
  data/parity geometry and per-shard checksums. Missing or corrupt shard
  payloads are erasures; reconstructed payloads and decoded content are
  checked. None/LZ4/Zstd decoding is bounded by the authenticated logical
  length. A snapshot-only object can be re-encoded to a different layout,
  compression and disk placement without changing its historical Block
  root or object ID.

This data-plane implementation is used by the experimental namespace and read-only FUSE wrapper below, not by the live ArgosFs production volume. The managed handle assumes
exclusive ownership of the backend for its lifetime, including quiescing
old asynchronous I/O before reopen. It conservatively requires all
configured metadata members for data allocation/reclamation and validates
data regions against those members. It does not acquire a cross-process
pool lease, implement complete production key retirement/provisioning,
the complete production namespace contract, or automatic maintenance scheduling.
The native codec is unencrypted; the generic payload decoder is a trusted
internal callback. These limitations remain production release gates.

## Opt-in managed pool envelope and command family

The canonical managed graph now has its own experimental raw superblock
required feature bit (bit 7), distinct from the previous materialized V3
adapter. The legacy volume open path explicitly rejects these pools.
The existing mkfs default is unchanged. A replicated fixed membership
catalog contains each member's exact superblock identity and geometry,
with a checksum, and is read under local exclusive leases. The metadata
root binds the pool UUID and configured arena geometry; the authenticated
data-region catalog is cross-checked against the envelope. Reopen accepts
arbitrary device ordering and a strict majority in explicit degraded mode.

The new `argosfs managed-v3` family provides mkfs, mount, info, audit,
snapshot, clone, rollback, delete-view, collect, metadata repair,
persistent scrub/evacuation/rekey controls and key epoch management.
It uses existing images or explicit devices; mkfs does not accept force
or overwrite existing recognized pools. On Linux raw block-device
opens request a kernel O_EXCL claim; loop images use flock. The leases
cover local cooperative access, not arbitrary raw writes or cross-host
fencing. Raw hardware qualification is still required.

The offline `managed-v3 migrate` command copies a complete verified
legacy raw/loop source into a separate, already formatted empty managed
destination. Source devices are opened read-only with exclusive local
claims, and member identities are checked again under those claims.
Isolated staging views are populated for the live image and each native
historical snapshot. They preserve directory entries (including non-UTF8),
hardlinks, symlinks, special inode types/rdev, sparse data windows,
permissions, ownership, timestamps, user xattrs, POSIX access/default
ACLs, directory quotas and retained storage-class/boot-critical flags.
The importer restores attributes after namespace/data writes and
independently checks inode metadata, directory identities and decoded
data. One transaction publishes the live root and every original snapshot
name, with historical views immutable. The source is never overwritten.
Failure leaves staging views for inspection/deletion; automatic copy
resume is not implemented. The report lists staging views on success.
The target's inode numbers can differ from the source. Historical images
are copied independently; old physical sharing is not preserved across
the copy. NFSv4 ACLs, unsupported xattrs and active reshape are refused.
An encrypted source requires an encrypted target. Storage policy flags
are preserved; boot-aware placement policy remains open.

Example for pre-created disposable images:

```sh
argosfs managed-v3 mkfs --images new.img --data-shards 1 --parity-shards 0
argosfs managed-v3 migrate --images new.img --source-images old.img --offline-confirmed
argosfs managed-v3 audit --images new.img
argosfs managed-v3 mount --images new.img --write /mnt/new
```

The command family is opt-in and experimental. This envelope's member
genesis catalog is immutable. Identity-bound joint epochs describe the
current members and layout. Offline membership changes and metadata
growth/compaction use the protocol below. Online transitions and
dynamic segment allocation remain release gates. Earlier unshipped
managed prototypes are not a supported on-disk upgrade source.

## Managed metadata arena growth and compaction

New managed pools require managed V3, arena-epoch, joint-topology, replacement and multi-replacement and block-aggregate feature bits.
Older development binaries reject the additional required bit. No released
format or default mkfs is changed. The immutable genesis catalog binds
two alternating epoch vote slots and independent per-member certificate
slots in the reserved allocator region.

`managed-v3 grow-metadata --images ... --bytes N` holds all configured
member leases. A complete audit and all-member certification precede the
switch. The free extent index must prove that the entire reserved data
tail is free; insufficient contiguous space rejects the operation.
Growth reserves a pair of disjoint page arenas, transfers the complete
authenticated tree (including the managed namespace, all snapshot and
clone roots, ownership and key registry), updates region/free-capacity
records only in the staged tree, and audits/certifies the result before
publishing any epoch vote. The old configuration is untouched during
staging. Subsequent compaction alternates the reserved arenas without
consuming further data space. Growing beyond the existing pair reserves
a larger new pair. `reclaim-metadata` relocates the current-sized pair to the high end of the device and returns abandoned contiguous metadata reserves to the data allocator in the newly certified configuration. A disjoint target is required; the operation may require rotating the current pair first. Before publication the original data region remains authoritative.

Each member votes only its latest valid epoch. A majority of identical
votes selects authority. With all members available, an exact adjacent
half/half split on even membership can finish the fully staged newer tree
after verified open. Full-pool reopen reconciles minority votes before
returning a writer. Degraded mixed votes and malformed records fail closed.
Independent certificates reject rollback behind a known committed epoch,
even if vote records disappear. The operation consumes the source handle:
any publication error requires reopen. This is an offline full-tree
transfer, not online segment growth, and uses additional space. For growth alone, the
member set does not change. Fault tests cover 0/1/2/3 votes on three
members, two of four votes, certified vote loss, repeated arena reuse,
snapshot contents and insufficient capacity.

## Append-only segmented metadata (opt-in)

Fresh `managed-v3 mkfs --segmented` pools use a stable virtual metadata
address space. The member-local radix allocator has a fixed geometry
reserved at genesis, sized for up to sixteen times the original metadata
region (also bounded by device capacity). Only the backed prefix of
logical pages is eligible for allocation. Appended segments are taken
from contiguous free data tails and are translated to physical ranges,
including I/O spanning segment boundaries. Existing roots, page IDs,
allocator addresses and logical checksums are unchanged.

`managed-v3 extend-metadata --bytes N` and the corresponding mounted
control command first commit a bounded data-tail reservation in the
current tree, certify it on all members, and then publish a configuration
epoch with the appended segments. If publication is interrupted before
the configuration becomes authoritative, reopen recognizes the durable
reservation; retry with the same extension size. The reservation remains
unavailable to data allocation. No full-tree copy is performed. The
mounted control command briefly excludes foreground transactions while
reserving and publishing; no claim of lock-free growth is made.

This is a separate required feature bit. Ordinary managed pools retain
their existing arena-pair layout. Segmented pools currently require all
members for extension, enough existing metadata headroom to commit the
reservation, and a contiguous free data tail. Joint-quorum member
addition, removal after evacuation, and replacement use a second,
disjoint virtual bank per retained member. Staging copies the logical
tree into the inactive bank; publication changes the active bank, and
the prior active bank remains reserved for reuse on the next topology
change. An ordinary extension never copies the tree. The epoch validates
the exact physical partition of both banks and their allocator maps,
including the reserved data tail. Pending extensions must be completed
before changing membership. Segmented reclaim/compaction remains
unsupported. Segment limits are 128 per member, the genesis allocator
maximum and the encoded epoch slot size.

## Managed joint-quorum topology changes

`managed-v3 reconfigure --offline-confirmed` adds blank devices and/or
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
is rejected. A healthy replacement can be implemented by adding the
replacement, evacuating the old member and removing it. The CLI supports
single or combined changes, but requires all old members accessible.
Recovery when both a vote and its certificate are damaged without matching evidence, retrying a partially initialized
blank-device addition, and dynamic metadata segment allocation remain
release gates. These are unreleased experimental format bits; previous
prototype builds cannot open this topology envelope.

A damaged configuration vote is excluded from election. With an
independently selected quorum and all current devices present, a full
metadata audit precedes repair of the damaged slot. A damaged certificate
must have an intact matching vote to bound its epoch; simultaneous
unbounded damage fails closed. Tests exercise both cases and subsequent
configuration changes.

## Missing-member replacement

`managed-v3 replace-missing --degraded --offline-confirmed --disk ID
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
the logical disk ID and geometry. Surviving old voters and all new
voters certify a staged disjoint metadata tree. The failed identity
does not count as a vote. A returned old disk is not a current member;
supplying both physical devices for the same logical ID is rejected
explicitly. The predecessor transaction ID and root hash are stored
in every new epoch. Recovery of an incomplete joint vote must verify
that the old authoritative tree has not advanced before finishing
publication. No current data is overwritten on surviving devices.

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
argosfs managed-v3 mount --images a.img,b.img,c.img --write \
  --control-socket /run/user/$(id -u)/argosfs-control/pool.sock /mnt/pool
argosfs managed-v3 control --socket /run/user/$(id -u)/argosfs-control/pool.sock \
  grow-metadata --bytes 33554432
```

Control commands include info, snapshot, grow-metadata, reconfigure,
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
kernel st_blocks, lseek, and fallocate calls. The block descriptor digest
version and managed required feature flags change; older experimental
managed pools are intentionally not accepted. Released formats are
unchanged.

## Real namespace scale workload

`create_empty_files` accepts up to 128 empty regular files per certified
transaction. Sorted updates merge into touched namespace leaves and
branches once; parent timestamps, inherited POSIX ACLs and zero-byte
quota membership records are published together. Duplicate names fail
the complete batch. Intermediate namespace nodes allocated and discarded
within a transaction are released directly, without pinning a nonexistent
historical root. Only previously published roots require deferred GC.

```sh
ARGOSFS_MANAGED_NAMESPACE_FILES=10000 cargo test --locked --test managed_v3_pool managed_large_actual_namespace_cold_open_and_snapshot -- --ignored --nocapture
```

This creates actual inode and directory records in a managed loop-image
pool, then checks snapshot creation, reopen, directory rank seek,
rename isolation and the complete allocator audit. The count can be
configured up to one million; the upper bound is a workload parameter,
not an assertion that million-file qualification has passed.

## Managed randomized reliability workload

Run the bounded namespace/snapshot reference-model fault workload with
a configurable step count and seed:

```sh
ARGOSFS_MANAGED_ZTEST_STEPS=2048 ARGOSFS_MANAGED_ZTEST_SEED=12345 \
  cargo test --locked --lib managed_randomized_snapshot_fault_recovery_workload -- --ignored --nocapture
```

The workload compares current and historical contents after writes,
truncate, snapshot creation/deletion, rollback and injected body,
root and certificate failures; it reopens and repairs replicas, runs
GC and independently audits allocator ownership. It is not a substitute
for physical power loss, million-inode namespace or distributed testing.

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
against a malicious disk writer. The separate experimental managed-v3 CLI is opt-in; default mkfs and existing volume paths remain unchanged.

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
rewrites the whole object and needs spare capacity. Full background
scheduler integration and production topology transitions remain open.

Tests cover a four-member pool with one absent device, degraded writes
using a healthy explicit layout, scrub repair of a snapshot-only object,
returning metadata member repair, retained-root retirement, finite
persistent scrub resume, and persistent member evacuation with live and
historical data.

## Disk-resident namespace and read-only FUSE views

The canonical managed graph now has a namespace-owning
`ManagedFilesystem` wrapper, separate from the old materialized volume.
Namespace nodes and Block nodes are authenticated, immutable logical trees.
Each View publishes both roots in a single certified transaction.
Initialization publishes the root directory, lifecycle, and data allocator
atomically; open reads region geometry and the root inode rather than
materializing the namespace. The block-only API refuses namespace arenas.

- Namespace operations include binary-name lookup, inode attributes,
  mkdir/create, regular-file hard links, empty-directory removal, unlink,
  and rename/replacement with directory-cycle protection. Directory
  enumeration uses bounded ranges, with authenticated subtree record counts
  to seek directly to a stable ordinal on an immutable view.
- Fixed 64 KiB logical blocks support sparse reads and writes within a block.
  An object write publishes the new inode size, Block mapping, ownership
  and allocator changes together after data readback. Truncation rewrites
  the final partial block when required; full covered Block subtrees are
  detached with boundary-path edits, and their outgoing ownership is
  processed by the persistent GC queue. Last unlink uses the same range
  removal, without enumerating every file block.
- Named immutable snapshots and writable clones share both roots. Full
  rollback switches both roots, without rewinding object placements or
  durable allocation counters. Namespace node retirement shares the
  bounded logical GC budget. The exhaustive audit checks each published
  view's reachability, directory parents, link counts, and Block mappings
  against the view's file sizes.
- The experimental `frontend::v3_readonly` adapter owns a managed
  filesystem handle and exposes a selected view through actual Linux FUSE
  lookup/getattr/open/read/readdir. It enforces read-only mount options and
  kernel permission checks. Ranked directory offsets do not require a
  complete directory cache. The dedicated mount test successfully reads
  historical data, hard links and binary names through filesystem system
  calls and rejects writes. The environment emitted a libfuse compatibility
  warning, but the tested operations succeeded.

The namespace now also persists nanosecond atime/mtime/ctime, directory
subdirectory counts (POSIX nlink), binary symlink targets and bounded
user.* xattrs. Explicit attribute changes, hard links and cross-directory
rename update these records transactionally. A write of up to 1 MiB,
including an unaligned multi-block write, stages all payloads and namespace
changes before publishing one certified transaction. The read-only FUSE
adapter exposes symlink and user xattr reads. Local regular-file pool
leases are obtained before opening or formatting roots via
`ManagedFilesystem::{format,open}_exclusive_loop`; all normal
FileBlockBackend regular-file opens take a shared advisory lock.
The exclusive lease therefore also conflicts with legacy backend opens
and hard-link/symlink aliases. Locks are tied to open file descriptions.

The namespace additionally supports persistent zero-link inode markers.
Unlink and replacement rename can retain an inode and its Block mappings
for a caller that owns outstanding open/kernel references. The inode
remains readable and writable by ID but cannot be relinked. Last-reference
reaping atomically removes the marker and detaches its Block range; ordinary
GC then releases the underlying ownership. After exclusive reopen, callers
can recover orphan markers in bounded batches. Snapshot, rollback and view
deletion currently refuse a view with open orphan inodes, rather than
accidentally capturing or discarding their lifetime.

### Experimental writable FUSE and constant-size capacity queries

The writable frontend owns an exclusive local loop lease and a writable
view. A serialized request state tracks kernel lookup counts and distinct
file/directory handles. FORGET and RELEASE reap persistent orphan inodes
only after the last reference disappears; replacement rename and unlink
preserve open files. Exclusive mount recovery removes abandoned orphan
records. Data is written through direct I/O and certified synchronously;
append selects EOF under the request lock. The frontend supports regular
file creation, directory operations, symlinks, hard links, user xattrs,
read/write, truncate, fsync, and combined size/ownership/mode/timestamp
setattr transactions. Bounded retirement maintenance is triggered by
foreground operations; idle mounts do not continuously publish roots.
The mount helper enforces kernel default permissions, nosuid and nodev
and does not enable allow_other. It is not an unrestricted multi-user
or production mount interface.

Per-member authenticated capacity counters are published atomically with
the free indexes and ownership records; audit independently checks them
against the complete extent partition. Statfs reads these counters
without traversing the free list or namespace. Writable capacity is a
fixed-layout, uncompressed estimate based on the selected devices'
minimum capacity/free bytes and the data shard count; fragmentation,
block rounding and metadata exhaustion may reduce usable capacity.
Read-only views report physical capacity and zero writable space.
There is no fixed inode count limit reported. Earlier unshipped managed
prototype arenas lack these counters and are rejected, rather than
silently deriving or inventing a final migration path.

The managed namespace also stores native POSIX access/default ACLs, with
mode synchronization, inheritance and setgid directory ownership. Mounts
negotiate kernel POSIX ACL support and refuse unsupported kernels rather
than silently enforce only mode bits. Special inode types and device IDs
are persisted; the mount helper remains nodev. Local flock and OFD byte
range locks use the kernel's single-mount fallback (no distributed locking
capability is advertised).

Directory quotas use persistent membership records keyed by (file, quota
root) and counts of directory links. A regular file contributes its size
once to each quota regardless of aliases. Resize queries just its
memberships, and same-quota rename skips subtree accounting. Cross-quota
moves update only the changed subtree and ancestor quota sets. A full audit
recomputes the ledger independently per view. Initial quota creation,
clearing and cross-quota subtree moves have an explicit transaction budget
of 32,768 files/directories and 131,072 visited edges; oversized operations
fail before publication. Unlinked open files are no longer reachable and
do not contribute to directory quotas. Quota configuration, data and
namespace share the snapshot root.

Compound writes group payloads by member, issue one ordered write batch
and one flush per participating device and independently verify every
shard before the metadata commit. Member workers run concurrently and
join before return, including on failure. Metadata publication remains serialized. Writable FUSE mounts use
eight event-loop workers and a shared read lock for read-only requests.
A bounded write queue groups at most eight independent inode writes
(4 MiB total, 1 MiB each) into one metadata transaction, with at most
500 microseconds of gathering delay. Same-inode writes remain ordered;
append offsets are resolved under the writer lock. Syscalls wait for
the certified result. Pre-publication semantic failures are retried
individually to preserve unrelated writes; ambiguous durability failures
are never replayed. Concurrent ordinary FUSE creates across independent directories can likewise share a certified sorted namespace
update (up to eight requests, at most 500 microseconds gathering delay).
Each request retains its own parent, mode, umask, credentials, quota roots,
open flags and handle. Semantic failures
fall back to independent creates; ambiguous failures are not retried.
Other multi-inode namespace operations still serialize. Leased managed handles now enable a bounded
16 MiB point record cache. Successful certified commits invalidate only
changed keys, negative entries are charged, fenced readers cannot serve
cache hits, and full audit/range scans bypass the cache.

Real Linux FUSE tests cover multi-block writes, open-unlink, replacement
rename, append, symlinks, truncation/regrowth, ACL inheritance/chmod,
FIFO creation, flock/OFD locking, unmount and audited reopen.

This is not the complete production namespace implementation. Reads use
noatime; creation time, NFSv4 ACLs, physical compressed/parity attribution,
full POSIX conformance, and concurrent metadata commits remain release
gates. Local loop and raw-device leases are not distributed fencing.
Automatic degraded layout selection, nonblocking online topology
reconfiguration, dynamic metadata
segmentation and production activation remain open.
The prototype format remains unfrozen.


## Experimental snapshot implementation

The transitional V3 engine implements named historical catalog edges in a
bounded-fanout snapshot index (domain 14). Values contain an authenticated
member-local pointer and a creation transaction, not an untrusted serialized
address. A historical catalog excludes the snapshot registry and pin index.
Ordinary metadata paths share immutable pages; creation retains existing
domain trees and allocates only the descriptor/index/catalog path. The
physical reference-count map and full graph audit now support sharing across
historical catalogs, and stale-member repair translates each shared physical
page once. The wire codec rejects fabricated snapshot records through the
generic transaction interface. Descriptor deletion and reference reclamation
use the existing certified transaction protocol.

The materialized volume bridge also provides experimental
`create_filesystem_snapshot`, `list_filesystem_snapshots`,
`read_snapshot_range` and `delete_filesystem_snapshot` APIs. A snapshot
barrier flushes the volume's deferred writes. The same transaction publishes
the named root and increments physical data extent pins. Overwrite, truncate,
unlink and orphan reclamation cannot release a pinned allocation. Multiple
snapshots count distinct references; last-reference deletion releases only
an extent not still reachable from the active namespace. Physical capacity
includes historical-only extents. Reopen checks the pin index against all
historical catalogs and allocator geometry. Read holds the live metadata
guard to prevent concurrent reclamation and uses current disk status with
the historical file encoding configuration. Fsck verifies historical shards
and reports damage; snapshot-only repair/relocation is not supported yet.

This is explicitly a **prototype**, not the final format described below:
- The prototype uses required root feature bit 63 and private pin domain
  0xff00, leaving the final feature bit 3 and domains 17–23 reserved.
  Development pools built against earlier experimental layouts are not
  compatible; no production pool uses this bit.
- The data pin index records physical extents rather than stable logical
  object IDs. Creation/deletion and reopen can enumerate all historical
  extents; deleting a large snapshot can trigger unbounded page retirement.
  Historical reads materialize a complete view. This deliberately does not
  claim path-bounded data snapshot creation, lazy mount, or bounded GC.
- Metadata replica repair and topology restaging preserve the entire
  snapshot DAG. Staging translates physical pointers into disjoint arenas,
  verifies the exact source logical root, and commits the new configuration
  metadata before joint-quorum publication. Member addition, paired-arena
  growth and removal of an unpinned member are supported and tested across
  reopen. Drain, removal or targeted rebuild of a historically pinned
  member is refused until object placement relocation is implemented.
  Snapshot-only shard verification is not repair.
- No rollback, writable clones, FUSE view mounting, writeback barrier
  integration, object-placement migration or production upgrade is exposed.
  Legacy JSON snapshot exports are not imported as native snapshots.

## Implemented core

- The existing COW B+ tree, quorum body/root/certificate barriers, readback,
  stale-member repair, and fencing are shared by the numeric and compound-key
  codecs. Numeric pages and root encoding remain byte-compatible.
- V3 uses distinct page/root/certificate magic, length-delimited ordered
  compound keys (two-byte domain, big-endian numeric components, binary name
  suffixes), and versioned record envelopes with bounded LZ4 expansion.
  Direct point, predecessor and bounded range queries do not require a
  logical-key/record-ID table. The V3 root is now an authenticated catalog of independent domain
  trees. Only changed domain roots are replaced and the catalog is published
  atomically. The current one-page catalog accommodates 96 nonempty domains;
  extensible catalog storage remains a release gate if more are needed.
- An authenticated member-local reference-count radix map tracks metadata
  pages. Each leaf holds 512 u32 counts; branches hold 64 authenticated
  child references and free counts. Entirely free subtrees are implicit.
  The deterministic allocator tail occupies about 0.6% of the logical arena
  (plus rounding). Three slots per node allow COW edits while preserving
  both retained root maps, without recursive allocator-of-allocator
  allocations. This is a fixed-region implementation; segmented growth is
  still required.
- The root/certificate binds the logical root, physical allocator root,
  retained alternate root identity and feature flags. Physical allocation
  is local; the voted logical identity excludes device-local page addresses
  and includes the feature masks. Unknown incompatible flags fail closed,
  unknown read-only-compatible flags prevent writable open, and compatible
  flags are preserved.
- On a normal certified open, verify the member/root/certificate headers,
  logical tree heads and allocator heads. Verify descendants on access.
  Reads can retry another member of the same certified generation. Never
  fall back to an older certified generation on a damaged path.
- An uncertified prepared quorum triggers exhaustive graph validation.
  A mismatched alternate root (e.g. interrupted root publication) requires
  rebuilding the actual reachable union before allocation. An unreadable
  allocator head prevents that member from writing. Corruption of the
  allocator must not become evidence that a page is free.
- During a transaction, allocate only zero-reference pages from the
  currently valid union; add staged outgoing edges/new root references
  before decrementing the overwritten root. Descend an old page only on a
  zero-reference transition. Flush and read back both body types before
  root publication; certify only after a confirmed root quorum. Full
  allocator audits compare persisted counts against both retained graphs.
- Typed record access supports inode cores, binary directory lookup and
  paging, predecessor extent lookup, xattrs, member/allocator cores,
  generation-bound transactions and atomic directory/parent-index edits
  with precondition checks. The bounded record cache is tied to a borrowed
  immutable generation; range scans bypass the hot point cache.
- An offline image-to-record converter covers the existing inode cores,
  dirents, blocks, xattrs, disks, data-allocator cores/free extents, and
  parent/file indexes. It also imports quota usage and hard-link membership
  counts, member-to-block references, global statistics and supplied audit
  events. The quota accounting reuses the supported format's semantics.
- Generation-bound dirty-overlay point reads and file-core accounting
  update logical usage and all existing nested quotas atomically. Block
  edits include member-reference changes. Namespace quota membership changes,
  data allocator mutations and full live-volume integration are still required.
- Resumable migration staging into a separate V3 arena commits each bounded
  batch together with its source digest and cursor. Reopen resolves ambiguous
  acknowledgements; verification compares every record and audits all
  configured member allocators. The legacy source is still materialized in
  memory and no production superblock publication is implemented.
- The existing volume API now has an experimental V3 compatibility adapter:
  raw/loop superblocks identify V3, the existing data-plane and namespace
  operations commit typed records, and ordinary recovery restores the
  authenticated image. The adapter materializes the namespace on open;
  this is not the final lazy writable mount. Primary updates reuse the
  existing persistent-map diff, including directory/block/free-extent
  deltas. File statistics are incrementally updated. Quota indexes are
  rebuilt only when a relevant namespace, size, or quota change requires
  it; this remains a materialized quota path.
- V3 membership transitions reuse the existing joint-quorum configuration
  protocol with separate staged arenas and format-aware recovery. The
  experimental growth operation reserves two equal larger arenas from
  a never-allocated data suffix and atomically switches the manifest.
  Later topology changes alternate those regions rather than carving
  additional space. Growth requires all current members and enough
  contiguous space for both copies. It copies the live metadata tree and
  does not yet reclaim superseded reserves after repeated growth, or
  implement segmented/path-bounded growth.

## Safety invariants

1. The full configured membership is bound to every root; missing members
   cannot reduce the majority.
2. No live metadata body or allocator slot reachable from either retained
   root can be overwritten by a prepared transaction.
3. A writable allocator must describe the exact union of the current and
   actual alternate root; if that proof is absent, full validation is
   required before rebuilding it.
4. No acknowledgement precedes durable quorum certification. An ambiguous
   publication fences the writer. Certified corruption never justifies
   rollback.
5. Read handles borrow/pin an immutable generation. A caller must exclude
   other processes writing the supplied arena for the handle lifetime.
   Long-lived user snapshots across writes are not implemented yet.
6. Unknown required formats or features must not be mistaken for older
   recoverable generations.

## Qualification and remaining gates

The unit tests exercise sparse billion-page allocator geometry, COW
retention, exact randomized reference counts, reopen/reclaim, torn
body/root/certificate phases, returned-member repair, damage refusal,
variable-length keys, non-UTF8 name conversion and bounded scans.

The synthetic 50,000-record, three-member fixture uses 24 read requests on
normal writable open and writes ten pages per member for a single
record edit. This measures the **standalone metadata engine**, not FUSE
mount, whole-volume startup, physical disk latency or Borg performance.

Before exposing any final-format mkfs/migration:

1. Finish runtime namespace/quota/index mutation paths and data-extent
   accounting. Extend the root catalog if required and finalize record schema
   evolution rules. Preserve unknown compatible data.
2. Replace the experimental materialized compatibility adapter with
   disk-resident transactions in the live volume model and remove whole-image dependencies from namespace, data allocation,
   quotas, verification, FUSE, CLI, health and Autopilot. Bound dirty
   memory, page caches, snapshot readers and maintenance windows.
3. Replace full-copy paired-arena growth with dynamic metadata segment
   growth/compaction and reclaim superseded regions. Implement the
   [snapshot ownership design](metadata-v3-snapshots.md) in full, including
   typed DAG edges, object placement indirection, reference ledgers, durable
   retirement, shared-root clone lifecycle and snapshot-aware topology,
   maintenance and recovery. Generalize local metadata repair and physical
   map retention to the complete graph; add safe allocator rebuild protocols.
   Snapshot semantics and format negotiation are mandatory even for an empty
   snapshot catalog.
4. Qualify V3 topology epochs and joint-quorum transitions under fault
   injection; design and
   connect authenticated source recovery to the implemented resumable
   staging/verification, then implement crash-safe superblock publication
   from both legacy formats. No production conversion without explicit approval.
5. Run mixed workload and power-cut/fault-injection qualification, compare
   old/new namespaces and physical extents, verify compatibility with old
   software, and measure real cold mounts at 294k, million and larger
   inode populations. Only then finalize feature flags and enable the
   format by default.

The existing format remains the supported deployment path while these
gates are open.

## Experimental volume integration tests

Loop-backed volume tests exercise immediate and group commit, file writes,
truncate, rename, hard links and nested metadata accounting through the actual
volume API, followed by reopen. Member add/remove across three configuration
epochs and rejection of an obsolete quorum are tested with the same workload
as numeric paged pools. Paired-region growth tests verify insufficient-space
refusal, durable data across reopen and reuse of the reserve on later
membership changes. These are not FUSE mount or physical power-cut benchmarks.

### Snapshot validation (experimental loop backend)

- Shared historical catalogs, bounded name paging, overwrite and deletion,
  exact physical allocator counts, certificate failure recovery and stale
  member graph repair.
- Immediate and deferred volume writes, hard links, rename, truncate, inline
  and block data, overwrite/unlink, restart, shared extent pins, capacity
  accounting, last-reference reclaim, orphan checking and historical-only
  corruption detection.
- Full DAG transfer across member addition, paired-arena growth, removal of
  a member without historical allocations, and reopen. The old historical
  content and live file remain readable. Removal of a pinned member fails
  closed. No actual power-cut or production FUSE performance claim.
