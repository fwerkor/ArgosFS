# Raw and loop block backend

ArgosFS uses the same certified segmented engine for raw devices, loop
images and host-directory volumes. Raw pools store data directly on
devices; loop pools provide the same semantics over image files. Host
pools use sparse member files under `ROOT/.argosfs/host/`. No underlying
filesystem is created inside the raw/loop member.

## Format and capacity

Member identity, required features, block size and topology are bound
to the certified configuration. Metadata uses independently allocated
authenticated COW pages in segmented storage; the allocator accounts
for metadata, retained recovery roots and payload extents. Segment
growth and reclamation are certified transactions, not changes to a
fixed checkpoint region. Unknown or obsolete formats are rejected.
Initial metadata backing on members of at least 128 MiB is capacity / 64,
bounded to 8 MiB–1 GiB, with additional space for the full-address allocation
map when needed. This leaves small members room for a disjoint staging bank;
metadata can grow later through certified segments.
Formatting must never implicitly overwrite a recognized or nonempty
device. Raw format version 2 uses BLAKE3 and cannot open SHA-256 version 1
pools. Back up files using the old software and restore into a newly formatted
pool if data from the old format must be retained.

The logical block size is selected at format time (default 64 KiB).
Physical member growth is supported through the certified topology
operation; shrinking a member is refused. Adding or removing members
uses joint quorum publication. See [architecture](architecture.md)
and [metadata engine](metadata-engine.md) for the geometry, ownership
and recovery invariants.

## Operation

See [CLI](cli.md) for pool selectors, [root filesystem](rootfs.md) for
format, import, mount and recovery examples, and [CapOS](capos-rootfs.md)
for boot integration. Use the managed commands or the owner-only
mounted control socket for topology, capacity and maintenance
operations. Never open a second writer on a mounted pool.

Writable mounts defer certification by default; durability boundaries,
strict mode and the negotiated-sync caveat are described in
[metadata engine](metadata-engine.md).
A successful durability barrier covers both payloads and the
certified metadata generation. Recoverable ENOSPC and an ambiguous
publication failure are distinct; the latter fences further writes.
