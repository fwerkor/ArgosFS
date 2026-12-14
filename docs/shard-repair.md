# Physical shard repair

BlockTree verifies data and metadata shard digests and reconstructs damaged or missing shards using the layout recorded in each BlockPtr. Scrub traverses live and snapshot trees; retired extents are reclaimed only after recovery barriers.

## Fast recovery of a known failed member

BlockTree pools require every configured member for a repair
scrub. Both `scrub` and `fsck --repair` reject missing members before
starting a sweep. A metadata-only `fsck` remains available with a surviving
metadata quorum; it is not a payload rebuild.

For a failed member, identify its logical disk ID with `inspect-pool`,
unmount the pool, and use the supported replacement command with all
surviving devices and a blank replacement of the same aligned capacity:

```sh
argosfs managed replace-missing --devices /dev/<survivor1>,/dev/<survivor2>,... \
  --degraded --offline-confirmed --disk disk-0003 \
  --replacement /dev/<blank-replacement> --json
```

Replace the placeholders with the actual device paths. For multiple missing
members use `managed replace-members`, supplying every missing slot and
its replacement. The old metadata configuration must retain a majority
and each referenced object must be reconstructable.

A card that is still readable can be replaced in place without an
add/evacuate/remove reshape:

```sh
argosfs managed replace-device --devices /dev/<member0>,/dev/<member1>,... \
  --offline-confirmed --old disk-0003 \
  --replacement /dev/<blank-replacement> --json
```

The replacement must have the same usable geometry. `k`, `m`, the logical
disk ID and logical object graph stay unchanged; only that
slot's data and metadata shards are rebuilt before one joint epoch is
published.

The old targeted `scrub --member` procedure is no longer supported,
including on host-backed pools. See
[Missing-member replacement](metadata-engine.md#missing-member-replacement)
for the current rebuild protocol and failure handling.

After replacement, run a full-member scrub, metadata verification and
application-level verification. A replacement is not a substitute for a
full integrity sweep.
