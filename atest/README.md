# atest

`atest` is the randomized crash and fault-injection stress harness for
ArgosFS, originally inspired by OpenZFS's `ztest`. It runs a concurrent namespace/data workload,
kills the workload process with `SIGKILL` at random points, recovers the pool, verifies every
durably committed file against a host-side oracle, and repairs/verifies parity.

It is intentionally a separate, workspace-excluded package. Nothing outside the
small `#[doc(hidden)]` backend-open hook in ArgosFS needs to know it exists, so
the harness can move to its own repository or distribution package later.

All test pools use the production certified metadata engine. Select the
metadata format independently of the workload profile with
`--metadata-format replicated|ec` on `run`, `model`, `mixed`, or `sweep`.
The default remains replicated. The same operations, oracle, fault injector
and assertions run against either format; model traces record the format and
replay/minimization preserve it (older traces default to replicated).
Reopening always discovers the format from the actual pool.

For example:

```sh
cargo run --release -- model --metadata-format ec --work-dir /tmp/ec-model --seed 356 --topology
cargo run --release -- sweep --metadata-format ec --work-dir /tmp/ec-sweep --operations rename
cargo run --release -- run --metadata-format ec --seed 356 --cycles 3
```

EC currently supports offline rather than mounted replacement; the common
topology test uses the corresponding production API while keeping the same
post-replacement oracle. Replicated pools still exercise mounted replacement.
Full EC feature-profile and mixed-outage campaigns can expose unsupported
capabilities or recovery failures; they are not silently skipped or relaxed.
CI continues to exercise the default format; other formats can use the same
commands independently during development.

## What it injects

The fault backend wraps the normal loop/raw backend:

| fault | behaviour |
|---|---|
| read EIO | returns `EIO` without reading |
| transient read flip | flips bits in the returned buffer only |
| durable bit rot | flips bits and writes the damaged bytes back to the image |
| write EIO | returns `EIO` without writing |
| write EIO after write | writes, then returns `EIO` (indeterminate commit) |
| write bit rot | writes silently corrupted bytes |
| torn write | persists only a sector-aligned prefix |
| lost write | silently discards the write |
| dropped flush | commits the volatile writes but skips the real barrier |
| volatile window | holds writes in a userspace write-back window; `SIGKILL` loses them |
| process kill | supervisor sends `SIGKILL` to the workload child |

Fault streams derive from `--seed` and cycle number; concurrent operation ordering may vary between runs. Injection is disabled while
the pool is opened and only armed after mount, so recovery itself is clean; the
crash is what exercises recovery. Metadata block shards are classified by I/O
role through the backend's metadata-shard entry points, not by physical offset,
because dynamically grown metadata can share the payload address range. By
default, durable read/write bit rot is restricted to payload shards; use
`--bit-rot-metadata` to include metadata. Metadata/journal write faults run at
a lower rate so one injected metadata error does not immediately fence the
whole pool.

## What it verifies

- every crash reopens the pool and runs `scrub()`;
- damage to durable oracle files is a hard failure by default; exploratory
  runs with `--allow-expected-loss` may retire candidate over-budget losses;
- damage within the parity budget (`m` or fewer shards) must be repaired; an
  unrecoverable stripe in that case is a hard failure;
- every remaining file in the host-side oracle must exist and match its BLAKE3
  digest;
- after the random cycles, a deterministic parity drill damages exactly the
  parity budget of a committed stripe, choosing one data slot and the remaining
  parity slots, and requires persisted repair without losing oracle data.

### Expected loss

Strict oracle verification is the default. Pass `--allow-expected-loss` only
for exploratory fault-model runs, not durability acceptance. A fault log
records I/O locations, not the lifetime of an extent or proof that a later
write did not repair it, so attribution is heuristic.

A pool with `m` parity shards cannot reconstruct `m + 1` damaged shards in one
stripe. atest matches scrub's unrecoverable `(inode, stripe)` results against
the cycle fault log and counts distinct shards hit by destructive faults
(`durable_bit_rot`, `write_bit_rot`, `torn_write`, `lost_write`). If more than
`m` were hit, the path is retired from the pool and from the oracle and listed
in the run summary's `expected_loss` array. Transient read faults and
indeterminate EIO-after-write events are not counted, so a recovery failure
within the parity budget still aborts the run.

