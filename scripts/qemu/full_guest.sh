#!/usr/bin/env bash
set -euo pipefail

repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
# shellcheck source=scripts/qemu/lib/common.sh
. "$repo/scripts/qemu/lib/common.sh"
artifacts="${ARGOSFS_TEST_ARTIFACTS:-$repo/target/argosfs-test-artifacts/qemu-full-guest}"
mkdir -p "$artifacts"

argosfs_qemu_select_arch
argosfs_qemu_require_binary

log="$artifacts/qemu-full-guest-$arch.log"
commands="$artifacts/qemu-full-guest.commands"
reject="${ARGOSFS_QEMU_REJECT:-Kernel panic|Bad file descriptor|argosfs-initrd: emergency|Oops:|BUG:|segfault}"
timeout_s="${ARGOSFS_QEMU_TIMEOUT:-360}"
console_timeout_s="${ARGOSFS_QEMU_FULL_CONSOLE_TIMEOUT:-600}"
done_marker="ARGOSFS_QEMU_FULL_GUEST_DONE"
console_ready_file="$artifacts/full-guest-console-ready"

cat >"$commands" <<'CMDS'
set -eu
echo ARGOSFS_QEMU_FULL_GUEST_BEGIN
awk '$2=="/"{print "ARGOSFS_ROOT_MOUNT " $1 " " $3 " " $4; exit}' /proc/mounts
test -e /run/argosfs-root-active && echo ARGOSFS_ROOT_MARKER_OK
command -v argosfs >/dev/null && echo ARGOSFS_BIN_OK
argosfs --help >/tmp/argosfs-help.txt && test -s /tmp/argosfs-help.txt && echo ARGOSFS_HELP_OK
test -r /etc/openwrt_release && . /etc/openwrt_release && echo "ARGOSFS_RELEASE ${DISTRIB_ID:-unknown} ${DISTRIB_RELEASE:-unknown}"
uname -a
mount
# Software and service operations that should not require network access.
if command -v apk >/dev/null; then apk info >/tmp/argosfs-pkg-list.txt && test -s /tmp/argosfs-pkg-list.txt && echo ARGOSFS_PKG_QUERY_OK; fi
if command -v opkg >/dev/null; then opkg list-installed >/tmp/argosfs-pkg-list.txt && test -s /tmp/argosfs-pkg-list.txt && echo ARGOSFS_PKG_QUERY_OK; fi
if command -v uci >/dev/null; then uci show system >/tmp/argosfs-uci-system.txt 2>/dev/null && echo ARGOSFS_UCI_QUERY_OK || true; fi
if [ -x /etc/init.d/network ]; then /etc/init.d/network enabled >/dev/null 2>&1 || true; /etc/init.d/network status >/tmp/argosfs-network-status.txt 2>&1 || true; echo ARGOSFS_SERVICE_QUERY_OK; fi
# Persistent root filesystem operations, not just tmpfs.
rootdir=/root/argosfs-ci-full
rm -rf "$rootdir"
mkdir -p "$rootdir/subdir"
printf 'alpha\n' >"$rootdir/file.txt"
printf 'beta\n' >>"$rootdir/file.txt"
test "$(wc -l <"$rootdir/file.txt")" -eq 2
cp "$rootdir/file.txt" "$rootdir/subdir/copy.txt"
ln -s ../file.txt "$rootdir/subdir/link.txt"
test "$(cat "$rootdir/subdir/link.txt")" = "alpha
beta"
chmod 600 "$rootdir/file.txt"
ls -l "$rootdir/file.txt" >/tmp/argosfs-file-ls.txt
mv "$rootdir/subdir/copy.txt" "$rootdir/subdir/renamed.txt"
dd if=/dev/zero of="$rootdir/sparse.bin" bs=4096 count=16 2>/dev/null
dd if=/dev/zero of="$rootdir/zeros.bin" bs=4096 count=16 2>/dev/null
sha256sum "$rootdir/file.txt" "$rootdir/zeros.bin" >/tmp/argosfs-root-sha256.txt
sync
echo ARGOSFS_ROOT_FILE_OPS_OK
# Exercise ArgosFS CLI inside the guest, including compression and encryption.
vol=/tmp/argosfs-guest-volume
src=/tmp/argosfs-guest-src
out=/tmp/argosfs-guest-out
rm -rf "$vol" "$src" "$out"
mkdir -p "$src" "$out"
printf 'compressible payload\n' >"$src/text.txt"
dd if=/dev/zero of="$src/zeros.bin" bs=4096 count=32 2>/dev/null
# Four different, nonzero compressible blocks prevent sparse/duplicate blocks
# from making a compression check pass accidentally.
awk 'BEGIN { for (i=1;i<=4;i++) for (j=0;j<4096;j++) printf "%08d", i }' >"$src/compressed.bin"
argosfs mkfs "$vol" --force --disks 4 --k 2 --m 1 --chunk-size 32768 --compression zstd >/tmp/argosfs-guest-mkfs.json
argosfs mkdir "$vol" /data --mode 755
argosfs put "$vol" "$src/text.txt" /data/text.txt
argosfs put "$vol" "$src/zeros.bin" /data/zeros.bin
argosfs health "$vol" --json >/tmp/argosfs-guest-before-compression.json
argosfs put "$vol" "$src/compressed.bin" /data/compressed.bin
argosfs health "$vol" --json >/tmp/argosfs-guest-after-compression.json
# Compare authenticated physical payload allocation, including parity.
payload_used() {
  awk '/"capacity": [0-9]/{capacity=$2+0} /"free": [0-9]/{used+=capacity-$2; n++} END{if (!n) exit 1; print used}' "$1"
}
before=$(payload_used /tmp/argosfs-guest-before-compression.json)
after=$(payload_used /tmp/argosfs-guest-after-compression.json)
test "$after" -gt "$before"
test "$((after - before))" -lt "$(wc -c <"$src/compressed.bin")"
argosfs get "$vol" /data/text.txt "$out/text.txt"
argosfs get "$vol" /data/zeros.bin "$out/zeros.bin"
cmp "$src/text.txt" "$out/text.txt"
cmp "$src/zeros.bin" "$out/zeros.bin"
key=/tmp/argosfs-guest.key
(umask 077; printf 'ci-guest-key\n' >"$key")
argosfs enable-encryption "$vol" --key-file "$key" --reencrypt >/tmp/argosfs-guest-encrypt.json
grep -Eq '"rewritten_objects":[[:space:]]*[1-9][0-9]*' /tmp/argosfs-guest-encrypt.json
grep -Eq '"damaged_objects":[[:space:]]*0' /tmp/argosfs-guest-encrypt.json
# A new process without a key must not be able to read encrypted payloads.
if (unset ARGOSFS_KEY ARGOSFS_KEY_FILE; argosfs cat "$vol" /data/compressed.bin >/dev/null 2>&1); then
  echo encrypted payload readable without a key >&2
  exit 1
