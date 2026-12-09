#!/usr/bin/env python3
"""Run Flowie's release benchmark suite and record a versioned snapshot in docs/dev/benchmarks.json.

Suites: flowie-core large_outline (scale 5 and 20), flowie-app super_outline, flowie-doc
sync_outline, and the hyperfine Wikipedia harness (skippable with --skip-wiki).

Examples:
  just bench-record                        # uses [workspace.package] version in Cargo.toml
  just bench-record 1.3.0                  # explicit version tag (v1.3.0)
  python3 scripts/bench/record.py --version 1.3.0 \
    --discussion-zh ~/Downloads/维基语料.md \
    --discussion-en ~/Downloads/goodwiki_all.md
  python3 scripts/bench/record.py --check  # validate docs/dev/benchmarks.json schema
"""

from __future__ import annotations

import argparse
import datetime as dt
import json
import math
import os
from pathlib import Path
import re
import statistics
import subprocess
import sys

try:
    import tomllib
except ModuleNotFoundError:  # pragma: no cover
    import tomli as tomllib  # type: ignore[no-redef]


ROOT = Path(__file__).resolve().parents[2]
BENCHMARKS_JSON = ROOT / "docs/dev/benchmarks.json"


def run_cmd(cmd: list[str], env: dict[str, str] | None = None) -> str:
    print(f"[bench-record] $ {' '.join(cmd)}", flush=True)
    proc = subprocess.run(cmd, cwd=ROOT, env=env, text=True, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, check=True)
    return proc.stdout


def parse_md_table(output: str) -> tuple[dict[str, tuple[str, str]], list[tuple[str, str, str]]]:
    rows: list[tuple[str, str, str]] = []
    by_step: dict[str, tuple[str, str]] = {}
    for line in output.splitlines():
        s = line.strip()
        if not (s.startswith("|") and s.endswith("|")):
            continue
        parts = [c.strip() for c in s.strip("|").split("|")]
        if len(parts) != 3 or parts[0] in ("step", "---"):
            continue
        step, t_val, heap_val = parts
        rows.append((step, t_val, heap_val))
        by_step[step] = (t_val, heap_val)
    return by_step, rows


def ms(val: str) -> float:
    m = re.search(r"([0-9]+(?:\.[0-9]+)?)\s*ms", val)
    if not m:
        raise ValueError(f"expected ms timing, got {val!r}")
    return round(float(m.group(1)), 1)


def mb(val: str) -> float:
    m = re.search(r"([0-9]+(?:\.[0-9]+)?)\s*MB", val)
    if not m:
        raise ValueError(f"expected MB value, got {val!r}")
    return round(float(m.group(1)), 1)


def step(m: dict[str, tuple[str, str]], pattern: str) -> tuple[str, str]:
    """The one step whose label matches `pattern` in full: for labels that carry a count,
    like `first sync: send 20199 records`."""
    hits = [v for k, v in m.items() if re.fullmatch(pattern, k)]
    if len(hits) != 1:
        raise KeyError(f"expected one step matching {pattern!r}, found {len(hits)}")
    return hits[0]


def read_workspace_version() -> str:
    data = tomllib.loads((ROOT / "Cargo.toml").read_text(encoding="utf-8"))
    return str(data["workspace"]["package"]["version"])


