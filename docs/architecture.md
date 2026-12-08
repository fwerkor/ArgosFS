# ArgosFS architecture

ArgosFS uses one production disk-resident certified metadata engine on host,
loop-image and raw-block pools. The retired materialized metadata and journal
formats are not supported. Formatting requires fresh devices; an incompatible
or nonempty device is not permission to erase it.

## Layers and source layout

- `src/volume_api.rs`: public `Volume` handle and shared pool lease.
- `src/storage/raw/managed_pool.rs`: physical member identity, topology,
  health observations and pool operations.
- `src/storage/raw/paged_metadata/`: authenticated copy-on-write tree,
  namespace and object ownership, segmented allocator, certification,
  snapshots, recovery and maintenance.
- `src/storage/backend.rs`: storage backend and physical device I/O.
- `src/data/`: payload compression, authenticated encryption and erasure
  coding, plus reusable I/O utilities.
- `src/frontend/`: FUSE, metrics and root filesystem integration.
- `src/security/`: ACL and permission semantics.
- `src/control/` and `src/cli/`: Autopilot and administration.

## Metadata and publication

Namespace and file mapping lookups traverse authenticated disk-resident
trees; the entire inode set is not loaded when opening a pool. A transaction
allocates and writes new pages and publishes a certified generation only
after the required durability barriers. Recovery verifies replica evidence
and the authenticated root before admitting subsequent mutations. Ambiguous
publication fences writes rather than treating the previous root as proof
that publication failed.

Metadata grows through certified, append-only segment configuration.
Reclamation must respect reachable historical roots, ownership records and
publication state. Snapshots share immutable mappings and payload objects;
logical object ownership and physical placement are separate, so relocating
a live object cannot rewrite the identity of a historical snapshot.

## Format capacity and logical blocks

The bootstrap catalog supports up to 256 members, matching the current
full-width GF(256) erasure-code limit. Small topology descriptors fit in
the bootstrap slot. Larger descriptors are stored in physically reserved
payload extents; a fixed-location, identity-bound anchor authenticates
the complete external vote. The two epoch parities have independent
reservations, and the certificate binds the canonical payload rather
than its physical location. Staging accounts for the new reservation
before publication, retaining the preceding parity. The allocator can
automatically enlarge the descriptor reservation, or administrators can
pre-reserve both parities using `managed reserve-configuration --bytes`
or its mounted control-socket equivalent. This removes the fixed 1 MiB
payload ceiling, but still requires sufficient contiguous free storage
and memory to decode the configuration. Large removals may need
pre-reservation on the retiring voters before changing membership.
Disk numbering uses the full unsigned 32-bit member index range with a
64-bit next-index sentinel, rather than the previous 10,000-index ceiling.
The mandatory bootstrap feature flags distinguish the revised wire layout.

The namespace block size is selected at format time (default 64 KiB,
powers of two from 4 KiB to 1 MiB). The authenticated lifecycle record and
member headers agree on this value. Range operations, sparse mappings,
audits and topology changes use the persisted value. Existing pools cannot
change block size by mounting with a different argument.

Physical members can grow while leased via `managed grow-members` or
the mounted control socket's `grow-members`. The immutable genesis
headers and a fixed-location mirror are independent of the new device end.
A joint-quorum configuration transfers the graph to a disjoint, larger
virtual metadata bank, admitting only the newly available physical
suffix; the prior bank and the original tail header remain reserved.
Shrinking a certified member is rejected. Growth needs complete membership
and sufficient free staging capacity.

## Payload and topology

File blocks map to checksummed objects. The recorded layout identifies the
data and parity geometry for each object. Compression and optional
authenticated encryption precede Reed–Solomon encoding. Reads verify and
reconstruct the object using the layout recorded with its current placement.
Reencoding, repair, key rotation and evacuation operate on object IDs rather
than walking every pathname that references an object.

