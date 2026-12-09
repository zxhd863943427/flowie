#!/bin/sh
# Build the browser version: web/pkg (flowie-app compiled to wasm with gpui_web, with its JS glue
# and types), then web/dist (the GPUI canvas page, OPFS storage worker, service worker, and wasm,
# bundled by Vite).
# Serve it with: flowie-server serve --web web/dist
# Needs the wasm32-unknown-unknown target and rustup's llvm-tools (see scripts/ci/wasm-check.sh).
set -eu
cd "$(dirname "$0")/../.."
bash scripts/ci/ensure-web-tools.sh wasm-bindgen
version=$(awk '/^name = "wasm-bindgen"$/ { getline; gsub(/version = |"/, ""); print; exit }' Cargo.lock)
for tool_bin in "$PWD/target/wasm-tools/$version/bin" "$PWD/target/wasm-tools"/binaryen-*/bin "$PWD/target/wasm-tools"/cargo-about-*/bin; do
    if [ -d "$tool_bin" ]; then
        PATH="$tool_bin:$PATH"
    fi
done
export PATH
wasm_bindgen=$(command -v wasm-bindgen)
if [ "${FLOWIE_WEB_FAST:-0}" = "1" ]; then
    export CARGO_PROFILE_RELEASE_LTO="${CARGO_PROFILE_RELEASE_LTO:-off}"
    export CARGO_PROFILE_RELEASE_CODEGEN_UNITS="${CARGO_PROFILE_RELEASE_CODEGEN_UNITS:-16}"
fi
host=$(rustc -vV | sed -n 's/^host: //p')
AR_wasm32_unknown_unknown="$(rustc --print sysroot)/lib/rustlib/$host/bin/llvm-ar" \
    cargo rustc -p flowie-app --no-default-features --lib --crate-type cdylib --target wasm32-unknown-unknown --release --locked
"$wasm_bindgen" --target web --out-dir web/pkg target/wasm32-unknown-unknown/release/flowie_app.wasm
if [ "${FLOWIE_WEB_FAST:-0}" = "1" ]; then
    echo "FLOWIE_WEB_FAST=1: skipping wasm-opt"
elif command -v wasm-opt >/dev/null 2>&1; then
    wasm-opt -Os \
        --enable-bulk-memory \
        --enable-nontrapping-float-to-int \
        --enable-sign-ext \
        --enable-mutable-globals \
        --enable-reference-types \
        --enable-simd \
        --strip-debug \
        --strip-producers \
        -o web/pkg/flowie_app_bg.wasm.opt web/pkg/flowie_app_bg.wasm
    mv web/pkg/flowie_app_bg.wasm.opt web/pkg/flowie_app_bg.wasm
elif [ -n "${CI:-}" ] || [ -n "${FLOWIE_REQUIRE_WASM_OPT:-}" ]; then
    echo "error: wasm-opt not found (install binaryen)" >&2
    exit 1
else
    echo "warning: wasm-opt not found; skipping wasm size optimization" >&2
fi
# Settings → About → Open-Source Notices: the Rust crates' licenses (cargo-about, when it is
# installed), then the npm packages' (web/scripts/notices.mjs). Kept out of git.
mkdir -p web/public
rm -f web/public/notices.txt
if command -v cargo-about >/dev/null 2>&1; then
    cargo about generate --no-default-features -c scripts/release/about.toml -m crates/flowie-app/Cargo.toml \
        scripts/release/about.hbs -o web/public/notices.txt 2>/dev/null || rm -f web/public/notices.txt
fi
if [ -f web/public/notices.txt ]; then
    {
        printf '\n================================================================================\nLucide icons\n--------------------------------------------------------------------------------\n'
        cat crates/flowie-ui/assets/icons/LICENSE
        printf '\n================================================================================\ngpui-macos (control metrics and colors)\n--------------------------------------------------------------------------------\n'
        cat crates/flowie-ui/src/ui/LICENSE-gpui-macos
        printf '\n================================================================================\nBuilt-in theme palettes\n--------------------------------------------------------------------------------\n'
        cat crates/flowie-ui/themes/LICENSE-themes
        printf '\n'
    } >> web/public/notices.txt
fi
(cd web && npm ci --no-audit --no-fund && node scripts/notices.mjs public/notices.txt && npm run check && npm run build)
echo "built web/pkg and web/dist"
