#!/usr/bin/env bash
set -euo pipefail

repo="$1"
profile="$2"
case "$profile" in
    debug) flags=() ;;
    release) flags=(--release) ;;
    *) echo "unsupported Cargo profile: $profile" >&2; exit 2 ;;
esac

if [[ ${ARGOSFS_CI_PREBUILT:-0} != 1 ]]; then
    cargo build --manifest-path "$repo/Cargo.toml" --bin argosfs --locked "${flags[@]}"
fi
test -x "$repo/target/$profile/argosfs" || {
    echo "missing executable: $repo/target/$profile/argosfs" >&2
    exit 1
}
