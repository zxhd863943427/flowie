//! UI-layer outline benchmark (`display` + `heights` + `gpui::ListState`) on 250k+ node DBs.
//!
//! ```text
//! FLOWIE_BENCH_DB=all cargo bench -p flowie-app --bench outline_perf
//! FLOWIE_BENCH_DB=test-db/en_db/flowie.sqlite cargo bench -p flowie-app --bench outline_perf
//! ```

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use flowie_app::outline::display::{patch_view_changes, PatchEnv};
use flowie_app::outline::heights::{row_text_width, wrap_lines, Heights};
use flowie_app::outline::row_tree::{RowEntry, RowTree, SegmentTree};
use flowie_app::outline::HEAD;
use flowie_core::{
    flatten_mapped, merge_leaving, store, tree::Change, BlockKind, DisplayRow, History, HistoryKind, NodeId, Query, Tree, ViewOptions, ROOT,
};
use gpui::{px, ListAlignment, ListOffset, ListState};

struct Counting;

static LIVE: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let p = unsafe { System.alloc(layout) };
        if !p.is_null() {
            LIVE.fetch_add(layout.size(), Ordering::Relaxed);
        }
        p
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
        LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let p = unsafe { System.realloc(ptr, layout, new_size) };
        if !p.is_null() {
            LIVE.fetch_add(new_size, Ordering::Relaxed);
            LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
        }
        p
    }
}

#[global_allocator]
static ALLOC: Counting = Counting;

fn live() -> usize {
    LIVE.load(Ordering::Relaxed)
}

fn mb(bytes: usize) -> String {
    format!("{:.1} MB", bytes as f64 / 1e6)
}

fn fmt_dur(d: Duration) -> String {
    let us = d.as_secs_f64() * 1e6;
    if us < 1000.0 {
        format!("{us:.2} µs")
    } else {
        format!("{:.3} ms", us / 1000.0)
    }
}

fn median_dur(mut durs: Vec<Duration>) -> Duration {
    durs.sort_unstable();
    durs[durs.len() / 2]
}

fn copy_db_to_temp(src_db: &Path) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().expect("create tempdir");
    let dst_db = dir.path().join("flowie.sqlite");
    std::fs::copy(src_db, &dst_db).expect("copy flowie.sqlite");
    for suffix in ["-wal", "-shm"] {
        let mut s = src_db.as_os_str().to_owned();
        s.push(suffix);
        let src_side = PathBuf::from(s);
        if src_side.exists() {
            let mut d = dst_db.as_os_str().to_owned();
            d.push(suffix);
            std::fs::copy(&src_side, PathBuf::from(d)).expect("copy sidecar");
        }
    }
    (dir, dst_db)
}

/// Deterministic Segoe UI / system UI font metrics for reproducible benchmarks.
fn deterministic_advance(ch: char, size: f32, bold: bool, mono: bool) -> f32 {
    if mono {
        return size * 0.6;
    }
    let bold_mul = if bold { 1.05 } else { 1.0 };
    if ch as u32 >= 0x2E80 {
        return size * bold_mul;
    }
    let ratio = match ch {
        ' ' => 0.27,
        'i' | 'l' | 'I' | '.' | ',' | ':' | ';' | '!' | '|' | '\'' => 0.28,
        't' | 'f' | 'r' | 'j' | '-' | '(' | ')' | '[' | ']' => 0.36,
        'm' | 'w' | 'M' | 'W' => 0.78,
        'A'..='Z' => 0.64,
        '0'..='9' => 0.54,
        _ => 0.50,
    };
    size * ratio * bold_mul
}

struct BenchOutline {
    tree: Tree,
    history: History,
    zoom: NodeId,
    query: String,
    hide_completed: bool,
    row_tree: Rc<RefCell<RowTree>>,
    list: ListState,
    heights: Heights,
    view_tag: (NodeId, bool, bool),
    column: f32,
}

