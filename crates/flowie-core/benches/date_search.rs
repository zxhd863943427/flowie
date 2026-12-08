//! Date-search benchmark: runs an interleaved, same-process 4×3 factorial matrix
//! comparing 4 dash-scanning strategies (`windows`, `position`, `find`, `match_indices`)
//! against 3 10-byte window checkers (`dash_iter`, `pat`, `digits_closure`),
//! plus plain substring (`2026-12-08`) and pre-optimization `date:` baselines.
//!
//! ```text
//! cargo bench -p flowie-core --bench date_search
//! FLOWIE_BENCH_NODES=50000 cargo bench -p flowie-core --bench date_search
//! FLOWIE_BENCH_DB=/path/to/flowie.sqlite cargo bench -p flowie-core --bench date_search
//! ```

use std::hint::black_box;
use std::path::Path;
use std::time::{Duration, Instant};

use flowie_bench_support::Words;
use flowie_core::search::{OutlineCursor, Query, SearchScratch};
#[cfg(feature = "store")]
use flowie_core::store;
use flowie_core::{flatten, markup, Node, NodeId, Tree, ViewOptions, ROOT};

fn env_usize(name: &str, default: usize) -> usize {
    std::env::var(name).ok().and_then(|s| s.parse().ok()).unwrap_or(default)
}

fn build_tree(total: usize, mut make_content: impl FnMut(usize) -> (String, String)) -> Tree {
    let groups = 64usize.min(total.max(1));
    let mut nodes = Vec::with_capacity(total);
    let mut next_id = 1u128;

    let mut group_ids = Vec::with_capacity(groups);
    for g in 0..groups {
        let id = NodeId(next_id);
        next_id += 1;
        let mut n = Node::new(id, ROOT, format!("{g:06}"));
        let (text, note) = make_content(g);
        n.text = text;
        n.note = note;
        nodes.push(n);
        group_ids.push(id);
    }

    for i in groups..total {
        let id = NodeId(next_id);
        next_id += 1;
        let parent = group_ids[i % groups];
        let mut n = Node::new(id, parent, format!("{i:08}"));
        let (text, note) = make_content(i);
        n.text = text;
        n.note = note;
        nodes.push(n);
    }

    Tree::from_nodes(nodes)
}

fn corpus_hyphenated(total: usize, target: &str) -> Tree {
    const WORDS: [&str; 12] = [
        "follow-up",
        "check-in",
        "well-known",
        "up-to-date",
        "step-by-step",
        "read-only",
        "cross-platform",
        "long-term",
        "project",
        "roadmap",
        "notes",
        "review",
    ];
    let mut words = Words::new(0x517C_C1B7_2722_0A95);
    build_tree(total, |i| {
        if i % 500 == 0 {
            return (format!("Milestone scheduled for {target} review"), format!("extra context {}", words.pick(&WORDS, 6, " ")));
        }
        let m = i % 10;
        let text = match m {
            0 | 1 => format!("Check [guide](https://example.com/docs/my-guide-v{i}) and {}", words.pick(&WORDS, 6, " ")),
            2 | 3 => format!("Run `foo-bar-baz-{i}` before {}", words.pick(&WORDS, 6, " ")),
            4 => format!("Task {i}: {}", words.pick(&WORDS, 8, " ")),
            5 => format!("Visit https://example.org/releases/v1-2-3/item-{i} for details"),
            _ => format!("Note item {i} without hyphens"),
        };
        let note = if m == 6 {
            "- sub-item check-list entry".to_string()
        } else if m == 7 {
            format!("see https://notes.internal/ref-{i}")
        } else {
            String::new()
        };
        (text, note)
    })
}

fn corpus_date_heavy(total: usize, target: &str) -> Tree {
    const PROSE: [&str; 8] = ["review", "sprint", "planning", "follow-up", "handoff", "design", "spec", "audit"];
    let mut words = Words::new(0x9E37_79B9_7F4A_7C15);
    build_tree(total, |i| {
        if i % 500 == 0 {
            return (format!("Target day {target} milestone"), String::new());
        }
        let m = i % 10;
        let year = 2025 + (i % 2);
        let month = 1 + (i % 11);
        let day = 1 + (i % 28);
        let other_date = format!("{year:04}-{month:02}-{day:02}");
        match m {
            0..=2 => (format!("{other_date} {}", words.pick(&PROSE, 7, " ")), String::new()),
            3 => (format!("Item {i} {}", words.pick(&PROSE, 6, " ")), format!("due {other_date}")),
            4 | 5 => (format!("See https://example.com/log/entry-{i} {}", words.pick(&PROSE, 5, " ")), String::new()),
            _ => (format!("Plain item {i} daily work"), String::new()),
        }
    })
}

