# CapOS ArgosFS Root Filesystem

CapOS uses ArgosFS as the runtime `/` filesystem. `/boot` or the EFI System
Partition may remain a normal bootloader-readable filesystem; `/usr`, `/etc`,
`/var`, `/home`, `/srv`, `/opt`, and the rest of runtime `/` are imported into
an ArgosFS pool.

## Build Flow

The CapOS package definition references:

```text
https://github.com/fwerkor/argosfs
```

It does not use a local `../argosfs` path. CapOS adds `TARGET_ROOTFS_ARGOSFS`
and makes it the default rootfs image type, selecting `argosfs`, `kmod-fuse`,
`libfuse3`, and `fuse3-utils`.
The package source URL is the GitHub repository, not a local relative checkout.

The image builder creates a loop-backed segmented pool and imports the
prepared CapOS root tree:

```bash
argosfs mkfs --backend loop --images disk0.img --k 1 --m 0
argosfs import-tree --backend loop --images disk0.img ROOT /
```

Metadata commits are certified synchronously: a transaction is durable only
after the quorum root and certificate are confirmed. There is no deferred
commit window to configure and no in-memory batch whose size an operator has
to tune. Writable FUSE mounts still group independent payload writes (at most
eight inodes, 4 MiB, 500 microseconds of gathering) and independent creates
(up to eight requests) into one certified transaction, so a bulk import is
fast without weakening durability.

The resulting rootfs still goes through the normal preflight/fsck boundary
before it is mounted.

The single-device image can evolve into a redundant layout as devices are
added. Membership changes use the joint-quorum protocol; data is evacuated
from an outgoing member before it is removed:

```bash
# Add a blank device as parity.
argosfs managed reconfigure --images disk0.img,disk1.img \
  --add disk1.img --data-shards 1 --parity-shards 1
# Move every object off disk-0000, then retire it.
argosfs drain-device --images disk0.img,disk1.img --device disk-0000
argosfs managed reconfigure --images disk0.img,disk1.img \
  --remove disk-0000 --data-shards 1 --parity-shards 0
```

All current members and added devices must be present and exclusively leased
for a configuration change, and a removed member must be fully evacuated first.
The segmented engine has no `reshape` command; a joint-quorum epoch replaces
the old in-place arena pair.

## initramfs Flow

`integrations/capos/initramfs/argosfs-root.sh`:

1. mounts `/proc`, `/sys`, `/dev`, and `/run`;
2. loads `fuse`;
3. parses `argosfs.pool`, `argosfs.devices`, `argosfs.images`,
   `argosfs.mode`, `argosfs.root`, `argosfs.debug`, `argosfs.replay`, and
   `argosfs.fsck`;
4. runs `argosfs scan`;
5. validates the requested `argosfs.pool` name or UUID on replay/fsck/preflight
   and mount commands;
6. replays the journal according to policy (`auto` only when `scan` reports an unclean pool);
7. runs pre-mount fsck according to policy (`auto` only for an unclean pool, `force` always repairs);
8. runs `preflight-root`;
9. mounts ArgosFS at `/sysroot`;
10. verifies an init exists;
11. calls `switch_root` or drops to emergency shell on failure.

CI can validate the logic without privileges:

```bash
scripts/tests/host/initramfs_dry_run.sh
```

## Kernel Command Line

Example:

```text
argosfs.images=/boot/disk0.img argosfs.mode=rw argosfs.root=/sysroot argosfs.replay=auto argosfs.fsck=auto
```

On a clean pool, the default `auto` policies skip journal replay and full fsck and rely on `preflight-root` before mounting. If `scan` reports the pool unclean, `auto` runs replay and fsck before preflight. Use `argosfs.replay=force` or `argosfs.fsck=force` for explicit maintenance/recovery boots.

For real block devices use `argosfs.devices=/dev/disk/by-id/...`.

## Recovery and Watchdog Assets

The repository provides CapOS-targeted systemd assets under
`integrations/capos/systemd/`. They prefer the shared
`/etc/argosfs/root-pool.json` selector and retain `ARGOSFS_BACKEND` plus
`ARGOSFS_DEVICES` as a compatibility fallback:

- `argosfs-root.service` verifies the opened root pool after switch-root.
- `argosfs-health.service` runs a readonly fsck health check.
- `argosfs-watchdog.service` periodically reruns readonly root preflight.
- `argosfs-recovery.target` isolates into emergency recovery mode.

The CapOS root mount explicitly enables `suid` semantics because FUSE mounts are
`nosuid` by default. This is required for normal system-root behavior, including
Linux `security.capability` file capabilities such as those used by snap-confine.
ArgosFS permits runtime writes only to that security xattr; other protected
`security.*` and `trusted.*` xattrs remain blocked by the filesystem policy.

Rootfs mode is conservative: plain `rw` is rejected when devices are missing;
use `degraded-ro` for readonly degraded boot or explicit `degraded-rw` when
operators accept the risk. `recovery` maps to a readonly mount. `preflight-root`
prints a machine-readable report before returning failure, including stable
issue codes and a recommended fallback mode for initramfs logs and watchdog
alerts.