impl BenchOutline {
    fn new(tree: Tree, db_path: Option<PathBuf>, column: f32) -> Self {
        let row_tree = Rc::new(RefCell::new(RowTree::new()));
        let mut heights = Heights::with_row_tree(row_tree.clone());
        heights.set_db_path(db_path);
        Self {
            tree,
            history: History::new(),
            zoom: ROOT,
            query: String::new(),
            hide_completed: false,
            row_tree: row_tree.clone(),
            list: ListState::new(0, ListAlignment::Top, px(600.)),
            heights,
            view_tag: (ROOT, false, true),
            column,
        }
    }

    fn patch_changes(&mut self, changes: &[Change], animate: bool) -> bool {
        let hint = self.row_height_hint();
        let mut env = PatchEnv {
            tree: &mut self.tree,
            zoom: self.zoom,
            hide_completed: self.hide_completed,
            has_query: !self.query.is_empty(),
            row_tree: &self.row_tree,
            list: &mut self.list,
            heights: &mut self.heights,
            anims: None,
            ghosts: None,
            row_height_hint: hint,
            animate,
        };
        let ok = patch_view_changes(&mut env, changes);
        if ok {
            self.view_tag = (self.zoom, self.hide_completed, self.query.is_empty());
        }
        ok
    }

    fn zoom_to(&mut self, zoom: NodeId) {
        self.zoom = zoom;
        self.refresh(false, true);
    }

    fn row_height_hint(&self) -> gpui::Pixels {
        let rt = self.row_tree.borrow();
        let len = rt.len();
        if len == 0 {
            return px(30.0);
        }
        let step = len.div_ceil(64).max(1);
        let (mut total, mut count) = (0.0f32, 0usize);
        for ix in (0..len).step_by(step) {
            let e_h = rt.height_at(ix);
            if e_h > 0.0 {
                total += e_h as f32;
                count += 1;
                continue;
            }
            let Some(d) = rt.display_at(ix) else { continue };
            if d.leaving {
                continue;
            }
            if let Some(h) = self.heights.cached_height(d.row.id, d.row.depth) {
                total += h;
                count += 1;
                continue;
            }
            let Some(node) = self.tree.get(d.row.id) else { continue };
            let src = self.tree.node(self.tree.source(d.row.id));
            let (font_size, line_h, top_pad) = match node.kind {
                BlockKind::H1 => (22.0, 32.0, 8.0),
                BlockKind::H2 => (18.5, 28.0, 6.0),
                BlockKind::H3 => (16.5, 26.0, 4.0),
                BlockKind::Code => (13.0, 21.0, 3.0),
                _ => (15.0, 24.0, 3.0),
            };
            let text_w = self.column - 2. * 36. - d.row.depth as f32 * 24. - 24.;
            let per_line = (text_w / (font_size * 0.5)).max(20.);
            let lines = (src.text.chars().count() as f32 / per_line).ceil().max(1.);
            let note = if src.note.is_empty() { 0.0 } else { 20.0 };
            total += line_h * lines + top_pad + 3.0 + note;
            count += 1;
        }
        px(if count == 0 { 30.0 } else { total / count as f32 })
    }