fn corpus_clean_cjk(total: usize, target: &str) -> Tree {
    const CJK: [&str; 10] = ["项目", "进度", "整理", "会议", "记录", "方案", "讨论", "待办", "归档", "总结"];
    let mut words = Words::new(0xA076_1D64_78BD_642F);
    build_tree(total, |i| {
        if i % 500 == 0 {
            return (format!("日程 {target} 周会总结"), String::new());
        }
        let text = if i % 20 == 0 {
            format!("阶段-总结 {}", words.pick(&CJK, 8, " "))
        } else {
            format!("条目 {i} {}", words.pick(&CJK, 8, " "))
        };
        (text, String::new())
    })
}

// --- 3 window checkers ---

#[inline]
fn check_dash_iter(w: &[u8]) -> bool {
    w[4] == b'-'
        && w[7] == b'-'
        && w[0..4].iter().all(u8::is_ascii_digit)
        && w[5..7].iter().all(u8::is_ascii_digit)
        && w[8..10].iter().all(u8::is_ascii_digit)
}

#[inline]
fn check_pat(w: &[u8]) -> bool {
    matches!(
        w,
        [y0, y1, y2, y3, b'-', m0, m1, b'-', d0, d1]
            if y0.is_ascii_digit()
                && y1.is_ascii_digit()
                && y2.is_ascii_digit()
                && y3.is_ascii_digit()
                && m0.is_ascii_digit()
                && m1.is_ascii_digit()
                && d0.is_ascii_digit()
                && d1.is_ascii_digit()
    )
}

#[inline]
fn check_digits_closure(b: &[u8]) -> bool {
    let digits = |r: std::ops::Range<usize>| b[r].iter().all(u8::is_ascii_digit);
    digits(0..4) && b[4] == b'-' && digits(5..7) && b[7] == b'-' && digits(8..10)
}

// --- 4 scanners (monomorphized per checker) ---

#[inline]
fn scan_windows(s: &str, check: impl FnMut(&[u8]) -> bool) -> bool {
    s.len() >= 10 && s.contains('-') && s.as_bytes().windows(10).any(check)
}

#[inline]
fn scan_position(s: &str, mut check: impl FnMut(&[u8]) -> bool) -> bool {
    let b = s.as_bytes();
    if b.len() < 10 || !s.contains('-') {
        return false;
    }
    let mut offset = 4;
    let end = b.len() - 5;
    while offset < end {
        let Some(rel) = b[offset..end].iter().position(|&c| c == b'-') else {
            return false;
        };
        let dash = offset + rel;
        if check(&b[dash - 4..dash + 6]) {
            return true;
        }
        offset = dash + 1;
    }
    false
}

#[inline]
fn scan_find(s: &str, mut check: impl FnMut(&[u8]) -> bool) -> bool {
    let b = s.as_bytes();
    if b.len() < 10 {
        return false;
    }
    let mut offset = 0;
    while let Some(rel) = s[offset..].find('-') {
        let dash = offset + rel;
        if dash + 6 > b.len() {
            return false;
        }
        if dash >= 4 && check(&b[dash - 4..dash + 6]) {
            return true;
        }
        offset = dash + 1;
    }
    false
}

#[inline]
fn scan_match_indices(s: &str, mut check: impl FnMut(&[u8]) -> bool) -> bool {
    let b = s.as_bytes();
    if b.len() < 10 {
        return false;
    }
    s.match_indices('-').take_while(|&(d, _)| d + 6 <= b.len()).any(|(d, _)| d >= 4 && check(&b[d - 4..d + 6]))
}

#[inline]
fn prefilter_old(s: &str) -> bool {
    s.len() >= 10 && s.contains('-')
}

#[inline]
fn date_prefix_with_prefilter(node: &Node, prefix: &str, mut prefilter: impl FnMut(&str) -> bool) -> bool {
    let mut field_hit =
        |s: &str| prefilter(s) && markup::parse(s).into_iter().any(|r| r.kind == markup::Kind::Date && s[r.range].starts_with(prefix));
    field_hit(&node.text) || (!node.note.is_empty() && field_hit(&node.note))
}