The oracle is an epoch manifest stored **outside** the pool. An epoch is
published only after `Volume::sync()` succeeds. A crash during the next epoch
therefore leaves the previous oracle intact, and extra uncommitted files are
allowed. Oracle publication happens before old-epoch deletion, so a crash in
the cleanup window can leave extra files but never a missing committed file.

## Run

```sh
cd atest
cargo run --release -- run \
  --cycles 20 \
  --kill-after-ms-min 500 \
  --kill-after-ms-max 5000 \
  --min-faults 50
```

Fast smoke run:

```sh
cargo run --release -- run --cycles 2 --min-faults 1 --no-parity-drill
```

For a time-based stress campaign, add `--duration-secs 1800`. The same pool
continues through crash/recovery cycles until both the elapsed time and the
minimum `--cycles` count are reached. The current cycle and the final parity
drill must complete successfully; hitting a deadline never counts as a pass.
Use `--profile` to select compression, caching, encryption and the default
stripe layout. Override the default layout independently with
`--geometry compact|wide` on `run`, `model` and `mixed`.
High-intensity chaos CI assigns independent 30-minute campaigns to each seed/profile for
model and crash workloads, and to the mixed workload. Model and mixed
campaigns complete whole iterations with fresh replayable seeds; crash
campaigns retain the same pool throughout. Deterministic boundary sweeps
remain separately exhaustive rather than time-limited.

A typical nightly job can use a fixed seed for replay, or omit it to generate
one. The seed and artifact directory are printed at startup, and the JSON summary prints fault counts. An explicit `--work-dir` must not already exist. Artifacts (images,
per-cycle worker and fault event logs, oracle) are retained on failure and when
`--keep-work-dir` is set.

Useful fault-rate options are percentages: `--read-error-pct`,
`--read-flip-pct`, `--bit-rot-pct`, `--write-error-pct`,
`--write-eio-after-pct`, `--write-bit-rot-pct`, `--torn-write-pct`,
`--lost-write-pct`, `--drop-flush-pct`. `--bit-rot-metadata` extends durable bit
rot to metadata/journal regions; by default only explicitly tagged payload
shard I/O receives durable bit rot, even when dynamically grown metadata
segments share the physical data address range. Transient errors still apply
to all I/O; `--discard-pending-on-drop-flush` makes a
dropped flush also discard volatile writes, modelling a cache that lies about
what it persisted.

The default standalone crash layout is a 3+2 pool on five 64 MiB loop
images. `--devices`, `--k`, `--m`, `--image-size`, and `--chunk-size`
are configurable.

### Heterogeneous geometry

Weekly campaigns reuse their two existing seed variants to exercise:

| Geometry | Starting data + parity | Per-member logical size |
|---|---|---|
| `compact` | 2+1, 3+1, 3+2, 4+2 | 512 MiB–2 GiB |
| `wide` | 5+2, 6+2, 7+3, 8+3, 9+3 | 1–4 GiB |

Each seed selects a layout and independently selects member capacities,
with at least two distinct sizes. The images are sparse, so logical
capacity is not reserved on the runner. Real writes still consume disk
space. Geometry is independent of the fault and feature profile;
explicit manual run geometry and `--geometry` are mutually exclusive.
Model traces store the exact initial layout and capacities so replay and
minimization do not regenerate them; old traces retain their previous
uniform geometry. Crash summaries and failure artifacts include geometry,
and mixed campaigns retain a geometry manifest even after deleting
successful pool images. The seed also determines the added/replacement
member's larger capacity and which member grows during topology rounds.
Small capacity fixtures remain in place; heterogeneous mixed rounds
exercise a 32 MiB + 128 MiB mirror reaching local ENOSPC while another
member still has free space, then verify reuse and remount durability.

For example:

```sh
cargo run --release -- run --seed 357 --geometry wide --profile zstd-deferred
cargo run --release -- model --seed 356 --geometry compact --topology --work-dir /tmp/hetero-model
cargo run --release -- model --replay /tmp/hetero-model/trace.json --work-dir /tmp/hetero-replay
cargo run --release -- mixed --seed 357 --geometry wide --rounds 2 --work-dir /tmp/hetero-mixed
```

