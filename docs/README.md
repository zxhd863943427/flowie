# Flowie Internal Maintainer Docs

Bilingual user guides, keyboard & search cheat sheets, Docker sync instructions, MCP setup, performance benchmarks, and public source-build & contribution guides live on **<https://flowie.org/docs/>** (中文：**[flowie.org/zh-cn/docs/](https://flowie.org/zh-cn/docs/)**, maintained in the companion website repository configured via `FLOWIE_SITE_DIR`).

The files in `docs/dev/` document internal architecture, storage invariants, and release runbooks for maintainers and coding agents:

| Guide | Covers |
|---|---|
| [Workspace Layout](dev/workspace.md) | Rust crates, desktop app modules, Apple (`apple/`) and browser (`web/`) layers, and data flow |
| [Outline Navigation](dev/outline-navigation.md) | Accepted behavior for history, zooming out, and an off-screen editing caret |
| [UI Framework](dev/ui-framework.md) | Design tokens, themes and theme files, fonts and sizes, and how components use them |
| [Performance & Benchmarks](dev/performance.md) | Core (`bench-core`), desktop GPUI (`bench-app`), 100 MiB Wikipedia (`bench-wiki`), and sync (`bench-sync`) suites, plus pre-release `benchmarks.json` snapshots |
| [Releases & Packaging](dev/releases.md) | Desktop releases (`release.yml`), Docker GHCR publishing (`docker.yml`), crates.io libraries (`crates.yml`), `web-preview` & `flowie.org` sync, and App Store packaging |
| [iCloud Sync Internals](dev/icloud.md) | CloudKit container, record types, image files, and deploying schema changes |
| [Versioning & Compatibility](dev/versioning.md) | SemVer rules, SQLite format migrations and backups, share packages, sync wire protocol, and MCP compatibility |
| [Todo Wiki](dev/wiki.md) | The maintainer's todo list: local `wiki/` clone (`scripts/setup-wiki.sh`) and the `to` task CLI |