    fn refresh(&mut self, animate: bool, reset_list: bool) {
        let opts = ViewOptions { hide_completed: self.hide_completed, query: (!self.query.is_empty()).then(|| Query::parse(&self.query)) };
        if opts.query.is_none() && !opts.hide_completed && !animate && reset_list {
            let activated = self.row_tree.borrow_mut().activate_zoom(&self.tree, self.zoom);
            if activated {
                let new_len = self.row_tree.borrow().len();
                let empty_hint = self.row_tree.borrow().is_live_empty() && !self.query.is_empty();
                let misses = if self.heights.column() > 0.0 && self.tree.contains(self.zoom) {
                    self.heights.recompute_active_readonly(&mut self.row_tree.borrow_mut(), self.zoom, empty_hint)
                } else {
                    None
                };
                if let Some(m) = misses {
                    self.heights.sync_zoom_clean(self.zoom, empty_hint);
                    if !m.is_empty() {
                        self.heights.extend_dirty_unique(m);
                    }
                } else {
                    self.heights.invalidate();
                }
                self.list.reset_with_uniform_height(new_len + HEAD + 1, self.row_height_hint());
                self.view_tag = (self.zoom, self.hide_completed, self.query.is_empty());
                return;
            }
        }

        let (new_rows, virtuals) = flatten_mapped(&self.tree, self.zoom, &opts);
        if !virtuals.is_empty() {
            self.tree.add_virtuals(virtuals);
        }
        let shown = self.row_tree.borrow().live_len();
        let animate = animate && new_rows.len().abs_diff(shown) <= 150;
        let old_snapshot = if animate { Some(self.row_tree.borrow_mut().collect_live_rows()) } else { None };
        let old_projected = if !animate && !reset_list { self.row_tree.borrow_mut().take_active_projected() } else { None };
        let old_len = self.row_tree.borrow().len();

        let (mut new_seg, dirty_misses) = if animate {
            let old = old_snapshot.unwrap();
            let merged = merge_leaving(&old, &new_rows);
            let rt = self.row_tree.borrow();
            let entries: Vec<RowEntry> = merged
                .into_iter()
                .map(|d| {
                    let layout = rt.get_node_layout(d.row.id);
                    let kind = self.tree.get(d.row.id).map_or(BlockKind::Bullet, |n| n.kind);
                    RowEntry::with_meta(d, kind, false, false, layout, 0.0)
                })
                .collect();
            (SegmentTree::from_entries(entries), None)
        } else {
            let inline_ok = self.heights.column() > 0.0 && self.tree.contains(self.zoom);
            let mut dirty_misses = inline_ok.then(Vec::new);
            let default_h = if inline_ok { 26.0 } else { 0.0 };
            let rt = self.row_tree.borrow();
            let entries: Vec<RowEntry> = new_rows
                .into_iter()
                .map(|row| {
                    let layout = rt.get_node_layout(row.id);
                    let kind = self.tree.get(row.id).map_or(BlockKind::Bullet, |n| n.kind);
                    let mut e = RowEntry::with_meta(DisplayRow { row, leaving: false }, kind, false, false, layout, default_h);
                    if let Some(ref mut misses) = dirty_misses {
                        if let Some(h) = self.heights.predict_entry_cached(e, None) {
                            e.height = h;
                        } else {
                            misses.push(row.id);
                            if misses.len() > 256 {
                                dirty_misses = None;
                            }
                        }
                    }
                    e
                })
                .collect();
            (SegmentTree::from_entries(entries), dirty_misses)
        };
        let new_len = new_seg.len();
        if reset_list || self.list.item_count() != old_len + HEAD + 1 || new_len.abs_diff(old_len) > 200 {
            self.row_tree.borrow_mut().set_projected(new_seg);
            self.list.reset_with_uniform_height(new_len + HEAD + 1, self.row_height_hint());
        } else if let Some(mut old_seg) = old_projected {
            let (prefix, old_end) = old_seg.diff_edges(&mut new_seg);
            let new_count = new_len.saturating_sub(old_len - old_end + prefix);
            let scroll_top = self.list.logical_scroll_top();
            let anchor = scroll_top.item_ix.checked_sub(HEAD).and_then(|ix| old_seg.display_at(ix)).map(|d| d.row.id);
            self.row_tree.borrow_mut().set_projected(new_seg);
            if !(old_end == prefix && new_count == 0) {
                self.list.splice(prefix + HEAD..old_end + HEAD, new_count);
            }
            if let Some(ix) = anchor.and_then(|id| self.row_tree.borrow().display_index(id)) {
                self.list.scroll_to(ListOffset { item_ix: ix + HEAD, offset_in_item: scroll_top.offset_in_item });
            }
        } else {
            self.row_tree.borrow_mut().set_projected(new_seg);
            self.list.reset_with_uniform_height(new_len + HEAD + 1, self.row_height_hint());
        }
        self.view_tag = (self.zoom, self.hide_completed, self.query.is_empty());
        if let Some(misses) = dirty_misses {
            let empty_hint = self.row_tree.borrow().is_live_empty() && !self.query.is_empty();
            self.heights.sync_zoom_clean(self.zoom, empty_hint);
            if !misses.is_empty() {
                self.heights.extend_dirty_unique(misses);
            }
        } else {
            self.heights.invalidate();
        }
    }