#[inline]
fn now_millis() -> i64 {
    flowie_core::tree::now_millis()
}

fn scan_count(tree: &Tree, mut pred: impl FnMut(&Node, &mut SearchScratch) -> bool) -> usize {
    let mut cursor = OutlineCursor::below(ROOT);
    let mut scratch = SearchScratch::default();
    let mut hits = 0usize;
    while let Some((id, _)) = cursor.next(tree) {
        let node = tree.node(id);
        if node.mirror != ROOT {
            cursor.skip_children();
        }
        if pred(node, &mut scratch) {
            hits += 1;
        }
    }
    hits
}

struct Stats {
    mean_ms: f64,
    stddev_ms: f64,
    min_ms: f64,
    max_ms: f64,
    median_ms: f64,
}

fn summarize(samples: &[Duration]) -> Stats {
    let mut sorted = samples.to_vec();
    sorted.sort();
    let n = sorted.len();
    let ms: Vec<f64> = sorted.iter().map(|d| d.as_secs_f64() * 1e3).collect();
    let mean_ms = ms.iter().sum::<f64>() / n as f64;
    let stddev_ms = if n > 1 {
        let var = ms.iter().map(|&x| (x - mean_ms).powi(2)).sum::<f64>() / (n - 1) as f64;
        var.sqrt()
    } else {
        0.0
    };
    Stats { mean_ms, stddev_ms, min_ms: ms[0], max_ms: ms[n - 1], median_ms: ms[n / 2] }
}