def parse_core_runs(out5: str, out20: str) -> dict:
    m5, rows5 = parse_md_table(out5)
    m20, rows20 = parse_md_table(out20)

    def db_Transition(rows: list[tuple[str, str, str]]) -> str:
        dbs = [h for step, _, h in rows if step == "database file" and h]
        return f"{dbs[0]} → {dbs[-1]}" if len(dbs) >= 2 else ""

    def import_row(m: dict[str, tuple[str, str]]) -> float:
        for k, (t_val, _) in m.items():
            if k.startswith("import "):
                return ms(t_val)
        raise KeyError("missing import row in large_outline output")

    return {
        "parse_wiki_md": {
            "s5": ms(m5["parse wiki Markdown"][0]),
            "s20": ms(m20["parse wiki Markdown"][0]),
            "noteS5": f"{m5['parse wiki Markdown'][1]} heap",
            "noteS20": f"{m20['parse wiki Markdown'][1]} heap",
        },
        "parse_opml": {
            "s5": ms(m5["parse moby_dick.opml"][0]),
            "s20": ms(m20["parse moby_dick.opml"][0]) if "parse moby_dick.opml" in m20 else None,
            "noteS5": f"{m5['parse moby_dick.opml'][1]} heap" if "parse moby_dick.opml" in m5 else "",
        },
        "import_tree": {
            "s5": import_row(m5),
            "s20": import_row(m20),
            "noteS5": f"{m5['tree'][1]} Tree",
            "noteS20": f"{m20['tree'][1]} Tree",
        },
        "record_undo": {
            "s5": ms(m5["record the import as an undo step"][0]),
            "s20": ms(m20["record the import as an undo step"][0]),
            "noteS5": f"+{m5['undo step for the import'][1]} delta",
            "noteS20": f"+{m20['undo step for the import'][1]} delta",
        },
        "flatten": {
            "s5": ms(m5["flatten, all expanded"][0]),
            "s20": ms(m20["flatten, all expanded"][0]),
        },
        "save_sqlite": {
            "s5": ms(m5["save to SQLite"][0]),
            "s20": ms(m20["save to SQLite"][0]),
            "noteS5": f"{rows5[[s for s, _, _ in rows5].index('save to SQLite') + 1][2]} DB",
            "noteS20": f"{rows20[[s for s, _, _ in rows20].index('save to SQLite') + 1][2]} DB",
        },
        "trash_all": {
            "s5": ms(m5["delete every novel (to the Trash)"][0]),
            "s20": ms(m20["delete every novel (to the Trash)"][0]),
        },
        "purge_all": {
            "s5": ms(m5["delete forever"][0]),
            "s20": ms(m20["delete forever"][0]),
        },
        "reclaim_pages": {
            "s5": ms(m5["reclaim free pages"][0]),
            "s20": ms(m20["reclaim free pages"][0]),
            "noteS5": db_Transition(rows5),
            "noteS20": db_Transition(rows20),
        },
    }


