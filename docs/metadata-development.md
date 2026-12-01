# Metadata architecture and development

## Format policy

ArgosFS has exactly one disk-resident, authenticated, segmented metadata
architecture. There is no legacy on-disk migration, downgrade or format
compatibility. Existing pools are not converted automatically: use fresh
devices or explicitly erase obsolete pools after backing up data. Recognized
or nonempty devices are still refused by formatting; incompatibility must
never be treated as permission to overwrite user data.

The managed pool implementation accepts only the segmented format. The
fixed-arena managed variant, its copy-based growth and the legacy-to-managed
migration implementation have been removed. The management CLI is
`argosfs managed`, with no version suffix.

Every production entry point now uses the same engine: raw/loop mkfs, root
mount/preflight, tree import/export, pool inspection, member lifecycle, basic
and policy maintenance, and host-directory volumes, whose members are sparse
files under `ROOT/.argosfs/host/`. A host directory written by the retired
format is refused rather than reinterpreted, and the few commands with no
segmented host implementation fail explicitly instead of falling back.

Later sections record historical development details; those are not
additional supported formats or migration requirements.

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
free-page counters from the mounted engine. No namespace scan or competing
device lease is required. The standalone `prometheus pool.json` command
holds the exclusive pool lease and is intended for offline observation.
Fenced state returns HTTP 503. Accepted clients are bounded and drained
when the mounted server is dropped. Legacy commit-phase histograms have not
yet been ported to the certified engine.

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

## Final-format snapshot architecture

The required on-disk ownership model is specified in
[Metadata: durable snapshots and shared data](metadata-snapshots.md).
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

## Managed pool envelope and command family

The managed pool uses a replicated immutable genesis catalog, authenticated
configuration epochs, majority metadata certificates and exclusive local
device leases. Every newly formatted pool uses segmented metadata; earlier
fixed-arena and legacy formats are rejected by this pool implementation.

Example using a fresh, pre-sized image:

```sh
argosfs managed mkfs --images new.img --data-shards 1 --parity-shards 0
argosfs managed audit --images new.img
argosfs managed mount --images new.img --write /mnt/new
```

The command family also supports snapshot, clone, rollback, delete-view,
metadata repair, scrub, evacuation, member replacement and key epochs.
No migration command or alternative metadata format selector is provided.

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
ARGOSFS_MANAGED_NAMESPACE_FILES=10000 cargo test --locked --test managed_pool managed_large_actual_namespace_cold_open_and_snapshot -- --ignored --nocapture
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
against a malicious disk writer. The separate experimental managed CLI is opt-in; default mkfs and existing volume paths remain unchanged.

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
- The experimental `frontend::managed_readonly` adapter owns a managed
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
noatime; creation time, physical compressed/parity attribution, full POSIX
conformance and concurrent metadata commits remain release gates. Local loop
and raw-device leases are not distributed fencing. Nonblocking online topology
reconfiguration and production activation remain open, and the format is not
frozen.

Ordered ACL evaluation is implemented in the daemon. On Linux the
`nfs4_acl` mount policy is required when an ordered grant must override
POSIX mode bits; the default native POSIX ACL negotiation enables kernel DAC.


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
variable-length keys, non-UTF8 name conversion, non-contiguous metadata
growth, plaintext conversion with an interrupted resume, ACL authorization
in both directions and bounded scans.

The synthetic 50,000-record, three-member fixture uses 24 read requests on
normal writable open and writes ten pages per member for a single
record edit. This measures the **standalone metadata engine**, not FUSE
mount, whole-volume startup, physical disk latency or Borg performance.

## Production status and remaining gates

Everything below reflects the state of this branch, not a plan.

Converted to the segmented engine:

- Block pools (loop and raw): mkfs, mount-root, preflight-root, recovery
  mount, health, fsck, scrub, rebalance, reshape, autopilot, snapshot,
  replay-journal, the namespace file tools, quotas, POSIX and NFSv4 ACLs,
  encryption provisioning and conversion, and the metrics endpoint.
