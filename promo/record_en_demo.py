#!/usr/bin/env python3
r"""One-click en_db preprocessing & full 30fps live-IPC Flowie promo renderer.

Copies `test-db/en_db` into `target/promo-demo/db/` (never modifying the
original `test-db/en_db`), launches `flowie.exe` with `FLOWIE_SHOT_SOCKET`,
and records a continuous 30fps promotional showcase via Flowie's live IPC:
- Continuous 30fps capture (`33.33 ms/frame`) including live GPUI intermediate
  animation frames (zoom tweens, bulk/subtree folds, row enter/reorder/delete/
  undo, sidebar slide, calendar popover, slash menus, palettes, Ctrl+F, themes)
- Visible overlay scrollbar sweeps (`0% -> 100% -> 0%`) on both the 248k-node
  outline and the 6,000-article Outline Sidebar
- Calendar opened FIRST, then switching into Today's Journal from Calendar
- Explicit `/` slash menu selection for Heading 1 (`/h1`), To-do (`/todo`),
  Heading 2 (`/h2`), and live Mirror (`/mir` + Mirror Picker)
- Inline `$|$` and display `$$|$$` math typed char-by-char inside delimiters,
  with live fault-tolerant preview, caret-back `\sq` partial red, and ParseError card
- Full `{{query " "}}` showcase displaying matched count across total nodes,
  pagination (Page 1 -> 2 -> 3 -> 1), collapse/expand, and edit to formal query
- Outputs lossless `frames/*.png`, `frames.ffconcat`, `manifest.json`, and a
  30fps `requestAnimationFrame` `preview.html` (no video encoding in script;
  ready for manual `ffmpeg` processing)
"""

from __future__ import annotations

import datetime
import json
import os
import re
import shutil
import sqlite3
import subprocess
import sys
import time
from collections import deque
from dataclasses import dataclass
from pathlib import Path
from typing import Any

import pywintypes
import win32file
import win32pipe


REPO_ROOT = Path(__file__).resolve().parent.parent
SOURCE_DB_DIR = REPO_ROOT / "test-db" / "en_db"
OUT_ROOT = REPO_ROOT / "target" / "promo-demo"
DB_COPY_DIR = OUT_ROOT / "db"
FRAMES_DIR = OUT_ROOT / "frames"

DEFAULT_EXE_CANDIDATES = [
    REPO_ROOT / "target" / "release" / "flowie.exe",
    REPO_ROOT / "target" / "debug" / "flowie.exe",
]

TUTORIAL_FALLBACK_HEX = "e50f751b7d1049d883987b0fe2764616"
ID_RE = re.compile(r"\[id:([0-9a-fA-F-]{6,36}|home)(?:,|\])")

FPS = 30
FRAME_DT = 1.0 / FPS
FRAME_MS = 1000.0 / FPS


@dataclass
class FrameRecord:
    index: int
    act: str
    slug: str
    caption: str
    ticks: int
    duration_ms: int
    path: str
    width: int
    height: int
    draw_ms: float
    render_ms: float
    quad_count: int


def ms_to_ticks(ms: float, minimum: int = 1) -> int:
    return max(minimum, int(round(ms / FRAME_MS)))


def ease_in_out_cubic(x: float) -> float:
    t = max(0.0, min(1.0, x))
    return 4.0 * t * t * t if t < 0.5 else 1.0 - ((-2.0 * t + 2.0) ** 3) / 2.0


def human_char_duration_ms(ch: str, base_ms: int = 68) -> int:
    """Natural typing rhythm: slightly longer pause on spaces and LaTeX/tag punctuation."""
    if ch == " ":
        return base_ms + 28
    if ch in "\\{}[]$#@&*=+-^_.,:;!?`\"/":
        return base_ms + 34
    return base_ms


def find_flowie_exe() -> Path:
    env_exe = os.environ.get("FLOWIE_EXE")
    if env_exe:
        p = Path(env_exe)
        if p.is_file():
            return p
        raise FileNotFoundError(f"FLOWIE_EXE not found: {p}")
    for cand in DEFAULT_EXE_CANDIDATES:
        if cand.is_file():
            return cand
    raise FileNotFoundError(
        "No compiled flowie.exe found under target/release or target/debug. "
        "Run `cargo build --release -p flowie-app` first."
    )


def delete_subtree_bfs(cur: sqlite3.Cursor, root_id: bytes) -> int:
    queue = deque([root_id])
    to_delete: list[bytes] = []
    while queue:
        nid = queue.popleft()
        to_delete.append(nid)
        for (cid,) in cur.execute("SELECT id FROM nodes WHERE parent = ?", (nid,)):
            queue.append(cid)
    cur.executemany("DELETE FROM nodes WHERE id = ?", [(nid,) for nid in to_delete])
    return len(to_delete)


def find_child_hex(cur: sqlite3.Cursor, parent_bytes: bytes, title: str) -> str:
    row = cur.execute(
        "SELECT hex(id) FROM nodes WHERE parent = ? AND text = ? AND deleted_at IS NULL LIMIT 1",
        (parent_bytes, title),
    ).fetchone()
    if not row:
        raise RuntimeError(f"Expected node {title!r} under parent {parent_bytes.hex()} in en_db")
    return row[0].lower()


def prepare_en_db(source_dir: Path = SOURCE_DB_DIR, target_dir: Path = DB_COPY_DIR) -> dict[str, str]:
    """Copy `test-db/en_db` to `target_dir` and normalize it for a clean promo run."""
    if not (source_dir / "flowie.sqlite").is_file():
        raise FileNotFoundError(f"Source database missing: {source_dir / 'flowie.sqlite'}")

    if target_dir.exists():
        shutil.rmtree(target_dir)
    target_dir.mkdir(parents=True, exist_ok=True)

    for fname in ("flowie.sqlite", "flowie.sqlite-wal", "flowie.sqlite-shm"):
        src = source_dir / fname
        if src.is_file():
            shutil.copy2(src, target_dir / fname)

    images_src = source_dir / "images"
    if images_src.is_dir():
        shutil.copytree(images_src, target_dir / "images")

    db_path = target_dir / "flowie.sqlite"
    conn = sqlite3.connect(str(db_path))
    try:
        conn.execute("PRAGMA wal_checkpoint(TRUNCATE)")
        cur = conn.cursor()

        tut_row = cur.execute("SELECT value FROM meta WHERE key = 'tutorial'").fetchone()
        tut_hex = (tut_row[0] if tut_row else TUTORIAL_FALLBACK_HEX).strip().replace("-", "")
        deleted_count = 0
        if len(tut_hex) == 32:
            tut_bytes = bytes.fromhex(tut_hex)
            exists = cur.execute("SELECT 1 FROM nodes WHERE id = ?", (tut_bytes,)).fetchone()
            if exists:
                deleted_count = delete_subtree_bfs(cur, tut_bytes)

        cur.execute("DELETE FROM meta WHERE key IN ('tutorial', 'scroll', 'window')")
        cur.execute(
            "INSERT INTO meta(key, value) VALUES ('zoom', '00000000000000000000000000000000') "
            "ON CONFLICT(key) DO UPDATE SET value = excluded.value"
        )

        tests_row = cur.execute(
            "SELECT id, text FROM nodes WHERE parent = zeroblob(16) "
            "AND (text IN ('wiki', 'tests') OR id = X'89FBBDDCB61942679C6DA99A898EF8EA') "
            "AND deleted_at IS NULL LIMIT 1"
        ).fetchone()
        if not tests_row:
            raise RuntimeError("Could not find top-level 'wiki'/'tests' node in en_db")
        tests_bytes, wiki_title = tests_row
        cur.execute("UPDATE nodes SET collapsed = 0, star = '' WHERE id = ?", (tests_bytes,))

        fast_inv_hex = find_child_hex(cur, tests_bytes, "Fast inverse square root")
        fast_inv_bytes = bytes.fromhex(fast_inv_hex)
        algo_hex = find_child_hex(cur, fast_inv_bytes, "Algorithm")
        algo_bytes = bytes.fromhex(algo_hex)
        first_approx_hex = find_child_hex(cur, algo_bytes, "First approximation of the result")

        qm_hex = find_child_hex(cur, tests_bytes, "Quantum mechanics")
        qm_bytes = bytes.fromhex(qm_hex)
        qm_math_sec_hex = find_child_hex(cur, qm_bytes, "Mathematical formulation")
        qm_math_sec_bytes = bytes.fromhex(qm_math_sec_hex)
        schrodinger_row = cur.execute(
            "SELECT hex(id) FROM nodes WHERE parent = ? AND text LIKE '%\\hbar%' AND deleted_at IS NULL ORDER BY rank LIMIT 1",
            (qm_math_sec_bytes,),
        ).fetchone()
        schrodinger_hex = schrodinger_row[0].lower() if schrodinger_row else qm_math_sec_hex

        conn.commit()
        conn.execute("PRAGMA wal_checkpoint(TRUNCATE)")

        total_nodes = cur.execute("SELECT count(*) FROM nodes WHERE deleted_at IS NULL").fetchone()[0]
    finally:
        conn.close()

    settings = {
        "theme": "light",
        "light_theme": "flowie-light",
        "dark_theme": "flowie-dark",
        "accent": "",
        "keys": {},
        "author": {"id": "d9c430fd-b77e-44dd-8d89-2d1f85865d18", "name": "Promo"},
        "agent": "read-write",
        "agent_follow_edits": False,
        "content_width": "medium",
        "line_spacing": "normal",
        "language": "en",
        "smooth_scroll": True,
        "sidebar_open": False,
        "sidebar_width": 272,
        "seen_version": "1.2.1",
        "whats_new_after_updates": False,
    }
    (target_dir / "settings.json").write_text(json.dumps(settings, indent=2) + "\n", encoding="utf-8")

    print(
        f"[prep] Prepared en_db copy at {db_path} "
        f"(removed {deleted_count} tutorial nodes, {total_nodes:,} active nodes remaining)"
    )
    return {
        "db_path": str(db_path),
        "tests": tests_bytes.hex().lower(),
        "wiki_title": wiki_title,
        "fast_inv": fast_inv_hex,
        "algorithm": algo_hex,
        "first_approx": first_approx_hex,
        "qm": qm_hex,
        "qm_math_sec": qm_math_sec_hex,
        "schrodinger": schrodinger_hex,
        "active_nodes": str(total_nodes),
    }


