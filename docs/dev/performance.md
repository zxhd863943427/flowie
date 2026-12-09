# Performance & Benchmarks

Flowie tracks engine throughput, GPUI frame latency, live heap retention, and cold-process startup across four reproducible benchmark suites, storing versioned release snapshots in [`docs/dev/benchmarks.json`](benchmarks.json).

At website build time, `$FLOWIE_SITE_DIR/scripts/sync-upstream.mjs` syncs `docs/dev/benchmarks.json` into the public bilingual interactive dashboard (<https://flowie.org/dev/performance/> / <https://flowie.org/zh-cn/dev/performance/>; architectural overview at <https://flowie.org/dev/architecture/>).

## Quick commands

```bash
just bench-core                                  # flowie-core 13.5k-row OPML / Markdown / SQLite benchmark (scale=5)
FLOWIE_BENCH_SCALE=20 just bench-core            # 54k-row scaled core benchmark (scale=20)
just bench-app                                   # 247k-node bilingual GPUI NodePage + PageHost benchmark
just bench-wiki                                  # hyperfine 20-run ~100 MiB zh/en Wikipedia cold-run benchmark
just bench-sync                                  # 20k-bullet two-outline sync through an in-memory server
just bench-record X.Y.Z --summary-en "…" --summary-zh "…"  # run full suite & upsert docs/dev/benchmarks.json
python3 scripts/bench/record.py --check          # validate docs/dev/benchmarks.json schema & isLatest invariant
```

All downloaded corpora and raw run outputs live under `target/bench-data/` (git-ignored) so zero large test assets enter Git history.

## Benchmark suites

### 1. Core engine & storage (`crates/flowie-core/benches/large_outline.rs`)

- **Entrypoint**: `just bench-core` (fetches `target/bench-data/moby_dick.opml` via `python3 scripts/bench/fetch.py moby-dick` when missing; override with `FLOWIE_BENCH_OPML`, or fall back to a deterministic synthetic novel).
- **Scale**: `FLOWIE_BENCH_SCALE` defaults to `5` (~13.5k rows); release snapshots record both `scale=5` and `scale=20` (~54k rows).
- **What it measures**: `outlinemd` Wikipedia-shaped Markdown and OPML parsing, `Tree` import, undo step delta recording, full-tree flatten, SQLite batch write, move-to-Trash, permanent purge, SQLite free-page reclamation, and database file size transitions — timed with `Instant` alongside retained live heap from `flowie_bench_support::CountingAllocator`.

### 2. Desktop GPUI super-outline (`crates/flowie-app/benches/super_outline.rs`)

- **Entrypoint**: `just bench-app` (`cargo bench -p flowie-app --bench super_outline`).
- **Scale**: `FLOWIE_BENCH_ARTICLES` controls the deterministic bilingual (`en` + `zh`) synthetic `Wikipedia` outline (`1 + articles * 13` nodes: `19_000` articles = `247,001` nodes in release; `500` articles in debug).
- **What it measures**: headless GPUI windows (`NodePage` and `PageHost` + `OutlineSidebar`) with platform text shaping, `scrollmap::HeightMap`, and `CountingAllocator`:
  - Cold SQLite `Workspace::open`, initial `NodePage::new` flatten, first render, and warm render.
  - Multi-level zoom-in / zoom-out (`Home` ↔ `Wikipedia` ↔ article), deep locate near row ~246k, smooth `WheelScroll` round-trip precision, and cross-level `ZoomOrigin` viewport restoration.
  - Single-branch and bulk `247k` expand / collapse (`set_fold`, `show_levels`).
  - Incremental `Ctrl+F` (`set_query`) and async `⌘K` (`quick_find`) search, plus typing and structural edits inside active search results, and edits from outside the page (an agent, sync) to 1 and 200 rows while results are open.
  - Create / move / delete among the ~19k children of one parent, and mirroring one bullet into 50 places, then typing in it.
  - Create / move / delete, fast-path content undo & redo, incremental structural undo, and full `247k` `⌘A` block selection.
  - `[[` inline link completion keystroke frame latency vs async `QuickFind` settle, and live `{{query …}}` embedded queries.
  - Multi-line `aligned` LaTeX display math layout, active live preview, and fault-tolerant malformed edits.
  - Post-bulk-expand drag-move hit-testing (`update_drop` + `clear_drop_outside_rows` while `DisplayPos` is unindexed and off-screen heights are mid-refinement), drop-indicator frame render, and `perform_drop` reordering.
  - Virtualized ~19k-row `OutlineSidebar` open, warm render, and typing coexistence.

### 3. End-to-end 100 MiB Wikipedia harness (`scripts/bench/wikipedia.py`)

- **Entrypoint**: `just bench-wiki` (requires [`hyperfine`](https://github.com/sharkdp/hyperfine); builds `target/bench-data/public-wiki/wiki-{zh,en}.md` from a pinned HuggingFace Wikimedia Parquet shard via `python3 scripts/bench/fetch.py wikipedia`, using `duckdb` directly or auto-bootstrapping through `uv`).
- **What it measures**: builds `super_outline` in `--release --locked`, prepares `zh.sqlite` and `en.sqlite` once (`super_outline wikipedia prepare`), and executes `--warmup 2 --runs 20` cold process invocations (`super_outline wikipedia run`).
- **Outputs**: writes `inputs.json` (SHA-256 digests, node/root counts, environment metadata), `wall-clock.json` (`hyperfine` timings and peak RSS), and `{zh,en}-phases.json` (median & p95 first-draw `open_ms`, `collapse_ms`, and `expand_ms`) under `target/bench-data/results/wikipedia-*/`.

### 4. Sync (`crates/flowie-doc/benches/sync_outline.rs`)

- **Entrypoint**: `just bench-sync` (`cargo bench -p flowie-doc --bench sync_outline`).
- **Scale**: `FLOWIE_BENCH_SYNC_ROWS` bullets (default `20_000`; `2_000` unoptimized), in pages of 100.
- **What it measures**: two `Workspace`s, each on its own SQLite database, syncing through `flowie_sync::MemoryServer` with `sync_once` in batches of 200 (the network left out): the first sync's send and receive, saving and reopening the received outline, a 1,000-record catch-up, single edits each way, an idle round, and the live heap of one synced outline (its sync bases included) against an unsynced one. `bench-record` stores it in each snapshot's `sync` section (snapshots up to v1.2.1 have none).

## Recording pre-release snapshots

Before tagging a desktop release (`vX.Y.Z` or `vX.Y.Z-rc.N` when engine, layout, parser, or search paths changed), record a fresh snapshot on the reference Apple M4 machine under idle background load so the tagged commit already contains the updated [`docs/dev/benchmarks.json`](benchmarks.json) when `.github/workflows/release.yml` triggers the website deploy hook:

```bash
# Full release run (bench-core s5/s20 + bench-app + bench-sync + hyperfine bench-wiki):
just bench-record 1.3.0 \
  --summary-en "One-line English summary of performance-relevant changes." \
  --summary-zh "一句话概括本版本性能相关演进。"

# Optionally include local Discussion #34 user Markdown corpora:
python3 scripts/bench/record.py --version 1.3.0 \
  --discussion-zh ~/Downloads/维基语料.md \
  --discussion-en ~/Downloads/goodwiki_all.md \
  --summary-en "…" --summary-zh "…"

# Fast iteration on core, desktop and sync numbers (carries forward prior wikiPublic & wikiDiscussion):
just bench-record 1.3.0 --skip-wiki

# Schema & invariant check (single isLatest entry, unique versions, non-empty sections):
python3 scripts/bench/record.py --check
```

## Extending benchmarks safely

- `scripts/bench/record.py` (`parse_core_runs`, `parse_app_run` and `parse_sync_run`) parses Markdown tables emitted by `large_outline.rs`, `super_outline.rs` and `sync_outline.rs` by exact `Report::step(...)` label, or by a full-label regex (`step`) for labels that carry a count.
- Adding new `r.step(...)` lines is backward-compatible as long as existing step names stay unchanged and any temporary mutations, zoom changes, or scroll offsets are restored before subsequent sections.
- When renaming an existing tracked step or adding a new dashboard metric to `docs/dev/benchmarks.json`, update `scripts/bench/record.py` (and `$FLOWIE_SITE_DIR` chart consumers if schema keys change) in lockstep and verify with `python3 scripts/bench/record.py --check`.
