#!/usr/bin/env bash
set -euo pipefail

repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
mkdir -p "$tmp/src" "$tmp/atest/src" "$tmp/restored" "$tmp/no-cargo"
cd "$tmp"
cat > Cargo.toml <<'TOML'
[package]
name = "argosfs"
version = "0.1.0"
edition = "2021"
[workspace]
exclude = ["atest"]
TOML
printf 'fn main() { println!("host fixture"); }\n' > src/main.rs
printf '#[test] fn fixture() { assert_eq!(2 + 2, 4); }\n' > src/lib.rs
cat > atest/Cargo.toml <<'TOML'
[package]
name = "argosfs-atest"
version = "0.1.0"
edition = "2021"
[[bin]]
name = "atest"
path = "src/main.rs"
TOML
printf 'fn main() { println!("atest fixture"); }\n' > atest/src/main.rs
cargo generate-lockfile --offline
cargo generate-lockfile --offline --manifest-path atest/Cargo.toml
for profile in debug release atest; do
    "$repo/scripts/ci/build-host-artifact.sh" "$profile" true "$tmp/$profile"
    tar -xzf "$tmp/$profile/host-build.tar.gz" -C "$tmp/restored"
    if [[ "$profile" != atest ]]; then
        tar -xzf "$tmp/$profile/lib-tests.tar.gz" -C "$tmp/restored"
        "$tmp/restored/target/$profile/argosfs" | grep -Fx "host fixture"
        "$tmp/restored/target/$profile/ci-lib-tests" fixture | grep -F "1 passed; 0 failed"
    else
        "$tmp/restored/atest/target/release/atest" | grep -Fx "atest fixture"
    fi
done
# A consumer must not call Cargo or accept a missing artifact.
printf '#!/bin/sh\nexit 99\n' > "$tmp/no-cargo/cargo"
chmod +x "$tmp/no-cargo/cargo"
export PATH="$tmp/no-cargo:$PATH"
export ARGOSFS_CI_PREBUILT=1
"$repo/scripts/ci/ensure-host-binary.sh" "$tmp/restored" debug
"$repo/scripts/ci/ensure-host-binary.sh" "$tmp/restored" release
rm "$tmp/restored/target/debug/argosfs"
if "$repo/scripts/ci/ensure-host-binary.sh" "$tmp/restored" debug; then
    echo "missing prebuilt binary was accepted" >&2
    exit 1
fi
echo "shared host artifact round trip passed"
