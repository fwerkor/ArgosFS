#!/usr/bin/env bash
set -euo pipefail

repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
. "$repo/scripts/qemu/lib/common.sh"
artifacts="${ARGOSFS_TEST_ARTIFACTS:-$repo/target/argosfs-test-artifacts/qemu-crash-recovery}"
mkdir -p "$artifacts"
argosfs_qemu_select_arch
argosfs_qemu_require_binary

monitor="$artifacts/qemu-monitor.sock"
monitor_log="$artifacts/qemu-monitor.log"
log1="$artifacts/qemu-crash-recovery-phase1-$arch.log"
log2="$artifacts/qemu-crash-recovery-phase2-$arch.log"
commands1="$artifacts/qemu-crash-recovery-phase1.commands"
commands2="$artifacts/qemu-crash-recovery-phase2.commands"
feeder_status_file="$artifacts/crash-phase1-feeder.status"
console_ready_file="$artifacts/crash-phase1-console-ready"
reject="${ARGOSFS_QEMU_REJECT:-Kernel panic|Bad file descriptor|argosfs-initrd: emergency|Oops:|BUG:|segfault}"
timeout_s="${ARGOSFS_QEMU_TIMEOUT:-1800}"
console_timeout_s="${ARGOSFS_QEMU_CRASH_CONSOLE_TIMEOUT:-600}"
done_marker="ARGOSFS_QEMU_CRASH_RECOVERY_DONE"

disks=()
for idx in 0 1 2 3; do
  disk="$artifacts/crash-$idx.img"
  qemu-img create -f raw "$disk" "${ARGOSFS_QEMU_CRASH_DISK_SIZE:-128M}" >/dev/null
  disks+=("$disk")
done

cat >"$commands1" <<'CMDS'
set -eu
echo ARGOSFS_QEMU_CRASH_RECOVERY_PHASE1_BEGIN
awk '$2=="/"{print "ARGOSFS_ROOT_MOUNT_PHASE1 " $1 " " $3 " " $4; exit}' /proc/mounts
test -e /run/argosfs-root-active && echo ARGOSFS_CRASH_ROOT_MARKER_PHASE1_OK
echo ARGOSFS_WAIT_CRASH_HOTPLUG
for dev in /dev/vdb /dev/vdc /dev/vdd /dev/vde; do
  name="${dev##*/}"
  for i in $(seq 1 60); do [ -b "$dev" ] && [ -e "/sys/class/block/$name" ] && break; sleep 1; done
  test -b "$dev"
  test -e "/sys/class/block/$name"
done
base=/tmp/argosfs-crash-base
out=/tmp/argosfs-crash-out
rm -rf "$base" "$out"
mkdir -p "$base/data" "$out"
printf 'before certified recovery\n' >"$base/data/crash.txt"
devs=/dev/vdb,/dev/vdc,/dev/vdd
all_devs=$devs,/dev/vde
argosfs mkfs --backend raw --devices "$devs" --k 2 --m 1 --compression zstd --pool-name crash-root >/tmp/argosfs-crash-mkfs.json
argosfs import-tree --backend raw --devices "$devs" "$base" /
mnt=/tmp/argosfs-raw-crash-mount
mkdir -p "$mnt"
argosfs managed mount --devices "$devs" --write "$mnt" >/tmp/argosfs-raw-crash-mount.log 2>&1 &
mount_pid=$!
for i in $(seq 1 60); do
  grep -q " $mnt " /proc/mounts && break
  kill -0 "$mount_pid"
  sleep 1
done
grep -q " $mnt " /proc/mounts
# Confirm a durable atomic replacement before killing the actual raw mount.
printf 'acknowledged raw replacement\n' >"$mnt/data/next"
sync
mv "$mnt/data/next" "$mnt/data/ack"
sync
(
  i=0
  while true; do
    dd if=/dev/zero of="$mnt/data/dirty-$((i % 4))" bs=64K count=32 conv=fsync 2>/dev/null || exit 1
    echo "$i" >/tmp/argosfs-raw-crash-progress
    i=$((i + 1))
  done
) &
writer_pid=$!
for i in $(seq 1 60); do
  [ -s /tmp/argosfs-raw-crash-progress ] && break
  kill -0 "$writer_pid"
  sleep 1