## Why the core hook exists

`StorageBackend` is already the natural seam for disk faults, but
`Volume::open` opens the certified pool. The harness uses
`Volume::open_with_backend`, a `#[doc(hidden)]` test seam that decorates leased
physical I/O before recovery. Normal callers use `Volume::open`.

## Limits

- The workload uses the Rust volume API rather than a mounted FUSE session. It
  exercises the volume, journal, allocator, erasure codec, and repair paths, but
  not kernel FUSE request scheduling. Run with --hang-pct to model a permanently
  non-returning member in a disposable child until SIGKILL; this does not
  prove a kernel or USB deadline guard can cancel a physical I/O.
- `SIGKILL` loses userspace buffers and the simulated volatile window, not the
  host page cache. A dropped flush models a missing barrier, not storage that
  silently lies about its cache contents. Use
  `--discard-pending-on-drop-flush` when testing that stronger (and generally
  unrecoverable) failure model.
- The oracle verifies durable committed files. Scratch mutations under injected
  torn/lost writes are expected to fail or expose stale data; only the durable
  oracle is a correctness assertion.

## Strict model traces and recovery boundaries

The separate model workload checks the exact file contents and directory
entries after each operation, without treating arbitrary failures as legal.
It exercises overlapping/disjoint writes to one inode, competing renames,
hard links, symlinks, range writes, truncation, deletion and persisted
transaction ordering. The optional topology drill opens a degraded pool,
adds a larger replacement, removes the missing member and rebalances; every
modeled file must still match. Atomic rename/unlink drills kill a subprocess
at selected mutating I/O boundaries and accept only whole old/new states
before sync or the new state after sync, including hard-link identity.

```sh
cargo run --release -- model --work-dir /tmp/model-356 --seed 356 --operations 256 --topology
cargo run --release -- model --work-dir /tmp/model-replay --replay /tmp/model-356/trace.json --minimize
cargo run --release -- model --work-dir /tmp/model-second --seed 357 --topology
```

New traces retain a seeded history oracle over live data, a nested snapshot
and a writable clone across ordinary operations, reopen, crash and topology
changes. The history drill checks reflink/dedup sharing, copy-on-write isolation,
view rollback/deletion, sparse reads beyond 4 GiB, hole punching, cross-directory
rename/exchange/hard links, and key rotation/rekey/retirement on encrypted pools.
The capacity profile also repeats mixed-size allocation and reclamation on a
fragmented near-full pool. Configured block size and cache budgets are applied
to actual fixtures; the deferred profile enables the real metadata overlay on
foreground handles. The old independent data-flush flag is not a supported
offline runtime setting.

The model saves a versioned operation trace before execution; failed runs
retain their pool and logs. With `--minimize`, a bounded delta debugger
removes chunks of operations and accepts a reduction only when two fresh
pools reproduce the same failure category and root error. Seeds and traces
reproduce operation inputs and the selected crash boundary, not the exact
OS thread schedule; races remain nondeterministic.

`run --recovery-cuts 2 --recovery-eios 1 --reorder-pending` additionally
interrupts recovery itself, injects a one-shot EIO during recovery, and
allows independent buffered writes to reach media out of issue order.
Overlapping writes retain their order, and successful flushes drain the
pending window. Recovery faults are logged separately and an unreached
boundary cannot count as an injected fault. Repeated recovery culminates
in a clean reopen with a strict durable-data oracle, independent namespace
and allocator interval checks, and non-repairing fsck. The scratch model
also treats wrong data/read errors as fatal when no new fault has been
observed since the last verified state; ambiguous scratch mutations remain
exploratory and are not durable-data guarantees.

The model does not replace mounted FUSE tests. CI uses the default metadata format.

### Combined features and repeated topology transitions

Use `--profile` to add a quota/ACL/xattr/links/content oracle that remains live
across normal operations, remounts, reshape, Autopilot and member replacement.
A quota race must admit exactly one of two competing writers, and rejected
writes must preserve the prior contents. The workload validates exact names,
bytes, link counts, permissions, ACLs, xattrs and logical quota usage. Optional
`--directory-entries` adds up to 4096 files to a nested quota subtree.

