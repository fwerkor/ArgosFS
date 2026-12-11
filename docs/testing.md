# Testing ArgosFS

ArgosFS uses two layers of filesystem tests.

## Library and CLI Tests

`cargo test` exercises the Rust volume, journal, ACL, import/export, path
encoding, repair, and command-line paths without mounting FUSE. These tests are
fast, deterministic, and suitable for every CI runner.

Raw/loop backend checks:

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace --all-features
scripts/tests/host/cli_features.sh
scripts/tests/host/loop_backend.sh
scripts/tests/host/block_lifecycle.sh
scripts/tests/host/crash_consistency.sh --unprivileged
scripts/tests/host/initramfs_dry_run.sh
scripts/tests/host/rootfs_smoke.sh
```

Privileged checks are provided but skip unless the environment is ready:

```bash
sudo ARGOSFS_RAW_TEST_DEVICES=/dev/...,/dev/... scripts/tests/host/raw_backend.sh --force
scripts/tests/host/privileged_fuse.sh
scripts/qemu/boot.sh
scripts/qemu/ops.sh
scripts/qemu/hotplug.sh
```

Loop/raw integration tests include raw superblock backup recovery, duplicate
device detection, one-missing-image degraded read, rootfs fail-closed preflight,
raw extent corruption repair, and raw data-write crash injection before journal
commit. The crash script runs only unprivileged crash/replay cases by default;
raw block devices, FUSE mounts, and QEMU boot are explicit privileged/local
checks and print a skip reason when unavailable.
`scripts/qemu/ops.sh` extends the QEMU boot check by activating the serial
console and running rootfs operations: verify the ArgosFS `/` mount, verify the
initramfs root marker under `/run`, read `/etc/openwrt_release`, exercise
create/read/symlink/delete on `/tmp`, and call `sync`.


`scripts/tests/host/cli_features.sh` is the fast host-backed feature gate used by the
CI architecture matrix. It covers CLI create/read/write/stat/ls/cat/get, chmod,
truncate, symlink, rename, snapshot, POSIX ACL, NFSv4 ACL, transparent
compression, encryption with re-encryption, scrub, fsck, journal verification,
and health output.

`scripts/tests/host/block_lifecycle.sh` is the non-destructive loop-block device
lifecycle gate. It creates a three-device pool, imports a dataset, adds a new
device, drains and removes an old device, replaces another device, reshapes the
pool, scrubs/fscks it, exports the dataset, and checks byte-for-byte equality.

## Randomized crash/fault atest

`atest/` is a separate, workspace-excluded package with its own `Cargo.toml`.
It provides the `atest` continuous stress tool:

```bash
cd atest
cargo test
cargo run --release -- run --cycles 20 --min-faults 50
```

The supervisor creates a 3+2 loop pool, runs concurrent namespace/data
workloads through a fault-injecting `StorageBackend` wrapper, kills the worker
with `SIGKILL`, then reopens, scrubs, and verifies every committed file against
a host-side BLAKE3 oracle. Injected faults include EIO, silent read/write bit
rot, torn writes, lost writes, skipped flush barriers, and a volatile write-back
window. A final parity drill damages a data shard in a backing image and
requires scrub to reconstruct it without losing the file. Strict oracle
verification is the default; any unrecoverable committed file fails the run.
For exploratory runs only, `--allow-expected-loss` enables heuristic attribution
of over-budget losses and retirement of affected paths. The event log alone
cannot prove that a fault still affects the current extent. See `atest/README.md`
for the fault model and tuning flags.

The wrapper uses `ArgosFs::open_loop_with_backend`/`open_raw_with_backend`, a
`#[doc(hidden)]` seam that installs the wrapper before recovery. The normal
`open_loop`/`open_raw` paths are unchanged.

`scripts/compat/run_deep_roundtrip.sh` adds host-filesystem import/export
coverage for byte-preserving names, hardlinks, symlinks, xattrs, metadata, and
CLI path literals. Its default mode does not require `/dev/fuse`.

## Real Mounted-FUSE Tests

`scripts/compat/with_fuse_mount.sh` is the shared mounted-test fixture. It:

- builds `target/release/argosfs`;
- creates a temporary ArgosFS volume and mountpoint;
- mounts through the real FUSE frontend;
- waits for readiness with `mountpoint(1)`;
- exports `ARGOSFS_COMPAT_MOUNTPOINT`, `ARGOSFS_COMPAT_ROOT`, and
  `ARGOSFS_COMPAT_WORKDIR` to the command it runs;
- unmounts and removes temporary files through a trap.