done
test -s /tmp/argosfs-raw-crash-progress
kill -0 "$mount_pid"
kill -KILL "$mount_pid"
status=0
wait "$mount_pid" || status=$?
test "$status" -eq 137
kill "$writer_pid" 2>/dev/null || true
wait "$writer_pid" 2>/dev/null || true
umount -l "$mnt"
echo ARGOSFS_RAW_CRASH_INJECTED_OK
# Reopen and verify the durable prefix before any topology operation.
argosfs fsck --backend raw --devices "$devs" >/tmp/argosfs-crash-fsck-before-add.json
argosfs export-tree --backend raw --devices "$devs" "$out"
grep -q 'before certified recovery' "$out/data/crash.txt"
grep -q 'acknowledged raw replacement' "$out/data/ack"
rm -rf "$out"
mkdir "$out"
argosfs add-device --backend raw --devices "$devs" --device /dev/vde >/tmp/argosfs-crash-add.json
argosfs list-devices --backend raw --devices "$all_devs" >/tmp/argosfs-crash-devices-after-recovery.json
grep -q '"disk-0003"' /tmp/argosfs-crash-devices-after-recovery.json
argosfs fsck --backend raw --devices "$all_devs" >/tmp/argosfs-crash-fsck.json
argosfs export-tree --backend raw --devices "$all_devs" "$out"
grep -q 'before certified recovery' "$out/data/crash.txt"
grep -q 'acknowledged raw replacement' "$out/data/ack"
echo ARGOSFS_RAW_CERTIFIED_RECOVERY_OK
mkdir -p /root/argosfs-hardkill
printf 'hardkill persistent baseline\n' | dd of=/root/argosfs-hardkill/marker.txt conv=fsync 2>/dev/null
echo ARGOSFS_READY_FOR_HOST_KILL
i=0
while true; do
  slot=$((i % 4))
  dd if=/dev/zero of="/root/argosfs-hardkill/dirty-$slot.bin" bs=64K count=64 2>/dev/null
  i=$((i + 1))
done
CMDS

cat >"$commands2" <<'CMDS'
set -eu
echo ARGOSFS_QEMU_CRASH_RECOVERY_PHASE2_BEGIN
awk '$2=="/"{print "ARGOSFS_ROOT_MOUNT_PHASE2 " $1 " " $3 " " $4; exit}' /proc/mounts
test -e /run/argosfs-root-active && echo ARGOSFS_CRASH_ROOT_MARKER_PHASE2_OK
grep -q 'hardkill persistent baseline' /root/argosfs-hardkill/marker.txt
echo ARGOSFS_HARDKILL_ROOT_REBOOT_OK
mkdir -p /root/argosfs-hardkill/after-recovery
printf 'after recovery write\n' | dd of=/root/argosfs-hardkill/after-recovery/payload.txt conv=fsync 2>/dev/null
grep -q 'after recovery write' /root/argosfs-hardkill/after-recovery/payload.txt
echo ARGOSFS_QEMU_CRASH_RECOVERY_DONE
poweroff -f || reboot -f || halt -f
CMDS

qemu_device_add() {
  local idx="$1" path="$2"
  local bus_arg rom_arg
  argosfs_qemu_monitor_command "$monitor" \
    "drive_add 0 if=none,file=$path,format=raw,id=crash$idx" "$monitor_log" || return
  bus_arg="$(argosfs_qemu_hotplug_bus_arg crash "$idx")"
  rom_arg=""
  [ "$arch" != "arm64" ] || rom_arg=",romfile="
  argosfs_qemu_monitor_command "$monitor" \
    "device_add virtio-blk-pci,drive=crash$idx,id=crashdisk$idx${bus_arg}${rom_arg}" "$monitor_log" || return
}

run_phase1_until_kill_marker() {
  rm -f "$monitor"
  argosfs_qemu_build_args
  argosfs_qemu_add_hotplug_ports 4 crash
  qemu_args+=(-monitor "unix:$monitor,server,nowait")
  : >"$monitor_log"
  : >"$log1"
  rm -f "$feeder_status_file" "$console_ready_file"
  local restore_errexit=0
  case $- in
    *e*) restore_errexit=1 ;;
  esac
  set +e
  # QEMU output is intentionally polled while this pipeline appends to the log.
  # shellcheck disable=SC2094
  {
    (
      feeder_status=0
      argosfs_qemu_wait_console_ready "$log1" 1 "$console_timeout_s" "$reject" "crash-recovery phase1 console prompt" 1 || feeder_status=$?
      if [ "$feeder_status" -eq 0 ]; then
        : >"$console_ready_file"
        argosfs_qemu_stream_script "$commands1" 1 /tmp/argosfs-qemu-crash-phase1.sh "$log1" || feeder_status=$?
      fi
      if [ "$feeder_status" -eq 0 ]; then
        argosfs_qemu_wait_log_marker "$log1" ARGOSFS_WAIT_CRASH_HOTPLUG 300 || feeder_status=$?
      fi
      if [ "$feeder_status" -eq 0 ]; then
        argosfs_qemu_wait_monitor "$monitor" 60 || feeder_status=$?
      fi
      if [ "$feeder_status" -eq 0 ]; then
        idx=0
        for disk in "${disks[@]}"; do
          if ! qemu_device_add "$idx" "$disk"; then
            feeder_status=1
            break
          fi
          idx=$((idx + 1))
        done
      fi
      printf '%s\n' "$feeder_status" >"$feeder_status_file"
    )
  } | timeout --kill-after="${ARGOSFS_QEMU_KILL_AFTER:-10}" "$timeout_s" "$qemu_bin" "${qemu_args[@]}" >"$log1" 2>&1 &
  qemu_pid=$!
  deadline=$((SECONDS + timeout_s))
  wait_status=1
  while [ "$SECONDS" -lt "$deadline" ]; do
    if grep -Eiq "$reject" "$log1" 2>/dev/null; then wait_status=2; break; fi
    if [ -s "$feeder_status_file" ] && [ "$(cat "$feeder_status_file")" -ne 0 ]; then wait_status=4; break; fi
    if argosfs_qemu_log_has_marker "$log1" ARGOSFS_READY_FOR_HOST_KILL; then wait_status=0; break; fi
    if ! kill -0 "$qemu_pid" 2>/dev/null; then wait_status=3; break; fi
    sleep 1
  done
  if kill -0 "$qemu_pid" 2>/dev/null; then
    argosfs_qemu_kill_tree "$qemu_pid"
  fi
  wait "$qemu_pid" >/dev/null 2>&1 || true
  argosfs_qemu_wait_process_gone "$qemu_pid" 30 || true
  if [ "$restore_errexit" -eq 1 ]; then
    set -e
  fi
  return "$wait_status"
}

