#!/usr/bin/env bash
# Ensure prebuilt WebAssembly build/test tools (wasm-bindgen, wasm-opt, cargo-about) are
# available under target/wasm-tools/ (or already on PATH with matching versions), verifying
# SHA-256 checksums before extracting.
#
# Usage:
#   scripts/ci/ensure-web-tools.sh [wasm-bindgen|wasm-opt|cargo-about]...
# Defaults to: wasm-bindgen.
set -euo pipefail
cd "$(dirname "$0")/../.."

BINARYEN_VERSION="version_134.a"
CARGO_ABOUT_VERSION="0.9.3"
CLEANUP_DIRS=()

cleanup() {
  if [ ${#CLEANUP_DIRS[@]} -gt 0 ]; then
    rm -rf "${CLEANUP_DIRS[@]}"
  fi
}
trap cleanup EXIT

make_tmp_dir() {
  local dir
  dir=$(mktemp -d)
  CLEANUP_DIRS+=("$dir")
  printf '%s\n' "$dir"
}

sha256_verify() {
  local expected="$1" file="$2"
  if command -v sha256sum >/dev/null 2>&1; then
    printf '%s  %s\n' "$expected" "$file" | sha256sum -c - >/dev/null
  elif command -v shasum >/dev/null 2>&1; then
    printf '%s  %s\n' "$expected" "$file" | shasum -a 256 -c - >/dev/null
  else
    echo "ensure-web-tools: neither sha256sum nor shasum found" >&2
    return 1
  fi
}

export_bin_dir() {
  local dir="$1"
  if [ -n "${GITHUB_PATH:-}" ]; then
    printf '%s\n' "$dir" >> "$GITHUB_PATH"
  fi
}

ensure_wasm_bindgen() {
  local version
  version=$(awk '/^name = "wasm-bindgen"$/ { getline; gsub(/version = |"/, ""); print; exit }' Cargo.lock)
  [ -n "$version" ] || { echo "ensure-web-tools: wasm-bindgen not found in Cargo.lock" >&2; return 1; }

  if command -v wasm-bindgen >/dev/null 2>&1 \
      && command -v wasm-bindgen-test-runner >/dev/null 2>&1 \
      && [ "$(wasm-bindgen --version 2>/dev/null || true)" = "wasm-bindgen $version" ]; then
    return 0
  fi

  local root="$PWD/target/wasm-tools/$version"
  local bin_dir="$root/bin"
  if [ -x "$bin_dir/wasm-bindgen" ] && [ -x "$bin_dir/wasm-bindgen-test-runner" ]; then
    export_bin_dir "$bin_dir"
    return 0
  fi

  local os arch target=""
  os=$(uname -s)
  arch=$(uname -m)
  case "$os/$arch" in
    Linux/x86_64) target="x86_64-unknown-linux-musl" ;;
    Linux/aarch64|Linux/arm64) target="aarch64-unknown-linux-gnu" ;;
    Darwin/arm64|Darwin/aarch64) target="aarch64-apple-darwin" ;;
    Darwin/x86_64) target="x86_64-apple-darwin" ;;
  esac

  if [ -n "$target" ]; then
    local base="wasm-bindgen-$version-$target"
    local url="https://github.com/wasm-bindgen/wasm-bindgen/releases/download/$version/$base.tar.gz"
    local tmp
    tmp=$(make_tmp_dir)
    if curl --proto '=https' --tlsv1.2 -fsSL --retry 5 -o "$tmp/$base.tar.gz" "$url" \
        && curl --proto '=https' --tlsv1.2 -fsSL --retry 5 -o "$tmp/$base.tar.gz.sha256sum" "$url.sha256sum"; then
      local expected
      expected=$(awk '{print $1; exit}' "$tmp/$base.tar.gz.sha256sum")
      if [ -n "$expected" ] && sha256_verify "$expected" "$tmp/$base.tar.gz"; then
        tar -xzf "$tmp/$base.tar.gz" -C "$tmp"
        mkdir -p "$bin_dir"
        for tool in wasm-bindgen wasm-bindgen-test-runner wasm2es6js; do
          if [ -f "$tmp/$base/$tool" ]; then
            mv "$tmp/$base/$tool" "$bin_dir/$tool"
            chmod +x "$bin_dir/$tool"
          fi
        done
        export_bin_dir "$bin_dir"
        return 0
      fi
    fi
    echo "ensure-web-tools: prebuilt wasm-bindgen $version unavailable, falling back to cargo install" >&2
  fi

  cargo install wasm-bindgen-cli --version "$version" --locked --root "$root"
  export_bin_dir "$bin_dir"
}