| Profile | Initial configuration |
|---|---|
| `lz4-cache` | 2+2, LZ4, 32 KiB chunks, 512 KiB L2 |
| `zstd-deferred` | 3+2, Zstd, 16 KiB chunks, L2, deferred metadata overlay |
| `uncompressed` | 4+1, no compression, 64 KiB chunks; independent real ENOSPC/reuse drill |
| `encrypted` | 2+2, LZ4, encryption; decoded cache disabled, disposable fixture key, encrypted block assertions |

With `--topology`, profiles interleave repeated transitions in the trace:
member add, bounded reshape with a reopen before completion, explicit
manual offline/online, bounded member rebalance and Autopilot, and then
one of four member lifecycles (absent-member replacement, physical
return after degraded writes, online drain/removal, or present-member replacement
and physical capacity growth). A foreground writer
and maintenance thread run concurrently against the same pool; the entire
external oracle is checked at intermediate transitions, not just at the end.
The workload uses only fresh image files in its work directory. Failed runs
retain images and the trace, including the profile and topology modes.

```sh
cargo run --release -- model --work-dir /tmp/combined-356 --seed 356 \
  --operations 72 --profile zstd-deferred --topology --directory-entries 128
cargo run --release -- model --work-dir /tmp/combined-replay \
  --replay /tmp/combined-356/trace.json
cargo run --release -- model --work-dir /tmp/combined-encrypted --seed 356 \
  --operations 0 --profile encrypted --topology
```

New combined traces also record mutating-I/O cut boundaries (2, 8, and 16,
rotated between rounds). The maintenance subprocess attempts a bounded reshape
step and a bounded member move, and the supervisor verifies the observed
SIGKILL marker or exact synced transaction ID before resuming the operation.
An additional one-shot write EIO during an unfinished reshape must be observed;
only explicit device/durability errors may explain a rejected request. Each
recovery checks the external oracle before scrub, then verifies physical
consistency after scrub. Older serialized traces without a cut remain valid.

These profiles cover representative combinations, not an exhaustive Cartesian
product. Use model --topology --topology-faults to opt into a seeded media fault
campaign during reshape, retaining fault events and verifying the original
oracle after reopen even when the worker fails. This flag is recorded in
the trace; unexpected corruption errors remain failures. The separate
run workload exercises media faults during ordinary I/O. Loop images model process interruption,
not actual power loss or all possible hardware failures. The topology sequence
is reproducible but OS scheduling is not.

## Mixed storage-management stress and crash sweeps

`mixed` runs foreground range writes, truncates, unlink, whole-file reads and
temporary file churn against live member EIO, missing-member reopen, add,
targeted reconstruction, removal, online layout conversion, rebalance and
Autopilot. Each shared-inode round checks its reads against legal intermediate
states and its final bytes against all six serial orders of the three
conflicting content mutations. The anchor hard link keeps that inode alive
while another name is unlinked. Other files have exact independent oracles.
It also injects simultaneous outages up to the parity budget, returns members
individually, and checks hard-link quota accounting, encryption conversion of the
already reshaped pool, key rejection, L2 overwrite coherence, hot-tier
migration on the host backend, and actual ENOSPC followed by extent reuse.
A changing file and its three most recent read-only snapshots remain in the
same pool across rounds; their independently generated contents and deleted
snapshot names are verified after topology transitions and recovery.
The high-intensity mixed campaigns use 16 compact or 12 wide rounds per pool.

A separate disposable 3+2 fixture discovers actual metadata shard extents
through the backend's metadata read hook. It corrupts observed extents on one
data and one parity member, requires exact current and historical contents
after cold reopen, scrubs and verifies persistent repair, and then tests
metadata-only read errors beyond the parity budget. No allocator offset
heuristics or whole-member outages are used for this drill. After repair,
the same pool loses both a data and a parity member; a single joint epoch
replaces them together, reconstructs their data and metadata, rejects stale
physical identities, and preserves the live and snapshot oracles.