run_phase2() {
  argosfs_qemu_build_args
  # shellcheck disable=SC2317 # Invoked indirectly by argosfs_qemu_run_with_feeder.
  crash_phase2_feeder() {
    set -e
    argosfs_qemu_wait_console_ready "$log2" 1 "$console_timeout_s" "$reject" "crash-recovery phase2 console prompt" 1
    argosfs_qemu_stream_script "$commands2" 1 /tmp/argosfs-qemu-crash-phase2.sh "$log2"
  }
  argosfs_qemu_run_with_feeder "$log2" "$timeout_s" crash_phase2_feeder "$qemu_bin" "${qemu_args[@]}"
  [ "$ARGOSFS_QEMU_FEEDER_STATUS" -eq 0 ] || return "$ARGOSFS_QEMU_FEEDER_STATUS"
  return "$ARGOSFS_QEMU_STATUS"
}

# Retry only the pre-script phase1 console startup. Retrying after the
# guest workload begins could hide a real storage failure or repeat mutations.
phase1_attempts="${ARGOSFS_QEMU_PHASE1_CONSOLE_ATTEMPTS:-2}"
case "$phase1_attempts" in
  ''|*[!0-9]*|0)
    echo "ARGOSFS_QEMU_PHASE1_CONSOLE_ATTEMPTS must be a positive integer" >&2
    exit 2
    ;;
esac

phase1_attempt=1
while true; do
  set +e
  run_phase1_until_kill_marker
  phase1_status=$?
  set -e
  if [ "$phase1_status" -eq 0 ]; then
    break
  fi

  feeder_status=""
  [ -s "$feeder_status_file" ] && feeder_status="$(cat "$feeder_status_file")"
  if [ "$phase1_status" -ne 4 ] || grep -Eiq "$reject" "$log1" || [ "$phase1_attempt" -ge "$phase1_attempts" ] || [ -e "$console_ready_file" ] || [ "$feeder_status" != "1" ]; then
    echo "QEMU crash recovery phase1 failed before host kill" >&2
    tail -n 500 "$log1" >&2 || true
    exit 1
  fi

  cp "$log1" "${log1%.log}-console-attempt-$phase1_attempt.log"
  echo "QEMU crash recovery $arch console did not become ready; retrying phase1 ($phase1_attempt/$phase1_attempts)" >&2
  phase1_attempt=$((phase1_attempt + 1))
done
if ! argosfs_qemu_log_has_marker "$log1" ARGOSFS_RAW_CRASH_INJECTED_OK || ! argosfs_qemu_log_has_marker "$log1" ARGOSFS_RAW_CERTIFIED_RECOVERY_OK; then
  echo "QEMU crash recovery phase1 missed raw certified recovery markers" >&2
  tail -n 500 "$log1" >&2 || true
  exit 1
fi
if grep -Eiq "$reject" "$log1"; then
  echo "QEMU crash recovery phase1 rejected pattern: $reject" >&2
  tail -n 500 "$log1" >&2 || true
  exit 1
fi

if ! run_phase2; then
  echo "QEMU crash recovery phase2 failed" >&2
  tail -n 500 "$log2" >&2 || true
  exit 1
fi
if grep -Eiq "$reject" "$log2"; then
  echo "QEMU crash recovery phase2 rejected pattern: $reject" >&2
  tail -n 500 "$log2" >&2 || true
  exit 1
fi
missing=()
for marker in ARGOSFS_QEMU_CRASH_RECOVERY_PHASE2_BEGIN ARGOSFS_CRASH_ROOT_MARKER_PHASE2_OK ARGOSFS_HARDKILL_ROOT_REBOOT_OK "$done_marker"; do
  argosfs_qemu_log_has_marker "$log2" "$marker" || missing+=("$marker")
done
argosfs_qemu_log_has_root_mount "$log2" ARGOSFS_ROOT_MOUNT_PHASE2 || missing+=("ARGOSFS_ROOT_MOUNT_PHASE2 fuse")
if [ "${#missing[@]}" -eq 0 ]; then
  echo "QEMU crash recovery test passed for $arch; artifacts=$artifacts"
  exit 0
fi

echo "QEMU crash recovery failed; missing markers: ${missing[*]}" >&2
tail -n 500 "$log2" >&2 || true
exit 1