    fn row_count(&self) -> usize {
        self.row_tree.borrow().live_len()
    }

    fn update_heights(&mut self) {
        let empty_hint = self.row_tree.borrow().is_live_empty() && !self.query.is_empty();
        self.heights.update_headless(&self.tree, &self.row_tree, self.zoom, empty_hint, self.column, |_| None, deterministic_advance);
    }

    fn commit_patched(&mut self, kind: HistoryKind, animate: bool) {
        let changes = if self.tree.journal_slice().len() <= 2048 { Some(self.tree.journal_slice().to_vec()) } else { None };
        self.history.commit(&mut self.tree, kind, None, None);
        let _ = self.tree.take_dirty();
        if !changes.as_ref().is_some_and(|c| self.patch_changes(c, animate)) {
            self.refresh(animate, false);
        }
        self.update_heights();
    }

    fn undo_patched(&mut self) {
        if let Some((_, changes)) = self.history.undo_with_changes(&mut self.tree) {
            let _ = self.tree.take_dirty();
            if !self.patch_changes(&changes, true) {
                self.refresh(true, false);
            }
            self.update_heights();
        }
    }

    fn redo_patched(&mut self) {
        if let Some((_, changes)) = self.history.redo_with_changes(&mut self.tree) {
            let _ = self.tree.take_dirty();
            if !self.patch_changes(&changes, true) {
                self.refresh(true, false);
            }
            self.update_heights();
        }
    }
}

fn find_largest_and_small_parent(tree: &Tree) -> (NodeId, NodeId, NodeId) {
    let mut max_kids = 0usize;
    let mut max_parent = ROOT;
    let mut small_parent = None;
    let mut sub_500 = (usize::MAX, ROOT);
    let mut counts: HashMap<NodeId, usize> = HashMap::new();
    let mut stack = vec![(ROOT, false)];
    while let Some((id, visited)) = stack.pop() {
        if visited {
            let kids = tree.children(id);
            if kids.len() > max_kids {
                max_kids = kids.len();
                max_parent = id;
            }
            if id != ROOT && !kids.is_empty() && kids.len() <= 20 && small_parent.is_none() {
                small_parent = Some(id);
            }
            let sum: usize = 1 + kids.iter().map(|c| counts.get(c).copied().unwrap_or(1)).sum::<usize>();
            counts.insert(id, sum);
            if id != ROOT && sum >= 50 {
                let diff = sum.abs_diff(500);
                if diff < sub_500.0 {
                    sub_500 = (diff, id);
                }
            }
        } else {
            stack.push((id, true));
            for &c in tree.children(id) {
                stack.push((c, false));
            }
        }
    }
    (max_parent, small_parent.unwrap_or(ROOT), sub_500.1)
}