def parse_app_run(out: str) -> tuple[dict, dict]:
    m, _ = parse_md_table(out)
    db_ms = ms(m["Workspace::open (load from SQLite)"][0])
    flat_ms = ms(m["NodePage::new (flatten + list reset)"][0])
    first_render = ms(m["startup first render (sync_heights + HeightMap + List)"][0])
    first_heap = m["startup first render (sync_heights + HeightMap + List)"][1]

    def pair(e_key: str, r_key: str) -> dict:
        e = ms(m[e_key][0])
        r = ms(m[r_key][0])
        return {"engine": e, "render": r, "total": round(e + r, 1)}

    collapse_first = ms(m["collapse all: through first draw"][1])
    expand_first = ms(m["expand all: through first draw"][1])
    collapse_r = 0.1
    expand_r = ms(m["expand Wikipedia: render (sync_heights + List)"][0])

    cmd_k_zh_in = ms(m['Ctrl+P input("另外")'][0])
    cmd_k_zh_res = ms(m['Ctrl+P results("另外")'][0])
    cmd_k_en_in = ms(m['Ctrl+P input("whale")'][0])
    cmd_k_en_res = ms(m['Ctrl+P results("whale")'][0])

    app = {
        "cold_open": {
            "engine": round(db_ms + flat_ms, 1),
            "render": first_render,
            "total": round(db_ms + flat_ms + first_render, 1),
            "detail": f"{db_ms} DB + {flat_ms} flatten · {first_heap} heap",
        },
        "warm_render": {"engine": None, "render": ms(m["warm render (no dirty heights)"][0]), "total": ms(m["warm render (no dirty heights)"][0])},
        "zoom_in_wiki": pair("zoom_in to Wikipedia: open_zoom only", "zoom_in to Wikipedia: render (sync_heights + List)"),
        "zoom_out_home": pair("zoom_out back to Home: open_zoom only", "zoom_out back to Home: render (sync_heights + List)"),
        "zoom_in_article": {"engine": None, "render": None, "total": ms(m["zoom_in to 1 article (13 rows) + render"][0])},
        "collapse_wiki": pair("collapse Wikipedia (247k -> 1 row): set_fold", "collapse Wikipedia: render (sync_heights + List)"),
        "expand_wiki": pair("expand Wikipedia (1 -> 247k rows): set_fold", "expand Wikipedia: render (sync_heights + List)"),
        "collapse_all": {"engine": round(max(0.1, collapse_first - collapse_r), 1), "render": collapse_r, "total": collapse_first},
        "expand_all": {"engine": round(max(0.1, expand_first - expand_r), 1), "render": expand_r, "total": expand_first},
        "cmd_f_zh": pair('Ctrl+F set_query("另外") only', 'Ctrl+F set_query("另外") render'),
        "cmd_f_en": pair('Ctrl+F set_query("whale") only', 'Ctrl+F set_query("whale") render'),
        "cmd_k_zh": {
            "engine": cmd_k_zh_in,
            "render": cmd_k_zh_res,
            "total": round(cmd_k_zh_in + cmd_k_zh_res, 1),
            "detail": f"{cmd_k_zh_in} ms input + {cmd_k_zh_res} ms async",
        },
        "cmd_k_en": {
            "engine": cmd_k_en_in,
            "render": cmd_k_en_res,
            "total": round(cmd_k_en_in + cmd_k_en_res, 1),
            "detail": f"{cmd_k_en_in} ms input + {cmd_k_en_res} ms async",
        },
        "edit_in_search": {"engine": None, "render": None, "total": ms(m["edit typing inside search results + render"][0])},
        "create_in_search": {"engine": None, "render": None, "total": ms(m["structural edit (create_after) inside search results + render"][0])},
        "clear_search": {"engine": None, "render": None, "total": ms(m["clear search -> 247k rows + render"][0])},
        "create_node": pair("create node: commit_structure", "create node: render (sync_heights + List)"),
        "move_down_node": pair("move_down node: move + commit_structure", "move_down node: render (sync_heights + List)"),
        "delete_node": pair("delete node: delete + commit_structure", "delete node: render (sync_heights + List)"),
    }

    ext = {
        "undo_content": ms(m["Cmd+Z content undo (fast-path) + render"][0]),
        "redo_content": ms(m["Cmd+Shift+Z content redo + render"][0]),
        "undo_structural": ms(m["Cmd+Z structural undo (incremental revert) + render"][0]),
        "select_all_247k": ms(m["Cmd+A full 247k block select + render (no ListState re-entrancy)"][0]),
        "link_keystroke": ms(m['[[ link input("whale") + immediate first draw'][0]),
        "link_async_settle": ms(m['[[ link async QuickFind settle ("whale") + render'][0]),
        "inline_query_warm": ms(m["inline query {{query whale}}: warm render"][0]),
        "inline_query_typing": ms(m["typing on neighbor while {{query whale}} visible + render"][0]),
        "inline_query_create": ms(m["create_after while {{query whale}} visible + render"][0]),
        "deep_locate_246k": ms(m["open_and_locate deep article near row ~246k + render"][0]),
        "deep_zoom_out_chain": ms(m["zoom_out 2nd level (Wikipedia -> Home preserving outer ZoomOrigin) + render"][0]),
        "math_aligned_display": ms(m["7-line aligned LaTeX formula: display layout + render"][0]),
        "math_aligned_live": ms(m["7-line aligned LaTeX formula: active edit + live preview render"][0]),
        "math_aligned_tolerant": ms(m["7-line aligned LaTeX formula: tolerant malformed edit + preview render"][0]),
        "sidebar_19k_open": ms(m["PageHost::new + open ~19k-item virtualized sidebar + render"][0]),
        "sidebar_19k_warm": ms(m["warm render with ~19k-item virtualized sidebar open"][0]),
        "sidebar_19k_typing": ms(m["typing edit while ~19k-item virtualized sidebar open + render"][0]),
        "outside_edit_1_in_search": ms(m["outside edit of 1 row while searching + render"][0]),
        "outside_edit_200_in_search": ms(step(m, r"outside edit of \d{2,} rows while searching \+ render")[0]),
        "wide_parent_create": ms(m["create among Wikipedia's children + render"][0]),
        "wide_parent_move_down": ms(m["move_down among Wikipedia's children + render"][0]),
        "wide_parent_delete": ms(m["delete among Wikipedia's children + render"][0]),
        "mirror_50_create": ms(m["mirror one bullet into 50 places + render"][0]),
        "mirror_50_typing": ms(m["typing in a bullet with 50 mirrors + render"][0]),
    }
    return app, ext


