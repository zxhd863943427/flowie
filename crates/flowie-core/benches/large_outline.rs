//! Large-outline benchmark: time and live heap of the steps a big document goes through,
//! from import to Delete forever, plus the database file's size. It measures the
//! reports in https://github.com/wesleyel/flowie/discussions/7 (#16–#19).
//!
//! ```text
//! scripts/fetch-bench-data.sh                                 # optional: the real moby_dick.opml
//! cargo bench -p flowie-core --bench large_outline            # the novel ×5, as in the report
//! FLOWIE_BENCH_SCALE=20 cargo bench -p flowie-core --bench large_outline
//! FLOWIE_BENCH_DB=all cargo bench -p flowie-core --bench large_outline
//! FLOWIE_BENCH_DB=test-db/cn_db/flowie.sqlite cargo bench -p flowie-core --bench large_outline
//! ```
//!
//! The novel is `target/bench-data/moby_dick.opml` (or the OPML file in `FLOWIE_BENCH_OPML`)
//! when there is one, and otherwise a generated outline of about the same size.
//!
//! No benchmark framework: each step runs once on a fresh tree, timed with `Instant`, and a
//! counting global allocator reports the heap that stays live after it.

use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use flowie_core::{flatten, flatten_mapped, io, store, BlockKind, History, HistoryKind, Item, NodeId, Query, Tree, ViewOptions, ROOT};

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

/// Deterministic filler text: words from a small vocabulary, picked by a xorshift generator.
struct Words(u64);

impl Words {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn sentence(&mut self, words: usize) -> String {
        const VOCAB: [&str; 16] = [
            "whale", "sea", "ship", "captain", "harpoon", "voyage", "the", "and", "of", "deep", "white", "crew", "storm", "oil", "wind",
            "sail",
        ];
        (0..words).map(|_| VOCAB[(self.next() % 16) as usize]).collect::<Vec<_>>().join(" ")
    }
}

/// One novel-sized outline (about the size of Bike's MobyDick.opml): 135 chapters, each a
/// heading with paragraph rows under it.
fn novel(words: &mut Words) -> Item {
    let chapters = (1..=135)
        .map(|c| Item {
            text: format!("Chapter {c}"),
            kind: BlockKind::H2,
            children: (0..20).map(|_| Item { text: words.sentence(70), kind: BlockKind::Paragraph, ..Default::default() }).collect(),
            ..Default::default()
        })
        .collect();
    Item { text: "Moby-Dick".into(), kind: BlockKind::H1, children: chapters, ..Default::default() }
}

/// A Markdown article dump in the shape of the Wikipedia corpus from #19: headings of every
/// level, paragraphs separated by blank lines, and the odd list.
fn wiki_markdown(words: &mut Words, articles: usize) -> String {
    let mut md = String::new();
    for a in 0..articles {
        md.push_str(&format!("# Article {a}\n\n{}\n\n", words.sentence(60)));
        for s in 0..4 {
            md.push_str(&format!("## Section {s}\n\n{}\n\n{}\n\n", words.sentence(80), words.sentence(80)));
            md.push_str(&format!("### Part\n\n{}\n\n#### Detail\n\n{}\n\n", words.sentence(50), words.sentence(50)));
            md.push_str(&format!("- {}\n- {}\n\n", words.sentence(8), words.sentence(8)));
        }
    }
    md
}

struct Report(Vec<(String, Duration, String)>);