- Host volumes: mkfs, tree import/export, put/get/cat/ls/stat, directory and
  node creation, symlink, rename, chmod, truncate, quotas, ACLs, snapshot,
  health and a real FUSE mount. The volume is a segmented pool whose members
  are sparse files under `ROOT/.argosfs/host/`.
- CapOS: scan, policy replay, policy fsck, preflight and a foreground root
  mount that hands an owner-only control socket to the new root, with health,
  audit and mutation refusal over that socket. Exercised by an integration
  test; a complete QEMU boot and power-loss qualification is still a release
  gate and has not been run here.

Mounted-FUSE properties worth stating because they differ from the retired
frontend, all measured on a real mount:

- The daemon evaluates POSIX DAC and named POSIX ACLs or ordered NFSv4 ACEs.
  Linux's native POSIX ACL capability also enables kernel permission checks.
  The explicit `nfs4_acl` mount policy uses only daemon authorization, disables
  native POSIX ACL xattr operations, and rejects kernel writeback. The
  cross-user real-FUSE regression passed on Linux, including an ordered
  read grant overriding mode 000 and an ordered read deny overriding 777.
  The default mode preserves native POSIX ACL tools.
- A fresh pool's namespace root belongs to the identity that ran `mkfs`.
  Ownership by uid 0 made an unprivileged mount unable to create anything.
- `statfs` serves cached figures and never takes the state lock, so it stays
  answerable during a synchronous certified commit: 0.5-2.6 ms under four
  concurrent writers, against roughly 1200 ms when it re-read the counters.
- Buffered and direct-I/O handles, explicit writeback selection, grouped
  asynchronous write/create replies, bounded execution queues and
  committed-capacity snapshots are implemented. The kernel chooses append
  offsets in writeback mode; only non-writeback writes resolve EOF in the
  daemon. Cache fills through write-only handles are allowed only in
  negotiated writeback mode. The queues drain before orphan recovery and
  lease release. The original compatibility assertions remain required.
- The original two-request-worker configuration is no longer clamped to
  four workers. The 500 ms latency and 240 s watchdog remain mandatory;
  qualification is pending. Backpressure can block request dispatch when
  a bounded queue fills. This is not a claim of lock-free commit publication.

The writable mount exports certified write/create transaction, grouped-request
and synchronization counters at `/commit-metrics` without waiting for the
filesystem transaction lock. These count actual certified-engine operations,
not the retired daemon dirty-extent cache. A two-request/two-commit-worker
real-FUSE regression passed 12 rounds with 3,041 statvfs samples and 1.66 ms
maximum latency; the 500 ms threshold was unchanged. Observing xattrs or
reading between certified writes does not trigger extra write transactions;
fsync executes one synchronization barrier. Mounted health includes the
configured, present, current and certified replica counts, fencing state,
stale members and first retained member failures. Recoverable ENOSPC retains
the previous certified generation, and a subsequent successful commit clears
the corresponding failure diagnostic.