fi
export ARGOSFS_KEY_FILE="$key"
argosfs encryption-status "$vol" >/tmp/argosfs-guest-encryption-status.json
grep -q '"enabled": true' /tmp/argosfs-guest-encryption-status.json
grep -q '"locked_key_epochs": \[\]' /tmp/argosfs-guest-encryption-status.json
argosfs scrub "$vol" >/tmp/argosfs-guest-scrub.json
grep -q '"complete": true' /tmp/argosfs-guest-scrub.json
grep -Eq '"scanned": [1-9][0-9]*' /tmp/argosfs-guest-scrub.json
grep -q '"failed": 0' /tmp/argosfs-guest-scrub.json
argosfs fsck "$vol" --repair --remove-orphans >/tmp/argosfs-guest-fsck.json
argosfs verify-journal "$vol" >/tmp/argosfs-guest-journal.json
argosfs health "$vol" --json >/tmp/argosfs-guest-health.json
for file in text.txt zeros.bin compressed.bin; do
  rm -f "$out/$file"
  argosfs get "$vol" "/data/$file" "$out/$file"
  cmp "$src/$file" "$out/$file"
done
unset ARGOSFS_KEY_FILE
rm -f "$key"
echo ARGOSFS_GUEST_FEATURES_OK
# Save a persistence marker for the reboot test and leave rootdir for inspection after reboot.
printf 'persistent marker\n' | dd of=/root/argosfs-reboot-marker.txt conv=fsync 2>/dev/null
echo ARGOSFS_QEMU_FULL_GUEST_DONE
poweroff -f || reboot -f || halt -f
CMDS

argosfs_qemu_build_args

# shellcheck disable=SC2317 # Invoked indirectly by argosfs_qemu_run_with_feeder.
qemu_feeder() {
	set -e
	argosfs_qemu_wait_console_ready "$log" 1 "$console_timeout_s" "$reject" "full-guest console prompt" 1
	: >"$console_ready_file"
	argosfs_qemu_stream_script "$commands" 1 /tmp/argosfs-qemu-full-guest.sh "$log"
}

argosfs_qemu_run_with_pre_script_retry "$log" "$timeout_s" "$console_ready_file" "full guest" "" qemu_feeder "$qemu_bin" "${qemu_args[@]}"
feeder_status="$ARGOSFS_QEMU_FEEDER_STATUS"
status="$ARGOSFS_QEMU_STATUS"

if [ "$feeder_status" -ne 0 ]; then
	echo "QEMU full guest feeder failed; status=$feeder_status" >&2
	tail -n 320 "$log" >&2 || true
	exit 1
fi

if grep -Eiq "$reject" "$log"; then
	echo "QEMU full guest failed; qemu status=$status; rejected pattern: $reject" >&2
	tail -n 320 "$log" >&2 || true
	exit 1
fi
missing=()
for marker in \
	ARGOSFS_QEMU_FULL_GUEST_BEGIN \
	ARGOSFS_ROOT_MARKER_OK \
	ARGOSFS_BIN_OK \
	ARGOSFS_HELP_OK \
	ARGOSFS_ROOT_FILE_OPS_OK \
	ARGOSFS_GUEST_FEATURES_OK \
	"$done_marker"; do
	if ! argosfs_qemu_log_has_marker "$log" "$marker"; then
		missing+=("$marker")
	fi
done
if ! argosfs_qemu_log_has_root_mount "$log"; then
	missing+=("ARGOSFS_ROOT_MOUNT fuse")
fi
if [ "${#missing[@]}" -eq 0 ]; then
	echo "QEMU full guest test passed for $arch; artifacts=$artifacts"
	exit 0
fi

echo "QEMU full guest failed; qemu status=$status; missing markers: ${missing[*]}" >&2
tail -n 320 "$log" >&2 || true
exit 1