fn bench_ui_db(name: &str, src_db: &Path) {
    println!("\n==================== UI PERF: {name} ({}) ====================", src_db.display());
    let (_tmp, db_path) = copy_db_to_temp(src_db);
    let base_heap = live();
    let conn = store::open(&db_path).expect("open");
    let (nodes, _) = store::load(&conn).expect("load");
    drop(conn);
    let tree = Tree::from_nodes(nodes);
    let (max_parent, small_parent, sub_500) = find_largest_and_small_parent(&tree);

    let mut ui = BenchOutline::new(tree, Some(db_path.clone()), 920.0);
    let mut results: Vec<(&str, String, String)> = Vec::new();

    // 1. Initial display + COLD height rebuild at ROOT
    let t = Instant::now();
    ui.refresh(false, true);
    let t_disp = t.elapsed();
    let t_h = Instant::now();
    ui.update_heights();
    let d_cold = t_h.elapsed();
    results.push(("initial_root_refresh", fmt_dur(t_disp), format!("{} rows", ui.row_count())));
    results.push((
        "cold_heights_root",
        fmt_dur(d_cold),
        format!("total={:.0}px, heap={}", ui.heights.total_height(), mb(live() - base_heap)),
    ));

    // Sanity check Fenwick sums and find
    let total_h = ui.heights.total_height();
    let mid_ix = ui.heights.map_len() / 2;
    let prefix_mid = ui.heights.prefix_height(mid_ix);
    let (found_ix, _) = ui.heights.find_offset(prefix_mid + 0.1);
    assert!(found_ix == mid_ix || found_ix == mid_ix.saturating_sub(1), "find_offset mismatch");
    let _ = total_h;

    // 2. Background L1+L2 precompute across the whole tree (equivalent to schedule_layout_cache)
    {
        let t_bg = Instant::now();
        ui.heights.precompute_all_headless(&ui.tree, &ui.row_tree, deterministic_advance);
        results.push(("bg_precompute_l1_l2", fmt_dur(t_bg.elapsed()), format!("heap={}", mb(live() - base_heap))));
    }

    // 3. Uniform zoom (after L1+L2 precompute, no PageCache): report median & max across 5 rounds
    {
        let mut d_out = Vec::new();
        let mut d_in = Vec::new();
        let mut in_rows = 0usize;
        for _ in 0..5 {
            let t = Instant::now();
            ui.zoom_to(max_parent);
            ui.update_heights();
            d_in.push(t.elapsed());
            in_rows = ui.row_count();

            let t = Instant::now();
            ui.zoom_to(ROOT);
            ui.update_heights();
            d_out.push(t.elapsed());
        }
        let max_in = d_in.iter().copied().max().unwrap_or_default();
        let max_out = d_out.iter().copied().max().unwrap_or_default();
        results.push((
            "zoom_out_to_root_uniform",
            fmt_dur(median_dur(d_out)),
            format!("{} rows, max={}", ui.row_count(), fmt_dur(max_out)),
        ));
        results.push(("zoom_in_large_page_uniform", fmt_dur(median_dur(d_in)), format!("{in_rows} rows, max={}", fmt_dur(max_in))));
    }

    // 4. Drag-resize width sweep (860 -> 800 -> 740 -> 680 -> 920) on active large page
    let work_page = if ui.row_count() > 1000 { ROOT } else { max_parent };
    ui.zoom_to(work_page);
    ui.update_heights();
    {
        let widths = [860.0f32, 800.0, 740.0, 680.0, 920.0];
        let mut durs = Vec::with_capacity(widths.len());
        for w in widths {
            let t = Instant::now();
            ui.column = w;
            ui.update_heights();
            durs.push(t.elapsed());
        }
        let max_w = durs.iter().copied().max().unwrap_or_default();
        results.push(("drag_resize_5_widths_median", fmt_dur(median_dur(durs)), format!("{} rows (860..920px)", ui.row_count())));
        results.push(("drag_resize_5_widths_max", fmt_dur(max_w), format!("{} rows (worst width)", ui.row_count())));
    }
    ui.zoom_to(work_page);
    ui.update_heights();
    let work_rows = ui.row_count();

    let target_child = ui.row_tree.borrow().live_at(work_rows / 2).expect("mid row").id;
    let small_sib = ui.tree.children(small_parent)[0];

    // 5. Edit node text
    {
        let orig = ui.tree.node(target_child).text.clone();
        let mut d_typing = Vec::new();
        let mut d_refresh = Vec::new();
        for i in 0..10 {
            let t = Instant::now();
            ui.tree.set_text(target_child, &format!("{orig} edit-{i}"));
            ui.history.commit(&mut ui.tree, HistoryKind::Typing(target_child), None, None);
            let _ = ui.tree.take_dirty();
            d_typing.push(t.elapsed());

            let t2 = Instant::now();
            ui.tree.set_text(target_child, &format!("{orig} patch-{i}"));
            ui.commit_patched(HistoryKind::Structure, false);
            d_refresh.push(t2.elapsed());
        }
        ui.tree.set_text(target_child, &orig);
        ui.commit_patched(HistoryKind::Structure, false);
        results.push(("edit_text_typing_only", fmt_dur(median_dur(d_typing)), format!("{work_rows} visible")));
        results.push(("edit_text_with_refresh", fmt_dur(median_dur(d_refresh)), format!("{work_rows} visible")));

        // Continuous typing burst: 100 consecutive `'a'` keystrokes with incremental height updates
        let mut buf = orig.clone();
        let mut d_100 = Vec::with_capacity(100);
        for _ in 0..100 {
            buf.push('a');
            let tk = Instant::now();
            ui.tree.set_text(target_child, &buf);
            ui.history.commit(&mut ui.tree, HistoryKind::Typing(target_child), None, None);
            let _ = ui.tree.take_dirty();
            ui.heights.mark_dirty(target_child);
            ui.update_heights();
            d_100.push(tk.elapsed());
        }
        ui.tree.set_text(target_child, &orig);
        ui.commit_patched(HistoryKind::Structure, false);
        let max_100 = d_100.iter().copied().max().unwrap_or_default();
        results.push(("typing_100_keystrokes_ui", fmt_dur(median_dur(d_100)), format!("per-keystroke, max={}", fmt_dur(max_100))));
    }

    // 6. Create node
    {
        let mut durs = Vec::new();
        let mut created = Vec::new();
        for i in 0..10 {
            let t = Instant::now();
            let nid = ui.tree.create_after(target_child, &format!("new bullet {i}"));
            ui.commit_patched(HistoryKind::Structure, true);
            durs.push(t.elapsed());
            created.push(nid);
        }
        for nid in created {
            ui.tree.delete(nid);
        }
        ui.commit_patched(HistoryKind::Structure, false);
        results.push(("create_node_ui", fmt_dur(median_dur(durs)), format!("{work_rows} visible")));
    }

    // 7. Move node (same-parent)
    {
        let parent = ui.tree.parent(target_child);
        let n_kids = ui.tree.children(parent).len();
        let mut durs = Vec::new();
        for i in 0..6 {
            let dst = if i % 2 == 0 { 0 } else { n_kids / 2 };
            let t = Instant::now();
            ui.tree.move_to(target_child, parent, dst);
            ui.commit_patched(HistoryKind::Structure, true);
            durs.push(t.elapsed());
        }
        results.push(("move_node_ui", fmt_dur(median_dur(durs)), format!("{work_rows} visible")));
    }

    // 8. Duplicate subtree (~500 nodes)
    {
        let mut durs = Vec::new();
        for _ in 0..3 {
            let t = Instant::now();
            let items = ui.tree.to_items(&[sub_500]);
            let p = ui.tree.parent(sub_500);
            let ix = ui.tree.index_in_parent(sub_500) + 1;
            let inserted = ui.tree.insert_items(p, ix, &items);
            ui.commit_patched(HistoryKind::Structure, true);
            durs.push(t.elapsed());
            for id in inserted {
                ui.tree.delete(id);
            }
            ui.commit_patched(HistoryKind::Structure, false);
        }
        results.push(("duplicate_subtree_ui", fmt_dur(median_dur(durs)), format!("{work_rows} visible")));
    }

    // 9. Mirror create + edit mirrored
    {
        let t = Instant::now();
        let m = ui.tree.create_mirror(target_child, small_parent, 0).unwrap();
        ui.commit_patched(HistoryKind::Structure, true);
        results.push(("create_mirror_ui", fmt_dur(t.elapsed()), format!("{work_rows} visible")));

        let orig = ui.tree.node(target_child).text.clone();
        let t2 = Instant::now();
        let s = ui.tree.source(m);
        ui.tree.set_text(s, "mirrored update");
        ui.commit_patched(HistoryKind::Typing(s), false);
        results.push(("edit_mirrored_ui", fmt_dur(t2.elapsed()), format!("{work_rows} visible")));

        ui.tree.set_text(target_child, &orig);
        ui.tree.delete(m);
        ui.commit_patched(HistoryKind::Structure, false);
    }

    // 10. Collapse / Expand
    {
        let mut durs = Vec::new();
        for i in 0..6 {
            let t = Instant::now();
            ui.tree.set_collapsed(small_sib, i % 2 == 0);
            ui.commit_patched(HistoryKind::Structure, true);
            durs.push(t.elapsed());
        }
        ui.tree.set_collapsed(small_sib, false);
        ui.commit_patched(HistoryKind::Structure, false);
        results.push(("fold_unfold_ui", fmt_dur(median_dur(durs)), format!("{work_rows} visible")));
    }

    // 11. Undo / Redo
    {
        let orig = ui.tree.node(target_child).text.clone();
        ui.tree.set_text(target_child, "undo ui");
        ui.commit_patched(HistoryKind::Structure, true);

        let mut du = Vec::new();
        let mut dr = Vec::new();
        for _ in 0..5 {
            let t = Instant::now();
            ui.undo_patched();
            du.push(t.elapsed());

            let t2 = Instant::now();
            ui.redo_patched();
            dr.push(t2.elapsed());
        }
        ui.undo_patched();
        assert_eq!(ui.tree.node(target_child).text, orig);
        results.push(("undo_ui", fmt_dur(median_dur(du)), format!("{work_rows} visible")));
        results.push(("redo_ui", fmt_dur(median_dur(dr)), format!("{work_rows} visible")));
    }

    // 12. Search toggle on ROOT + Warm sidecar reopen
    {
        ui.zoom_to(ROOT);
        ui.update_heights();
        let q = if name.contains("cn") { "中国" } else { "system" };
        let mut durs = Vec::new();
        let mut hits = 0;
        for _ in 0..3 {
            let t = Instant::now();
            ui.query = q.to_string();
            ui.refresh(false, true);
            ui.update_heights();
            hits = ui.row_count();
            durs.push(t.elapsed());

            ui.query.clear();
            ui.refresh(false, true);
            ui.update_heights();
        }
        results.push(("search_ui", fmt_dur(median_dur(durs)), format!("{hits} matches (q={q})")));

        // Save sidecar synchronously, reopen on fresh BenchOutline, measure warm height rebuild
        ui.heights.save_sidecar_sync(&ui.tree, &ui.row_tree, deterministic_advance);
        let conn2 = store::open(&db_path).expect("open2");
        let (nodes2, _) = store::load(&conn2).expect("load2");
        drop(conn2);
        let mut ui2 = BenchOutline::new(Tree::from_nodes(nodes2), Some(db_path.clone()), 920.0);
        ui2.zoom = work_page;
        ui2.refresh(false, true);
        let t_warm = Instant::now();
        ui2.update_heights();
        results.push(("warm_sidecar_heights", fmt_dur(t_warm.elapsed()), format!("{} rows (from .layout.cache)", ui2.row_count())));
    }

    // Keep wrap_lines / row_text_width referenced for sanity check
    assert_eq!(wrap_lines("hello world", row_text_width(920.0, 0, BlockKind::Bullet), |_| 8.0), 1);

    println!("| ui op | median time | detail |\n|---|---:|---|");
    for (op, t, detail) in results {
        println!("| {op} | {t} | {detail} |");
    }
}

fn main() {
    let real_arg =
        std::env::var("FLOWIE_BENCH_DB").ok().or_else(|| std::env::args().skip(1).find(|a| a == "--real-db").map(|_| "all".to_string()));
    let Some(target) = real_arg else {
        // Keep `cargo test --benches` fast when FLOWIE_BENCH_DB is not set.
        return;
    };
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let targets: Vec<(&str, PathBuf)> = if target == "all" {
        vec![("cn_db", root.join("test-db/cn_db/flowie.sqlite")), ("en_db", root.join("test-db/en_db/flowie.sqlite"))]
    } else {
        vec![("custom", PathBuf::from(target))]
    };
    for (name, path) in targets {
        if !path.is_file() {
            eprintln!("skipping {name}: missing {}", path.display());
            continue;
        }
        bench_ui_db(name, &path);
    }
}
