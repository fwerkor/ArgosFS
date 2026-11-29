#!/usr/bin/env bash
# Host-volume CLI feature matrix.
#
# A host volume is a segmented pool whose members are sparse files under
# `ROOT/.argosfs/host`. This exercises the operations that reach it through the
# certified engine: formatting, namespace tools, extended attributes, ACLs,
# snapshots, encryption including conversion of existing plaintext, and the
# maintenance entry points.
set -euo pipefail

repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)"
artifacts="${ARGOSFS_TEST_ARTIFACTS:-$repo/target/argosfs-test-artifacts/cli-features}"
rm -rf "$artifacts"
mkdir -p "$artifacts"/{src,out,keys,logs}

cargo build --manifest-path "$repo/Cargo.toml" --bin argosfs --locked
argosfs="$repo/target/debug/argosfs"
volume="$artifacts/volume"
key_file="$artifacts/keys/argosfs.key"
printf 'argosfs-ci-feature-key\n' >"$key_file"
chmod 0600 "$key_file"

python3 - <<'PY' "$artifacts/src"
from pathlib import Path
import random
import sys
root = Path(sys.argv[1])
(root / "small.txt").write_text("ArgosFS CLI feature test\n" * 32, encoding="utf-8")
(root / "compressible.bin").write_bytes(b"argosfs-compressible-block\n" * 2048)
rng = random.Random(0xA2605F5)
(root / "random.bin").write_bytes(bytes(rng.getrandbits(8) for _ in range(64 * 1024)))
PY

# Format a three-member host volume; the metadata is the segmented format.
"$argosfs" mkfs "$volume" --disks 3 --k 2 --m 1 >"$artifacts/logs/mkfs.json"
python3 - <<'PY' "$volume"
import json, sys
from pathlib import Path
root = Path(sys.argv[1])
for index in range(3):
    if not (root / f".argosfs/host/disk-{index:04}.img").is_file():
        raise SystemExit(f"missing member image {index}")
if (root / ".argosfs/meta.json").exists():
    raise SystemExit("retired directory metadata was written")
PY

"$argosfs" mkdir "$volume" /data
"$argosfs" put "$volume" "$artifacts/src/small.txt" /data/small.txt
"$argosfs" put "$volume" "$artifacts/src/compressible.bin" /data/compressible.bin
"$argosfs" put "$volume" "$artifacts/src/random.bin" /data/random.bin
"$argosfs" ls "$volume" /data --json >"$artifacts/logs/ls-data.json"
"$argosfs" stat "$volume" /data/small.txt >"$artifacts/logs/stat-small.json"
"$argosfs" cat "$volume" /data/small.txt >"$artifacts/out/cat-small.txt"
"$argosfs" get "$volume" /data/random.bin "$artifacts/out/random.bin"
cmp "$artifacts/src/small.txt" "$artifacts/out/cat-small.txt"
cmp "$artifacts/src/random.bin" "$artifacts/out/random.bin"

# Namespace and metadata operations.
"$argosfs" symlink "$volume" /data/small.txt /data/small.symlink
"$argosfs" cat "$volume" /data/small.symlink >"$artifacts/out/symlink-small.txt"
"$argosfs" rename "$volume" /data/small.symlink /data/small.renamed-link
"$argosfs" chmod "$volume" /data/small.txt 600
"$argosfs" truncate "$volume" /data/small.txt 12
"$argosfs" cat "$volume" /data/small.txt >"$artifacts/out/small-truncated.txt"
test "$(wc -c <"$artifacts/out/small-truncated.txt")" -eq 12
"$argosfs" rm "$volume" /data/small.renamed-link
"$argosfs" mknod "$volume" /data/compat.fifo --mode 010600 --rdev 0
"$argosfs" stat "$volume" /data/compat.fifo >"$artifacts/logs/stat-fifo.json"
"$argosfs" rm "$volume" /data/compat.fifo

# Snapshots capture the namespace; the original data stays readable.
"$argosfs" snapshot "$volume" ci-snapshot >"$artifacts/logs/snapshot.txt"
cmp "$artifacts/src/random.bin" <("$argosfs" cat "$volume" /data/random.bin)

# POSIX and NFSv4 ACLs.
"$argosfs" set-posix-acl "$volume" /data/random.bin 'user::rw-,group::r--,mask::r--,other::---'
"$argosfs" get-posix-acl "$volume" /data/random.bin >"$artifacts/logs/random.posix-acl"
"$argosfs" set-posix-acl "$volume" /data 'user::rwx,group::r-x,mask::r-x,other::---' --default-acl
"$argosfs" get-posix-acl "$volume" /data --default-acl >"$artifacts/logs/data.default-posix-acl"
cat >"$artifacts/logs/nfs4-acl.json" <<'JSON'
{"entries":[{"ace_type":"allow","principal":"EVERYONE@","flags":[],"permissions":["read"]}]}
JSON
"$argosfs" set-nfs4-acl "$volume" /data/random.bin "@$artifacts/logs/nfs4-acl.json"
"$argosfs" get-nfs4-acl "$volume" /data/random.bin >"$artifacts/logs/random.nfs4-acl.json"

# Quotas.
"$argosfs" set-quota "$volume" /data 1048576 >"$artifacts/logs/set-quota.json"
"$argosfs" quota "$volume" /data >"$artifacts/logs/quota.json"
"$argosfs" clear-quota "$volume" /data >"$artifacts/logs/clear-quota.json"

