#!/bin/sh
# Run flowie-wasm's tests compiled to wasm, under Node: the outline, SQLite and sync engine as
# the browser runs them. Needs Node, the wasm32-unknown-unknown target and rustup's
# llvm-tools (SQLite's C code is archived with llvm-ar; the system ar can't index wasm). The
# wasm-bindgen test runner matching Cargo.lock is installed under target/ when missing.
set -eu
cd "$(dirname "$0")/../.."
bash scripts/ci/ensure-web-tools.sh wasm-bindgen
version=$(awk '/^name = "wasm-bindgen"$/ { getline; gsub(/version = |"/, ""); print; exit }' Cargo.lock)
if command -v wasm-bindgen-test-runner >/dev/null 2>&1 && [ "$(wasm-bindgen --version 2>/dev/null || true)" = "wasm-bindgen $version" ]; then
    runner=$(command -v wasm-bindgen-test-runner)
else
    runner="$PWD/target/wasm-tools/$version/bin/wasm-bindgen-test-runner"
fi
host=$(rustc -vV | sed -n 's/^host: //p')
ar="$(rustc --print sysroot)/lib/rustlib/$host/bin/llvm-ar"
[ -x "$ar" ] || { echo "llvm-ar missing: rustup component add llvm-tools" >&2; exit 1; }
AR_wasm32_unknown_unknown="$ar" CARGO_TARGET_WASM32_UNKNOWN_UNKNOWN_RUNNER="$runner" \
    cargo test -p flowie-wasm --target wasm32-unknown-unknown --locked