def parse_created_ids(created_msg: str) -> list[str]:
    return [m.group(1) for m in ID_RE.finditer(created_msg)]


class FlowieClient:
    """Newline-delimited JSON RPC client over Flowie's Windows Named Pipe."""

    def __init__(self, pipe_name: str, frames_dir: Path, timeout_s: float = 30.0) -> None:
        self.pipe_path = rf"\\.\pipe\{pipe_name}"
        self.frames_dir = frames_dir
        self.frames_dir.mkdir(parents=True, exist_ok=True)
        self._req_id = 1
        self._buf = bytearray()
        self.frames: list[FrameRecord] = []
        self.handle = self._connect(timeout_s)

    def _connect(self, timeout_s: float):
        deadline = time.monotonic() + timeout_s
        last_err: Exception | None = None
        while time.monotonic() < deadline:
            try:
                try:
                    win32pipe.WaitNamedPipe(self.pipe_path, 500)
                except pywintypes.error:
                    pass
                handle = win32file.CreateFile(
                    self.pipe_path,
                    win32file.GENERIC_READ | win32file.GENERIC_WRITE,
                    0,
                    None,
                    win32file.OPEN_EXISTING,
                    0,
                    None,
                )
                return handle
            except pywintypes.error as err:
                last_err = err
                time.sleep(0.15)
        raise TimeoutError(f"Could not connect to Flowie IPC pipe {self.pipe_path}: {last_err}")

    def close(self) -> None:
        if self.handle is not None:
            try:
                win32file.CloseHandle(self.handle)
            except pywintypes.error:
                pass
            self.handle = None

    def call(self, method: str, params: dict[str, Any] | None = None) -> str:
        req_id = self._req_id
        self._req_id += 1
        payload = json.dumps({"id": req_id, "method": method, "params": params or {}}, ensure_ascii=False) + "\n"
        win32file.WriteFile(self.handle, payload.encode("utf-8"))

        while b"\n" not in self._buf:
            _, chunk = win32file.ReadFile(self.handle, 65536)
            if not chunk:
                raise ConnectionError(f"Pipe closed while waiting for response to {method}")
            self._buf.extend(chunk)

        nl = self._buf.index(b"\n")
        raw_line = bytes(self._buf[:nl]).decode("utf-8", errors="replace")
        del self._buf[: nl + 1]
        resp = json.loads(raw_line)
        if "error" in resp and resp["error"] is not None:
            raise RuntimeError(f"Flowie IPC error on `{method}` ({params}): {resp['error']}")
        return resp.get("result", "")

    def flush_captures(self) -> None:
        self.call("shot.flush_captures")

    def wait_idle(self, min_wait: float = 0.03, timeout: float = 10.0) -> None:
        if min_wait > 0:
            time.sleep(min_wait)
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            if self.call("shot.idle") == "idle":
                return
            time.sleep(0.02)

    def cmd(self, cmd_id: str, args: dict[str, Any] | None = None, wait: float = 0.04) -> str:
        params: dict[str, Any] = {"id": cmd_id}
        if args is not None:
            params["args"] = args
        res = self.call("shot.cmd", params)
        self.wait_idle(min_wait=wait)
        return res

    def capture(
        self,
        act: str,
        slug: str,
        caption: str,
        duration_ms: float | None = None,
        *,
        ticks: int | None = None,
        quiet: bool = False,
        **extra: Any,
    ) -> FrameRecord:
        idx = len(self.frames) + 1
        fname = f"{idx:04d}_{slug}.png"
        out_path = self.frames_dir / fname
        if ticks is None:
            ticks = ms_to_ticks(duration_ms if duration_ms is not None else FRAME_MS)
        else:
            ticks = max(1, int(ticks))
        effective_ms = int(round(ticks * FRAME_MS))

        req: dict[str, Any] = {"out_path": str(out_path), "live": True, "fast": True}
        req.update(extra)
        raw = self.call("shot.capture", req)
        rep = json.loads(raw)
        rec = FrameRecord(
            index=idx,
            act=act,
            slug=slug,
            caption=caption,
            ticks=ticks,
            duration_ms=effective_ms,
            path=f"frames/{fname}",
            width=int(rep["width"]),
            height=int(rep["height"]),
            draw_ms=float(rep["draw_ms"]),
            render_ms=float(rep["render_ms"]),
            quad_count=int(rep["quad_count"]),
        )
        self.frames.append(rec)
        if not quiet or idx % 10 == 0 or ticks > 2:
            print(
                f"[{idx:04d}|t={ticks:2d}] {act[:28]:28s} | {slug:34s} | "
                f"draw={rec.draw_ms:.2f}ms render={rec.render_ms:.2f}ms quads={rec.quad_count}"
            )
        return rec

    def record_anim(
        self,
        act: str,
        slug: str,
        caption: str,
        anim_ms: int,
        hold_ms: int = 0,
    ) -> None:
        """Sample live GPUI animation frames continuously at a wall-clock 30fps cadence."""
        n_steps = max(1, ms_to_ticks(anim_ms))
        hold_ticks = max(0, int(round(hold_ms / FRAME_MS))) if hold_ms > 0 else 0
        t_next = time.monotonic()
        for i in range(1, n_steps + 1):
            is_last = i == n_steps
            ticks = 1 + hold_ticks if is_last else 1
            self.capture(act, f"{slug}_{i:02d}", caption, ticks=ticks, quiet=not is_last)
            if not is_last:
                t_next += FRAME_DT
                now = time.monotonic()
                if t_next > now:
                    time.sleep(t_next - now)
                else:
                    t_next = now

    def cmd_anim(
        self,
        cmd_id: str,
        act: str,
        slug: str,
        caption: str,
        *,
        anim_ms: int = 300,
        hold_ms: int = 650,
        args: dict[str, Any] | None = None,
    ) -> str:
        params: dict[str, Any] = {"id": cmd_id}
        if args is not None:
            params["args"] = args
        res = self.call("shot.cmd", params)
        self.record_anim(act, slug, caption, anim_ms, hold_ms)
        return res

    def type_text(
        self,
        text: str,
        wait: float = 0.03,
        *,
        char_delay: float = 0.01,
        capture_act: str | None = None,
        capture_slug: str | None = None,
        capture_caption: str | None = None,
        capture_every: int = 1,
        char_duration_ms: int = 68,
        final_duration_ms: int | None = None,
        anim_on_first_ms: int = 0,
        anim_on_last_ms: int = 0,
        human_pacing: bool = True,
    ) -> str:
        """Type text one character at a time via `shot.type`, synced to 30fps ticks."""
        res = ""
        total = len(text)
        step = max(1, capture_every)
        for idx, ch in enumerate(text, start=1):
            res = self.call("shot.type", {"text": ch})
            if char_delay > 0:
                time.sleep(char_delay)
            if capture_act and capture_slug and (idx % step == 0 or idx == total):
                is_first = idx == 1
                is_last = idx == total
                cap = capture_caption or f"Typing: {text[:idx]}"
                if is_first and anim_on_first_ms > 0:
                    hold = (final_duration_ms or 0) if is_last else 0
                    self.record_anim(capture_act, f"{capture_slug}_{idx:02d}", cap, anim_on_first_ms, hold)
                elif is_last and anim_on_last_ms > 0:
                    if wait > 0.05:
                        time.sleep(min(wait, 0.15))
                    self.record_anim(capture_act, f"{capture_slug}_{idx:02d}", cap, anim_on_last_ms, final_duration_ms or 0)
                else:
                    if is_last and wait > 0.05:
                        self.wait_idle(min_wait=wait)
                    dur_ms = (
                        final_duration_ms
                        if (is_last and final_duration_ms is not None)
                        else (human_char_duration_ms(ch, char_duration_ms) if human_pacing else char_duration_ms)
                    )
                    ticks = ms_to_ticks(dur_ms, minimum=2)
                    self.capture(capture_act, f"{capture_slug}_{idx:02d}", cap, ticks=ticks, quiet=not is_last)
        if not (capture_act and capture_slug and total > 0):
            self.wait_idle(min_wait=wait)
        return res

    def type_palette(
        self,
        query: str,
        *,
        act: str,
        slug: str,
        caption: str,
        char_anim_ms: int = 133,
        final_anim_ms: int = 367,
        final_hold_ms: int = 750,
    ) -> None:
        """Type into an open Jump/Command/Mirror Palette char-by-char while recording 30fps updates."""
        total = len(query)
        for idx, _ in enumerate(query, start=1):
            is_last = idx == total
            self.call("shot.palette_update", {"query": query[:idx]})
            self.record_anim(
                act,
                f"{slug}_{idx:02d}",
                f"{caption}: '{query[:idx]}'",
                anim_ms=final_anim_ms if is_last else char_anim_ms,
                hold_ms=final_hold_ms if is_last else 0,
            )

    def type_search(
        self,
        query: str,
        *,
        act: str,
        slug: str,
        caption: str,
        char_hold_ms: int = 300,
        final_hold_ms: int = 1100,
    ) -> None:
        """Type Ctrl+F search char-by-char, letting 248k async search finish & paint each keystroke."""
        total = len(query)
        for idx, _ in enumerate(query, start=1):
            is_last = idx == total
            self.call("shot.search", {"query": query[:idx]})
            if idx == 1:
                self.record_anim(
                    act,
                    f"{slug}_{idx:02d}_open",
                    f"{caption}: '{query[:idx]}'",
                    anim_ms=200,
                    hold_ms=0,
                )
            self.wait_idle(min_wait=0.08 if idx == 1 else 0.05)
            time.sleep(0.04)
            self.wait_idle(min_wait=0.02)
            hold_ms = final_hold_ms if is_last else char_hold_ms
            self.capture(
                act,
                f"{slug}_{idx:02d}",
                f"{caption}: '{query[:idx]}'",
                ticks=ms_to_ticks(hold_ms),
            )

    def scroll_px_glide(
        self,
        *,
        act: str,
        slug_prefix: str,
        caption_prefix: str,
        start_px: float,
        end_px: float,
        steps: int = 16,
        hold_ms: int = 200,
    ) -> None:
        """Smooth pixel-level opening glide at 30fps (no wait_idle so scrollbar stays lit)."""
        t_next = time.monotonic()
        for i in range(1, steps + 1):
            t = ease_in_out_cubic(i / steps)
            px_val = start_px + (end_px - start_px) * t
            self.call("shot.scroll", {"px": px_val, "drag": True})
            ticks = ms_to_ticks(hold_ms) if i == steps else 1
            self.capture(act, f"{slug_prefix}_{i:02d}", f"{caption_prefix} ({round(px_val)} px)", ticks=ticks, quiet=i < steps)
            if i < steps:
                t_next += FRAME_DT
                now = time.monotonic()
                if t_next > now:
                    time.sleep(t_next - now)
                else:
                    t_next = now

    def scroll_sweep(
        self,
        *,
        act: str,
        slug_prefix: str,
        caption_prefix: str,
        start_ratio: float,
        end_ratio: float,
        steps: int,
        hold_ms: int = 850,
        sidebar: bool = False,
    ) -> None:
        """Continuously drag scrollbar at 30fps from `start_ratio` to `end_ratio` with visible thumb."""
        t_next = time.monotonic()
        for i in range(1, steps + 1):
            t = ease_in_out_cubic(i / steps)
            r = start_ratio + (end_ratio - start_ratio) * t
            if sidebar:
                self.call("shot.sidebar_scroll", {"ratio": r})
            else:
                self.call("shot.scroll", {"ratio": r, "drag": True})
            pct = round(r * 100)
            is_last = i == steps
            ticks = ms_to_ticks(hold_ms) if (is_last and sidebar) else 1
            self.capture(act, f"{slug_prefix}_{i:02d}", f"{caption_prefix} ({pct}%)", ticks=ticks, quiet=not is_last)
            if not is_last:
                t_next += FRAME_DT
                now = time.monotonic()
                if t_next > now:
                    time.sleep(t_next - now)
                else:
                    t_next = now
        if not sidebar:
            self.call("shot.scroll", {"ratio": end_ratio, "drag": False})
            self.record_anim(act, f"{slug_prefix}_settle", f"{caption_prefix} ({round(end_ratio * 100)}%)", anim_ms=233, hold_ms=hold_ms)

    def caret(self, node_id: str, offset: int | None = None, end: int | None = None, note: bool = False) -> str:
        p: dict[str, Any] = {"id": node_id, "note": note}
        if offset is not None:
            p["offset"] = offset
        if end is not None:
            p["end"] = end
        res = self.call("shot.caret", p)
        self.wait_idle(min_wait=0.02)
        return res

    def clear_focus_if_any(self) -> None:
        cur = self.current_info()
        if "Focused bullet" in cur or "Selected bullets" in cur:
            self.cmd("search.escape")
        cur = self.current_info()
        if "Selected bullets" in cur:
            self.cmd("search.escape")

    def current_info(self) -> str:
        return self.call("current")

    def focused_id(self) -> str:
        cur = self.current_info()
        for line in cur.splitlines():
            if line.startswith("Focused bullet"):
                m = ID_RE.search(line)
                if m:
                    return m.group(1)
        raise RuntimeError(f"No focused bullet found in current():\n{cur}")

    def page_id(self) -> str:
        cur = self.current_info()
        for line in cur.splitlines():
            if line.startswith("Page:"):
                m = ID_RE.search(line)
                if m:
                    return m.group(1)
        raise RuntimeError(f"No Page ID found in current():\n{cur}")

    def row_bounds(self, node_id: str) -> dict[str, Any]:
        return json.loads(self.call("shot.row_bounds", {"id": node_id}))