It skips with JSONL output when `/dev/fuse`, kernel FUSE support,
`fusermount3`/`fusermount`, `mountpoint(1)`, or Python 3 are unavailable.

Run the mounted compatibility suite with:

```bash
scripts/compat/run_mounted_fuse_compat.sh
```

The mounted suite performs normal Unix syscalls through the mounted directory:
create/read/write/truncate, `chmod`, permitted `chown`, `utimensat`/`stat`,
`user.*` xattrs, symlink/readlink, hardlink inode equality, non-UTF-8 byte
filenames, rename overwrite, `RENAME_NOREPLACE` when the kernel exposes it,
sticky directory setup and cross-user enforcement when uid switching is
available, concurrent readers/writers, `fsync`, and `sync`.

To reproduce the four-concurrent-`fsync` FUSE request starvation reported
in issue #228, use a Linux system with usable `/dev/fuse`:

```bash
cargo build --release --bin argosfs
python3 tests/fuse_request_starvation.py --binary target/release/argosfs
```

This test uses two independent FUSE request readers and two filesystem
execution workers, four synchronized file writers, and repeated `statvfs`
calls. It validates file contents and asserts a 100 ms maximum observed
`statvfs` latency under the standalone test workload; the threshold is a
regression signal, not a hard real-time filesystem guarantee. The regular
mounted-FUSE compatibility suite also runs this test (12 rounds, 500 ms
threshold to accommodate noisy shared CI runners). Adjust `--rounds` and
`--max-statfs-ms` when running on slower systems.
Timestamp checks require sub-millisecond round trips because the current
metadata format stores times as floating-point seconds.

The unmounted integration suite also covers sparse-file `SEEK_DATA`/`SEEK_HOLE`
planning from ArgosFS block extents. Mounted FUSE `lseek` forwards those queries
after flushing any dirty writeback extent for the inode.
FUSE `copy_file_range` shares aligned immutable file objects in bounded metadata
transactions; incompatible layouts and partial boundary blocks use the normal
read/write path. The engine and mounted tests verify shared object identities,
sparse holes, independent writes, deferred commits, recovery, and full payload
capacity. Linux FUSE does not currently expose the VFS remap hook used by
`FICLONE` / `FICLONERANGE`; applications should use `copy_file_range` rather
than requiring `cp --reflink=always`.
`fallocate(mode=0)` extends regular files with zero-filled allocated ranges;
advanced fallocate modes such as punch-hole and keep-size currently return
`ENOTSUP`.

`scripts/compat/run_fuse_smoke.sh` remains a quick mounted smoke check for basic
I/O and metadata.

## pjdfstest

Run the default pjdfstest subset on a temporary ArgosFS mount with:

```bash
scripts/compat/run_pjdfstest.sh target/argosfs-artifacts/compat/pjdfstest.jsonl
```

Or run against an existing ArgosFS mount:

```bash
scripts/compat/run_pjdfstest.sh --mounted /mnt/argosfs target/argosfs-artifacts/compat/pjdfstest.jsonl
```

The wrapper refuses to run unless `mountpoint(1)` confirms the target is an
actual mounted filesystem. The general-purpose wrapper emits a structured skip
when `prove` or a pjdfstest checkout is absent. Required CI uses
`scripts/tests/host/pjdfstest_compat.sh`, checks out pjdfstest explicitly, mounts
with `allow_other,default_permissions`, runs the subset as root, and treats any
missing prerequisite as a failure. Clone pjdfstest at `./pjdfstest` or set
`PJDFSTEST_ROOT=/path/to/pjdfstest` for local runs.

The default subset is:

```text
chmod chown link mkdir open rename rmdir symlink truncate unlink utimensat
```

Override it with `ARGOSFS_PJDFSTEST_TESTS="open rename unlink"` when narrowing a
local debug run.

## xfstests-Style Local Runs

The full xfstests generic suite is not enabled in default CI because it expects
root-managed scratch devices, loopback or block-device setup, and kernel-level
test controls that are not reliably available on GitHub-hosted runners. For
local compatibility work, use the mounted harness to create the ArgosFS mount,
then point selected generic tests at that mount from an xfstests checkout.

Recommended local prerequisites:

```bash
sudo apt-get install -y build-essential pkg-config fuse3 attr acl \
  perl python3
```

Optional:

```bash
# pjdfstest
git clone https://github.com/pjd/pjdfstest.git

# xfstests and its distro-specific dependencies
git clone https://git.kernel.org/pub/scm/fs/xfs/xfstests-dev.git
```


## CI Matrix

