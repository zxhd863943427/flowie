# Releases & Packaging

All cross-repository commands are controlled via environment variables (`FLOWIE_SITE_DIR`, `FLOWIE_PRIVATE_DIR`, `FLOWIE_TAP_REPO`, `FLOWIE_REPO` — see `.env.example`).

## Desktop releases and Homebrew

- **Test packages**: run **Desktop Packages** (`.github/workflows/release.yml`) manually on a branch or tag (optionally selecting a single `platform`: `all`, `macos`, `windows`, or `linux`); it uploads workflow artifacts and publishes nothing.
- **Releases**: push a `vX.Y.Z` or `vX.Y.Z-rc.N` tag that matches `Cargo.toml` and both changelogs. The workflow builds and smoke-tests the macOS universal zip and the Windows and Linux preview packages, then publishes the GitHub release (RCs as prereleases) and updates the Homebrew cask via `FLOWIE_TAP_REPO` (`scripts/release/update-tap-cask.sh`). Hosting the latest desktop archives and update manifests (`updates/latest.json`, `updates/candidate.json`) on Cloudflare R2 (`media.flowie.org`) and `flowie.org/updates/` runs in `$FLOWIE_SITE_DIR` (`scripts/sync-r2.mjs`, `scripts/sync-upstream.mjs`).
- **macOS signing**: with the `APPLE_DEVELOPER_ID_*` and `APPLE_NOTARY_*` repository secrets set, the app is Developer ID signed and notarized; without them it is ad-hoc signed.

## Docker image (`flowie-server`)

`.github/workflows/docker.yml` publishes `ghcr.io/<owner>/flowie-server` for `linux/amd64` and `linux/arm64`:

- Pull requests: build and smoke-test only.
- Pushes to `main` that touch the server or its crates: the `main` tag.
- `vX.Y.Z`: `X.Y.Z`, `X.Y`, `X` and `latest`. `vX.Y.Z-rc.N`: only `X.Y.Z-rc.N`.

## Website and browser app (`flowie.org`)

The public website and bilingual documentation live in the companion website repository (`$FLOWIE_SITE_DIR`) and deploy on Cloudflare Pages at <https://flowie.org/> (browser preview at <https://flowie.org/app/>).

- `.github/workflows/pages.yml` builds `web/dist` (`scripts/release/build-web.sh`), uploads `flowie-web-dist.tar.gz` to the rolling `web-preview` GitHub prerelease on `main`, deploys legacy GitHub Pages `301` redirects, and triggers `FLOWIE_SITE_DEPLOY_HOOK` (when configured) so Cloudflare Pages rebuilds `flowie.org`.
- `.github/workflows/release.yml` also triggers `FLOWIE_SITE_DEPLOY_HOOK` after publishing a desktop release so `/download/`, `/changelog/`, and `/dev/performance/` refresh automatically.
- **Pre-release benchmark snapshots**: before tagging a release, run `just bench-record X.Y.Z` (`scripts/bench/record.py`, see [docs/dev/performance.md](performance.md)) on the reference Apple M4 machine to execute `bench-core` (`scale=5` & `scale=20`), `bench-app` (`super_outline`), and `bench-wiki` (`hyperfine`) and upsert the versioned entry in `docs/dev/benchmarks.json` (validated via `python3 scripts/bench/record.py --check`). `$FLOWIE_SITE_DIR/scripts/sync-upstream.mjs` pulls `docs/dev/benchmarks.json` into the interactive multi-version `/dev/performance/` dashboard at build time.
- Local website build against this checkout:
  ```bash
  FLOWIE_REPO="$PWD" npm --prefix "$FLOWIE_SITE_DIR" run build
  ```

## Crates.io libraries

Five workspace crates (`midrank`, `mathglyph`, `outlinemd`, `scrollmap`, `treeloom`) are dual-licensed (`MIT OR Apache-2.0`) and released independently to crates.io on their own SemVer cadence:

- **Maintainer CLI** (`scripts/release/crate-release.sh`):
  - `status`: show each crate's current version, latest `<crate>-v*` tag, and changed files since that tag.
  - `check [<crate>...]`: run full verification (`scripts/ci/check-crates.sh`).
  - `bump <crate> <version>`: update `crates/<crate>/Cargo.toml`, the single-line inline dependency in root `Cargo.toml`, `crates/<crate>/CHANGELOG.md`, and `Cargo.lock`.
  - `notes <crate> [<version>]`: extract release notes from `crates/<crate>/CHANGELOG.md`.
  - `tag <crate>`: verify a clean working tree and passing checks, create an annotated `<crate>-v<version>` tag, and print the `git push` command (never pushes automatically).
  - `publish <crate> [--dry-run]`: run `cargo publish --locked -p <crate> [--dry-run]` locally.
- **Tags**: standalone crate releases always use `<crate>-vX.Y.Z` (or `<crate>-vX.Y.Z-rc.N`) — never `v*`, which is reserved for Flowie desktop and Docker releases.
- **Workflow** (`.github/workflows/crates.yml`): triggers on `<crate>-v*` tag pushes or manually via `workflow_dispatch` (select a crate or `all`, optionally enabling `publish` for a single crate on `main`). It verifies the target crate(s) with `scripts/ci/check-crates.sh`, publishes to crates.io using `CRATES_IO_TOKEN` (or `CARGO_REGISTRY_TOKEN`) when set or GitHub OIDC Trusted Publishing (`rust-lang/crates-io-auth-action@v1`) otherwise, and creates a non-latest GitHub Release on tag pushes. Locally, `crate-release.sh publish` also picks up `CRATES_IO_TOKEN` from `.env` when `CARGO_REGISTRY_TOKEN` is unset.

## App Store, screenshots & media (`$FLOWIE_PRIVATE_DIR`)

Mac and iOS App Store metadata, store screenshot capture & framing scripts, the headless-browser showcase GIF recorder (`demo_gif.py`, uploaded to Cloudflare R2), signed `.pkg` / `.ipa` packaging scripts, and `fastlane` lanes live in the private release repository (`$FLOWIE_PRIVATE_DIR`), referencing this checkout via `FLOWIE_REPO`:

```bash
FLOWIE_REPO="$PWD" "$FLOWIE_PRIVATE_DIR/scripts/package-appstore.sh" --local
FLOWIE_REPO="$PWD" "$FLOWIE_PRIVATE_DIR/scripts/package-ios.sh"
FLOWIE_REPO="$PWD" FLOWIE_SITE_DIR="$FLOWIE_SITE_DIR" python3 "$FLOWIE_PRIVATE_DIR/scripts/macos.py"
FLOWIE_REPO="$PWD" FLOWIE_SITE_DIR="$FLOWIE_SITE_DIR" uv run "$FLOWIE_PRIVATE_DIR/scripts/ios.py"
FLOWIE_REPO="$PWD" FLOWIE_R2_BUCKET=flowie-media uv run "$FLOWIE_PRIVATE_DIR/scripts/demo_gif.py" --upload-r2
```