impl Report {
    fn step<T>(&mut self, name: &str, f: impl FnOnce() -> T) -> T {
        let start = Instant::now();
        let out = f();
        self.0.push((name.to_string(), start.elapsed(), mb(live())));
        out
    }
    fn note(&mut self, name: &str, value: String) {
        self.0.push((name.to_string(), Duration::ZERO, value));
    }
    fn print(&self) {
        println!("| step | time | live heap / value |\n|---|---:|---:|");
        for (name, time, value) in &self.0 {
            let time = if time.is_zero() { String::new() } else { format!("{:.1} ms", time.as_secs_f64() * 1e3) };
            println!("| {name} | {time} | {value} |");
        }
    }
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

fn compute_stats(tree: &Tree) -> (usize, usize, NodeId, usize, usize, usize) {
    let total = tree.records().count();
    let live = tree.len();
    let mut max_depth = 0usize;
    let mut max_kids = 0usize;
    let mut max_parent = ROOT;
    let mut stack: Vec<(NodeId, usize)> = tree.children(ROOT).iter().map(|&c| (c, 1)).collect();
    while let Some((id, depth)) = stack.pop() {
        max_depth = max_depth.max(depth);
        let kids = tree.children(id);
        if kids.len() > max_kids {
            max_kids = kids.len();
            max_parent = id;
        }
        for &c in kids {
            stack.push((c, depth + 1));
        }
    }
    let mut mirrors = 0usize;
    let mut link_nodes = 0usize;
    for n in tree.nodes() {
        if n.mirror != ROOT {
            mirrors += 1;
        }
        if n.text.contains("flowie:") || n.note.contains("flowie:") {
            link_nodes += 1;
        }
    }
    (total, live, max_parent, max_kids, max_depth, mirrors + link_nodes)
}

fn count_mirrors_and_links(tree: &Tree) -> (usize, usize) {
    let mut mirrors = 0usize;
    let mut links = 0usize;
    for n in tree.nodes() {
        if n.mirror != ROOT {
            mirrors += 1;
        }
        if n.text.contains("flowie:") || n.note.contains("flowie:") {
            links += 1;
        }
    }
    (mirrors, links)
}

fn find_mid_and_leaf(tree: &Tree, large_parent: NodeId) -> (NodeId, NodeId, NodeId) {
    // Pick:
    // - mid_page: a node with 20..500 descendants (or any non-leaf)
    // - small_parent: a parent with <= 20 children
    // - deep_leaf: a leaf at depth >= 4
    let mut mid_page = None;
    let mut small_parent = None;
    let mut deep_leaf = None;
    let mut stack: Vec<(NodeId, usize)> = tree.children(ROOT).iter().map(|&c| (c, 1)).collect();
    while let Some((id, depth)) = stack.pop() {
        let kids = tree.children(id);
        if id != large_parent && !kids.is_empty() && kids.len() <= 20 && small_parent.is_none() {
            small_parent = Some(id);
        }
        if id != large_parent && kids.len() >= 10 && kids.len() <= 300 && mid_page.is_none() {
            mid_page = Some(id);
        }
        if kids.is_empty() && depth >= 4 && deep_leaf.is_none() {
            deep_leaf = Some(id);
        }
        if mid_page.is_some() && small_parent.is_some() && deep_leaf.is_some() {
            break;
        }
        for &c in kids {
            stack.push((c, depth + 1));
        }
    }
    (mid_page.unwrap_or(large_parent), small_parent.unwrap_or(ROOT), deep_leaf.unwrap_or_else(|| tree.children(large_parent)[0]))
}

fn find_subtree_around(tree: &Tree, target_count: usize) -> NodeId {
    let mut best = (usize::MAX, ROOT);
    let mut counts: HashMap<NodeId, usize> = HashMap::new();
    // Post-order count
    let mut stack = vec![(ROOT, false)];
    while let Some((id, visited)) = stack.pop() {
        if visited {
            let sum: usize = 1 + tree.children(id).iter().map(|c| counts.get(c).copied().unwrap_or(1)).sum::<usize>();
            counts.insert(id, sum);
            if id != ROOT && sum >= 50 {
                let diff = sum.abs_diff(target_count);
                if diff < best.0 {
                    best = (diff, id);
                }
            }
        } else {
            stack.push((id, true));
            for &c in tree.children(id) {
                if !tree.children(c).is_empty() {
                    stack.push((c, false));
                }
            }
        }
    }
    best.1
}

fn bench_real_db(name: &str, src_db: &Path) {
    println!("\n==================== {name} ({}) ====================", src_db.display());
    let (_tmp, db_path) = copy_db_to_temp(src_db);
    let base_heap = live();

    // 1. Open DB breakdown
    let t_open = Instant::now();
    let mut conn = store::open(&db_path).expect("store::open");
    let d_open = t_open.elapsed();

    let t_load = Instant::now();
    let (nodes, _meta) = store::load(&conn).expect("store::load");
    let d_load = t_load.elapsed();
    let loaded_count = nodes.len();

    let t_tree = Instant::now();
    let mut tree = Tree::from_nodes(nodes);
    let d_tree = t_tree.elapsed();
    let tree_heap = live().saturating_sub(base_heap);

    let t_purge = Instant::now();
    let purged = tree.purge_expired(flowie_core::tree::now_millis()).len();
    let d_purge = t_purge.elapsed();

    let (total, live_n, max_parent, max_kids, max_depth, _) = compute_stats(&tree);
    let (mirrors, link_nodes) = count_mirrors_and_links(&tree);
    let root_vis = flatten(&tree, ROOT, &ViewOptions::default()).len();
    let large_vis = flatten(&tree, max_parent, &ViewOptions::default()).len();
    let (mid_page, small_parent, deep_leaf) = find_mid_and_leaf(&tree, max_parent);

    println!(
        "stats: total={total}, live={live_n}, trashed={}, max_depth={max_depth}, max_direct_kids={max_kids} (parent={max_parent}), mirrors={mirrors}, link_nodes={link_nodes}, vis_root={root_vis}, vis_large_page={large_vis}, purged={purged}",
        total - live_n
    );
    println!("open breakdown: store::open={}, store::load({loaded_count})={}, Tree::from_nodes={}, purge_expired={}, total_open={}, tree_heap={}",
        fmt_dur(d_open), fmt_dur(d_load), fmt_dur(d_tree), fmt_dur(d_purge), fmt_dur(d_open + d_load + d_tree + d_purge), mb(tree_heap));

    let mut rows_out: Vec<(&str, String, String)> = Vec::new();
    rows_out.push(("open_db_total", fmt_dur(d_open + d_load + d_tree + d_purge), mb(tree_heap)));

    // 2. Zoom-in / Zoom-out (flatten_mapped + add_virtuals)
    for (label, target) in
        [("zoom_root", ROOT), ("zoom_large_page", max_parent), ("zoom_mid_page", mid_page), ("zoom_deep_leaf", deep_leaf)]
    {
        let mut durs = Vec::new();
        let mut count = 0;
        let iters = if target == ROOT && root_vis > 50_000 { 5 } else { 10 };
        for _ in 0..iters {
            let t = Instant::now();
            let (rows, virtuals) = flatten_mapped(&tree, target, &ViewOptions::default());
            count = rows.len();
            tree.add_virtuals(virtuals);
            durs.push(t.elapsed());
        }
        rows_out.push((label, fmt_dur(median_dur(durs)), format!("{count} rows")));
    }

    let mut history = History::new();
    let giant_child = tree.children(max_parent)[tree.children(max_parent).len() / 2];
    let small_child = tree.children(small_parent)[0];

    // 3. Edit node text (set_text + commit + take_dirty)
    for (label, id) in [("edit_text_giant_parent", giant_child), ("edit_text_small_parent", small_child)] {
        let orig = tree.node(id).text.clone();
        let mut durs = Vec::new();
        for i in 0..50 {
            let next = format!("{orig} edit-{i}");
            let t = Instant::now();
            tree.set_text(id, &next);
            history.commit(&mut tree, HistoryKind::Typing(id), None, None);
            let _dirty = tree.take_dirty();
            durs.push(t.elapsed());
        }
        // Revert cleanly
        tree.set_text(id, &orig);
        history.commit(&mut tree, HistoryKind::Structure, None, None);
        let _ = tree.take_dirty();
        history.seal();
        rows_out.push((label, fmt_dur(median_dur(durs)), mb(live().saturating_sub(base_heap))));
    }

    // 4. Create node (create_after + commit + take_dirty)
    for (label, sib) in [("create_node_giant_parent", giant_child), ("create_node_small_parent", small_child)] {
        let mut durs = Vec::new();
        let mut created = Vec::new();
        for i in 0..30 {
            let t = Instant::now();
            let nid = tree.create_after(sib, &format!("new node {i}"));
            history.commit(&mut tree, HistoryKind::Structure, None, None);
            let _ = tree.take_dirty();
            durs.push(t.elapsed());
            created.push(nid);
        }
        for nid in created {
            tree.delete(nid);
        }
        history.commit(&mut tree, HistoryKind::Structure, None, None);
        let _ = tree.take_dirty();
        rows_out.push((label, fmt_dur(median_dur(durs)), mb(live().saturating_sub(base_heap))));
    }

    // 5. Move node (same-parent in giant parent, cross-parent, cross-page)
    {
        let n_len = tree.children(max_parent).len();
        let moving = tree.children(max_parent)[0];
        let mut durs = Vec::new();
        for i in 0..30 {
            let dst = if i % 2 == 0 { n_len / 2 } else { 0 };
            let t = Instant::now();
            tree.move_to(moving, max_parent, dst);
            history.commit(&mut tree, HistoryKind::Structure, None, None);
            let _ = tree.take_dirty();
            durs.push(t.elapsed());
        }
        rows_out.push(("move_same_giant_parent", fmt_dur(median_dur(durs)), mb(live().saturating_sub(base_heap))));

        let other_root = tree.children(ROOT).iter().copied().find(|&c| c != max_parent && c != small_parent).unwrap_or(small_parent);
        let mut durs_cross = Vec::new();
        for i in 0..30 {
            let (p, ix) = if i % 2 == 0 { (small_parent, 0) } else { (other_root, 0) };
            let t = Instant::now();
            tree.move_to(moving, p, ix);
            history.commit(&mut tree, HistoryKind::Structure, None, None);
            let _ = tree.take_dirty();
            durs_cross.push(t.elapsed());
        }
        tree.move_to(moving, max_parent, 0);
        history.commit(&mut tree, HistoryKind::Structure, None, None);
        let _ = tree.take_dirty();
        rows_out.push(("move_cross_page", fmt_dur(median_dur(durs_cross)), mb(live().saturating_sub(base_heap))));
    }

    // 6. Copy & Duplicate (single leaf and ~500-node subtree)
    {
        let mut durs_leaf = Vec::new();
        for _ in 0..30 {
            let t = Instant::now();
            let items = tree.to_items(&[deep_leaf]);
            let ix = tree.index_in_parent(deep_leaf) + 1;
            let p = tree.parent(deep_leaf);
            let inserted = tree.insert_items(p, ix, &items);
            history.commit(&mut tree, HistoryKind::Structure, None, None);
            let _ = tree.take_dirty();
            durs_leaf.push(t.elapsed());
            for id in inserted {
                tree.delete(id);
            }
            history.commit(&mut tree, HistoryKind::Structure, None, None);
            let _ = tree.take_dirty();
        }
        rows_out.push(("duplicate_single_leaf", fmt_dur(median_dur(durs_leaf)), "1 node".into()));

        let sub_root = find_subtree_around(&tree, 500);
        let sub_count = 1 + tree.descendants(sub_root).len();
        let mut durs_sub = Vec::new();
        let mut last_dirty = (Vec::new(), Vec::new());
        for _ in 0..5 {
            let t = Instant::now();
            let items = tree.to_items(&[sub_root]);
            let p = tree.parent(sub_root);
            let ix = tree.index_in_parent(sub_root) + 1;
            let inserted = tree.insert_items(p, ix, &items);
            history.commit(&mut tree, HistoryKind::Structure, None, None);
            last_dirty = tree.take_dirty();
            durs_sub.push(t.elapsed());
            for id in inserted {
                tree.delete(id);
            }
            history.commit(&mut tree, HistoryKind::Structure, None, None);
            let _ = tree.take_dirty();
        }
        rows_out.push(("duplicate_subtree", fmt_dur(median_dur(durs_sub)), format!("{sub_count} nodes")));

        // 11. SQLite write_batch single & 500-node batch
        let single_node = tree.node(giant_child).clone();
        let mut durs_sql1 = Vec::new();
        for _ in 0..10 {
            let t = Instant::now();
            store::write_batch(&mut conn, std::slice::from_ref(&single_node), &[], &[]).unwrap();
            durs_sql1.push(t.elapsed());
        }
        rows_out.push(("sqlite_write_batch_1", fmt_dur(median_dur(durs_sql1)), "1 row".into()));

        if !last_dirty.0.is_empty() {
            let batch_len = last_dirty.0.len();
            let mut durs_sql_b = Vec::new();
            for _ in 0..5 {
                let t = Instant::now();
                store::write_batch(&mut conn, &last_dirty.0, &[], &[]).unwrap();
                durs_sql_b.push(t.elapsed());
            }
            rows_out.push(("sqlite_write_batch_sub", fmt_dur(median_dur(durs_sql_b)), format!("{batch_len} rows")));
        }
    }

    // 7. Mirror: create_mirror, edit mirrored source, mirrors_of & backlinks (with 50 mirrors + 50 backlinks)
    {
        let m_src = giant_child;
        let m_id = {
            let t = Instant::now();
            let m = tree.create_mirror(m_src, small_parent, 0).unwrap();
            history.commit(&mut tree, HistoryKind::Structure, None, None);
            let _ = tree.take_dirty();
            rows_out.push(("create_mirror", fmt_dur(t.elapsed()), "1 mirror".into()));
            m
        };
        // Edit via mirrored node's source
        let orig = tree.node(m_src).text.clone();
        let mut durs_me = Vec::new();
        for i in 0..30 {
            let t = Instant::now();
            let s = tree.source(m_id);
            tree.set_text(s, &format!("{orig} m-{i}"));
            history.commit(&mut tree, HistoryKind::Typing(s), None, None);
            let _ = tree.take_dirty();
            durs_me.push(t.elapsed());
        }
        tree.set_text(m_src, &orig);
        history.commit(&mut tree, HistoryKind::Structure, None, None);
        let _ = tree.take_dirty();
        rows_out.push(("edit_mirrored_source", fmt_dur(median_dur(durs_me)), "1 node".into()));

        // Stress 50 mirrors + 50 backlinks for in_outline_order
        let mut extra = Vec::new();
        let kids_pool: Vec<NodeId> = tree.children(max_parent).iter().take(50).copied().collect();
        for (i, &p) in kids_pool.iter().enumerate() {
            if let Some(m) = tree.create_mirror(m_src, p, 0) {
                extra.push(m);
            }
            let lnk = tree.create_at(p, 0, &format!("ref {i} [target](flowie:{m_src})"));
            extra.push(lnk);
        }
        history.commit(&mut tree, HistoryKind::Structure, None, None);
        let _ = tree.take_dirty();

        let mut durs_mo = Vec::new();
        let mut durs_bl = Vec::new();
        for _ in 0..20 {
            let t = Instant::now();
            let _ = tree.mirrors_of(m_src);
            durs_mo.push(t.elapsed());
            let t2 = Instant::now();
            let _ = tree.backlinks(m_src);
            durs_bl.push(t2.elapsed());
        }
        rows_out.push(("mirrors_of_51", fmt_dur(median_dur(durs_mo)), "51 mirrors".into()));
        rows_out.push(("backlinks_50", fmt_dur(median_dur(durs_bl)), "50 backlinks".into()));

        for id in extra {
            tree.delete(id);
        }
        tree.delete(m_id);
        history.commit(&mut tree, HistoryKind::Structure, None, None);
        let _ = tree.take_dirty();
    }

    // 8. Collapse & Expand (small & huge)
    {
        let mut durs_col = Vec::new();
        for i in 0..10 {
            let collapsed = i % 2 == 0;
            let t = Instant::now();
            tree.set_collapsed(small_parent, collapsed);
            history.commit(&mut tree, HistoryKind::Structure, None, None);
            let _ = tree.take_dirty();
            let _ = flatten_mapped(&tree, ROOT, &ViewOptions::default());
            durs_col.push(t.elapsed());
        }
        tree.set_collapsed(small_parent, false);
        history.commit(&mut tree, HistoryKind::Structure, None, None);
        let _ = tree.take_dirty();
        rows_out.push(("fold_small_plus_flatten", fmt_dur(median_dur(durs_col)), format!("parent={small_parent}")));

        let orig_col = tree.node(max_parent).collapsed;
        let mut durs_big = Vec::new();
        for i in 0..6 {
            let collapsed = i % 2 == 0;
            let t = Instant::now();
            tree.set_collapsed(max_parent, collapsed);
            history.commit(&mut tree, HistoryKind::Structure, None, None);
            let _ = tree.take_dirty();
            let _ = flatten_mapped(&tree, ROOT, &ViewOptions::default());
            durs_big.push(t.elapsed());
        }
        tree.set_collapsed(max_parent, orig_col);
        history.commit(&mut tree, HistoryKind::Structure, None, None);
        let _ = tree.take_dirty();
        rows_out.push(("fold_giant_plus_flatten", fmt_dur(median_dur(durs_big)), format!("parent={max_parent}")));
    }

    // 9. Undo & Redo (text edit, move, subtree duplicate)
    {
        history.seal();
        let orig = tree.node(giant_child).text.clone();
        tree.set_text(giant_child, "undo text test");
        history.commit(&mut tree, HistoryKind::Typing(giant_child), None, None);
        let _ = tree.take_dirty();
        let mut u_text = Vec::new();
        let mut r_text = Vec::new();
        for _ in 0..15 {
            let t = Instant::now();
            history.undo(&mut tree);
            let _ = tree.take_dirty();
            u_text.push(t.elapsed());
            let t2 = Instant::now();
            history.redo(&mut tree);
            let _ = tree.take_dirty();
            r_text.push(t2.elapsed());
        }
        history.undo(&mut tree);
        let _ = tree.take_dirty();
        assert_eq!(tree.node(giant_child).text, orig);
        rows_out.push(("undo_text", fmt_dur(median_dur(u_text)), "1 change".into()));
        rows_out.push(("redo_text", fmt_dur(median_dur(r_text)), "1 change".into()));

        // Move undo/redo
        let moving = tree.children(max_parent)[0];
        let half = tree.children(max_parent).len() / 2;
        tree.move_to(moving, max_parent, half);
        history.commit(&mut tree, HistoryKind::Structure, None, None);
        let _ = tree.take_dirty();
        let mut u_mv = Vec::new();
        let mut r_mv = Vec::new();
        for _ in 0..15 {
            let t = Instant::now();
            history.undo(&mut tree);
            let _ = tree.take_dirty();
            u_mv.push(t.elapsed());
            let t2 = Instant::now();
            history.redo(&mut tree);
            let _ = tree.take_dirty();
            r_mv.push(t2.elapsed());
        }
        history.undo(&mut tree);
        let _ = tree.take_dirty();
        rows_out.push(("undo_move", fmt_dur(median_dur(u_mv)), "1 move".into()));
        rows_out.push(("redo_move", fmt_dur(median_dur(r_mv)), "1 move".into()));

        // Subtree duplicate undo/redo
        let sub_root = find_subtree_around(&tree, 500);
        let items = tree.to_items(&[sub_root]);
        let p = tree.parent(sub_root);
        let ix = tree.index_in_parent(sub_root) + 1;
        let _ = tree.insert_items(p, ix, &items);
        history.commit(&mut tree, HistoryKind::Structure, None, None);
        let _ = tree.take_dirty();
        let mut u_dup = Vec::new();
        let mut r_dup = Vec::new();
        for _ in 0..5 {
            let t = Instant::now();
            history.undo(&mut tree);
            let _ = tree.take_dirty();
            u_dup.push(t.elapsed());
            let t2 = Instant::now();
            history.redo(&mut tree);
            let _ = tree.take_dirty();
            r_dup.push(t2.elapsed());
        }
        history.undo(&mut tree);
        let _ = tree.take_dirty();
        rows_out.push(("undo_subtree_dup", fmt_dur(median_dur(u_dup)), "~500 nodes".into()));
        rows_out.push(("redo_subtree_dup", fmt_dur(median_dur(r_dup)), "~500 nodes".into()));
    }

    // 10. Search queries via flatten_mapped
    let is_cn = name.contains("cn");
    let queries = if is_cn {
        vec![("search_common", "中国"), ("search_rare", "flowie_nonexistent_xyz_999"), ("search_filter", "is:todo")]
    } else {
        vec![("search_common", "system"), ("search_rare", "flowie_nonexistent_xyz_999"), ("search_filter", "is:todo")]
    };
    for (label, q_str) in queries {
        let mut durs = Vec::new();
        let mut hits = 0usize;
        for _ in 0..5 {
            let opts = ViewOptions { query: Some(Query::parse(q_str)), ..Default::default() };
            let t = Instant::now();
            let (rows, _) = flatten_mapped(&tree, ROOT, &opts);
            hits = rows.len();
            durs.push(t.elapsed());
        }
        rows_out.push((label, fmt_dur(median_dur(durs)), format!("{hits} rows (q={q_str})")));
    }

    println!("| op | median time | detail |\n|---|---:|---|");
    for (op, t, detail) in rows_out {
        println!("| {op} | {t} | {detail} |");
    }
}

fn main() {
    let real_arg =
        std::env::var("FLOWIE_BENCH_DB").ok().or_else(|| std::env::args().skip(1).find(|a| a == "--real-db").map(|_| "all".to_string()));
    if let Some(target) = real_arg {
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
            bench_real_db(name, &path);
        }
        return;
    }