ensure_wasm_opt() {
  if command -v wasm-opt >/dev/null 2>&1; then
    return 0
  fi

  local root="$PWD/target/wasm-tools/binaryen-$BINARYEN_VERSION"
  local bin_dir="$root/bin"
  if [ -x "$bin_dir/wasm-opt" ]; then
    export_bin_dir "$bin_dir"
    return 0
  fi

  local os arch slug="" sha=""
  os=$(uname -s)
  arch=$(uname -m)
  case "$os/$arch" in
    Linux/x86_64)
      slug="x86_64-linux"
      sha="1d36402f83ccef82f7d53ed5cc4a1f55b73b4e9e141e469397cdcdc33d46f6dd"
      ;;
    Linux/aarch64|Linux/arm64)
      slug="aarch64-linux"
      sha="9dee1c7735f4aaff2a18bd62b6087147f49dff66e709de436ffa7560a208c4df"
      ;;
    Darwin/arm64|Darwin/aarch64)
      slug="arm64-macos"
      sha="59b85a599916ea2956cf2cd83d7daf26911b3aa695c2102bb1daf39b818d732c"
      ;;
    Darwin/x86_64)
      slug="x86_64-macos"
      sha="d79456af91d338282f04bce729445c84da569442b91fb1f0eab2c94175ed99ac"
      ;;
    *)
      echo "ensure-web-tools: unsupported platform $os/$arch for prebuilt wasm-opt" >&2
      return 1
      ;;
  esac

  local archive="binaryen-$BINARYEN_VERSION-$slug.tar.gz"
  local url="https://github.com/WebAssembly/binaryen/releases/download/$BINARYEN_VERSION/$archive"
  local tmp
  tmp=$(make_tmp_dir)

  curl --proto '=https' --tlsv1.2 -fsSL --retry 5 -o "$tmp/$archive" "$url"
  sha256_verify "$sha" "$tmp/$archive"
  mkdir -p "$root"
  tar -xzf "$tmp/$archive" --strip-components=1 -C "$root"
  chmod +x "$bin_dir/wasm-opt"
  export_bin_dir "$bin_dir"
}

ensure_cargo_about() {
  if command -v cargo-about >/dev/null 2>&1; then
    return 0
  fi

  local root="$PWD/target/wasm-tools/cargo-about-$CARGO_ABOUT_VERSION"
  local bin_dir="$root/bin"
  if [ -x "$bin_dir/cargo-about" ]; then
    export_bin_dir "$bin_dir"
    return 0
  fi

  local os arch target="" sha=""
  os=$(uname -s)
  arch=$(uname -m)
  case "$os/$arch" in
    Linux/x86_64)
      target="x86_64-unknown-linux-musl"
      sha="3ad1e94ea1e63d69d1961f4fb15ccbbe9575d906111f96d2cb4dce6df48f71b4"
      ;;
    Linux/aarch64|Linux/arm64)
      target="aarch64-unknown-linux-musl"
      sha="eb4d9ff6ebd2518152a8308729431a04b3836e71d2bd5ead7aea69f91a71162e"
      ;;
    Darwin/arm64|Darwin/aarch64)
      target="aarch64-apple-darwin"
      sha="45520df8680978a6e7c4023ace0e3f311c73efc208cd68e5a7f4ed4822fa0349"
      ;;
    *)
      echo "ensure-web-tools: no prebuilt cargo-about for $os/$arch; skipping optional notices" >&2
      return 0
      ;;
  esac

  local base="cargo-about-$CARGO_ABOUT_VERSION-$target"
  local url="https://github.com/EmbarkStudios/cargo-about/releases/download/$CARGO_ABOUT_VERSION/$base.tar.gz"
  local tmp
  tmp=$(make_tmp_dir)

  curl --proto '=https' --tlsv1.2 -fsSL --retry 5 -o "$tmp/$base.tar.gz" "$url"
  sha256_verify "$sha" "$tmp/$base.tar.gz"
  tar -xzf "$tmp/$base.tar.gz" -C "$tmp"
  mkdir -p "$bin_dir"
  mv "$tmp/$base/cargo-about" "$bin_dir/cargo-about"
  chmod +x "$bin_dir/cargo-about"
  export_bin_dir "$bin_dir"
}

if [ $# -eq 0 ]; then
  set -- wasm-bindgen
fi

for tool in "$@"; do
  case "$tool" in
    wasm-bindgen) ensure_wasm_bindgen ;;
    wasm-opt) ensure_wasm_opt ;;
    cargo-about) ensure_cargo_about ;;
    *)
      echo "Usage: scripts/ci/ensure-web-tools.sh [wasm-bindgen|wasm-opt|cargo-about]..." >&2
      exit 2
      ;;
  esac
done