Clean-pool verification also checks data extent bounds, distinct shard slots
and members, object enumeration progress and overlaps of physical data
placements independently of the production audit. This is a cross-check of
the exposed placement graph, not a second implementation of the allocator.

`sweep` exercises rename replacement, unlink, overwrite, cross-block range
write, truncate, hard link, quota, xattr, exchange, punch, snapshot creation
and deletion, rollback, GC, layout changes and resumable plaintext conversion.
Topology sweeps additionally cover member addition, removal after
evacuation, and physical member growth. They compare the exact old/new
certified epoch, stripe geometry, member order, per-member usable capacity
and historical data. The recovery candidate set includes an added member
once its bootstrap is complete; there is no fallback that arbitrarily
chooses an older epoch. After sync only the new state is legal. The sweep also covers the
entire evacuation state machine and a scrub that repairs actual media damage,
including resumable cursors, independent live and snapshot-only payloads,
and the evacuated member's free capacity. Present and missing physical slot
replacement are scanned through their destination writes and joint epoch
publication. A missing-member predecessor must be readable with only the
survivors before the test restores the original disk for final full-pool
checks. A certified replacement must select the new physical path and reject
a full-pool open using the old identity.

Recovery-only sweeps activate the boundary counter before opening the pool.
`recoverrepair` starts with damaged data and metadata shards on a single
member; `recoverepoch` and `recoverepochmid` start from exact image bytes
left by an interrupted configuration transaction at the last or middle
observed mutation boundary. The second crash cannot change the epoch chosen
by a clean control recovery or lose the pre-crash durable oracle. This
enumerates the second crash at these representative starting states, not
the Cartesian product of every first-crash and second-crash boundary.
The replacement decorator measures destination/publication mutations while
reading from the original claimed source; the final undecorated reopen is
checked by the oracle rather than included in that mutation count.

Conversion
is a multi-transaction sweep: acknowledged conversions must have no plaintext
live placements, while interrupted conversions must preserve bytes and resume. For each transaction, complete
baseline runs measure mutating I/O calls through sync. Each trial restores the
same synchronized image bytes at the same paths, clears backend caches, and
uses a fixed fixture-derived wall clock in the isolated mutation worker.
This prevents unrelated metadata compression or tree layout differences from
changing the observed boundary count. Trials exercise each observed ordinal;
a short path that never reaches the selected ordinal does not count. Multiple end probes detect longer paths, and failure to
reach an observed ordinal or exceeding the configured limit fails the run.
Every recovery must match the whole old or new state, and a completed sync
requires the new state. This enumerates observed I/O ordinals, not every
possible internal thread schedule or physical power-loss state.

The optional mixed fixture `--namespace-entries N` (128–1,000,000)
creates a single directory in shuffled batches, validates key-based and
ordinal pagination with exact names and inode IDs, retains a populated
snapshot through live renames/deletions and cold reopen, and rolls back
to an empty generation. It deletes the retained views, reclaims the
physical space and repeats the workload in the same pool, bounding
post-cleanup allocation relative to its empty baseline. The high-intensity
compact/wide campaigns run 8192/4096 entries respectively in their first
iteration. The upper argument limit is not a claim of completed
million-entry qualification.

```sh
cargo run --release -- mixed --work-dir /tmp/mixed --seed 356 --rounds 4 --namespace-entries 8192
cargo run --release -- sweep --work-dir /tmp/sweep
cargo run --release -- sweep --work-dir /tmp/sweep-other --operations delete,overwrite
cargo run --release -- sweep --work-dir /tmp/sweep-topology --operations addmember,removemember,growmember
cargo run --release -- sweep --work-dir /tmp/sweep-maintenance --operations evacuate,scrub,replacepresent,replacemissing
cargo run --release -- sweep --work-dir /tmp/sweep-recovery --operations recoverrepair,recoverepoch,recoverepochmid
```

The PR smoke and weekly gate use the default format. The weekly gate runs
namespace and maintenance crash sweeps and seeded multi-round mixed stress. Successful
sweep trials delete their disposable images but retain configs and boundary
logs; failures retain the affected images. Use a new work directory on replay.