    // `cargo test --benches` runs this with --bench too; keep that run small.
    let scale: usize = std::env::var("FLOWIE_BENCH_SCALE").ok().and_then(|s| s.parse().ok()).unwrap_or(5);
    let mut words = Words(0x9E37_79B9_7F4A_7C15);
    let mut r = Report(Vec::new());
    let base = live();
    r.note("baseline", mb(base));

    // Markdown import (#19).
    let md = wiki_markdown(&mut words, 200 * scale);
    r.note("wiki Markdown size", mb(md.len()));
    let parsed = r.step("parse wiki Markdown", || io::parse_any(&md));
    fn walk(items: &[Item], rows: &mut usize, note: &mut usize, hashes: &mut usize) {
        for it in items {
            *rows += 1;
            *note = (*note).max(it.note.len());
            *hashes += it.text.starts_with('#') as usize;
            walk(&it.children, rows, note, hashes);
        }
    }
    let (mut rows, mut longest_note, mut hashes) = (0, 0, 0);
    walk(&parsed, &mut rows, &mut longest_note, &mut hashes);
    r.note("  rows / longest note / rows starting with #", format!("{rows} / {longest_note} B / {hashes}"));
    drop(parsed);
    drop(md);

    // A large outline: import, undo step, expand, delete, delete forever (#16, #18).
    let opml = std::env::var_os("FLOWIE_BENCH_OPML")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/bench-data/moby_dick.opml"));
    let real = std::fs::read_to_string(&opml).ok().map(|xml| {
        let items = r.step("parse moby_dick.opml", || io::parse_opml(&xml));
        r.note("  OPML file", mb(xml.len()));
        items
    });
    let source = if real.is_some() { "moby_dick.opml" } else { "a generated novel" };
    let before_items = live();
    let items: Vec<Item> = (0..scale).flat_map(|_| real.clone().unwrap_or_else(|| vec![novel(&mut words)])).collect();
    drop(real);
    let mut tree = Tree::new();
    r.step(&format!("import {source} ×{scale} ({} rows)", Item::count(&items)), || tree.insert_items(ROOT, 0, &items));
    drop(items);
    let mut history = History::new();
    r.step("record the import as an undo step", || history.commit(&mut tree, HistoryKind::Structure, None, None));
    // Weigh the undo step by dropping the history; the steps below start without it.
    let with_undo = live() - before_items;
    drop(std::mem::take(&mut history));
    let tree_bytes = live() - before_items;
    r.note("  tree", mb(tree_bytes));
    r.note("  undo step for the import", mb(with_undo - tree_bytes));
    let shown = r.step("flatten, all expanded", || flatten(&tree, ROOT, &ViewOptions::default()));
    r.note("  visible rows", shown.len().to_string());
    drop(shown);

