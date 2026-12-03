#!/usr/bin/env bash
set -euo pipefail

profile="$1"
lib_tests="$2"
output="$3"
mkdir -p "$output"

case "$profile" in
    debug) flags=() ;;
    release) flags=(--release) ;;
    ztest)
        cargo build --manifest-path ztest/Cargo.toml --locked --release
        tar -czf "$output/host-build.tar.gz" ztest/target/release/argosfs-ztest
        exit 0
        ;;
    *) echo "unsupported Cargo profile: $profile" >&2; exit 2 ;;
esac

cargo build --locked --bin argosfs "${flags[@]}"
tar -czf "$output/host-build.tar.gz" "target/$profile/argosfs"
if [[ "$lib_tests" == true ]]; then
    binary=$(cargo test --locked --lib --no-run "${flags[@]}" --message-format=json |
        python3 -c '
import json
import sys
executables = []
for line in sys.stdin:
    item = json.loads(line)
    if item.get("reason") == "compiler-artifact" and item["profile"]["test"] and item.get("executable"):
        executables.append(item["executable"])
if len(executables) != 1:
    raise SystemExit(f"expected one library test executable, got {executables}")
print(executables[0])
')
    install -m 0755 "$binary" "target/$profile/ci-lib-tests"
    tar -czf "$output/lib-tests.tar.gz" "target/$profile/ci-lib-tests"
fi
