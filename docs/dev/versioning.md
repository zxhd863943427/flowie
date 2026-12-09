# Versioning and Compatibility

Releases follow [Semantic Versioning](https://semver.org/) (`X.Y.Z`, with `-rc.N` candidates), and every stored or network format has its own version.

## Version inventory

| Surface | Current | Defined in | Rule |
|---|---|---|---|
| App release | `1.2.2` | `Cargo.toml`, `v*` tags | See below. |
| Standalone crates (`midrank`, `mathglyph`, `outlinemd`, `scrollmap`, `treeloom`) | `0.1.0` | `crates/<crate>/Cargo.toml`, root `[workspace.dependencies]`, `<crate>-v*` tags | Independent SemVer, dual-licensed `MIT OR Apache-2.0`, published to crates.io via `scripts/release/crate-release.sh`. |
| SQLite database | `FORMAT = 6`, `MIN_READER = 6`, `BASELINE = 5` | `crates/flowie-core/src/store/mod.rs`, `formats/v*.sql` | Upgraded in place with a backup; an older build opens a newer database only if `min_reader <= FORMAT`. |
| `.flowie` package | `VERSION = 1` | `crates/flowie-core/src/package/mod.rs` | Newer major versions are refused; unknown optional fields are ignored. |
| Sync protocol | `VERSION = 1`, `/v1/…` | `crates/flowie-sync/src/wire.rs`, `crates/flowie-server/src/lib.rs` | Unknown fields and kinds are kept; breaking changes bump the version or add `/v2/`. |
| MCP | protocol `2025-06-18` | `crates/flowie-app/src/agent/mcp.rs` | Additive in minor releases; tools are marked **Deprecated** before removal. |

## Release rules

- **Patch**: fixes only. No database, package or wire format change; no MCP break.
- **Minor**: features, and at most one database format step. An additive migration keeps `min_reader`, so older builds keep working (every write updates only the columns it knows, via `ON CONFLICT … DO UPDATE`); a non-additive one raises it, and older builds refuse the database.
- **Major**: breaking changes only.
- **Release candidates**: the database format is frozen at `rc.1`. Released `formats/v*.sql` snapshots and migrations are never edited. `scripts/ci/check-formats.sh` (in CI and releases) enforces this and rejects row-replacing writes (`INSERT OR REPLACE`).
- **Changelogs**: each RC lists changes since the previous RC; the final release sums them up.

## Database format upgrades

On opening an older database (1.0 or later), Flowie first saves `flowie.sqlite.backup-v<old>-<timestamp>` beside it (keeping the three newest), then upgrades in one transaction. If either step fails, the database is untouched. To roll back, quit and rename a backup to `flowie.sqlite`, then use the older Flowie. A database from a newer Flowie is never changed. Pre-1.0 databases (below `BASELINE = 5`) aren't upgraded: they are moved aside as `flowie.sqlite.old-<timestamp>` and a new outline starts.

To change the format, edit `SCHEMA` and append to `MIGRATIONS` in `crates/flowie-core/src/store/mod.rs`; that module's docs list the required tests.

## Preview components

Windows and Linux builds, self-hosted sync, the browser app (`flowie-app` on `gpui_web` / `web/`) and the Apple FFI/UI layer are previews: their UX, settings and internal details may change between minor releases, with manual steps noted in the changelogs. They still follow the database backup and migration rules above.