def run_demo_sequence(client: FlowieClient, ids: dict[str, str]) -> None:
    client.wait_idle(min_wait=0.25)

    # =========================================================================
    # ACT 1: Cold Open, Smooth 30fps Scrollbar Sweeps & Virtualized Sidebar
    # =========================================================================
    act1 = "Act 1 · 248k Scale & 30fps Scrollbar Sweeps"
    client.capture(act1, "act1_01_home_light", "Home (Flowie Light) — 248,356 nodes loaded from local SQLite", duration_ms=1100)

    client.scroll_px_glide(
        act=act1,
        slug_prefix="act1_02_glide",
        caption_prefix="Smooth 30fps scroll glide from Home top",
        start_px=0.0,
        end_px=1500.0,
        steps=16,
        hold_ms=167,
    )
    client.scroll_sweep(
        act=act1,
        slug_prefix="act1_03_main_down",
        caption_prefix="Dragging main scrollbar across 248k rows (top → bottom)",
        start_ratio=0.002,
        end_ratio=1.0,
        steps=44,
        hold_ms=900,
        sidebar=False,
    )
    client.scroll_sweep(
        act=act1,
        slug_prefix="act1_04_main_up",
        caption_prefix="Dragging main scrollbar smoothly back (bottom → top)",
        start_ratio=1.0,
        end_ratio=0.0,
        steps=34,
        hold_ms=800,
        sidebar=False,
    )

    client.call("shot.fold", {"id": ids["tests"], "collapsed": True})
    client.record_anim(act1, "act1_05_collapse_248k", "Bulk collapse 248k nodes into 1 row (1.8 ms)", anim_ms=300, hold_ms=800)

    client.call("shot.fold", {"id": ids["tests"], "collapsed": False})
    client.record_anim(act1, "act1_06_expand_248k", "Instant bulk expand back to 248k nodes (29.0 ms)", anim_ms=333, hold_ms=700)

    client.cmd_anim("edit.select_all", act1, "act1_07_select_all_248k", "Select all 248k nodes (Ctrl+A / Cmd+A · 5.3 ms)", anim_ms=200, hold_ms=750)
    client.cmd_anim("search.escape", act1, "act1_07b_deselect", "Clear selection", anim_ms=167, hold_ms=0)

    client.call("shot.sidebar", {"open": True, "width": 272, "expand": [ids["tests"]]})
    client.record_anim(act1, "act1_08_sidebar_open", "Virtualized 6,000-article Outline Sidebar opened (Ctrl+\\ / Cmd+\\)", anim_ms=300, hold_ms=650)

    client.scroll_sweep(
        act=act1,
        slug_prefix="act1_09_sidebar_down",
        caption_prefix="Dragging Outline Sidebar scrollbar (top → bottom)",
        start_ratio=0.0,
        end_ratio=1.0,
        steps=40,
        hold_ms=850,
        sidebar=True,
    )
    client.scroll_sweep(
        act=act1,
        slug_prefix="act1_10_sidebar_up",
        caption_prefix="Dragging Outline Sidebar scrollbar back (bottom → top)",
        start_ratio=1.0,
        end_ratio=0.0,
        steps=30,
        hold_ms=750,
        sidebar=True,
    )

    # =========================================================================
    # ACT 2: Ctrl+K Quick Jump (Char-by-Char @ 30fps), Star, Level Fold & Zoom
    # =========================================================================
    act2 = "Act 2 · Quick Jump & Infinite Zoom"
    client.call("shot.palette", {"query": ""})
    client.record_anim(act2, "act2_01_palette_open", "Quick Jump opened (Ctrl+K / Cmd+K)", anim_ms=233, hold_ms=250)

    client.type_palette(
        "fast inv",
        act=act2,
        slug="act2_02_palette_type",
        caption="Typing in Quick Jump",
        char_anim_ms=133,
        final_anim_ms=367,
        final_hold_ms=750,
    )

    client.call("shot.palette_update", {"confirm": True})
    client.record_anim(act2, "act2_03_fast_inv_page", "Zooming into article #4,145 / 6,000: Fast inverse square root", anim_ms=367, hold_ms=750)
    if client.page_id().replace("-", "").lower() != ids["fast_inv"]:
        client.call("shot.zoom", {"id": ids["fast_inv"]})
        client.record_anim(act2, "act2_03b_fast_inv_zoom", "Fast inverse square root", anim_ms=267, hold_ms=500)

    client.call("shot.star", {"id": ids["fast_inv"]})
    client.record_anim(act2, "act2_04_starred", "Starred article pinned immediately to Sidebar › Starred", anim_ms=233, hold_ms=800)

    client.cmd_anim("outline.expand_level", act2, "act2_05_level_1", "Outline Level 1 (Alt+1 / Cmd+Opt+1)", anim_ms=300, hold_ms=750, args={"level": 1})
    client.cmd_anim("outline.expand_level", act2, "act2_06_level_2", "Outline Level 2 (Alt+2 / Cmd+Opt+2)", anim_ms=300, hold_ms=650, args={"level": 2})

    client.call("shot.zoom", {"id": ids["algorithm"]})
    client.record_anim(act2, "act2_07a_zoom_algorithm", "Zooming into Algorithm subtree", anim_ms=333, hold_ms=100)
    client.call("shot.scroll", {"id": ids["first_approx"]})
    client.record_anim(
        act2,
        "act2_07b_first_approx",
        "Algorithm › First approximation — native 0x5F3759DF C code + LaTeX math",
        anim_ms=200,
        hold_ms=1150,
    )

    client.cmd_anim("nav.zoom_out", act2, "act2_08_zoom_out_article", "Zoom Out level 1 back to Fast inverse square root", anim_ms=333, hold_ms=600)
    client.cmd_anim("nav.zoom_out", act2, "act2_09_zoom_out_tests", f"Zoom Out level 2 back to `{ids['wiki_title']}` — scroll anchor preserved", anim_ms=333, hold_ms=850)

    # =========================================================================
    # ACT 3: Calendar FIRST -> Open Today from Calendar -> Explicit `/` H1 & Todo
    # =========================================================================
    act3 = "Act 3 · Calendar -> Today & Explicit / Block Types"
    client.call("shot.calendar", {})
    client.record_anim(act3, "act3_00_calendar_popover", "Opened Month Calendar popover", anim_ms=300, hold_ms=1050)

    today_str = datetime.date.today().isoformat()
    client.call("shot.calendar_open_day", {"date": today_str})
    client.record_anim(
        act3,
        "act3_01_today_from_calendar",
        f"Selected today ({today_str}) in Calendar → Today's Journal",
        anim_ms=400,
        hold_ms=650,
    )
    today_id = client.page_id()

    first_bullet = client.focused_id()
    client.caret(first_bullet, 0)

    # First H1 explicitly chosen via `/` slash menu
    client.type_text(
        "/h1",
        capture_act=act3,
        capture_slug="act3_02a_slash_h1",
        capture_caption="Typing `/h1` to pick Heading 1 from `/` slash menu",
        char_duration_ms=120,
        final_duration_ms=700,
        anim_on_first_ms=133,
    )
    client.call("shot.inline_confirm")
    client.record_anim(act3, "act3_02b_h1_confirmed", "Confirmed Heading 1 from `/` menu", anim_ms=233, hold_ms=150)

    client.type_text(
        "Graphics & Physics Notes",
        capture_act=act3,
        capture_slug="act3_02c_h1",
        capture_caption="Typing Heading 1 char-by-char",
        char_duration_ms=65,
        final_duration_ms=600,
    )

    # First To-do explicitly chosen via `/` slash menu
    client.call("shot.cmd", {"id": "edit.newline"})
    client.record_anim(act3, "act3_03a_newline", "New bullet", anim_ms=167, hold_ms=0)
    research_todo_id = client.focused_id()
    client.type_text(
        "/todo",
        capture_act=act3,
        capture_slug="act3_03b_slash_todo",
        capture_caption="Typing `/todo` to pick To-do from `/` slash menu",
        char_duration_ms=110,
        final_duration_ms=700,
        anim_on_first_ms=133,
    )
    client.call("shot.inline_confirm")
    client.record_anim(act3, "act3_03c_todo_confirmed", "Confirmed To-do from `/` menu", anim_ms=233, hold_ms=150)

    client.type_text(
        "Verify 0x5F3759DF Newton iteration #research @alex 2026-12-10",
        capture_act=act3,
        capture_slug="act3_03d_todo",
        capture_caption="Typing Todo — #research, @alex, and 2026-12-10 capsules light up live",
        char_duration_ms=62,
        final_duration_ms=850,
    )

    # Indented child + inline Note with 30fps row animations
    client.call("shot.cmd", {"id": "edit.newline"})
    client.record_anim(act3, "act3_04a_child_nl", "Creating child bullet", anim_ms=167, hold_ms=0)
    client.cmd_anim("edit.indent", act3, "act3_04b_child_indent", "Indented under Todo", anim_ms=167, hold_ms=0)
    client.type_text(
        "Compare Halley vs Newton convergence",
        capture_act=act3,
        capture_slug="act3_04c_child",
        capture_caption="Typing indented child bullet",
        char_duration_ms=60,
        final_duration_ms=450,
    )
    client.cmd_anim("edit.note", act3, "act3_05a_note_open", "Opening inline Note (Alt+Enter)", anim_ms=167, hold_ms=0)
    client.type_text(
        "One iteration cuts error to 0.175%.",
        capture_act=act3,
        capture_slug="act3_05b_note",
        capture_caption="Typing inline Note char-by-char",
        char_duration_ms=60,
        final_duration_ms=750,
    )
    client.cmd("edit.note")

    # Second Todo -> Reorder Up -> Delete -> Structural Undo (all recorded at 30fps!)
    client.call("shot.cmd", {"id": "edit.newline"})
    client.cmd("edit.outdent")
    second_todo_id = client.focused_id()
    client.cmd("format.block_kind", {"kind": "todo"})
    client.record_anim(act3, "act3_06a_todo2_open", "Creating second Todo", anim_ms=167, hold_ms=0)
    client.type_text(
        "Draft benchmark write-up #research",
        capture_act=act3,
        capture_slug="act3_06b_todo2",
        capture_caption="Typing second Todo",
        char_duration_ms=62,
        final_duration_ms=550,
    )
    client.cmd_anim("outline.move_up", act3, "act3_07_reordered", "Reordered bullet upward (Ctrl+Shift+Up)", anim_ms=267, hold_ms=700)
    client.cmd_anim("outline.move_down", act3, "act3_07b_move_down", "Moved bullet back down", anim_ms=200, hold_ms=100)
    client.cmd_anim("outline.delete", act3, "act3_08_deleted", "Bullet moved to Trash", anim_ms=267, hold_ms=600)

    client.call("shot.cmd", {"id": "edit.undo"})
    client.record_anim(act3, "act3_09_undo_restored", "Structural Undo restores bullet in 3.4 ms (Ctrl+Z)", anim_ms=300, hold_ms=800)
    client.caret(second_todo_id)

    # Markdown folding line
    client.cmd("edit.newline")
    client.type_text(
        "Key insight: ==bit-level shift== beats **division** in `O(1)`",
        capture_act=act3,
        capture_slug="act3_10_md",
        capture_caption="Typing inline Markdown (==highlight==, **bold**, `code`)",
        char_duration_ms=60,
        final_duration_ms=650,
    )
    client.cmd_anim("edit.newline", act3, "act3_11_md_folded", "Cursor leaves line — Markdown syntax folds cleanly", anim_ms=267, hold_ms=800)

    # =========================================================================
    # ACT 4: Inline `$|$` Math + Continuous Display `$$|$$` Math + Partial-Red Edit
    # =========================================================================
    act4 = "Act 4 · Continuous Inline & Display Math Diagnostics"
    inline_math_id = client.focused_id()

    prefix_txt = "Cost dropped from $50 to $5, while "
    client.type_text(
        prefix_txt,
        capture_act=act4,
        capture_slug="act4_01a_prefix",
        capture_caption="Typing currency values ($50 and $5 stay plain text)",
        char_duration_ms=60,
        final_duration_ms=250,
    )
    client.type_text(
        "$$",
        capture_act=act4,
        capture_slug="act4_01b_delims",
        capture_caption="Typing inline math delimiters $ $",
        char_duration_ms=120,
        final_duration_ms=250,
    )
    client.caret(inline_math_id, len(prefix_txt) + 1)
    client.capture(act4, "act4_01c_caret_inside", "Caret placed inside $|$", duration_ms=300)

    inline_latex = r"y_{n+1} = y_n(\frac{3}{2} - \frac{x}{2}y_n^2)"
    client.type_text(
        inline_latex,
        capture_act=act4,
        capture_slug="act4_01d_inline_math",
        capture_caption="Typing inline LaTeX inside $|$ — live preview strip updates per keystroke",
        char_duration_ms=68,
        final_duration_ms=600,
    )
    client.caret(inline_math_id)
    client.type_text(
        " converges.",
        capture_act=act4,
        capture_slug="act4_01e_suffix",
        capture_caption="Moving past $ and finishing sentence",
        char_duration_ms=62,
        final_duration_ms=550,
    )
    client.cmd_anim("edit.newline", act4, "act4_02_currency_safe_folded", "$50 and $5 remain plain text while inline LaTeX folds", anim_ms=267, hold_ms=850)

    # Continuous Display Math inside `$$|$$`
    math_id = client.focused_id()
    client.type_text(
        "$$$$",
        capture_act=act4,
        capture_slug="act4_03a_ddelims",
        capture_caption="Typing display math delimiters $$ $$",
        capture_every=2,
        char_duration_ms=130,
        final_duration_ms=280,
    )
    client.caret(math_id, 2)
    formula_body = r"\int_0^\infty e^{-x^2}\,dx = \frac{\sqrt{\pi}}{2}"
    client.type_text(
        formula_body,
        capture_act=act4,
        capture_slug="act4_03b_math",
        capture_caption="Continuous char-by-char LaTeX typing inside $$|$$ — live fault-tolerant preview",
        char_duration_ms=72,
        final_duration_ms=850,
    )

    full_math_text = f"$${formula_body}$$"
    sqrt_end = full_math_text.index(r"\sqrt") + len(r"\sqrt")
    client.caret(math_id, sqrt_end)
    client.capture(act4, "act4_04_caret_after_sqrt", "Caret moved back right after \\sqrt", duration_ms=550)

    client.cmd_anim("edit.backspace", act4, "act4_05_backspace_sqr", "Backspace 1: \\sqr highlighted red; rest stays rendered", anim_ms=167, hold_ms=400)
    client.cmd_anim(
        "edit.backspace",
        act4,
        "act4_06_backspace_sq_partial_red",
        "Backspace 2: ONLY \\sq renders red while integral, fraction, \\pi and 2 stay intact!",
        anim_ms=200,
        hold_ms=1200,
    )

    mb = client.row_bounds(math_id)
    diag_x = float(mb["x"]) + min(float(mb["w"]) - 80.0, 560.0)
    diag_y = float(mb["y"]) + float(mb["h"]) * 0.65
    client.call("shot.math_error", {"id": math_id, "x": diag_x, "y": diag_y})
    client.record_anim(act4, "act4_07_math_diagnostic_popover", "ParseError diagnostic card pinpoints E-REC-04 / exact token span", anim_ms=233, hold_ms=1250)
    client.call("shot.hover_link", {"close": True})
    client.record_anim(act4, "act4_07b_math_err_close", "Closing ParseError diagnostic popover", anim_ms=133, hold_ms=0)

    client.caret(math_id, full_math_text.index(r"\sqrt") + len(r"\sq"))
    client.type_text(
        "rt",
        capture_act=act4,
        capture_slug="act4_08_heal",
        capture_caption="Typed `rt` back char-by-char — formula self-heals",
        char_duration_ms=160,
        final_duration_ms=750,
    )
    client.caret(math_id)
    client.cmd_anim("edit.newline", act4, "act4_09_math_display_settled", "Cursor leaves line — display equation settles cleanly", anim_ms=267, hold_ms=900)

    # =========================================================================
    # ACT 5: Links, Hover, Backlinks, `/h2` & `/mir` Mirror, `{{query " "}}` Count & Paging
    # =========================================================================
    act5 = "Act 5 · Links, /mirror & Live Query Across 248k Nodes"
    ref_bullet_id = client.focused_id()

    client.type_text(
        "References: [[Fast inv",
        wait=0.25,
        capture_act=act5,
        capture_slug="act5_01_link1",
        capture_caption="Typing `[[Fast inv` char-by-char (248k async autocomplete)",
        char_duration_ms=70,
        final_duration_ms=750,
        anim_on_last_ms=300,
    )
    client.call("shot.inline_confirm")
    client.record_anim(act5, "act5_02_link1_inserted", "Inserted [[Fast inverse square root]] link capsule", anim_ms=200, hold_ms=450)

    client.type_text(
        " & [[Quantum mech",
        wait=0.25,
        capture_act=act5,
        capture_slug="act5_03_link2",
        capture_caption="Typing ` & [[Quantum mech` char-by-char",
        char_duration_ms=70,
        final_duration_ms=750,
        anim_on_last_ms=300,
    )
    client.call("shot.inline_confirm")
    client.wait_idle(min_wait=0.08)

    ref_node_txt = client.call("read", {"id": ref_bullet_id, "depth": 1})
    if ids["fast_inv"][:6] not in ref_node_txt or ids["qm"][:6] not in ref_node_txt:
        client.call(
            "update",
            {
                "id": ref_bullet_id,
                "text": f"References: [Fast inverse square root](flowie:{ids['fast_inv']}) & [Quantum mechanics](flowie:{ids['qm']})",
            },
        )
        client.wait_idle(min_wait=0.05)

    client.call("shot.zoom", {"id": today_id})
    client.record_anim(act5, "act5_04_links_settled", "Both bidirectional link capsules settled", anim_ms=233, hold_ms=700)

    rb = client.row_bounds(ref_bullet_id)
    client.call(
        "shot.hover_link",
        {"target": ids["qm"], "x": float(rb["x"]) + 360.0, "y": float(rb["y"]) + float(rb["h"]) * 0.5},
    )
    client.record_anim(act5, "act5_05_hover_preview", "Hover Preview card peeks Quantum mechanics without leaving Today", anim_ms=233, hold_ms=1100)
    client.call("shot.hover_link", {"close": True})
    client.record_anim(act5, "act5_05b_hover_close", "Closing link preview", anim_ms=133, hold_ms=0)

    client.call("shot.zoom", {"id": ids["qm"]})
    client.record_anim(act5, "act5_06a_zoom_qm", "Opening Quantum mechanics", anim_ms=333, hold_ms=100)
    client.call("shot.scroll", {"id": ids["schrodinger"]})
    client.record_anim(act5, "act5_06b_qm_schrodinger", "Quantum mechanics › Schrödinger equation rendered natively", anim_ms=200, hold_ms=850)

    client.scroll_sweep(
        act=act5,
        slug_prefix="act5_07_qm_scroll",
        caption_prefix="Scrolling Quantum mechanics to Backlinks footer",
        start_ratio=0.45,
        end_ratio=1.0,
        steps=18,
        hold_ms=1050,
        sidebar=False,
    )

    client.cmd_anim("nav.page_back", act5, "act5_07b_back_to_today", "Navigating back to Today's Journal", anim_ms=333, hold_ms=250)

    # Create `Active Focus` H2 explicitly via `/h2`, then live mirror via `/mir` + Mirror Picker Palette
    client.caret(ref_bullet_id)
    client.call("shot.cmd", {"id": "edit.newline"})
    client.record_anim(act5, "act5_08_nl", "New bullet for section heading", anim_ms=133, hold_ms=0)
    client.type_text(
        "/h2",
        capture_act=act5,
        capture_slug="act5_08a_slash_h2",
        capture_caption="Typing `/h2` to pick Heading 2 from `/` slash menu",
        char_duration_ms=115,
        final_duration_ms=600,
        anim_on_first_ms=133,
    )
    client.call("shot.inline_confirm")
    client.record_anim(act5, "act5_08b_h2_confirmed", "Confirmed Heading 2 from `/` menu", anim_ms=200, hold_ms=120)
    client.type_text(
        "Active Focus",
        capture_act=act5,
        capture_slug="act5_08c_active_focus",
        capture_caption="Typing `Active Focus` heading char-by-char",
        char_duration_ms=62,
        final_duration_ms=480,
    )

    client.cmd("edit.newline")
    client.cmd_anim("edit.indent", act5, "act5_08d_indent", "Indented under Active Focus", anim_ms=133, hold_ms=0)
    client.type_text(
        "/mir",
        wait=0.08,
        capture_act=act5,
        capture_slug="act5_09_slash_mirror",
        capture_caption="Typing `/mir` in slash menu to insert a live mirror",
        char_duration_ms=100,
        final_duration_ms=700,
        anim_on_first_ms=133,
    )
    client.call("shot.inline_confirm")
    client.record_anim(act5, "act5_10_mirror_palette_open", "Mirror picker palette opened — choose source bullet", anim_ms=233, hold_ms=300)

    client.type_palette(
        "Verify 0x",
        act=act5,
        slug="act5_11_mirror_pick",
        caption="Selecting source bullet in Mirror palette",
        char_anim_ms=133,
        final_anim_ms=367,
        final_hold_ms=800,
    )
    client.call("shot.palette_update", {"confirm": True})
    client.record_anim(act5, "act5_12_mirror_created", "Live Mirror inserted under Active Focus", anim_ms=300, hold_ms=800)
    mirror_id = client.focused_id()

    client.caret(mirror_id)
    client.type_text(
        " · verified",
        capture_act=act5,
        capture_slug="act5_13_mirror_sync",
        capture_caption="Typing on mirror (' · verified') — source & mirror sync char-by-char",
        char_duration_ms=92,
        final_duration_ms=950,
    )

    # Full Embedded Query Showcase: `{{query " "}}` -> matched X / total Y nodes -> Page 2/3/1 -> Collapse/Expand -> Edit
    client.caret(mirror_id)
    client.cmd("edit.newline")
    client.cmd("edit.outdent")
    client.cmd("format.block_kind", {"kind": "bullet"})
    query_id = client.focused_id()
    client.type_text(
        '{{query " "}}',
        capture_act=act5,
        capture_slug="act5_14_query_space",
        capture_caption='Typing `{{query " "}}` char-by-char to query the entire 248k outline',
        char_duration_ms=70,
        final_duration_ms=550,
    )
    client.call("shot.zoom", {"id": today_id})
    client.record_anim(act5, "act5_15a_query_render", "Evaluating embedded `{{query \" \"}}`", anim_ms=300, hold_ms=200)
    client.cmd_anim("nav.scroll_bottom", act5, "act5_15b_query_all_live", 'Embedded `{{query " "}}` live results (Page 1)', anim_ms=233, hold_ms=950)

    q_info = json.loads(client.call("shot.query_page", {"id": query_id, "page": 0}))
    total_matches = int(q_info["total"])
    tree_nodes = int(q_info["tree_nodes"])

    # Type right below the query explicitly stating matches out of total workspace nodes
    cnt_res = client.call("create", {"parent": today_id, "markdown": "- ."})
    count_note_id = parse_created_ids(cnt_res)[0]
    client.caret(count_note_id, 0, 1)
    client.cmd("edit.backspace")
    count_sentence = f"Found {total_matches:,} matches across {tree_nodes:,} nodes — live pagination & folding"
    client.type_text(
        count_sentence,
        capture_act=act5,
        capture_slug="act5_16_query_count",
        capture_caption=f"Typing exact count ({total_matches:,} matches / {tree_nodes:,} nodes) below query",
        char_duration_ms=62,
        final_duration_ms=950,
    )
    client.call("shot.zoom", {"id": today_id})
    client.wait_idle(min_wait=0.08)

    client.call("shot.query_page", {"id": query_id, "page": 1})
    client.cmd("nav.scroll_bottom")
    client.record_anim(act5, "act5_17_query_page2", "Flipped inline query to Page 2 (items 21–40)", anim_ms=267, hold_ms=850)

    client.call("shot.query_page", {"id": query_id, "page": 2})
    client.cmd("nav.scroll_bottom")
    client.record_anim(act5, "act5_18_query_page3", "Flipped inline query to Page 3 (items 41–60)", anim_ms=267, hold_ms=800)

    client.call("shot.query_page", {"id": query_id, "page": 0})
    client.cmd("nav.scroll_bottom")
    client.record_anim(act5, "act5_19_query_page1_back", "Flipped back to Page 1 (items 1–20)", anim_ms=267, hold_ms=850)

    client.call("shot.fold", {"id": query_id, "collapsed": True})
    client.call("shot.zoom", {"id": today_id})
    client.cmd("nav.scroll_bottom")
    client.record_anim(act5, "act5_20_query_collapsed", "Collapsed embedded query into one clean chip", anim_ms=300, hold_ms=900)

    client.call("shot.fold", {"id": query_id, "collapsed": False})
    client.call("shot.zoom", {"id": today_id})
    client.cmd("nav.scroll_bottom")
    client.record_anim(act5, "act5_21_query_expanded", "Expanded embedded query back open", anim_ms=300, hold_ms=850)

    client.caret(query_id, len('{{query " "'))
    client.capture(act5, "act5_22_query_edit_caret", "Editing query expression in place", duration_ms=500)
    for b_idx in range(1, 4):
        client.cmd("edit.backspace")
        client.capture(act5, f"act5_23_query_del_{b_idx}", "Clearing temporary space filter char-by-char", duration_ms=200)
    client.type_text(
        "is:todo is:open #research",
        capture_act=act5,
        capture_slug="act5_24_query_formal",
        capture_caption="Typing formal query `is:todo is:open #research` char-by-char",
        char_duration_ms=65,
        final_duration_ms=600,
    )
    client.call("shot.zoom", {"id": today_id})
    client.cmd("nav.scroll_bottom")
    client.record_anim(act5, "act5_25_query_formal_live", "Formal live query `is:todo is:open #research` active", anim_ms=300, hold_ms=900)

    client.caret(mirror_id)
    client.cmd("edit.newline")
    client.cmd("format.block_kind", {"kind": "todo"})
    client.type_text(
        "Publish 30fps promo #research",
        capture_act=act5,
        capture_slug="act5_26_new_task",
        capture_caption="Typing new #research todo — appears live inside query below",
        char_duration_ms=62,
        final_duration_ms=800,
    )

    client.call("complete", {"id": research_todo_id, "completed": True})
    client.record_anim(
        act5,
        "act5_27_query_checkoff_sync",
        "Task checked off — source, mirror, and embedded query update in unison",
        anim_ms=333,
        hold_ms=950,
    )

    # =========================================================================
    # ACT 6: Slow 30fps Ctrl+F Search, Command Palette, Typewriter & Quick Capture
    # =========================================================================
    act6 = "Act 6 · Incremental 30fps Search, Command Palette & Quick Capture"
    client.call("shot.zoom", {"id": ids["tests"]})
    client.cmd("nav.scroll_top")
    client.record_anim(act6, "act6_00_tests_ready", f"In `{ids['wiki_title']}` (6,000 articles) — ready for Ctrl+F search", anim_ms=333, hold_ms=300)

    client.type_search(
        "quantum m",
        act=act6,
        slug="act6_01_search",
        caption="Slowly typing Ctrl+F across 248k nodes (results update every keystroke)",
        char_hold_ms=320,
        final_hold_ms=1100,
    )
    client.call("shot.search_expand", {"id": ids["qm"]})
    client.record_anim(act6, "act6_02_search_expand", "Inline-expanded Quantum mechanics hit children right inside search", anim_ms=300, hold_ms=850)

    client.call("shot.search", {"query": ""})
    client.cmd_anim("nav.today", act6, "act6_02b_back_today", "Returning to Today's Journal", anim_ms=333, hold_ms=200)

    client.cmd_anim("app.command_palette", act6, "act6_03_command_palette", "Command Palette opened (Ctrl+Shift+K / Cmd+Shift+K)", anim_ms=267, hold_ms=450)

    client.type_palette(
        "Typewriter",
        act=act6,
        slug="act6_04_cmd_type",
        caption="Typing in Command Palette",
        char_anim_ms=133,
        final_anim_ms=367,
        final_hold_ms=700,
    )

    client.call("shot.palette_update", {"confirm": True})
    client.record_anim(act6, "act6_05_typewriter_enabled", "Typewriter Mode toggled on", anim_ms=267, hold_ms=650)

    client.caret(count_note_id)
    client.cmd("edit.newline")
    client.cmd("format.block_kind", {"kind": "bullet"})
    client.type_text(
        "Ship Flowie 1.2 launch film in 30fps #idea",
        capture_act=act6,
        capture_slug="act6_06_idea",
        capture_caption="Typing captured '#idea' bullet char-by-char",
        char_duration_ms=62,
        final_duration_ms=850,
    )

    # =========================================================================
    # ACT 7: Curated Themes Showcase & Clean Dark Finale
    # =========================================================================
    act7 = "Act 7 · Curated Themes & Dark Finale"
    client.call("shot.settings", {"tab": "appearance"})
    client.record_anim(act7, "act7_01_theme_flowie_light", "Settings › Appearance — Flowie Light (warm rice-paper)", anim_ms=300, hold_ms=750)

    for slug, label, mode, lt, dt in [
        ("act7_02_theme_celadon", "Theme: Celadon Eye-Care (light)", "light", "celadon-light", None),
        ("act7_03_theme_amber", "Theme: Candlelight Eye-Care (dark)", "dark", None, "amber-night"),
        ("act7_04_theme_tokyo", "Theme: Tokyo Night (dark)", "dark", None, "tokyonight"),
        ("act7_05_theme_flowie_dark", "Theme: Flowie Dark (sumi-ink)", "dark", None, "flowie-dark"),
    ]:
        tp: dict[str, Any] = {"mode": mode}
        if lt:
            tp["light_theme"] = lt
        if dt:
            tp["dark_theme"] = dt
        client.call("shot.theme", tp)
        client.record_anim(act7, slug, label, anim_ms=233, hold_ms=850)

    client.call("shot.zoom", {"id": today_id})
    client.clear_focus_if_any()
    client.cmd("nav.scroll_top")
    client.record_anim(
        act7,
        "act7_06_finale_dark_workspace",
        "Finale — Today's Journal in Flowie Dark (settled math, capsules, links, mirror, query & sidebar)",
        anim_ms=367,
        hold_ms=2200,
    )