fn bench_tree(name: &str, tree: &Tree, target: &str, iters: usize) {
    let mut total_nodes = 0usize;
    let mut pass_old_guard = 0usize;
    let mut pass_new_guard = 0usize;

    let mut cursor = OutlineCursor::below(ROOT);
    while let Some((id, _)) = cursor.next(tree) {
        let node = tree.node(id);
        if node.mirror != ROOT {
            cursor.skip_children();
        }
        total_nodes += 1;
        if prefilter_old(&node.text) || prefilter_old(&node.note) {
            pass_old_guard += 1;
        }
        if scan_match_indices(&node.text, check_pat) || scan_match_indices(&node.note, check_pat) {
            pass_new_guard += 1;
        }
    }

    let plain_q = Query::parse(target);
    let date_q = Query::parse(&format!("date:{target}"));
    let before_q = Query::parse(&format!("before:{target}"));
    let now = now_millis();

    let mut candidates: Vec<(&str, Box<dyn FnMut() -> usize>)> = vec![
        ("scan plain", Box::new(|| scan_count(tree, |n, s| plain_q.matches_with(n, now, s)))),
        ("scan old date: (contains('-'))", Box::new(|| scan_count(tree, |n, _| date_prefix_with_prefilter(n, target, prefilter_old)))),
        // 4 scanners × 3 checkers (12 combinations)
        (
            "windows + dash_iter",
            Box::new(|| scan_count(tree, |n, _| date_prefix_with_prefilter(n, target, |s| scan_windows(s, check_dash_iter)))),
        ),
        ("windows + pat", Box::new(|| scan_count(tree, |n, _| date_prefix_with_prefilter(n, target, |s| scan_windows(s, check_pat))))),
        (
            "windows + digits_closure",
            Box::new(|| scan_count(tree, |n, _| date_prefix_with_prefilter(n, target, |s| scan_windows(s, check_digits_closure)))),
        ),
        (
            "position + dash_iter",
            Box::new(|| scan_count(tree, |n, _| date_prefix_with_prefilter(n, target, |s| scan_position(s, check_dash_iter)))),
        ),
        ("position + pat", Box::new(|| scan_count(tree, |n, _| date_prefix_with_prefilter(n, target, |s| scan_position(s, check_pat))))),
        (
            "position + digits_closure",
            Box::new(|| scan_count(tree, |n, _| date_prefix_with_prefilter(n, target, |s| scan_position(s, check_digits_closure)))),
        ),
        (
            "find + dash_iter",
            Box::new(|| scan_count(tree, |n, _| date_prefix_with_prefilter(n, target, |s| scan_find(s, check_dash_iter)))),
        ),
        ("find + pat", Box::new(|| scan_count(tree, |n, _| date_prefix_with_prefilter(n, target, |s| scan_find(s, check_pat))))),
        (
            "find + digits_closure",
            Box::new(|| scan_count(tree, |n, _| date_prefix_with_prefilter(n, target, |s| scan_find(s, check_digits_closure)))),
        ),
        (
            "match_indices + dash_iter",
            Box::new(|| scan_count(tree, |n, _| date_prefix_with_prefilter(n, target, |s| scan_match_indices(s, check_dash_iter)))),
        ),
        (
            "match_indices + pat",
            Box::new(|| scan_count(tree, |n, _| date_prefix_with_prefilter(n, target, |s| scan_match_indices(s, check_pat)))),
        ),
        (
            "match_indices + digits_closure",
            Box::new(|| scan_count(tree, |n, _| date_prefix_with_prefilter(n, target, |s| scan_match_indices(s, check_digits_closure)))),
        ),
    ];

    // Warmup + correctness assertion across all date variants.
    let mut hits = Vec::with_capacity(candidates.len());
    for (_, f) in &mut candidates {
        let count = f();
        black_box(count);
        hits.push(count);
    }
    let expected_date_hits = hits[1];
    for ((label, _), &count) in candidates.iter().zip(&hits).skip(1) {
        assert_eq!(count, expected_date_hits, "{label} disagreed on match count in {name}");
    }

    // Interleaved timing rounds so CPU boost / thermal drift hits every candidate equally.
    let mut samples: Vec<Vec<Duration>> = vec![Vec::with_capacity(iters); candidates.len()];
    for round in 0..iters {
        let n = candidates.len();
        for k in 0..n {
            let idx = (round + k) % n;
            let start = Instant::now();
            let count = candidates[idx].1();
            black_box(count);
            samples[idx].push(start.elapsed());
        }
    }

    // Also measure interleaved flatten (current Query::parse implementation).
    let flat_names = ["flatten plain", "flatten date:", "flatten before:"];
    let mut flat_samples: [Vec<Duration>; 3] = [Vec::with_capacity(iters), Vec::with_capacity(iters), Vec::with_capacity(iters)];
    let flat_queries = [&plain_q, &date_q, &before_q];
    let mut flat_counts = [0usize; 3];
    for (i, q) in flat_queries.iter().enumerate() {
        let rows = flatten(tree, ROOT, &ViewOptions { query: Some((*q).clone()), ..Default::default() });
        flat_counts[i] = rows.len();
        black_box(rows);
    }
    for round in 0..iters {
        for k in 0..3 {
            let idx = (round + k) % 3;
            let start = Instant::now();
            let rows = flatten(tree, ROOT, &ViewOptions { query: Some(flat_queries[idx].clone()), ..Default::default() });
            black_box(&rows);
            flat_samples[idx].push(start.elapsed());
        }
    }

    let stats: Vec<Stats> = samples.iter().map(|s| summarize(s)).collect();
    let plain_mean = stats[0].mean_ms;
    let old_mean = stats[1].mean_ms;

    println!("\n### {name}");
    println!(
        "- nodes: `{total_nodes}` | pass old `contains('-')`: `{pass_old_guard}` ({:.1}%) | pass `YYYY-MM-DD` prefilter: `{pass_new_guard}` ({:.1}%) | date matches: `{expected_date_hits}` (plain hits: `{}`)",
        pass_old_guard as f64 * 100.0 / total_nodes.max(1) as f64,
        pass_new_guard as f64 * 100.0 / total_nodes.max(1) as f64,
        hits[0],
    );
    println!("| benchmark (interleaved, n={iters}) | mean (ms) | stddev (ms) | range (min–max ms) | median (ms) | hits | vs plain | vs old date: |");
    println!("|---|---:|---:|---:|---:|---:|---:|---:|");
    for ((label, _), (st, &count)) in candidates.iter().zip(stats.iter().zip(&hits)) {
        let vs_plain = st.mean_ms / plain_mean;
        let vs_old = old_mean / st.mean_ms;
        println!(
            "| {label} | {:.3} | {:.3} | {:.3}–{:.3} | {:.3} | {count} | {vs_plain:.2}x | {vs_old:.2}x |",
            st.mean_ms, st.stddev_ms, st.min_ms, st.max_ms, st.median_ms
        );
    }

    // 4×3 matrix summary (rows = scanner, cols = checker).
    let scanners = ["windows", "position", "find", "match_indices"];
    let best_idx = (2..14).min_by(|&a, &b| stats[a].mean_ms.total_cmp(&stats[b].mean_ms)).unwrap();
    println!("\n4×3 Matrix (mean ± stddev ms, fastest = **{}**):", candidates[best_idx].0);
    println!("| scanner \\ checker | dash_iter | pat | digits_closure |");
    println!("|---|---:|---:|---:|");
    for (r, sname) in scanners.iter().enumerate() {
        let base = 2 + r * 3;
        let cell = |idx: usize| {
            let st = &stats[idx];
            if idx == best_idx {
                format!("**{:.3} ± {:.3}**", st.mean_ms, st.stddev_ms)
            } else {
                format!("{:.3} ± {:.3}", st.mean_ms, st.stddev_ms)
            }
        };
        println!("| {sname} | {} | {} | {} |", cell(base), cell(base + 1), cell(base + 2));
    }

    println!();
    println!("| flatten (interleaved, n={iters}) | mean (ms) | stddev (ms) | range (min–max ms) | median (ms) | rows | vs plain |");
    println!("|---|---:|---:|---:|---:|---:|---:|");
    let flat_stats: Vec<Stats> = flat_samples.iter().map(|s| summarize(s)).collect();
    let flat_plain_mean = flat_stats[0].mean_ms;
    for (i, label) in flat_names.iter().enumerate() {
        let st = &flat_stats[i];
        println!(
            "| {label} | {:.3} | {:.3} | {:.3}–{:.3} | {:.3} | {} | {:.2}x |",
            st.mean_ms,
            st.stddev_ms,
            st.min_ms,
            st.max_ms,
            st.median_ms,
            flat_counts[i],
            st.mean_ms / flat_plain_mean
        );
    }
}