Host volumes use member images under `ROOT/.argosfs/host/`; loop and raw
pools address the same member envelope on images or block devices. All three
use the same certified tree, object encoding and topology protocol. Adding a
member, removing one after evacuation, and changing `k`/`m` are certified
configuration operations. Replacing one card with a same-geometry blank
device is a slot-preserving operation: `k`, `m`, the logical disk ID, the
metadata arenas and the object graph stay unchanged, and only the replacement
member's own data and metadata replica are rebuilt.

Pools formatted with `--ec-metadata` make bulk metadata one logical tree
stored as erasure-coded blocks across the same `k+m` members as data. The
4 KiB logical pages and authenticated root remain unchanged; physical blocks
use the data block size, the same Reed-Solomon codec, and alternating shard
banks for crash safety. The root/epoch vote and certificate records remain
replicated on every member, so configuration quorum and recovery do not depend
on reconstructing the bulk metadata tree.

Per-member tier and weight preferences are authenticated observations.
With explicit tiers, ordinary writes and tier migration may select narrower
member subsets while retaining configured parity. Weight breaks ties where
subset members must be selected. Explicit maintenance layouts can widen
placement without changing the recorded object tier. Heterogeneous capacity
pressure and sustained maintenance interaction remain qualification targets.

## Mount, security and administration

The native Linux FUSE endpoint lives in `src/frontend/fuse/`. It reads
kernel messages from `/dev/fuse`, validates native-endian ABI fields and
writes atomic replies with `writev`. It supports Linux ABI 7.23 through 7.42
and negotiates only implemented capabilities. The daemon has no dependency
on fuser or libfuse. Root mounts use the kernel mount syscall; unprivileged
mounts use the system fusermount helper only to acquire the device descriptor.
Kernel locking falls back to local VFS locks rather than advertising remote
locking. Bounded directory buffers, batch forget, extended INIT, kernel
writeback, READDIRPLUS and negotiated SYNCFS are implemented. Writable mounts
defer metadata publication by default, with `fsync`, snapshot, control and
clean-unmount barriers as the durability boundaries; `-o sync`/`-o dirsync`
and `--strict-durability` pools certify every request synchronously instead.
The negotiated SYNCFS capability is reported in telemetry rather than used to
decide the policy, because kernels offer it only to servers holding
`CAP_SYS_ADMIN` in the initial user namespace and a silent downgrade to
per-request certification costs an authenticated transaction per request.

The optional FUSE-over-io_uring endpoint uses the same filesystem callbacks
and reply guard as the classic transport. It registers bounded per-CPU
request slots and combines reply submission with fetching the next request.
The classic device channel remains available for lifecycle and notification
messages. Enable it for qualification with `ARGOSFS_FUSE_URING=required`;
`ARGOSFS_FUSE_URING=1` permits pre-negotiation fallback on unsupported
kernels. Real Linux 7.0 KVM qualification establishes functional operation. The
classic transport remains the default: ring mode improves small creates
but reduces direct-read throughput in the measured workload. See the
performance plan for results and the outstanding crash-test observation. The initial ring implementation uses ordinary
payload buffers, not kernel-to-userspace zero-copy.


FUSE uses the shared leased volume. The writable path supports bounded
request queues and grouped publication; committed capacity and commit
counters are exposed without waiting for namespace mutations. Stateful
transactions are still serialized. POSIX ACL and authoritative ordered ACL
mount policies are distinct. Full NFSv4 protocol qualification remains open.

CapOS preflight and root monitoring use the certified engine. Root handoff
keeps an owner-only control socket for health, information and audit
requests. Standalone administration and mounted metrics report certified
state, including physical member identity and failure diagnostics.

## Qualification

See [Certified metadata engine](metadata-engine.md) for
implementation details and remaining release gates.
Production qualification includes real mounted namespace workloads,
snapshot recovery, replica faults, degraded topology, kernel writeback,
ACLs and CapOS boot. Small local regressions do not establish the results of
the million-inode, issue 390, long randomized or full QEMU workloads.
