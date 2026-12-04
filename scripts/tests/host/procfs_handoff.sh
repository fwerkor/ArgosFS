#!/usr/bin/env bash
# A root FUSE daemon must authenticate non-root requests after initramfs
# moves procfs into the real root. Keep the move isolated from the host.
set -euo pipefail
binary="$(realpath "${1:?usage: procfs_handoff.sh ARGOSFS_BINARY}")"
if [[ $(id -u) != 0 ]]; then
    exec sudo "$0" "$binary"
fi
exec unshare --mount --propagation private bash -s -- "$binary" <<'INNER'
set -euo pipefail
binary="$1"
d="$(mktemp -d)"
pid=""
moved=0
cleanup() {
    if (( moved )); then mount --move "$d/proc" /proc || true; fi
    if mountpoint -q "$d/mnt"; then umount "$d/mnt" || umount -l "$d/mnt"; fi
    if [[ -n "$pid" ]]; then kill "$pid" 2>/dev/null || true; wait "$pid" 2>/dev/null || true; fi
    rm -rf "$d"
}
trap cleanup EXIT
chmod 755 "$d"
mkdir -p "$d/src/sbin" "$d/src/tmp/run/ubus" "$d/src/dev" "$d/src/proc" "$d/src/run" "$d/src/sys" "$d/mnt" "$d/proc"
chmod 755 "$d/src" "$d/src/sbin" "$d/src/tmp" "$d/src/tmp/run"
printf '#!/bin/sh\nexit 0\n' > "$d/src/sbin/init"
chmod 755 "$d/src/sbin/init"
printf 'group-only\n' > "$d/src/group-file"
chown 0:82 "$d/src/group-file"
chmod 640 "$d/src/group-file"
chown 81:81 "$d/src/tmp/run/ubus"
"$binary" mkfs --backend loop --images "$d/disk.img" --k 1 --m 0 --image-size 67108864 --pool-name root >/dev/null
"$binary" import-tree --backend loop --images "$d/disk.img" "$d/src" /
for mode in rw ro; do
    "$binary" mount-root --backend loop --images "$d/disk.img" --target "$d/mnt" --mode "$mode" --foreground -o allow_other >"$d/mount.log" 2>&1 &
    pid=$!
    for _ in $(seq 1 100); do
        if mountpoint -q "$d/mnt"; then break; fi
        if ! kill -0 "$pid"; then cat "$d/mount.log"; exit 1; fi
        sleep .1
    done
    mountpoint -q "$d/mnt" || { cat "$d/mount.log"; exit 1; }
    # Do not prime the non-root credential lookup before the handoff.
    mount --move /proc "$d/proc"
    moved=1
    test ! -e /proc/self/status
    setpriv --reuid=81 --regid=81 --groups=82 "$d/mnt/sbin/init"
    test "$(setpriv --reuid=81 --regid=81 --groups=82 cat "$d/mnt/group-file")" = group-only
    if setpriv --reuid=83 --regid=83 --clear-groups cat "$d/mnt/group-file" 2>/dev/null; then
        echo "unexpected read without supplementary group" >&2
        exit 1
    fi
    if [[ "$mode" = rw ]]; then
        setpriv --reuid=81 --regid=81 --clear-groups python3 -c 'import socket,sys; s=socket.socket(socket.AF_UNIX); s.bind(sys.argv[1]); s.close()' "$d/mnt/tmp/run/ubus/ubus.sock"
    fi
    mount --move "$d/proc" /proc
    moved=0
    umount "$d/mnt"
    wait "$pid"
    pid=""
done
echo 'procfs handoff regression passed (rw and ro)'
INNER