# Maintenance entry points all speak the certified graph.
"$argosfs" fsck "$volume" >"$artifacts/logs/fsck-readonly.json"
"$argosfs" replay-journal "$volume" >"$artifacts/logs/replay.json"
python3 - <<'PY' "$artifacts/logs/replay.json"
import json, sys
from pathlib import Path
report = json.loads(Path(sys.argv[1]).read_text())
if report.get("metadata_source") != "certified-root":
    raise SystemExit("replay did not report the certified root")
PY
"$argosfs" autopilot "$volume" --once --dry-run >"$artifacts/logs/autopilot-dry-run.txt"
"$argosfs" autopilot "$volume" --once --explain --json >"$artifacts/logs/autopilot-explain.json"
"$argosfs" scrub "$volume" >"$artifacts/logs/scrub.json"
"$argosfs" rebalance "$volume" >"$artifacts/logs/rebalance.json"
"$argosfs" health "$volume" --json >"$artifacts/logs/health.json"
"$argosfs" inspect-pool --pool-config <(printf '{"backend":"loop","images":[]}') >/dev/null 2>&1 || true

# Encrypting a populated volume converts the existing plaintext in place.
"$argosfs" enable-encryption "$volume" --key-file "$key_file" >"$artifacts/logs/enable-encryption.json"
python3 - <<'PY' "$artifacts/logs/enable-encryption.json"
import json, sys
from pathlib import Path
report = json.loads(Path(sys.argv[1]).read_text())
if not report.get("encryption_enabled"):
    raise SystemExit("encryption did not become enabled")
if int(report.get("rewritten_objects", 0)) < 1:
    raise SystemExit("conversion did not rewrite any plaintext object")
if int(report.get("damaged_objects", 0)) != 0:
    raise SystemExit("conversion reported damage")
PY
python3 - <<'PY' "$volume" "$key_file"
import json, sys
from pathlib import Path
root, key = Path(sys.argv[1]), sys.argv[2]
pool = root / ".argosfs/host"
if not any(pool.iterdir()):
    raise SystemExit("host member images disappeared")
json.dump(
    {"backend": "host", "images": [str(root)], "key_files": {"1": key}},
    open(root.parent / "pool-key.json", "w"),
)
PY
# Reading without the key must fail; with it, the original bytes come back.
if "$argosfs" cat "$volume" /data/compressible.bin >/dev/null 2>"$artifacts/logs/no-key.err"; then
  echo "encrypted volume was readable without the key" >&2
  exit 1
fi
"$argosfs" put "$artifacts/pool-key.json" "$artifacts/src/small.txt" /data/kept.txt
cmp "$artifacts/src/compressible.bin" <("$argosfs" cat "$artifacts/pool-key.json" /data/compressible.bin)
# A second enable is refused; rotation is the explicit command.
if "$argosfs" enable-encryption "$volume" --key-file "$key_file" >/dev/null 2>&1; then
  echo "enable-encryption succeeded twice" >&2
  exit 1
fi
# A host volume exposes its members as images, so key management goes through
# the managed family with the member paths the formatter created. Rotation
# needs both the old and the new material unlocked.
members="$(printf '%s,' "$volume"/.argosfs/host/disk-*.img)"
members="${members%,}"
printf 'argosfs-rotated-key\n' >"$artifacts/keys/rotated.key"
chmod 0600 "$artifacts/keys/rotated.key"
"$argosfs" managed add-key-epoch --images "$members" \
  --key-file "1=$key_file" "$artifacts/keys/rotated.key" >"$artifacts/logs/add-key-epoch.json"
python3 - <<'PY2' "$artifacts/logs/add-key-epoch.json"
import json, sys
from pathlib import Path
epoch = json.loads(Path(sys.argv[1]).read_text())
if int(epoch) != 2:
    raise SystemExit(f"unexpected rotated epoch {epoch}")
PY2
# The refreshed volume still needs both epochs unlocked to be read.
python3 - <<'PY2' "$volume" "$key_file" "$artifacts/keys/rotated.key"
import json, sys
from pathlib import Path
root, old, new = Path(sys.argv[1]), sys.argv[2], sys.argv[3]
json.dump(
    {"backend": "host", "images": [str(root)], "key_files": {"1": old, "2": new}},
    open(root.parent / "rotated.json", "w"),
)
PY2
cmp "$artifacts/src/compressible.bin" <("$argosfs" cat "$artifacts/rotated.json" /data/compressible.bin)

# Tree import and export through the same engine.
mkdir -p "$artifacts/tree/nested"
printf 'tree import\n' >"$artifacts/tree/file.txt"
printf 'nested\n' >"$artifacts/tree/nested/file.txt"
selector="$artifacts/rotated.json"
"$argosfs" import-tree "$selector" "$artifacts/tree" /tree >"$artifacts/logs/import-tree.json"
"$argosfs" export-tree "$selector" "$artifacts/out/export" >"$artifacts/logs/export-tree.json"
cmp "$artifacts/tree/file.txt" "$artifacts/out/export/tree/file.txt"
cmp "$artifacts/tree/nested/file.txt" "$artifacts/out/export/tree/nested/file.txt"

# A populated volume is never overwritten by a second format.
if "$argosfs" mkfs "$volume" --disks 3 --k 2 --m 1 >/dev/null 2>&1; then
  echo "mkfs overwrote a populated host volume" >&2
  exit 1
fi

echo "ArgosFS host CLI feature test passed; artifacts=$artifacts"
