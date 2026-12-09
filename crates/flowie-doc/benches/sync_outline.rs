//! Sync benchmark: two outlines, each in its own database, syncing a large outline through
//! an in-memory server, the way the desktop sync thread drives them (minus the network).
//!
//! ```text
//! cargo bench -p flowie-doc --bench sync_outline            # 20,000 bullets
//! FLOWIE_BENCH_SYNC_ROWS=100000 cargo bench -p flowie-doc --bench sync_outline
//! ```
//!
//! No benchmark framework: each step runs once, timed with `Instant`, and a counting global
//! allocator reports the heap that stays live after it.

use flowie_bench_support::{format_mb as mb, live_bytes as live, CountingAllocator, Report, Words};
use flowie_core::images::ImageDir;
use flowie_core::{NodeId, ROOT};
use flowie_doc::Workspace;
use flowie_sync::{sync_once, Engine, MemoryServer};

#[global_allocator]
static ALLOC: CountingAllocator = CountingAllocator::new();

/// Records per pull or push, as the sync driver sends them.
const BATCH: usize = 200;

fn sentence(words: &mut Words, count: usize) -> String {
    const VOCAB: [&str; 12] = ["note", "idea", "plan", "the", "and", "of", "today", "draft", "review", "meeting", "笔记", "想法"];
    words.pick(&VOCAB, count, " ")
}

fn open(db: &std::path::Path) -> Workspace {
    let (mut ws, _) = Workspace::open(db, ImageDir::beside(db), |_| {}).unwrap();
    ws.set_sync_remote("bench");
    ws
}

fn main() {
    // `cargo test --benches` runs this unoptimized; keep that run small.
    let default_rows = if cfg!(debug_assertions) { 2_000 } else { 20_000 };
    let rows: usize = std::env::var("FLOWIE_BENCH_SYNC_ROWS").ok().and_then(|s| s.parse().ok()).unwrap_or(default_rows);
    let mut words = Words::new(0x5EED_CAFE_F00D_0001);
    let mut r = Report::new();
    r.note("baseline", mb(live()));

    let dir = tempfile::tempdir().unwrap();
    let (db_a, db_b) = (dir.path().join("a.sqlite"), dir.path().join("b.sqlite"));
    let mut server = MemoryServer::new();
    let sync = |ws: &mut Workspace, server: &mut MemoryServer| sync_once(&mut Engine::new(), ws, server, BATCH).unwrap();

    // Device a writes the outline: pages of 100 bullets each.
    let mut a = open(&db_a);
    let mut bullets: Vec<NodeId> = Vec::with_capacity(rows);
    for p in 0..rows.div_ceil(100) {
        let page = a.tree.create_at(ROOT, p, &format!("Page {p}"));
        for i in 0..100.min(rows - bullets.len()) {
            bullets.push(a.tree.create_at(page, i, &sentence(&mut words, 12)));
        }
    }
    a.commit_with_imports(None, None, None);
    a.flush().unwrap();
    r.note("  one outline, unsynced", mb(live()));
    let records = a.tree.len() - 1;
    let report = r.step(&format!("first sync: send {records} records"), || sync(&mut a, &mut server));
    r.note("  sent", report.sent.to_string());

    // Device b starts empty and takes all of it.
    let mut b = open(&db_b);
    let report = r.step(&format!("first sync: receive {records} records"), || sync(&mut b, &mut server));
    r.note("  received", report.received.to_string());
    r.step("  save what it received", || b.flush().unwrap());
    drop(b);
    let mut b = r.step("open the synced outline", || open(&db_b));
    r.note("  nodes", b.tree.len().to_string());

    // a edits a thousand bullets spread over the outline; b pulls them as one catch-up.
    let edited: Vec<NodeId> = bullets.iter().step_by((bullets.len() / 1000).max(1)).take(1000).copied().collect();
    for &id in &edited {
        let text = sentence(&mut words, 12);
        a.tree.set_text(id, &text);
    }
    a.commit_with_imports(None, None, None);
    r.step(&format!("send {} edited records", edited.len()), || sync(&mut a, &mut server));
    let report = r.step(&format!("receive {} remote edits", edited.len()), || sync(&mut b, &mut server));
    r.note("  received", report.received.to_string());

    // One edit each way: the cost of a sync round on a large outline.
    let one = bullets[bullets.len() / 2];
    a.tree.set_text(one, "edited on a");
    a.commit_typing(one, None, None);
    r.step("send one edit", || sync(&mut a, &mut server));
    r.step("receive one remote edit", || sync(&mut b, &mut server));
    assert_eq!(b.tree.node(one).text, "edited on a");
    b.tree.set_text(one, "edited on b");
    b.commit_typing(one, None, None);
    r.step("send one edit back", || sync(&mut b, &mut server));
    r.step("receive it", || sync(&mut a, &mut server));
    assert_eq!(a.tree.node(one).text, "edited on b");
    r.step("an idle sync round", || sync(&mut a, &mut server));

    r.step("  save both", || {
        a.flush().unwrap();
        b.flush().unwrap();
    });
    // The in-memory server keeps every version it was sent; weigh the outlines without it.
    drop(server);
    r.note("  live heap left (two synced outlines)", mb(live()));
    drop(b);
    r.note("  one synced outline (its sync bases included)", mb(live()));
    r.print();
}
