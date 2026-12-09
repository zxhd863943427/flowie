#!/usr/bin/env bash
# Sign and notarize a macOS .app bundle into a distributable .zip archive.
#
# Usage:
#   scripts/release/sign-macos.sh <app-path> <output-zip>
#
# Modes:
#   1. CI secrets: when APPLE_DEVELOPER_ID_CERTIFICATE_P12, APPLE_NOTARY_KEY_ID,
#      APPLE_NOTARY_ISSUER_ID, and APPLE_NOTARY_API_KEY are set, imports the certificate
#      into an ephemeral keychain, signs with hardened runtime, notarizes, and staples.
#   2. Local identity: when APPLE_SIGN_IDENTITY is set, signs with that keychain identity
#      and notarizes if APPLE_NOTARY_PROFILE (or APPLE_NOTARY_* API key) is also set.
#   3. Fallback: ad-hoc signs without notarization when no signing credentials are set.
set -euo pipefail

APP="${1:?Usage: scripts/release/sign-macos.sh <app-path> <output-zip>}"
ZIP="${2:?Usage: scripts/release/sign-macos.sh <app-path> <output-zip>}"

[ -d "$APP" ] || { echo "sign-macos: app bundle not found: $APP" >&2; exit 1; }
mkdir -p "$(dirname "$ZIP")"

notice() {
  if [ "${GITHUB_ACTIONS:-}" = "true" ]; then
    echo "::notice::$1"
  else
    echo "sign-macos: $1"
  fi
}

notarize_with_api_key() {
  local workdir="$1"
  local key_file="$workdir/AuthKey.p8"
  printf '%s' "$APPLE_NOTARY_API_KEY" > "$key_file"
  chmod 600 "$key_file"
  xcrun notarytool submit "$ZIP" \
    --key "$key_file" \
    --key-id "$APPLE_NOTARY_KEY_ID" \
    --issuer "$APPLE_NOTARY_ISSUER_ID" \
    --wait
}

if [[ -n "${APPLE_DEVELOPER_ID_CERTIFICATE_P12:-}" && -n "${APPLE_NOTARY_KEY_ID:-}" && -n "${APPLE_NOTARY_ISSUER_ID:-}" && -n "${APPLE_NOTARY_API_KEY:-}" ]]; then
  workdir=$(mktemp -d "${RUNNER_TEMP:-/tmp}/flowie-sign.XXXXXX")
  keychain="$workdir/notary.keychain-db"
  p12="$workdir/dev-id.p12"
  keychain_pass=$(openssl rand -hex 24)
  prev_keychains=()
  while IFS= read -r line; do
    cleaned=$(printf '%s' "$line" | sed -E 's/^[[:space:]]*"?//; s/"?[[:space:]]*$//')
    [ -n "$cleaned" ] && prev_keychains+=("$cleaned")
  done < <(security list-keychains -d user)

  cleanup_signing() {
    if [ ${#prev_keychains[@]} -gt 0 ]; then
      security list-keychains -d user -s "${prev_keychains[@]}" >/dev/null 2>&1 || true
    fi
    security delete-keychain "$keychain" >/dev/null 2>&1 || true
    rm -rf "$workdir"
  }
  trap cleanup_signing EXIT

  printf '%s' "$APPLE_DEVELOPER_ID_CERTIFICATE_P12" | base64 --decode > "$p12"
  chmod 600 "$p12"
  security create-keychain -p "$keychain_pass" "$keychain"
  security set-keychain-settings -lut 21600 "$keychain"
  security unlock-keychain -p "$keychain_pass" "$keychain"
  security import "$p12" -P "${APPLE_DEVELOPER_ID_CERTIFICATE_PASSWORD:-}" -A -t cert -f pkcs12 -k "$keychain"
  security set-key-partition-list -S apple-tool:,apple:,codesign: -s -k "$keychain_pass" "$keychain"
  if [ ${#prev_keychains[@]} -gt 0 ]; then
    security list-keychains -d user -s "$keychain" "${prev_keychains[@]}"
  else
    security list-keychains -d user -s "$keychain"
  fi

  identity=$(security find-identity -v -p codesigning "$keychain" | grep -E '"Developer ID Application: ' | head -1 | sed -E 's/^.*"(.*)"$/\1/')
  test -n "$identity"
  codesign --force --options runtime --timestamp --sign "$identity" "$APP"
  codesign --verify --strict --verbose=2 "$APP"
  rm -f "$ZIP"
  ditto -c -k --keepParent "$APP" "$ZIP"

  notarize_with_api_key "$workdir"
  xcrun stapler staple "$APP"
  xcrun stapler validate "$APP"
  rm -f "$ZIP"
  ditto -c -k --keepParent "$APP" "$ZIP"
elif [[ -n "${APPLE_SIGN_IDENTITY:-}" ]]; then
  codesign --force --options runtime --timestamp --sign "$APPLE_SIGN_IDENTITY" "$APP"
  codesign --verify --strict --verbose=2 "$APP"
  rm -f "$ZIP"
  ditto -c -k --keepParent "$APP" "$ZIP"

  if [[ -n "${APPLE_NOTARY_PROFILE:-}" ]]; then
    xcrun notarytool submit "$ZIP" --keychain-profile "$APPLE_NOTARY_PROFILE" --wait
    xcrun stapler staple "$APP"
    xcrun stapler validate "$APP"
    rm -f "$ZIP"
    ditto -c -k --keepParent "$APP" "$ZIP"
  elif [[ -n "${APPLE_NOTARY_KEY_ID:-}" && -n "${APPLE_NOTARY_ISSUER_ID:-}" && -n "${APPLE_NOTARY_API_KEY:-}" ]]; then
    workdir=$(mktemp -d "${RUNNER_TEMP:-/tmp}/flowie-sign.XXXXXX")
    trap 'rm -rf "$workdir"' EXIT
    notarize_with_api_key "$workdir"
    xcrun stapler staple "$APP"
    xcrun stapler validate "$APP"
    rm -f "$ZIP"
    ditto -c -k --keepParent "$APP" "$ZIP"
  fi
else
  notice "APPLE_DEVELOPER_ID_CERTIFICATE_P12 / APPLE_NOTARY_API_KEY not set; signing ad-hoc without notarization."
  codesign --force --sign - "$APP"
  codesign --verify --strict "$APP"
  rm -f "$ZIP"
  ditto -c -k --keepParent "$APP" "$ZIP"
fi