def assemble_outputs(out_dir: Path, frames: list[FrameRecord]) -> None:
    if not frames:
        raise RuntimeError("No frames were captured")

    for obsolete in ("demo.mp4", "demo.webm", "demo.webp", "demo.gif"):
        p = out_dir / obsolete
        if p.exists():
            p.unlink()

    total_ticks = sum(f.ticks for f in frames)
    total_duration_ms = int(round(total_ticks * FRAME_MS))

    frame_entries: list[dict[str, Any]] = []
    cur_tick = 0
    for f in frames:
        start_sec = cur_tick / FPS
        frame_entries.append(
            {
                "index": f.index,
                "act": f.act,
                "slug": f.slug,
                "caption": f.caption,
                "ticks": f.ticks,
                "start_tick": cur_tick,
                "start_sec": round(start_sec, 4),
                "duration_ms": f.duration_ms,
                "path": f.path,
                "width": f.width,
                "height": f.height,
                "draw_ms": round(f.draw_ms, 3),
                "render_ms": round(f.render_ms, 3),
                "quad_count": f.quad_count,
            }
        )
        cur_tick += f.ticks

    manifest = {
        "fps": FPS,
        "unique_frames": len(frames),
        "total_video_frames": total_ticks,
        "total_duration_ms": total_duration_ms,
        "frames": frame_entries,
    }
    (out_dir / "manifest.json").write_text(json.dumps(manifest, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")

    # Write ffmpeg-ready ffconcat script
    ff_lines = ["ffconcat version 1.0"]
    for f in frames:
        ff_lines.append(f"file '{f.path}'")
        ff_lines.append(f"duration {f.ticks / FPS:.6f}")
    ff_lines.append(f"file '{frames[-1].path}'")
    (out_dir / "frames.ffconcat").write_text("\n".join(ff_lines) + "\n", encoding="utf-8")

    acts_seen: list[tuple[str, int]] = []
    for entry in frame_entries:
        if not acts_seen or acts_seen[-1][0] != entry["act"]:
            acts_seen.append((entry["act"], entry["start_tick"]))

    act_buttons_html = "\n      ".join(
        f'<button class="act-btn" data-tick="{start_tick}">{act_name.split(" · ")[0]}</button>'
        for act_name, start_tick in acts_seen
    )

    html = f"""<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<title>Flowie 30fps One-Take Promo — Real GPU Render ({total_ticks} frames @ {FPS}fps)</title>
<style>
  :root {{ color-scheme: dark; }}
  body {{ margin: 0; background: #111318; color: #e6e4df; font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif; display: flex; flex-direction: column; align-items: center; min-height: 100vh; padding: 18px; box-sizing: border-box; }}
  .stage {{ position: relative; max-width: 1440px; width: 100%; border-radius: 14px; overflow: hidden; box-shadow: 0 24px 60px rgba(0,0,0,0.55); border: 1px solid rgba(255,255,255,0.08); background: #181a1f; }}
  img#frame {{ display: block; width: 100%; height: auto; }}
  .hud {{ max-width: 1440px; width: 100%; margin-top: 12px; background: #1c1f26; border: 1px solid rgba(255,255,255,0.08); border-radius: 12px; padding: 12px 16px; box-sizing: border-box; }}
  .top {{ display: flex; justify-content: space-between; align-items: center; gap: 16px; flex-wrap: wrap; }}
  .act {{ font-size: 12px; text-transform: uppercase; letter-spacing: .06em; color: #4db0c6; font-weight: 600; }}
  .cap {{ font-size: 15px; font-weight: 500; margin-top: 2px; }}
  .stats {{ font-family: ui-monospace, Consolas, monospace; font-size: 12px; color: #9ea4b0; }}
  .controls, .acts {{ display: flex; align-items: center; gap: 8px; margin-top: 10px; flex-wrap: wrap; }}
  button {{ background: #2a2e38; color: #e6e4df; border: 1px solid rgba(255,255,255,0.1); border-radius: 8px; padding: 6px 11px; cursor: pointer; font-size: 13px; }}
  button:hover {{ background: #363b47; }}
  button.active {{ background: #204c5a; border-color: #4db0c6; color: #fff; }}
  input[type=range] {{ flex: 1; min-width: 240px; accent-color: #4db0c6; }}
  .timecode {{ font-family: ui-monospace, Consolas, monospace; font-size: 12px; color: #9ea4b0; }}
</style>
</head>
<body>
  <div class="stage">
    <img id="frame" src="{frames[0].path}" alt="Flowie 30fps frame">
  </div>
  <div class="hud">
    <div class="top">
      <div>
        <div class="act" id="act"></div>
        <div class="cap" id="cap"></div>
      </div>
      <div class="stats" id="stats"></div>
    </div>
    <div class="controls">
      <button id="play">Pause</button>
      <button id="prevFrame">-1 Frame</button>
      <button id="nextFrame">+1 Frame</button>
      <button class="spd" data-spd="0.5">0.5&times;</button>
      <button class="spd active" data-spd="1.0">1.0&times;</button>
      <button class="spd" data-spd="1.5">1.5&times;</button>
      <button class="spd" data-spd="2.0">2.0&times;</button>
      <input id="scrub" type="range" min="0" max="{total_ticks - 1}" value="0">
      <span class="timecode" id="timecode"></span>
    </div>
    <div class="acts">
      {act_buttons_html}
    </div>
  </div>
  <script>
    const FPS = {FPS};
    const TOTAL_TICKS = {total_ticks};
    const FRAMES = {json.dumps(frame_entries, ensure_ascii=False)};
    const imgEl = document.getElementById("frame");
    const actEl = document.getElementById("act");
    const capEl = document.getElementById("cap");
    const statsEl = document.getElementById("stats");
    const timeEl = document.getElementById("timecode");
    const scrub = document.getElementById("scrub");
    const playBtn = document.getElementById("play");
    const actBtns = Array.from(document.querySelectorAll(".act-btn"));
    const spdBtns = Array.from(document.querySelectorAll(".spd"));

    const CACHE = new Map();
    let playing = true;
    let speed = 1.0;
    let curTickFloat = 0.0;
    let lastTs = null;
    let lastShotIdx = -1;

    function findShotAtTick(tick) {{
      let lo = 0, hi = FRAMES.length - 1;
      while (lo < hi) {{
        const mid = (lo + hi + 1) >> 1;
        if (FRAMES[mid].start_tick <= tick) lo = mid;
        else hi = mid - 1;
      }}
      return lo;
    }}

    function preloadAround(shotIdx) {{
      const keepStart = Math.max(0, shotIdx - 10);
      const keepEnd = Math.min(FRAMES.length - 1, shotIdx + 45);
      for (const k of CACHE.keys()) {{
        if (k < keepStart || k > keepEnd) CACHE.delete(k);
      }}
      for (let i = shotIdx; i <= keepEnd; i++) {{
        if (!CACHE.has(i)) {{
          const im = new Image();
          im.src = FRAMES[i].path;
          CACHE.set(i, im);
        }}
      }}
    }}

    function renderTick(tick) {{
      const tInt = Math.max(0, Math.min(TOTAL_TICKS - 1, Math.floor(tick)));
      const sIdx = findShotAtTick(tInt);
      const f = FRAMES[sIdx];
      if (sIdx !== lastShotIdx) {{
        lastShotIdx = sIdx;
        const cached = CACHE.get(sIdx);
        imgEl.src = cached && cached.complete ? cached.src : f.path;
        preloadAround(sIdx);
        actEl.textContent = `[shot #${{f.index}}/${{FRAMES.length}}] ${{f.act}}`;
        capEl.textContent = f.caption;
        statsEl.textContent = `${{f.width}}x${{f.height}} · draw ${{f.draw_ms}}ms · render ${{f.render_ms}}ms · ${{f.quad_count}} quads`;
        actBtns.forEach((b, bi) => {{
          const start = Number(b.dataset.tick);
          const nextStart = bi + 1 < actBtns.length ? Number(actBtns[bi + 1].dataset.tick) : TOTAL_TICKS;
          b.classList.toggle("active", tInt >= start && tInt < nextStart);
        }});
      }}
      scrub.value = tInt;
      const curSec = (tInt / FPS).toFixed(1);
      const totSec = (TOTAL_TICKS / FPS).toFixed(1);
      timeEl.textContent = `f ${{tInt + 1}}/${{TOTAL_TICKS}} (${{curSec}}s / ${{totSec}}s @ ${{FPS}}fps)`;
      playBtn.textContent = playing ? "Pause" : "Play";
    }}

    function loop(ts) {{
      if (lastTs !== null && playing) {{
        const dt = Math.min(0.1, (ts - lastTs) / 1000.0);
        curTickFloat = (curTickFloat + dt * FPS * speed) % TOTAL_TICKS;
      }}
      lastTs = ts;
      renderTick(curTickFloat);
      requestAnimationFrame(loop);
    }}

    playBtn.onclick = () => {{ playing = !playing; renderTick(curTickFloat); }};
    document.getElementById("prevFrame").onclick = () => {{
      playing = false;
      curTickFloat = (Math.floor(curTickFloat) - 1 + TOTAL_TICKS) % TOTAL_TICKS;
      renderTick(curTickFloat);
    }};
    document.getElementById("nextFrame").onclick = () => {{
      playing = false;
      curTickFloat = (Math.floor(curTickFloat) + 1) % TOTAL_TICKS;
      renderTick(curTickFloat);
    }};
    scrub.oninput = (e) => {{
      playing = false;
      curTickFloat = Number(e.target.value);
      renderTick(curTickFloat);
    }};
    spdBtns.forEach((b) => {{
      b.onclick = () => {{
        speed = Number(b.dataset.spd);
        spdBtns.forEach((x) => x.classList.toggle("active", x === b));
      }};
    }};
    actBtns.forEach((b) => {{
      b.onclick = () => {{
        curTickFloat = Number(b.dataset.tick);
        playing = true;
        renderTick(curTickFloat);
      }};
    }});
    window.addEventListener("keydown", (e) => {{
      if (e.code === "Space") {{ e.preventDefault(); playBtn.click(); }}
      else if (e.code === "ArrowLeft") {{ e.preventDefault(); document.getElementById("prevFrame").click(); }}
      else if (e.code === "ArrowRight") {{ e.preventDefault(); document.getElementById("nextFrame").click(); }}
    }});
    renderTick(0);
    requestAnimationFrame(loop);
  </script>
</body>
</html>
"""
    (out_dir / "preview.html").write_text(html, encoding="utf-8")
    print(
        f"[out] Generated {len(frames)} lossless PNGs ({total_ticks} frames @ {FPS}fps = {total_duration_ms/1000:.1f}s), "
        f"manifest.json, frames.ffconcat, and preview.html in {out_dir}"
    )
    print(
        f"[ffmpeg] ffmpeg -f concat -safe 0 -i {out_dir / 'frames.ffconcat'} "
        f"-vsync cfr -r {FPS} -c:v libx264 -crf 16 -pix_fmt yuv420p {out_dir / 'demo.mp4'}"
    )


def main() -> int:
    exe = find_flowie_exe()
    if FRAMES_DIR.exists():
        shutil.rmtree(FRAMES_DIR)
    FRAMES_DIR.mkdir(parents=True, exist_ok=True)

    ids = prepare_en_db()
    pipe_name = f"flowie-promo-{os.getpid()}.sock"

    env = os.environ.copy()
    env["FLOWIE_DB"] = ids["db_path"]
    env["FLOWIE_SHOT_SOCKET"] = pipe_name
    env["FLOWIE_WINDOW_SIZE"] = "1440x900"
    env.setdefault("FLOWIE_SHOT_CHROME", "0")

    print(f"[launch] Starting {exe} with FLOWIE_DB={ids['db_path']} pipe={pipe_name}")
    proc = subprocess.Popen([str(exe)], env=env, cwd=str(REPO_ROOT))
    client: FlowieClient | None = None
    try:
        client = FlowieClient(pipe_name, FRAMES_DIR, timeout_s=35.0)
        run_demo_sequence(client, ids)
        client.flush_captures()
        assemble_outputs(OUT_ROOT, client.frames)
        try:
            client.call("shot.cmd", {"id": "app.quit"})
        except Exception:
            pass
    finally:
        if client is not None:
            client.close()
        try:
            proc.wait(timeout=8.0)
        except subprocess.TimeoutExpired:
            proc.terminate()
            proc.wait(timeout=5.0)

    return 0


if __name__ == "__main__":
    sys.exit(main())
