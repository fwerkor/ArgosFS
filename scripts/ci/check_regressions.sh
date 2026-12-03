#!/usr/bin/env bash
set -euo pipefail

fail() {
  echo "guard failed: $*" >&2
  exit 1
}

require_absent() {
  local pattern="$1"
  local file="$2"
  local reason="$3"
  if grep -nE "$pattern" "$file" >/tmp/argosfs-guard-match 2>/dev/null; then
    cat /tmp/argosfs-guard-match >&2
    fail "$reason"
  fi
}

require_present() {
  local pattern="$1"
  local file="$2"
  local reason="$3"
  if ! grep -nE "$pattern" "$file" >/dev/null 2>/dev/null; then
    fail "$reason"
  fi
}

echo "[1/9] rust formatting / clippy / tests"
cargo fmt -- --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test

echo "[2/9] deep roundtrip checks"
bash scripts/compat/run_deep_roundtrip.sh
if [ -e /dev/fuse ] && { command -v fusermount3 >/dev/null 2>&1 || command -v fusermount >/dev/null 2>&1; } && grep -q 'nodev[[:space:]]\+fuse' /proc/filesystems; then
  ARGOSFS_DEEP_FUSE=1 bash scripts/compat/run_deep_roundtrip.sh
else
  echo "skip FUSE deep roundtrip: /dev/fuse, fusermount, or kernel fuse unavailable"
fi

echo "[3/9] mounted FUSE compatibility checks"
bash scripts/compat/run_mounted_fuse_compat.sh

echo "[4/9] byte-safe namespace and FUSE regressions"
cargo test --locked --test volume namespace_names_links_and_read_transactions
cargo test --locked --test volume rename_and_open_orphans_preserve_inode_identity
require_absent 'name\.to_string_lossy\(\)' src/frontend/managed_writable.rs \
  "FUSE xattr/name handling must not use to_string_lossy"
require_present 'let Some\(name\) = name\.to_str\(\)' src/frontend/managed_writable.rs \
  "FUSE xattrs must explicitly validate UTF-8 names"
require_present 'position != 0' src/frontend/managed_writable.rs \
  "FUSE setxattr must reject nonzero position"

echo "[5/9] import/export metadata guard"
require_present 'iter_path_bytes' src/cli/tree.rs \
  "export_tree must use byte-preserving paths"
require_present 'readlink_inode_bytes' src/cli/tree.rs \
  "export_tree must export symlink targets as bytes"
require_present 'fs::hard_link' src/cli/tree.rs \
  "export_tree must preserve hardlinks"
require_present 'imported_files = BTreeMap::<\(u64, u64\), u64>::new\(\)' src/cli/tree.rs \
  "import_tree must detect hardlinks by source dev/inode"
require_present 'let mut directories = vec!\[\(source\.to_path_buf\(\), dest_ino\)\]' src/cli/tree.rs \
  "import_tree must restore source-root metadata onto destination root"
require_present 'apply_export_metadata\(volume, root_attr\.ino, dest, &root_attr\)' src/cli/tree.rs \
  "export_tree must restore ArgosFS root metadata onto export root"
require_present 'is_internal_export_xattr' src/cli/tree.rs \
  "export must filter ArgosFS-internal xattrs"
require_absent 'Some\(libc::EPERM\).*return Ok\(Vec::new\(\)\)' src/cli/tree.rs \
  "import must not treat xattr EPERM as no xattrs"
require_absent 'Some\(libc::EACCES\).*return Ok\(Vec::new\(\)\)' src/cli/tree.rs \
  "import must not treat xattr EACCES as no xattrs"

echo "[6/9] device number / mknod guard"
require_present 'rdev: u32' src/storage/raw/paged_metadata/objects/namespace.rs \
  "certified device metadata must retain the full FUSE wire device number"
require_present 'u32::try_from\(rdev\)' src/cli/mod.rs \
  "CLI must reject overflowing device numbers instead of truncating"

echo "[7/9] transaction and durability guard"
cargo test --locked --test certified_durability
cargo test --locked --lib managed_objects_certificate_failure_recovery_keeps_allocator_and_payload_atomic
cargo test --locked --lib managed_namespace_atomic_write_and_rename_recover_lost_certificate
cargo test --locked --lib managed_parallel_payload_batch_failure_does_not_publish
if [[ -e src/volume/mod.rs || -e src/metadata/journal.rs || -e src/storage/raw/store.rs ]]; then
  fail "retired metadata engines must not return"
fi

echo "[8/9] compat script guard"
require_present 'cd "\$mountpoint"' scripts/compat/run_pjdfstest.sh \
  "pjdfstest must run inside requested mountpoint"
require_present 'mountpoint -q "\$mountpoint"' scripts/compat/run_pjdfstest.sh \
  "pjdfstest must verify actual mountpoint"
require_present 'mountpoint -q "\$ARGOSFS_COMPAT_MOUNTPOINT"' scripts/compat/run_fuse_smoke.sh \
  "fuse smoke must verify actual mountpoint"
require_present 'managed control --socket /run/argosfs-control/root.sock health' integrations/capos/systemd/argosfs-watchdog.service \
  "rootfs watchdog must query the mount owner rather than reopening leased devices"
require_present 'kill -0 "\$pid"' scripts/compat/with_fuse_mount.sh \
  "FUSE helper must fail if mount process exits"
require_present 'mountpoint -q "\$mountpoint"' scripts/compat/with_fuse_mount.sh \
  "FUSE helper must wait for mountpoint(1)"
require_present 'mounted_fuse_ops.py' scripts/compat/run_mounted_fuse_compat.sh \
  "mounted FUSE compatibility script must run syscall behavior checks"

echo "[9/9] experiment reproducibility guard"
require_absent 'random\.Random\(424242\)' scripts/experiments/run_failure_matrix.py \
  "failure matrix must not hardcode seed"
require_present 'def run_scenario\(base, mode, scenario, run_id\)' scripts/experiments/run_failure_matrix.py \
  "failure matrix scenarios should be keyed by the recorded run id"

echo "regression checks passed"
