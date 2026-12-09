# Workspace Layout

A Rust Cargo workspace, plus Swift for Apple platforms (`apple/`) and a thin TypeScript shell for the browser (`web/`).

## Crates

| Crate | Role |
|---|---|
| `flowie-core` | Model and persistence, no UI: tree and edit ops (using `midrank` for sibling ordering and `outlinemd` for Markdown/plain-text/OPML import and export), SQLite store (`store/`, `formats/v*.sql`), undo, search, journal, `.flowie` packages, images. Builds for wasm without its default features. |
| `flowie-doc` | Document layer, no GPUI: `Workspace` (the open outline and its commit/undo path) and `api`, the facade shared by desktop, browser and iOS. |
| `flowie-sync` | Sync engine, no IO: built on `treeloom` for HLC, movable-tree CRDT topology, and field-by-field merge; adds the Flowie wire format, `Engine`, and HTTP backend. |
| `flowie-editor` | Editing logic with no GPUI, builds for wasm: page state that names bullets, reconciling it after undo, sync or agent edits, and the row height map (backed by `scrollmap`). |
| `flowie-server` | Self-hosted sync server (axum + SQLite); can also serve `web/dist`. |
| `flowie-ffi` | UniFFI bindings for the Apple apps. |
| `flowie-cloudkit` | iCloud sync on macOS (Swift built by `build.rs`); see [iCloud Sync Internals](icloud.md). |
| `flowie-wasm` | The first browser client's core; the app no longer uses it, but CI still runs its tests (`scripts/ci/wasm-check.sh`). |
| `midrank` | Standalone crate (`0.1.0`, `MIT OR Apache-2.0`, published to crates.io): concurrent-safe base-62 fractional indexing keys with ASCII byte-order sorting. |
| `mathglyph` | Standalone crate (`0.1.0`, `MIT OR Apache-2.0`, published to crates.io): vector KaTeX math layout (RaTeX) and optional native GPUI element (`gpui` feature). |
| `outlinemd` | Standalone crate (`0.1.0`, `MIT OR Apache-2.0`, published to crates.io): lossless Markdown, indented plain-text, and OPML 2.0 outline parser and serializer. |
| `scrollmap` | Standalone crate (`0.1.0`, `MIT OR Apache-2.0`, published to crates.io): Fenwick variable-height virtual list map and optional GPUI overlay scrollbar (`gpui` feature). |
| `treeloom` | Standalone crate (`0.1.0`, `MIT OR Apache-2.0`, published to crates.io): IO-free hybrid logical clocks, movable-tree CRDT topology, and field-level LWW sync engine. |
| `flowie-ui` | The app's bottom layers (GPUI): `i18n` (`t!`, `locales/`), `platform`, `command_schema`, `image`, `ui`, `text`, `components`, `config`. A crate of its own so editing the layers above doesn't recompile it, and so it can't import them. |
| `flowie-services` | The app's service layer (GPUI): `DocumentSession`, `FileService` and the sync runtime. Builds on `flowie-ui` and knows nothing of commands, pages or the shell. |
| `flowie-app` | The GPUI app for desktop and browser (binary `flowie`, also `flowie mcp`), on top of `flowie-ui` and `flowie-services`. |
| `third_party/gpui-pre-*` | Patched GPUI backends (macOS without private APIs, for the App Store; web). Keep the patches when bumping `gpui-kit`; `scripts/ci/check-gpui-patches.sh --check` diffs them against their crates.io sources. |

## `flowie-ui/src`, `flowie-services/src` and `flowie-app/src`

`flowie-app` re-exports the other two at its root, so app code still writes `crate::ui::…` and `crate::services::…`.

- `shell/`: app shell, desktop and web hosts, page navigation, overlays, menu bar.
- `pages/`: the outline page (`node_page/`), Settings, Trash, What's New.
- `services/` *(flowie-services)*: `DocumentSession` (transactions, undo), file IO, sync runtime.
- `commands/`: command execution primitives (`CommandRegistry`), static user action metadata (`ActionId` / `ACTIONS`), and keymap, menu, `/` slash, and palette projections.
- `agent/`: the MCP server (<https://flowie.org/guide/mcp/>); its outline operations run on `AppShell` in `shell/agent_tools.rs`.
- `overlays/`, `share/`: floating overlays and modals, `.flowie` import/export.
- `debug_api/`: headless & live GPUI offscreen screenshot, keystroke simulation, and frame-pacing debug API (opt-in `debug-api` feature; omitted from default, Web, and release builds).
- `config/`, `platform/`, `components/`, `text/`, `ui/`, `i18n.rs`, `image.rs`, `command_schema.rs` *(flowie-ui)*: settings, platform glue, UI building blocks, translations. Themes, fonts and sizes are described in [UI Framework](ui-framework.md).

An edit goes through `DocumentSession` into `Workspace`, which records undo, queues the database write and marks sync state; the page then re-renders.

### Module layering

A module may import only modules in its own layer or below. Cargo enforces the `flowie-ui` and `flowie-services` layers; inside `flowie-app`, the `layering.rs` test fails when an import points up (`shell` and `agent` importing `debug_api` under `debug-api` is the one exception).

| Layer | Modules | Crate |
|---|---|---|
| 8 | `debug_api` (`debug-api` feature) | `flowie-app` |
| 7 | `shell` | `flowie-app` |
| 6 | `share` | `flowie-app` |
| 5 | `pages`, `overlays` | `flowie-app` |
| 4 | `commands`, `agent`, `tutorial` | `flowie-app` |
| 3 | `services` | `flowie-services` |
| 2 | `components`, `config` | `flowie-ui` |
| 1 | `ui`, `text` | `flowie-ui` |
| 0 | `i18n`, `platform`, `command_schema`, `image` | `flowie-ui` |

A low layer that must call up takes a callback or plain data rather than importing the higher type.

### Platform seams

Per-target code sits behind one `#[cfg]` at module level: the parent declares `#[path = "native.rs"]` and `#[path = "web.rs"]` (or `unix.rs`/`windows.rs`) versions of the same module, with the same signatures in both, as in `file_service/`, `session_images/`, `shell/window/`, `pages/settings/agent/`, `agent/ipc/` and `services/sync/`. Extend both files together so a change for one target can't silently skip the other.

## Other directories

- `apple/`: `FlowieKit` (Swift package: CloudKit, iOS UI, share inbox), `FlowieApp` (the iOS app, built with Tuist), and `PrivacyInfo.xcprivacy`.
- `web/`: Vite shell that runs `flowie-app` on a `<canvas>` via `gpui_web`, with an OPFS storage worker, a PWA service worker and Playwright tests.
- `scripts/`: build, packaging, benchmark, icon and check scripts (`ci/`, `release/`, `apple/`, `bench/`, `assets/`).
- `wiki/`: local clone of the todo wiki, never committed ([Todo Wiki](wiki.md)).
- External companion repositories (referenced via environment variables in `.env` — see `.env.example`):
  - `$FLOWIE_SITE_DIR`: Astro + Starlight website and bilingual documentation at <https://flowie.org>.
  - `$FLOWIE_PRIVATE_DIR`: private App Store metadata, store screenshot framing, and `fastlane` release tooling.