def parse_sync_run(out: str) -> dict:
    """`flowie-doc --bench sync_outline`: two outlines syncing through an in-memory server."""
    m, _ = parse_md_table(out)
    return {
        "records": int(m["sent"][1]),
        "first_sync_send": ms(step(m, r"first sync: send \d+ records")[0]),
        "first_sync_receive": ms(step(m, r"first sync: receive \d+ records")[0]),
        "save_received": ms(m["save what it received"][0]),
        "open_synced": ms(m["open the synced outline"][0]),
        "send_1k": ms(step(m, r"send \d+ edited records")[0]),
        "receive_1k": ms(step(m, r"receive \d+ remote edits")[0]),
        "send_one": ms(m["send one edit"][0]),
        "receive_one": ms(m["receive one remote edit"][0]),
        "idle_round": ms(m["an idle sync round"][0]),
        "heapUnsyncedMb": mb(m["one outline, unsynced"][1]),
        "heapSyncedMb": mb(m["one synced outline (its sync bases included)"][1]),
    }


def parse_wiki_report(report_dir: Path) -> dict:
    inputs = json.loads((report_dir / "inputs.json").read_text(encoding="utf-8"))["inputs"]
    wall = json.loads((report_dir / "wall-clock.json").read_text(encoding="utf-8"))["results"]
    wall_by_lang = {entry["name"]: entry["measurements"] for entry in wall}
    out: dict[str, dict] = {}
    for lang in ("zh", "en"):
        info = inputs[lang]
        phases = json.loads((report_dir / f"{lang}-phases.json").read_text(encoding="utf-8"))
        meas = wall_by_lang[lang]

        def med_p95(metric: str) -> tuple[float, float]:
            vals = sorted(float(r[metric]) for r in phases)
            p95 = vals[math.ceil(0.95 * len(vals)) - 1]
            return round(statistics.median(vals), 1), round(p95, 1)

        open_med, open_p95 = med_p95("open_ms")
        col_med, col_p95 = med_p95("collapse_ms")
        exp_med, exp_p95 = med_p95("expand_ms")
        walls = [float(m["time_wall_clock"]["value"]) for m in meas]
        rss = [float(m["memory_peak_resident"]["value"]) / (1024 * 1024) for m in meas]
        out[lang] = {
            "dataset": Path(info["path"]).name,
            "sizeMib": round(int(info["bytes"]) / (1024 * 1024), 1),
            "nodes": int(info["nodes"]),
            "roots": int(info["root_rows"]),
            "openMedian": open_med,
            "openP95": open_p95,
            "collapseMedian": col_med,
            "collapseP95": col_p95,
            "expandMedian": exp_med,
            "expandP95": exp_p95,
            "wallMedianS": round(statistics.median(walls), 2),
            "rssMib": round(statistics.median(rss)),
        }
    return out


def run_wiki_harness(zh: Path, en: Path, runs: int, warmup: int) -> dict:
    out = run_cmd([sys.executable, "scripts/bench/wikipedia.py", str(zh), str(en), "--runs", str(runs), "--warmup", str(warmup)])
    m = re.search(r"Report directory:\s*(.+)", out)
    if not m:
        raise RuntimeError("wikipedia.py did not report an output directory")
    return parse_wiki_report(Path(m.group(1).strip()))