#[cfg(feature = "store")]
fn load_tree_from_db(db_path: &Path) -> Result<Tree, String> {
    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    let file_name = db_path.file_name().ok_or_else(|| "missing database filename".to_string())?;
    let dest = dir.path().join(file_name);
    std::fs::copy(db_path, &dest).map_err(|e| format!("copy {}: {e}", db_path.display()))?;
    for suffix in ["-wal", "-shm"] {
        let sidecar = Path::new(&format!("{}{}", db_path.display(), suffix)).to_path_buf();
        if sidecar.exists() {
            let side_dest = Path::new(&format!("{}{}", dest.display(), suffix)).to_path_buf();
            std::fs::copy(&sidecar, &side_dest).map_err(|e| format!("copy {}: {e}", sidecar.display()))?;
        }
    }
    let conn = store::open(&dest).map_err(|e| format!("open {}: {e}", dest.display()))?;
    let (nodes, _stars) = store::load(&conn).map_err(|e| format!("load {}: {e}", dest.display()))?;
    Ok(Tree::from_nodes(nodes))
}

fn main() {
    let default_iters = if cfg!(debug_assertions) { 2 } else { 20 };
    let n = env_usize("FLOWIE_BENCH_NODES", 20_000);
    let iters = env_usize("FLOWIE_BENCH_ITERS", default_iters);
    let target = std::env::var("FLOWIE_BENCH_QUERY_DATE").unwrap_or_else(|_| "2026-12-08".to_string());

    println!("Date search 4x3 matrix benchmark (nodes={n}, iters={iters}, target={target}, debug={})", cfg!(debug_assertions));

    if let Ok(db) = std::env::var("FLOWIE_BENCH_DB") {
        #[cfg(feature = "store")]
        match load_tree_from_db(Path::new(&db)) {
            Ok(tree) => bench_tree(&format!("Database: {db}"), &tree, &target, iters),
            Err(err) => eprintln!("Failed to load FLOWIE_BENCH_DB={db}: {err}"),
        }
        #[cfg(not(feature = "store"))]
        eprintln!("FLOWIE_BENCH_DB={db} ignored because `store` feature is disabled");
        return;
    }

    let c1 = corpus_hyphenated(n, &target);
    bench_tree("Corpus 1: Hyphenated prose / URLs / code (no other dates)", &c1, &target, iters);

    let c2 = corpus_date_heavy(n, &target);
    bench_tree("Corpus 2: Date-heavy outline (~40% other dates)", &c2, &target, iters);

    let c3 = corpus_clean_cjk(n, &target);
    bench_tree("Corpus 3: Clean CJK / plain text (~5% hyphens)", &c3, &target, iters);
}
