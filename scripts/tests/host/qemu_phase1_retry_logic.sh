#!/usr/bin/env bash
set -euo pipefail

repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)"
tmp="$(mktemp -d)"
. "$repo/scripts/tests/host/qemu_test_diagnostics.sh"
trap 'argosfs_qemu_test_cleanup "$?" "$tmp" "qemu_phase1_retry_logic"' EXIT

kernel="$tmp/kernel"
rootfs="$tmp/rootfs"
: >"$kernel"
: >"$rootfs"

cat >"$tmp/qemu-no-console" <<'QEMU'
#!/usr/bin/env bash
cat >/dev/null
QEMU
chmod +x "$tmp/qemu-no-console"

cat >"$tmp/qemu-img" <<'QEMU_IMG'
#!/usr/bin/env bash
set -euo pipefail
[ "$#" -eq 5 ]
[ "$1" = create ]
[ "$2" = -f ]
[ "$3" = raw ]
: >"$4"
QEMU_IMG
chmod +x "$tmp/qemu-img"

run_no_console_case() {
  local script="$1"
  local name="${script%.sh}"
  local artifacts="$tmp/no-console-$arch-$name"
  local output="$tmp/no-console-$arch-$name.out"
  local start status elapsed

  mkdir -p "$artifacts"
  start=$SECONDS
  set +e
  PATH="$tmp:$PATH" \
    ARGOSFS_QEMU_ARCH="$arch" \
    ARGOSFS_QEMU_BIN="$tmp/qemu-no-console" \
    ARGOSFS_QEMU_KERNEL="$kernel" \
    ARGOSFS_QEMU_ROOTFS="$rootfs" \
    ARGOSFS_TEST_ARTIFACTS="$artifacts" \
    ARGOSFS_QEMU_TIMEOUT=12 \
    ARGOSFS_QEMU_CRASH_CONSOLE_TIMEOUT=1 \
    ARGOSFS_QEMU_CHAOS_CONSOLE_TIMEOUT=1 \
    ARGOSFS_QEMU_PHASE1_CONSOLE_ATTEMPTS=1 \
    "$repo/scripts/qemu/$script" >"$output" 2>&1
  status=$?
  set -e
  elapsed=$((SECONDS - start))

  [ "$status" -ne 0 ]
  if [ "$elapsed" -ge 6 ]; then
    echo "$script did not fail fast after console timeout: ${elapsed}s" >&2
    cat "$output" >&2
    exit 1
  fi
  if grep -q 'timed out waiting for QEMU guest shell' "$output"; then
    echo "$script feeder continued after console timeout" >&2
    cat "$output" >&2
    exit 1
  fi
  [ "$(cat "$artifacts"/*phase1-feeder.status)" -eq 1 ]
}

cat >"$tmp/qemu-second-console" <<'QEMU'
#!/usr/bin/env bash
count=0
[ ! -s "$FAKE_QEMU_COUNT" ] || count="$(cat "$FAKE_QEMU_COUNT")"
count=$((count + 1))
printf '%s\n' "$count" >"$FAKE_QEMU_COUNT"
if [ "$count" -ge 2 ]; then
  printf 'Please press Enter to activate this console.\n'
fi
cat
QEMU
chmod +x "$tmp/qemu-second-console"

run_retry_boundary_case() {
  local script="$1"
  local attempts="$2"
  local name="${script%.sh}-$attempts"
  local artifacts="$tmp/retry-$arch-$name"
  local output="$tmp/retry-$arch-$name.out"
  local count_file="$tmp/retry-$arch-$name.count"
  local status retries

  mkdir -p "$artifacts"
  set +e
  PATH="$tmp:$PATH" \
    FAKE_QEMU_COUNT="$count_file" \
    ARGOSFS_QEMU_ARCH="$arch" \
    ARGOSFS_QEMU_BIN="$tmp/qemu-second-console" \
    ARGOSFS_QEMU_KERNEL="$kernel" \
    ARGOSFS_QEMU_ROOTFS="$rootfs" \
    ARGOSFS_TEST_ARTIFACTS="$artifacts" \
    ARGOSFS_QEMU_TIMEOUT=20 \
    ARGOSFS_QEMU_CRASH_CONSOLE_TIMEOUT=2 \
    ARGOSFS_QEMU_CHAOS_CONSOLE_TIMEOUT=2 \
    ARGOSFS_QEMU_SHELL_READY_TIMEOUT=3 \
    ARGOSFS_QEMU_PHASE1_CONSOLE_ATTEMPTS="$attempts" \
    "$repo/scripts/qemu/$script" >"$output" 2>&1
  status=$?
  set -e

  [ "$status" -ne 0 ]
  [ "$(cat "$count_file")" -eq 2 ]
  find "$artifacts" -maxdepth 1 -name '*console-attempt-1.log' -print -quit | grep -q .
  find "$artifacts" -maxdepth 1 -name '*phase1-console-ready' -print -quit | grep -q .
  retries="$(grep -c 'retrying phase1' "$output" || true)"
  [ "$retries" -eq 1 ]
  [ "$(grep -c 'timed out waiting for QEMU guest shell' "$output" || true)" -eq 1 ]
}

for arch in ${ARGOSFS_TEST_QEMU_ARCHES:-arm64 x86_64}; do
  for script in crash_recovery.sh mixed_chaos.sh; do
    run_no_console_case "$script"
    run_retry_boundary_case "$script" ""
    run_retry_boundary_case "$script" 3
  done
done

printf 'QEMU phase1 fail-fast/retry tests passed\n'
