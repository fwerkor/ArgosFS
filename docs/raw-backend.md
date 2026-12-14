# Raw and loop block backend

ArgosFS uses the same certified BlockTree engine for raw devices, loop
images and host-directory volumes. Raw pools store data directly on
devices; loop pools provide the same semantics over image files. Host
pools use sparse member files under `ROOT/.argosfs/host/`. No underlying
filesystem is created inside the raw/loop member.

## Format and capacity

Member identity, required features, block size and topology are bound
to the certified configuration. Data and bulk metadata share the same
per-member physical DataRegion and extent allocator. Each authenticated
copy-on-write tree block carries a self-describing BlockPtr with its
shard layout and checksums. A fixed 256 KiB root ring per member stores
replicated root and quorum certificate records. Retired extents return
to the shared allocator after the recovery-root barrier; metadata grows
as needed without reserved banks or a separate extension operation.
Formatting must never implicitly overwrite a recognized or nonempty
device. Obsolete formats are rejected; back up files using the software
that created the pool before reformatting.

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