The default GitHub Actions workflow splits validation into parallel jobs:

- Rust format, Clippy, and docs on x86_64.
- Rust unit/integration tests on x86_64 and arm64 GitHub-hosted Linux runners.
- Host CLI feature tests on x86_64 and arm64.
- Loop-block lifecycle tests on x86_64 and arm64.
- Compatibility/rootfs suites split by test family, including mandatory
  cross-user FUSE permission enforcement and a real pjdfstest checkout.
- Artifact-gated QEMU boot, guest operation, and hotplug harnesses for x86_64
  and arm64.
- CapOS target compile smoke jobs for `x86_64` and `armsr_armv8`.


## Weekly High-Intensity Chaos CI

`Weekly high-intensity chaos CI` runs every Wednesday at 03:00 in the
Asia/Shanghai time zone and can also be dispatched manually. One required gate
combines four large parallel matrices:

- The core reference-model matrix generates 12 fresh cryptographic 64-bit seeds
  by default. Every seed runs independently on x86_64 and arm64 with 1,500
  direct core operations against a 4+2 volume, periodic fsck/scrub, and exact
  exported-tree comparison.
- The mounted FUSE/POSIX matrix runs six seeds on both native architectures with
  1,200 operations per seed. It exercises ordinary and positioned writes,
  append, sparse growth, mmap, open-file rename/unlink, hard links, xattrs,
  fsync, concurrent workers, and periodic clean unmount, offline validation,
  and remount. The same matrix also retains mandatory cross-user permission and
  pjdfstest baselines.
- The FUSE/storage-fault matrix repeats runtime read EIO reconstruction, write
  error propagation, raw data corruption with scrub repair, and a degraded
  read-only mount at the exact 3+2 parity limit. A direct raw CLI EIO/corruption
  baseline remains in this matrix for independent storage-layer diagnosis.
- The CapOS QEMU chaos matrix builds one image per architecture and runs
  rootfs stress, block lifecycle stress, crash recovery, and mixed hot-remove,
  replacement, hard-kill, and reboot recovery suites on x86_64 and arm64. The
  default rootfs stress phase lasts one hour in each architecture.

The generated seed set, commit, run ID, parameters, operation streams, serial
logs, and consistency checkpoints are retained for replay. Manual dispatch can
supply explicit seeds and adjust operation counts or QEMU stress duration. A
scheduled failure opens or updates a single issue for the combined four-matrix
gate.


## Full CapOS QEMU CI

The heavy `Full CapOS QEMU CI` workflow runs for pull requests, pushes to
`main`, and manual dispatches. The workflow builds full CapOS images with
ArgosFS as the root filesystem, discovers bootable QEMU artifacts, then runs
real guest tests instead of artifact-gated skips. Scheduled high-intensity QEMU
coverage is provided by the weekly four-matrix workflow instead.

Default full targets:

- `x86_64` / CapOS `x86_64`
- `arm64` / CapOS `armsr_armv8`

The full guest test covers:

- booting the generated CapOS image under QEMU;
- verifying the ArgosFS root marker and `/` mounted through FUSE;
- ordinary root filesystem operations on `/root` rather than only `/tmp`;
- package database queries, UCI query, and init/service status queries when the
  image exposes those tools;
- running the `argosfs` CLI inside the guest;
- creating a guest ArgosFS volume and testing compression, encryption,
  re-encryption, scrub, fsck, journal verification, and health output;
- virtio block hot-add and hot-remove, including an ArgosFS raw-backend mkfs,
  import, readback, fsck, and scrub cycle on the hot-added disk;
- rebooting the guest and verifying rootfs persistence across journal replay;
- a mixed chaos scenario that keeps concurrent rootfs mutations active while a
  3+2 raw-pool member is physically hot-removed, verifies reads using exactly
  the minimum three members, replaces and scrubs the failed member, hard-kills
  QEMU during dirty root writes, and validates both rootfs and raw-pool recovery
  after reboot.

The workflow uploads the CapOS build logs, target configs, discovered QEMU
artifact manifest, serial logs, QEMU command files, and `bin/targets` outputs.

Known limits:

- The quick unprivileged mounted smoke suite may still skip `chown` or
  cross-user sticky checks, but the required mounted-permissions job covers
  those operations under a privileged UID-switching harness.
- `RENAME_NOREPLACE` is skipped only on kernels or architectures without
  `renameat2`.
- The complete xfstests generic suite remains local-run only; required CI uses
  the mounted compatibility and pjdfstest subsets plus dedicated block and QEMU
  fault scenarios.