def validate_store(data: dict) -> None:
    assert data.get("schemaVersion") == 1, "expected schemaVersion == 1"
    assert isinstance(data.get("environment"), dict), "missing environment"
    releases = data.get("releases")
    assert isinstance(releases, list) and len(releases) >= 1, "releases must be a non-empty list"
    latest_count = sum(1 for r in releases if r.get("isLatest"))
    assert latest_count == 1, f"expected exactly 1 isLatest release, found {latest_count}"
    seen = set()
    for r in releases:
        ver = r.get("version")
        assert isinstance(ver, str) and ver, "release missing version"
        assert ver not in seen, f"duplicate version {ver}"
        seen.add(ver)
        assert isinstance(r.get("app"), dict), f"{ver}: missing app section"
        # Snapshots before the sync suite existed have none.
        assert r.get("sync") is None or isinstance(r["sync"], dict), f"{ver}: sync section must be an object"


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--version", help="version string without leading v (default: workspace Cargo.toml version)")
    parser.add_argument("--date", default=dt.date.today().isoformat(), help="ISO date YYYY-MM-DD (default: today)")
    parser.add_argument("--summary-en", default="", help="one-line English release performance summary")
    parser.add_argument("--summary-zh", default="", help="one-line Chinese release performance summary")
    parser.add_argument("--discussion-zh", type=Path, help="optional Discussion #34 Chinese Markdown corpus")
    parser.add_argument("--discussion-en", type=Path, help="optional Discussion #34 English Markdown corpus")
    parser.add_argument("--skip-wiki", action="store_true", help="skip hyperfine Wikipedia benchmarks (carry forward previous wiki sections if present)")
    parser.add_argument("--runs", type=int, default=20, help="hyperfine measured runs (default: 20)")
    parser.add_argument("--warmup", type=int, default=2, help="hyperfine warmup runs (default: 2)")
    parser.add_argument("--check", action="store_true", help="validate docs/dev/benchmarks.json without running benchmarks")
    args = parser.parse_args()

    store = json.loads(BENCHMARKS_JSON.read_text(encoding="utf-8"))
    if args.check:
        validate_store(store)
        print(f"[bench-record] {BENCHMARKS_JSON.relative_to(ROOT)} OK ({len(store['releases'])} release snapshots)")
        return

    version = (args.version or read_workspace_version()).lstrip("v")
    commit = subprocess.run(["git", "rev-parse", "--short", "HEAD"], cwd=ROOT, text=True, capture_output=True, check=True).stdout.strip()
    rustc_ver = subprocess.run(["rustc", "-V"], text=True, capture_output=True, check=True).stdout.strip().split("(")[0].strip()

    run_cmd([sys.executable, "scripts/bench/fetch.py", "moby-dick"])
    out_core_5 = run_cmd(["cargo", "bench", "-p", "flowie-core", "--bench", "large_outline"])
    env20 = {**os.environ, "FLOWIE_BENCH_SCALE": "20"}
    out_core_20 = run_cmd(["cargo", "bench", "-p", "flowie-core", "--bench", "large_outline"], env=env20)
    core = parse_core_runs(out_core_5, out_core_20)

    out_app = run_cmd(["cargo", "bench", "-p", "flowie-app", "--bench", "super_outline"])
    app, app_ext = parse_app_run(out_app)

    out_sync = run_cmd(["cargo", "bench", "-p", "flowie-doc", "--bench", "sync_outline"])
    sync = parse_sync_run(out_sync)

    prev_latest = next((r for r in store["releases"] if r.get("version") == version), None) or store["releases"][0]
    if args.skip_wiki:
        wiki_public = prev_latest.get("wikiPublic")
        wiki_disc = prev_latest.get("wikiDiscussion")
    else:
        run_cmd([sys.executable, "scripts/bench/fetch.py", "wikipedia"])
        wiki_public = run_wiki_harness(
            ROOT / "target/bench-data/public-wiki/wiki-zh.md",
            ROOT / "target/bench-data/public-wiki/wiki-en.md",
            args.runs,
            args.warmup,
        )
        if args.discussion_zh and args.discussion_en:
            wiki_disc = run_wiki_harness(args.discussion_zh.expanduser(), args.discussion_en.expanduser(), args.runs, args.warmup)
        else:
            wiki_disc = prev_latest.get("wikiDiscussion")

    store["environment"]["rustc"] = rustc_ver
    existing = next((r for r in store["releases"] if r.get("version") == version), None)
    summary_en = args.summary_en or (existing["summary"]["en"] if existing else f"Flowie v{version} release benchmark snapshot.")
    summary_zh = args.summary_zh or (existing["summary"]["zh"] if existing else f"Flowie v{version} 发版性能基准快照。")

    entry = {
        "version": version,
        "tag": f"v{version}",
        "date": args.date,
        "commit": commit,
        "isLatest": True,
        "summary": {"en": summary_en, "zh": summary_zh},
        "core": core,
        "app": app,
        "appExtended": app_ext,
        "sync": sync,
        "wikiPublic": wiki_public,
        "wikiDiscussion": wiki_disc,
    }

    others = []
    for r in store["releases"]:
        if r.get("version") == version:
            continue
        r_copy = dict(r)
        r_copy["isLatest"] = False
        others.append(r_copy)
    store["releases"] = [entry, *others]
    validate_store(store)
    BENCHMARKS_JSON.write_text(json.dumps(store, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    print(f"[bench-record] updated {BENCHMARKS_JSON.relative_to(ROOT)} for v{version} ({commit})")


if __name__ == "__main__":
    main()