Capacity classification (follow-up to #400): preparation failures are counted
against current root holders. When every current holder either prepares or
reports local page exhaustion and a quorum cannot stage, return ENOSPC, not
EROFS. The certified base remains unchanged; stale replicas remain separate
from physical data-member availability. The reclamation budget is checked
against staged allocations and the new authenticated free-page aggregate.
Deferred foreground publication shortens batches under allocator pressure,
using workset counts and bytes as an early-drain signal rather than a hard
capacity limit. If actual preparation returns ENOSPC, retain the earlier
accepted overlay and undo the unacknowledged triggering edit, including
materialized inode updates. A background ENOSPC retains the pending overlay
for retry/reclamation. Payload verification and ambiguous root/certificate
failures still fence. The focused heterogeneous-arena, deferred rejection,
and background capacity recovery regressions pass; full heterogeneous
capacity stress and performance qualification remain release gates. #401's
fixed mkfs arena override is unnecessary for the segmented format.

The certified member envelope and physical device discovery no longer call
the retired raw store. Host member addition, probing, removal and rebalance
now use the same certified topology and allocation protocols as raw/loop pools.
An addition publishes a durable pending discovery entry before initialization;
reopen discovers initialized pending members and the certified epoch decides
which are active. Removal evacuates first and retains detached images under
a retired name. The integration regression exercises external host images,
interrupted discovery-name publication and byte-exact recovery.

Member observations are authenticated lifecycle records keyed by logical
member and physical device UUID. SMART refresh and user health counters are
persisted; replacement never inherits the old device's evidence. Autopilot
uses real member health and respects the require-degraded condition.
Administrative mark-disk accepts online/degraded/draining risk annotations;
offline, failed and removed require explicit certified topology operations.
Member tier and weight overrides are authenticated observations. With no
explicit tier assignments the default remains full-width encoding. If a
requested tier has members, normal writes and tier migration select a subset
containing all preferred-tier members and at least one data shard in addition
to the configured parity count. Missing positions are chosen with weighted,
deterministic rendezvous scoring by inode. Weights affect selection only
when there is a choice of subset members. Missing tiers fall back to full
width. Explicit reshape, repair and evacuation can use wider layouts to
satisfy their topology requirements and preserve the object's tier label.
Capacity exhaustion does not silently reduce parity; the present selection
policy has not been qualified under sustained heterogeneous capacity pressure.
The local placement regression verifies migration, subsequent writes, a
one-member loss and snapshot recovery in a 2+1 pool.

The production FUSE SIGKILL test writes/fsyncs a temporary file, atomically
replaces a committed record, kills the mount during the next operation and
checks the recovered value against acknowledged and attempted generations.
It also verifies an earlier snapshot and runs audit and payload scrub.
The three-cycle local smoke passed; CI runs twelve cycles.

The public `Volume` handle now wraps the certified pool and shares its exclusive
lease and transaction lock. The standalone ztest harness uses only this handle;
its namespace, topology, mixed workload, crash supervisor, parity drill and
atomic crash sweeps no longer open the retired engine. CI uses two seed variants
instead of two formats. Local strict Clippy and all 22 ztest unit tests passed,
along with a 16-operation fault/topology model, process-kill/parity drill and one
mixed round. Mixed testing exposed a stale metadata replica after a transient
outage; certified repair now precedes further payload allocation and a dedicated
regression verifies both the unacknowledged-write rejection and recovery.
The CLI has no old-format selector or upgrade commands. The QEMU crash script
uses a real raw FUSE daemon SIGKILL instead of a retired journal hook; full VM
execution remains unverified. Atomic RENAME_EXCHANGE is implemented in the
certified namespace and FUSE, with quota, snapshot, inode identity and cycle
checks. Real mounted exchange/noreplace/overwrite tests passed; nine old
namespace tests have been transferred to `tests/volume.rs`.

The old FUSE implementation, private writeback/queue/cache modules, and
capacity snapshot cache have been removed. The mounted kernel writeback
regression verifies overlapping writes, sparse growth, truncation, fsync,
and reopening. Root preflight now uses the same certified pool policy as
production mounting. Standalone metrics use the certified Volume, including
authenticated member health, and mounted writeback/sync counters remain
independent of the namespace lock. The old journal-specific replay fixtures
are replaced by certified durability tests; readonly tests use the shared
Volume API and check that reconstructing a damaged shard does not mutate it.
All six fuzz binaries compile; four new certified-format targets passed
short local input regressions (not a long coverage-guided campaign).
The 4+4 physical replacement benchmark passed a three-file smoke.

Format scalability update: the new mandatory bootstrap feature expands the
catalog to 256 members and encodes epoch descriptors with the compressed
record codec. The fixed 128-segment count is gone; actual encoded size and
physical capacity still constrain the descriptor. A synthetic 256-member
epoch with 131 segments per member passes catalog/epoch round-trip and
corruption checks. The full unsigned member index is usable and exhaustion
is represented by a wider next-index sentinel. The namespace block size
is now persisted in the authenticated lifecycle and superblocks, selected
at format time, validated during reopen and used in namespace audit.
Real 4 KiB, 128 KiB and 1 MiB pool tests cover cross-block writes, holes,
truncate, topology addition, snapshots and reopen.

Physical member growth now uses a certified, staged allocator geometry
transition, stable header identities and high disjoint virtual banks.
An immutable fixed-location bootstrap mirror allows recovery after the
physical end has moved. Tests cover two successive grows, one-member
growth, compaction, snapshots, primary-header damage, and minority/majority
configuration publication. Actual 33-member data encoding and one-member
degraded reconstruction also pass. The prior 32-shard data-plane limit and
256-additional-interval count limit are removed.

The topology descriptor no longer has a fixed bootstrap payload ceiling.
Versioned canonical votes may reside in independently reserved physical
extents, authenticated by the fixed anchor and joint-quorum certificate.
The inactive parity can be enlarged via a staged allocator transition
without overwriting the preceding parity. Ordinary topology staging
plans external space automatically; metadata extension/reclaim can stage
a larger reservation before publishing their own geometry. Both parities
can also be pre-reserved explicitly. A retiring voter must have sufficient
reservation for the joint vote; use pre-reservation before very large
removals. Local tests round-trip a descriptor with 220,000 fragmented
segments, reopen and repair damaged external votes by quorum, and
increase reservations after compaction. The representation is still
materialized in memory and requires contiguous reserved extents; the
genesis catalog retains the current GF(256) full-width member limit.

Remaining gates, stated plainly:

1. The retired public `ArgosFs`, `volume`, `journal`, `store`, image
   conversion and materialized metadata implementations have been removed.
   All production paths use the certified engine. The numeric tree codec is
   compiled only for algorithm tests. Relevant legacy behavior regressions
   have been transferred in part; historical performance/behavior coverage
   has not yet been established as equivalent. Old journal/writeback
   instrumentation is not a substitute for certified-engine I/O, cache and
   commit-phase performance telemetry.
2. A full NFSv4 VFS/protocol qualification remains open. Linux native POSIX
   ACL and authoritative ordered ACL negotiation are distinct mount policies.
3. Certified stateful operations remain serialized; nonblocking statfs and
   commit metrics do not imply lock-free commits or nonblocking topology.
   Tier placement has a defined parity-preserving subset policy; sustained
   capacity pressure and maintenance/placement interaction remain to qualify.
4. Million-inode, 333k-entry raw-loop, sustained fault injection, physical
   power loss and complete QEMU boot qualification remain release gates.
   Neither the three-file repair smoke nor bounded local fuzz executions
   satisfy the full benchmark or coverage-guided campaign gates.

## Mandatory mounted large-namespace regression ([#390](https://github.com/fwerkor/ArgosFS/issues/390))

This is a release gate for PR #383, independent of the standalone million-inode
engine workload and of obsolete-format import/upgrade issues. On `fff2df4`,
a freshly created 4+4 pool grown from eight to nine 31.3 GB members completed
an 18,206-entry control but returned `EROFS` through FUSE after 84,187 copied
entries (84,291 inodes, 9.2 GB copied) of a roughly 333k-entry backup.
The mount still reported `rw`, offline inspection listed no errors, and the
verifier reported 157,328 unverified shards on stopping. The root cause is
unconfirmed; verifier shutdown alone is not evidence of write fencing.

The dedicated real-FUSE regression is implemented in
`scripts/qualification/large_mounted_namespace.py` and registered in the existing Rust CI mounted-FUSE suite (2,048-entry smoke
by default; full workload via the `full_mounted_namespace` dispatch input)
and weekly high-intensity chaos CI (full 333k entries). The nine-member small-loop-image regression originally
exposed two independent defects: the reclamation reserve was derived from
virtual arena size rather than backed pages, and no-op reclaim misclassified
already allocated data ranges as unclaimed metadata. Both are fixed. The
four-entry regression completed rsync/checksum comparison, two compaction
and reclaim cycles, incremental rsync, mounted and offline audits, payload
scrub and reopen verification. All 15 segmented-pool unit regressions pass;
the new test also covers automatic extension headroom excluding reclamation
reserve. Full-size raw-loop, interruption and physical-device qualification
remain open.

Acceptance checklist (all outstanding until demonstrated on the final engine):

- [ ] Reproduce the workload through the actual writable production FUSE mount
  on a freshly formatted 4+4 pool, adding the ninth member through the real
  topology API. Use raw devices or loop-backed block devices in CI; retain a
  physical SD-card/slow-device qualification separately. Run the 18k control
  and then a deterministic mixed tree of at least 333,000 entries on the same
  pool, with nested directories, varied file sizes, symlinks, hardlinks and
  attribute changes. Include enough payload to pass 9.2 GB and cross the old
  failure threshold; reserve sufficient device capacity for completion.
- [ ] Require a successful rsync exit, correct namespace, contents, links and
  supported attributes, continued create/write/rename/unlink after the copy,
  and an incremental rsync. Exercise dynamic metadata growth with a small
  initial reservation and repeated reclamation/compaction without disrupting
  mounted writes. No unexpected `EROFS`, silent fence or fixed-arena ceiling.
- [ ] Measure peak RSS, live/backed/free metadata pages, segment growth,
  transaction failures and verification backlog. Exercise slow verification
  and sustained writes; backlog must be bounded or apply explicit backpressure,
  and required verification must complete or be durably resumable. Investigate
  whether the historical verifier warning was a cause or a shutdown symptom;
  if that path is removed, qualify its replacement integrity guarantees.
- [ ] Explicitly test genuine data/metadata exhaustion, I/O faults and quorum
  loss. Report the actual failure class and first causal error via mounted
  health/metrics and logs; report `ENOSPC` for recoverable exhaustion and
  distinguish justified fencing from an apparently healthy writable mount.
  Do not weaken integrity checks or bypass a necessary fence to pass this gate.
- [ ] Unmount, reopen, verify journal/certified roots and allocator ownership,
  run full payload verification and compare the resulting tree to the source.
  Exercise interruption during growth, writes and verification and confirm
  safe recovery, with no loss of acknowledged durable data. Document recovery
  guidance that does not require erasing a recoverable pool.
- [ ] Run the full real-FUSE GitHub Actions regression in the existing Rust CI
  manual full mode or weekly chaos workflow, with deterministic fixture generation, explicit assertions,
  recorded resource use and diagnostic artifacts on failure. A skipped FUSE
  test, direct engine benchmark or success on the 18k control alone does not
  satisfy this gate. Report actual SD-card coverage separately from CI.

Keep #390 open until the relevant regression and recovery evidence are
available. No old-format migration or compatibility work is required.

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

## Certified production hot paths

The mounted namespace has bounded, generation-keyed decoded inode, positive
and negative name, and aligned directory-page caches. A certified logical
root change invalidates all three; fenced writers cannot serve cached records.
Directory pages prime name lookup for subsequent stat/open. Lookups hold a
shared namespace guard while recording lookup references. Native POSIX
attributes receive a five-second kernel TTL, while ordered ACL authorization
remains uncached. Writable name entries retain zero kernel TTL because parent
ordered ACLs may change at runtime; read-only POSIX views can cache entries.

The default POSIX mount automatically negotiates kernel writeback where
available. Direct I/O, explicit no_kernel_writeback, synchronous root mounts
and ordered-ACL mounts retain their non-writeback paths; explicit
kernel_writeback still requires kernel support. Ordinary kernel writeback
may stage dirty pages until writeback/fsync. A completed daemon write still
requires certified publication. Read-only reopen retains coherent kernel
page-cache data. FLUSH confirms committed replicas without repeating the
whole-device barrier; explicit fsync still performs it. A verified certificate
for an intact paired current root is reused rather than rewritten.

Groups accept up to sixteen independent writes or a contiguous run on the
same handle (four MiB aggregate); write-through append resolves each EOF
separately. A combined pre-publication semantic failure retries individual
requests; a failed/ambiguous durability operation never does. Independent
creates group up to 32 requests. Whole-block writes borrow the input directly,
new partial blocks avoid unnecessary old-data reads, and healthy foreground
reads authenticate only data shards; parity is read for recovery and all
shards remain checked by scrub/repair. The decoded logical digest and
AEAD checks are preserved.

The logical COW pages and physical allocator COW pages now share a single
body flush and remain independently readback-verified before root publication.
The root and certificate barriers remain separate: an ordinary single-member
metadata transaction has three flushes, not four. Empty body phases avoid an
empty flush. The member phases run inline for one participant and in parallel
for multiple participants. Maintenance stages eligible namespace/block node
and physical placement reclamation in one edit. It only rotates an otherwise
uncollectable retained root, and never releases placements while a configured
member still retains an older physical root. Fault-injection and reopen/audit
regressions exercise the three barriers and combined GC.

PR performance reports also measure the pull request base on the same runner
and filesystem using the same benchmark harness and Release build mode. The
artifact contains base/candidate raw samples and median ratios; they remain
diagnostic until an explicit performance qualification threshold is adopted.

### Batch COW path planning

The record catalog applies sorted per-domain updates in a single traversal
of the affected tree paths, rather than hashing and encoding each ancestor
once for every key. Staged physical nodes are reused in decoded form while
checking the exact pointer identity. Changes retain deterministic ordering,
verify each persisted page, and preserve untouched subtrees and recovery
roots. Regular creates share the existing namespace batch-edit path. A
compound write stages its object placements first, then replaces all block
mappings and inode records in bounded batches; intermediate block roots
never enter the retirement ledger, and transient references are released
immediately. Free-space overlay seeks use ordered range lookups. The on-disk
record and page encodings are unchanged.

Local phase profiling on a tmpfs-backed loop image showed that COW planning
and logical staging, not the actual durability barrier, dominated small-file
latency. The performance qualification therefore checks both planning
amplification and end-to-end throughput, without changing fsync semantics.

The final object-graph schema separates immutable namespace/block node bodies
from their authenticated incoming-edge ledgers. Each ledger binds the full
node descriptor and the count. Updating a shared reference no longer decodes,
compresses, and stages the node body; the last release still validates that
body before traversing its outgoing edges. Exhaustive audit checks that the
body and ledger sets match, every descriptor is correct, and every count is
exact. The object-graph lifecycle key identifies the revised record schema;
intermediate development images must be reformatted, not silently migrated.

## Writable FUSE metadata durability

Automatic mounts defer certified metadata publication when the kernel offers
`FUSE_HAS_SYNCFS`. The bounded pending overlay is visible to the mount, but
the certified on-disk root changes only on successful publication. Periodic
publication occurs every 500 ms, with pressure thresholds of 32 edits, 2 MiB
and 8192 keys. File/directory fsync, synchronous writes, control operations
requiring a durable view and clean unmount drain the overlay. A publication
failure fences the writer; uncommitted changes may be lost on a crash.

On kernels that do not forward filesystem-wide sync requests, automatic
mounts certify synchronously to preserve syncfs semantics. Explicit `-o async`
opts into deferred publication on those kernels; use file/directory fsync
or clean unmount for durability, because sync/syncfs alone cannot drain the
userspace overlay. Strict durability selected at mkfs or via sync/dirsync
mount options overrides asynchronous metadata submission. Offline managed
operations remain synchronous. See `metadata-performance-plan.md` for
qualification and performance progress.

### Compact logical record encoding

The final development schema uses version-2 record envelopes. Hot namespace,
block graph, object, reference and free-space records use canonical positional
Postcard binary encoding; stripe descriptors explicitly encode option and enum
tags rather than relying on the public JSON schema. Cold management records
retain bounded JSON encoding with optional compression. Logical node digest
domains authenticate the canonical binary representation. This changes the
unreleased development wire format, not the authenticated COW architecture;
existing development images must be freshly formatted.

### Deferred data barrier

Asynchronous foreground edits write their payloads before accepting the pending
metadata overlay, but defer the device flush and byte-exact readback into the
same bounded publication group. The expected bytes remain resident until
verification, with a 16 MiB pressure threshold plus at most one bounded edit.
Every affected device is flushed and every expected shard checked before the
new certified metadata root can be published. A failed data barrier fences
the writer and leaves the preceding certified generation authoritative. Strict
and maintenance operations retain immediate data verification.