    // The database (#17).
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("bench.sqlite");
    let mut conn = store::open(&path).unwrap();
    let (up, del) = tree.take_dirty();
    r.step("save to SQLite", || store::write_batch(&mut conn, &up, &del, &[]).unwrap());
    drop((up, del));
    let size = |p: &std::path::Path| mb(std::fs::metadata(p).map(|m| m.len() as usize).unwrap_or(0));
    r.note("  database file", size(&path));

    let roots: Vec<_> = tree.children(ROOT).to_vec();
    r.step("delete every novel (to the Trash)", || {
        for id in &roots {
            tree.trash(*id);
        }
        history.commit(&mut tree, HistoryKind::Structure, None, None);
    });
    let (up, del) = tree.take_dirty();
    store::write_batch(&mut conn, &up, &del, &[]).unwrap();
    drop((up, del));
    r.step("delete forever", || {
        for id in tree.trashed() {
            let ids = tree.purge(id);
            history.forget(&ids);
        }
    });
    let (up, del) = tree.take_dirty();
    r.step("  save the deletes", || store::write_batch(&mut conn, &up, &del, &[]).unwrap());
    drop((up, del));
    r.note("  live heap left (tree + undo)", mb(live() - base));
    r.note("  database file", size(&path));
    r.step("  reclaim free pages", || store::reclaim_free_pages(&conn).unwrap());
    r.note("  database file", size(&path));
    drop(conn);
    drop(history);
    drop(tree);
    r.print();
}
