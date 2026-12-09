//! Super-outline benchmark reproducing the ~250k-node scenarios from Discussion #34:
//!
//! 1. Startup DB load + initial height/scrollbar build (Problem 4)
//! 2. Zoom-in / Zoom-out between Home, Wikipedia (19k direct children, 247k subtree), and an article (Problem 5)
//! 3. Expand / Collapse on the full 247k outline (Problem 1)
//! 4. Search (`Ctrl+F` `set_query` and `Ctrl+P` `quick_find`) per keystroke (Problem 2)
//! 5. Editing inside search results (typing vs structural edit) (Problem 3)
//! 6. Create / Move / Delete nodes on the 247k outline (Problem 6)
//! 7. Single-step Undo / Redo (`⌘Z` / `⌘⇧Z`) & full-outline `⌘A` block selection
//! 8. `[[` inline link completion keystroke responsiveness vs async `QuickFind` settle
//! 9. Inline query (`{{query ...}}`) render + typing & structural edit coexistence
//! 10. Virtualized outline sidebar (`PageHost` + `OutlineSidebar`) with ~19k qualifying articles
//! 11. Deep-outline locate, zoom-in, and zoom-origin viewport restoration near row ~240k
//! 12. Multi-line `aligned` LaTeX display math render, live preview, and tolerant repair
//! 13. Post-bulk-expand drag-move hit-testing, drop-indicator render, and `perform_drop` near row ~247k
//!
//! Run in release mode:
//! ```text
//! cargo bench -p flowie-app --bench super_outline
//! FLOWIE_BENCH_ARTICLES=19000 cargo bench -p flowie-app --bench super_outline
//! ```

#[path = "wikipedia/fixture.rs"]
mod fixture;

use std::collections::HashMap;
use std::time::Instant;

use flowie_app::command_schema::CommandId;
use flowie_app::commands::keymap::KeymapEngine;
use flowie_app::commands::{builtin::register_builtins, install_commands, CommandRegistry};
use flowie_app::config::{AppConfig, ConfigStore};
use flowie_app::overlays::palette::{PaletteChoice, PaletteModal, PaletteMode};
use flowie_app::pages::node_page::{Edit, NodePage, Target, HEAD};
use flowie_app::pages::{Page, PageRoute};
use flowie_app::services::file_service::FileService;
use flowie_app::services::session::DocumentSession;
use flowie_app::shell::outline_sidebar::visible_outline_rows;
use flowie_app::shell::page_host::PageHost;
use flowie_app::ui::theme::ThemeRegistry;
use flowie_bench_support::{format_mb as mb, CountingAllocator, Report, Words};
use flowie_core::{images::ImageDir, store, BlockKind, Item, NodeId, Tree, ROOT};
use flowie_doc::{find, Workspace};
use gpui::{px, size, AppContext as _, Entity, TestAppContext, TestDispatcher, WindowBounds, WindowOptions};
use serde_json::json;

#[global_allocator]
static ALLOC: CountingAllocator = CountingAllocator::new();

fn en_words(w: &mut Words, count: usize) -> String {
    const VOCAB: [&str; 16] = [
        "whale", "ocean", "history", "article", "section", "theory", "system", "outline", "bridge", "signal", "memory", "layout", "index",
        "vector", "branch", "search",
    ];
    w.pick(&VOCAB, count, " ")
}

fn cjk_words(w: &mut Words, count: usize) -> String {
    const VOCAB: [&str; 12] = ["另外", "维基百科", "大纲", "性能", "测试", "节点", "搜索", "结构", "缓存", "算法", "索引", "渲染"];
    w.pick(&VOCAB, count, "")
}

/// Builds `1 + articles * 13` nodes: `Wikipedia` with `articles` children, each having 2 sections
/// and 10 paragraphs/bullets (~247,001 nodes when `articles = 19_000`).
fn build_wikipedia_items(articles: usize) -> Item {
    let mut w = Words::new(0x9E37_79B9_7F4A_7C15);
    let children = (0..articles)
        .map(|a| {
            let lead = if a % 2 == 0 { en_words(&mut w, 24) } else { cjk_words(&mut w, 18) };
            let sec1 = Item {
                text: format!("Section {a}.1"),
                kind: BlockKind::H2,
                children: (0..4)
                    .map(|k| Item {
                        text: if (a + k) % 3 == 0 { cjk_words(&mut w, 22) } else { en_words(&mut w, 28) },
                        kind: BlockKind::Paragraph,
                        ..Default::default()
                    })
                    .collect(),
                ..Default::default()
            };
            let sec2 = Item {
                text: format!("Section {a}.2"),
                kind: BlockKind::H2,
                children: (0..5)
                    .map(|k| Item {
                        text: if k % 2 == 0 { en_words(&mut w, 16) } else { cjk_words(&mut w, 14) },
                        kind: BlockKind::Bullet,
                        ..Default::default()
                    })
                    .collect(),
                ..Default::default()
            };
            Item {
                text: format!("Article {a}: {lead}"),
                kind: BlockKind::H1,
                children: vec![Item { text: lead, kind: BlockKind::Paragraph, ..Default::default() }, sec1, sec2],
                ..Default::default()
            }
        })
        .collect();
    Item { text: "Wikipedia".into(), kind: BlockKind::H1, children, ..Default::default() }
}

fn test_session(ws: Workspace) -> (TestAppContext, Entity<DocumentSession>) {
    let text_system = gpui_platform::current_platform(false).text_system();
    let mut cx = TestAppContext::build_with_text_system(TestDispatcher::new(0), None, text_system);
    let session = cx.new(|_| DocumentSession::new(ws, None, &[], None));
    (cx, session)
}

fn open_outline(cx: &mut TestAppContext, session: &Entity<DocumentSession>) -> (gpui::WindowHandle<NodePage>, Entity<NodePage>) {
    let config = cx.new(|_| ConfigStore::new(AppConfig::default()));
    let window = cx.update(|cx| {
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(gpui::Bounds::new(gpui::point(px(0.), px(0.)), size(px(1280.), px(800.))))),
                ..Default::default()
            },
            |_, cx| cx.new(|cx| NodePage::new(session.clone(), config, ROOT, Default::default(), cx)),
        )
        .unwrap()
    });
    let page = cx.update(|cx| window.entity(cx).unwrap());
    (window, page)
}

fn main() {
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("wikipedia")) {
        fixture::run().expect("Wikipedia corpus benchmark");
        return;
    }
    let default_articles = if cfg!(debug_assertions) { 500 } else { 19_000 };
    let articles: usize = std::env::var("FLOWIE_BENCH_ARTICLES").ok().and_then(|s| s.parse().ok()).unwrap_or(default_articles);
    assert!(articles > 0, "FLOWIE_BENCH_ARTICLES must be positive");
    let mut r = Report::new();
    r.note("articles / expected nodes", format!("{articles} / {}", 1 + articles * 13));

    // Build and persist SQLite database.
    let db_path = std::env::temp_dir().join(format!("flowie_super_outline_{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&db_path);
    let (wiki_id, mid_article, mid_leaf) = {
        let item = r.step("generate corpus items", || build_wikipedia_items(articles));
        let mut tree = Tree::new();
        let inserted = r.step("insert items into Tree", || tree.insert_items(ROOT, 0, &[item]));
        let wiki_id = inserted[0];
        let mid_article = tree.children(wiki_id)[articles / 2];
        let mid_leaf = tree.children(mid_article)[0];
        let mut conn = store::open(&db_path).unwrap();
        let dirty = tree.take_dirty();
        r.step("save 250k tree to SQLite", || store::write_batch(&mut conn, &dirty, &[]).unwrap());
        (wiki_id, mid_article, mid_leaf)
    };
    r.note("SQLite file size", mb(std::fs::metadata(&db_path).map(|m| m.len() as usize).unwrap_or(0)));

    // 1. Startup: load DB from disk + build NodePage + first render (heights + scrollbar).
    let (ws, _) = r.step("Workspace::open (load from SQLite)", || Workspace::open(&db_path, ImageDir::beside(&db_path), |_| {}).unwrap());
    r.note("loaded node count", ws.tree.len().to_string());

    let (mut cx, session) = test_session(ws);
    let (window_handle, page) = r.step("NodePage::new (flatten + list reset)", || open_outline(&mut cx, &session));
    let window: gpui::AnyWindowHandle = window_handle.into();
    let draw_frame = |cx: &mut TestAppContext| {
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            window.refresh();
            window.draw(cx).clear(cx);
        })
        .unwrap();
    };

    r.step("startup first render (sync_heights + HeightMap + List)", || {
        draw_frame(&mut cx);
    });

    r.step("warm render (no dirty heights)", || {
        page.update(&mut cx, |_, cx| cx.notify());
        draw_frame(&mut cx);
    });

    // 2. Zoom-in & Zoom-out (Problem 5).
    r.step("zoom_in to Wikipedia: open_zoom only", || {
        cx.update_window(window, |_, window, cx| {
            page.update(cx, |p, cx| {
                p.prepare_zoom(wiki_id, cx);
                p.open_zoom(wiki_id, true, window, cx);
            });
        })
        .unwrap();
    });
    r.step("zoom_in to Wikipedia: render (sync_heights + List)", || draw_frame(&mut cx));

    r.step("zoom_out back to Home: open_zoom only", || {
        cx.update_window(window, |_, window, cx| {
            page.update(cx, |p, cx| {
                p.prepare_zoom(ROOT, cx);
                p.open_zoom(ROOT, true, window, cx);
            });
        })
        .unwrap();
    });
    r.step("zoom_out back to Home: render (sync_heights + List)", || draw_frame(&mut cx));

    r.step("zoom_in to 1 article (13 rows) + render", || {
        cx.update_window(window, |_, window, cx| {
            page.update(cx, |p, cx| {
                p.prepare_zoom(mid_article, cx);
                p.open_zoom(mid_article, true, window, cx);
            });
        })
        .unwrap();
        draw_frame(&mut cx);
    });

    r.step("zoom_out back to Wikipedia: open_zoom only", || {
        cx.update_window(window, |_, window, cx| {
            page.update(cx, |p, cx| {
                p.prepare_zoom(wiki_id, cx);
                p.open_zoom(wiki_id, true, window, cx);
            });
        })
        .unwrap();
    });
    r.step("zoom_out back to Wikipedia: render (sync_heights + List)", || draw_frame(&mut cx));

    // Return to Home for expand/collapse/edit tests.
    cx.update_window(window, |_, window, cx| {
        page.update(cx, |p, cx| {
            p.prepare_zoom(ROOT, cx);
            p.open_zoom(ROOT, true, window, cx);
        });
    })
    .unwrap();
    draw_frame(&mut cx);

    // 3. Expand / Collapse (Problem 1).
    r.step("collapse mid_article: set_fold", || {
        page.update(&mut cx, |p, cx| {
            p.set_edit_only(Some(flowie_app::pages::node_page::Edit::new(Target::Text(mid_article), 0)), cx);
            p.set_fold(true, cx);
        });
    });
    r.step("collapse mid_article: render (sync_heights + List)", || draw_frame(&mut cx));

    r.step("expand mid_article: set_fold", || {
        page.update(&mut cx, |p, cx| {
            p.set_edit_only(Some(flowie_app::pages::node_page::Edit::new(Target::Text(mid_article), 0)), cx);
            p.set_fold(false, cx);
        });
    });
    r.step("expand mid_article: render (sync_heights + List)", || draw_frame(&mut cx));

    r.step("collapse Wikipedia (247k -> 1 row): set_fold", || {
        page.update(&mut cx, |p, cx| {
            p.set_edit_only(Some(flowie_app::pages::node_page::Edit::new(Target::Text(wiki_id), 0)), cx);
            p.set_fold(true, cx);
        });
    });
    r.step("collapse Wikipedia: render (sync_heights + List)", || draw_frame(&mut cx));

    r.step("expand Wikipedia (1 -> 247k rows): set_fold", || {
        page.update(&mut cx, |p, cx| {
            p.set_edit_only(Some(flowie_app::pages::node_page::Edit::new(Target::Text(wiki_id), 0)), cx);
            p.set_fold(false, cx);
        });
    });
    r.step("expand Wikipedia: render (sync_heights + List)", || draw_frame(&mut cx));

    // The page-wide commands change the saved fold state of every branch, including hidden ones.
    for (name, levels) in [("collapse all", 1), ("expand all", usize::MAX)] {
        let first_draw = r.step(&format!("{name}: show_levels + render"), || {
            let start = Instant::now();
            let first_draw = cx
                .update_window(window, |_, window, cx| {
                    page.update(cx, |p, cx| p.show_levels(levels, cx));
                    window.refresh();
                    window.draw(cx).clear(cx);
                    start.elapsed()
                })
                .unwrap();
            draw_frame(&mut cx);
            first_draw
        });
        r.note(&format!("  {name}: through first draw"), format!("{:.1} ms", first_draw.as_secs_f64() * 1e3));
        let expected = if levels == 1 { 1 } else { 1 + articles * 13 };
        assert_eq!(page.read_with(&cx, |p, _| p.rows.len()), expected);
    }

    // 4. Search (Problem 2): Ctrl+F incremental typing + Ctrl+P quick_find.
    for q in ["l", "li", "另外", "w", "wh", "whale"] {
        r.step(&format!("Ctrl+F set_query(\"{q}\") only"), || {
            page.update(&mut cx, |p, cx| p.set_query(q.to_string(), cx));
        });
        r.step(&format!("Ctrl+F set_query(\"{q}\") render"), || draw_frame(&mut cx));
    }
    let matched_hits = page.read_with(&cx, |p, _| p.rows.len());
    r.note("  Ctrl+F hits for \"whale\"", matched_hits.to_string());

    let (modal, vcx) = cx.add_window_view(|window, cx| PaletteModal::new(PaletteMode::Jump, session.clone(), window, cx));
    for q in ["另", "另外", "wh", "whale"] {
        let expected = r.step(&format!("Ctrl+P quick_find(\"{q}\", limit=40)"), || {
            session.read_with(vcx, |s, _| find::quick_find(&s.ws.tree, q, 40, &[]))
        });
        r.step(&format!("Ctrl+P input(\"{q}\")"), || modal.update(vcx, |m, cx| m.set_query(q.to_owned(), cx)));
        r.step(&format!("Ctrl+P results(\"{q}\")"), || vcx.run_until_parked());
        modal.read_with(vcx, |m, _| {
            let nodes: Vec<_> = m
                .entries
                .iter()
                .filter_map(|e| match e.choice {
                    PaletteChoice::Node(id) => Some(id),
                    _ => None,
                })
                .collect();
            assert_eq!(nodes, expected);
        });
    }

    // 5. Editing inside search results (Problem 3).
    let first_hit: NodeId = page.read_with(&cx, |p, _| p.rows.last().map(|r| r.id).unwrap_or(mid_leaf));
    r.step("edit typing inside search results + render", || {
        page.update(&mut cx, |p, cx| {
            p.set_edit_only(Some(flowie_app::pages::node_page::Edit::new(Target::Text(first_hit), 0)), cx);
            p.replace_edit_text(0..0, "x", false, cx);
        });
        draw_frame(&mut cx);
    });

    r.step("structural edit (create_after) inside search results + render", || {
        page.update(&mut cx, |p, cx| {
            let new_id = p.session.update(cx, |s, _| s.ws.tree.create_after(first_hit, "whale extra"));
            p.set_edit_only(Some(flowie_app::pages::node_page::Edit::new(Target::Text(new_id), 0)), cx);
            p.commit_structure(None, false, cx);
        });
        draw_frame(&mut cx);
    });

    r.step("clear search -> 247k rows + render", || {
        page.update(&mut cx, |p, cx| p.set_query(String::new(), cx));
        draw_frame(&mut cx);
    });

    // 6. Create / Move / Delete on 247k outline (Problem 6).
    let created = r.step("create node: commit_structure", || {
        page.update(&mut cx, |p, cx| {
            let id = p.session.update(cx, |s, _| s.ws.tree.create_after(mid_leaf, "new item"));
            p.set_edit_only(Some(flowie_app::pages::node_page::Edit::new(Target::Text(id), 0)), cx);
            p.commit_structure(None, false, cx);
            id
        })
    });
    r.step("create node: render (sync_heights + List)", || draw_frame(&mut cx));

    r.step("move_down node: move + commit_structure", || {
        page.update(&mut cx, |p, cx| {
            p.set_edit_only(Some(flowie_app::pages::node_page::Edit::new(Target::Text(created), 0)), cx);
            p.move_down(cx);
        });
    });
    r.step("move_down node: render (sync_heights + List)", || draw_frame(&mut cx));

    r.step("delete node: delete + commit_structure", || {
        page.update(&mut cx, |p, cx| {
            p.set_edit_only(Some(flowie_app::pages::node_page::Edit::new(Target::Text(created), 0)), cx);
            p.delete_node(cx);
        });
    });
    r.step("delete node: render (sync_heights + List)", || draw_frame(&mut cx));

    let targets = session.read_with(&cx, |s, _| {
        let children = s.ws.tree.children(wiki_id);
        children.iter().skip(100.min(children.len().saturating_sub(5))).take(5).copied().collect::<Vec<_>>()
    });
    r.step("5 consecutive deletes + renders", || {
        for id in targets {
            page.update(&mut cx, |p, cx| {
                p.set_edit_only(Some(flowie_app::pages::node_page::Edit::new(Target::Text(id), 0)), cx);
                p.delete_node(cx);
            });
            draw_frame(&mut cx);
        }
    });

    // 6b. Edits from outside the page (an agent, sync) while search results are open: the
    // results take them row by row instead of scanning the outline again.
    page.update(&mut cx, |p, cx| p.set_query("whale".to_string(), cx));
    draw_frame(&mut cx);
    let outside = |cx: &mut TestAppContext, change: &dyn Fn(&mut Tree)| {
        session.update(cx, |s, cx| {
            change(&mut s.ws.tree);
            s.commit_structure(None, None, None, false, false, cx);
        });
        draw_frame(cx);
    };
    r.step("outside edit of 1 row while searching + render", || {
        outside(&mut cx, &|t| t.set_text(mid_leaf, "a whale seen from outside"));
    });
    let spread: Vec<NodeId> = session.read_with(&cx, |s, _| {
        let children = s.ws.tree.children(wiki_id);
        children.iter().step_by((children.len() / 200).max(1)).take(200).map(|&a| s.ws.tree.children(a)[0]).collect()
    });
    r.step(&format!("outside edit of {} rows while searching + render", spread.len()), || {
        outside(&mut cx, &|t| {
            for &id in &spread {
                t.set_text(id, "whale sighted far apart");
            }
        });
    });
    page.update(&mut cx, |p, cx| p.set_query(String::new(), cx));
    draw_frame(&mut cx);

    // 6c. A parent with every article as a child (~19k siblings in release).
    let wide_sibling = session.read_with(&cx, |s, _| {
        let children = s.ws.tree.children(wiki_id);
        children[children.len() / 2]
    });
    r.note("  Wikipedia's children", session.read_with(&cx, |s, _| s.ws.tree.children(wiki_id).len()).to_string());
    let wide_new = r.step("create among Wikipedia's children + render", || {
        let id = page.update(&mut cx, |p, cx| {
            let id = p.session.update(cx, |s, _| s.ws.tree.create_after(wide_sibling, "new article"));
            p.set_edit_only(Some(Edit::new(Target::Text(id), 0)), cx);
            p.commit_structure(None, false, cx);
            id
        });
        draw_frame(&mut cx);
        id
    });
    r.step("move_down among Wikipedia's children + render", || {
        page.update(&mut cx, |p, cx| {
            p.set_edit_only(Some(Edit::new(Target::Text(wide_new), 0)), cx);
            p.move_down(cx);
        });
        draw_frame(&mut cx);
    });
    r.step("delete among Wikipedia's children + render", || {
        page.update(&mut cx, |p, cx| {
            p.set_edit_only(Some(Edit::new(Target::Text(wide_new), 0)), cx);
            p.delete_node(cx);
        });
        draw_frame(&mut cx);
    });

    // 6d. One bullet shown in 50 places: its mirrors sit under a page of their own at the end of
    // Home, removed again before the next section.
    let mirrors_page = r.step("mirror one bullet into 50 places + render", || {
        let page_id = session.update(&mut cx, |s, cx| {
            let tree = &mut s.ws.tree;
            let page_id = tree.create_at(ROOT, tree.children(ROOT).len(), "mirrors");
            for i in 0..50 {
                tree.create_mirror(mid_leaf, page_id, i);
            }
            s.commit_structure(None, None, None, false, false, cx);
            page_id
        });
        draw_frame(&mut cx);
        page_id
    });
    r.step("typing in a bullet with 50 mirrors + render", || {
        page.update(&mut cx, |p, cx| {
            p.set_edit_only(Some(Edit::new(Target::Text(mid_leaf), 0)), cx);
            p.replace_edit_text(0..0, "m", false, cx);
        });
        draw_frame(&mut cx);
    });
    page.update(&mut cx, |p, cx| {
        p.set_edit_only(Some(Edit::new(Target::Text(mirrors_page), 0)), cx);
        p.delete_node(cx);
    });
    draw_frame(&mut cx);

    // Install shell/theme/math globals for extended Discussion #34 UI scenarios (Sections 7–12).
    cx.update(|cx| {
        let host = flowie_app::platform::create_host();
        flowie_app::platform::install_platform(host.clone(), cx);
        ThemeRegistry::with_custom(&[]).install(cx);
        let mut reg = CommandRegistry::new();
        register_builtins(&mut reg);
        install_commands(reg, cx);
        KeymapEngine::install(&AppConfig::default(), host.as_ref(), cx);
        mathglyph::load_fonts(cx);
    });

    let top_article = session.read_with(&cx, |s, _| s.ws.tree.children(wiki_id)[0]);
    let top_leaf = session.read_with(&cx, |s, _| s.ws.tree.children(top_article)[0]);
    let deep_article = session.read_with(&cx, |s, _| {
        let kids = s.ws.tree.children(wiki_id);
        kids[kids.len().saturating_sub(20)]
    });
    page.update(&mut cx, |p, cx| p.scroll_to_top(cx));
    draw_frame(&mut cx);

    // 7. Single-step Undo / Redo (`⌘Z` / `⌘⇧Z`) & full-outline `⌘A` block selection.
    let orig_top_leaf = session.read_with(&cx, |s, _| s.ws.tree.node(top_leaf).text.clone());
    cx.update_window(window, |_, window, cx| {
        page.update(cx, |p, cx| {
            p.start_edit(Target::Text(top_leaf), 0, window, cx);
            p.replace_edit_text(0..0, "undo-probe ", false, cx);
        });
    })
    .unwrap();
    draw_frame(&mut cx);

    r.step("Cmd+Z content undo (fast-path) + render", || {
        cx.update_window(window, |_, window, cx| {
            page.update(cx, |p, cx| p.handle_command(&CommandId::new("edit.undo"), &json!({}), window, cx).unwrap());
        })
        .unwrap();
        draw_frame(&mut cx);
    });
    assert_eq!(session.read_with(&cx, |s, _| s.ws.tree.node(top_leaf).text.clone()), orig_top_leaf);

    r.step("Cmd+Shift+Z content redo + render", || {
        cx.update_window(window, |_, window, cx| {
            page.update(cx, |p, cx| p.handle_command(&CommandId::new("edit.redo"), &json!({}), window, cx).unwrap());
        })
        .unwrap();
        draw_frame(&mut cx);
    });
    cx.update_window(window, |_, window, cx| {
        page.update(cx, |p, cx| p.handle_command(&CommandId::new("edit.undo"), &json!({}), window, cx).unwrap());
    })
    .unwrap();
    draw_frame(&mut cx);

    let undo_struct_node = page.update(&mut cx, |p, cx| {
        let id = p.session.update(cx, |s, _| s.ws.tree.create_after(top_leaf, "temp structural row"));
        p.set_edit_only(Some(Edit::new(Target::Text(id), 0)), cx);
        p.commit_structure(None, false, cx);
        id
    });
    draw_frame(&mut cx);

    r.step("Cmd+Z structural undo (incremental revert) + render", || {
        cx.update_window(window, |_, window, cx| {
            page.update(cx, |p, cx| p.handle_command(&CommandId::new("edit.undo"), &json!({}), window, cx).unwrap());
        })
        .unwrap();
        draw_frame(&mut cx);
    });
    assert!(!session.read_with(&cx, |s, _| s.ws.tree.contains(undo_struct_node)));

    let empty_probe = page.update(&mut cx, |p, cx| {
        let id = p.session.update(cx, |s, _| s.ws.tree.create_after(top_leaf, ""));
        p.set_edit_only(Some(Edit::new(Target::Text(id), 0)), cx);
        p.commit_structure(None, false, cx);
        id
    });
    draw_frame(&mut cx);
    r.step("Cmd+A full 247k block select + render (no ListState re-entrancy)", || {
        page.update(&mut cx, |p, cx| {
            p.set_edit_only(Some(Edit::new(Target::Text(empty_probe), 0)), cx);
            p.select_all(cx);
        });
        draw_frame(&mut cx);
    });
    page.update(&mut cx, |p, cx| {
        p.set_block_only(None, cx);
        p.set_edit_only(Some(Edit::new(Target::Text(empty_probe), 0)), cx);
        p.delete_node(cx);
    });
    draw_frame(&mut cx);

    // 8. `[[` Inline Link Completion (`InlineKind::Link`): immediate keystroke frame vs async QuickFind settle.
    let link_draft = page.update(&mut cx, |p, cx| {
        let id = p.session.update(cx, |s, _| s.ws.tree.create_after(top_leaf, ""));
        p.set_edit_only(Some(Edit::new(Target::Text(id), 0)), cx);
        p.commit_structure(None, false, cx);
        id
    });
    draw_frame(&mut cx);
    cx.update_window(window, |_, window, cx| {
        page.update(cx, |p, cx| p.start_edit(Target::Text(link_draft), 0, window, cx));
    })
    .unwrap();

    for token in ["[[", "w", "wh", "whale"] {
        r.step(&format!("[[ link input({token:?}) + immediate first draw"), || {
            cx.update_window(window, |_, window, cx| {
                page.update(cx, |p, cx| {
                    let end = p.edit_text(cx).len();
                    p.replace_edit_text(end..end, token, false, cx);
                });
                window.refresh();
                window.draw(cx).clear(cx);
            })
            .unwrap();
        });
    }
    let link_entries = r.step("[[ link async QuickFind settle (\"whale\") + render", || {
        draw_frame(&mut cx);
        page.read_with(&cx, |p, cx| p.inline_entries(cx).len())
    });
    assert!(link_entries > 0, "expected [[whale inline link completions");
    page.update(&mut cx, |p, cx| {
        p.set_edit_only(Some(Edit::new(Target::Text(link_draft), 0)), cx);
        p.delete_node(cx);
    });
    draw_frame(&mut cx);

    // 9. Inline Query (`{{query ...}}`) + typing & structural edit coexistence on 247k outline.
    let query_node = r.step("inline query {{query whale}}: create + initial eval + render", || {
        let id = page.update(&mut cx, |p, cx| {
            let id = p.session.update(cx, |s, _| s.ws.tree.create_after(top_leaf, "{{query whale}}"));
            p.set_edit_only(Some(Edit::new(Target::Text(top_leaf), 0)), cx);
            p.commit_structure(None, false, cx);
            id
        });
        draw_frame(&mut cx);
        id
    });

    r.step("inline query {{query whale}}: warm render", || {
        page.update(&mut cx, |_, cx| cx.notify());
        draw_frame(&mut cx);
    });

    r.step("typing on neighbor while {{query whale}} visible + render", || {
        cx.update_window(window, |_, window, cx| {
            page.update(cx, |p, cx| {
                p.start_edit(Target::Text(top_leaf), 0, window, cx);
                p.replace_edit_text(0..0, "q", false, cx);
            });
        })
        .unwrap();
        draw_frame(&mut cx);
    });

    let query_neighbor = r.step("create_after while {{query whale}} visible + render", || {
        let id = page.update(&mut cx, |p, cx| {
            let id = p.session.update(cx, |s, _| s.ws.tree.create_after(top_leaf, "sibling near query"));
            p.set_edit_only(Some(Edit::new(Target::Text(id), 0)), cx);
            p.commit_structure(None, false, cx);
            id
        });
        draw_frame(&mut cx);
        id
    });
    page.update(&mut cx, |p, cx| {
        for id in [query_neighbor, query_node] {
            p.set_edit_only(Some(Edit::new(Target::Text(id), 0)), cx);
            p.delete_node(cx);
        }
    });
    draw_frame(&mut cx);

    // 10. Deep-outline locate (~row 246k), smooth WheelScroll stepping, and cross-level ZoomOrigin restoration.
    r.step("open_and_locate deep article near row ~246k + render", || {
        cx.update_window(window, |_, window, cx| {
            page.update(cx, |p, cx| p.open_and_locate(ROOT, deep_article, window, cx));
        })
        .unwrap();
        draw_frame(&mut cx);
        draw_frame(&mut cx);
    });
    r.step("smooth WheelScroll (+180 px down & -180 px up) near row ~246k + renders", || {
        let start_anchor = page.read_with(&cx, |p, _| p.scroll_anchor());
        for delta in [180.0_f32, -180.0_f32] {
            page.update(&mut cx, |p, _| p.push_wheel(px(delta)));
            for _ in 0..40 {
                let running = cx
                    .update_window(window, |_, window, cx| {
                        let cont = page.update(cx, |p, cx| p.step_wheel_headless(1.0 / 60.0, window, cx));
                        window.refresh();
                        window.draw(cx).clear(cx);
                        cont
                    })
                    .unwrap();
                if !running {
                    break;
                }
            }
        }
        let end_anchor = page.read_with(&cx, |p, _| p.scroll_anchor());
        assert_eq!(start_anchor.row, end_anchor.row, "round-trip deep WheelScroll must preserve row precision");
    });
    let home_deep_row = page.read_with(&cx, |p, _| p.scroll_anchor().row);
    r.step("zoom_in from Home deep scroll position directly to article + render", || {
        cx.update_window(window, |_, window, cx| {
            page.update(cx, |p, cx| p.zoom_to(deep_article, window, cx));
        })
        .unwrap();
        draw_frame(&mut cx);
    });
    r.step("zoom_out 1 level (article -> Wikipedia intermediate ancestor) + render", || {
        cx.update_window(window, |_, window, cx| {
            page.update(cx, |p, cx| p.zoom_out(window, cx));
        })
        .unwrap();
        draw_frame(&mut cx);
    });
    r.step("zoom_out 2nd level (Wikipedia -> Home preserving outer ZoomOrigin) + render", || {
        cx.update_window(window, |_, window, cx| {
            page.update(cx, |p, cx| p.zoom_out(window, cx));
        })
        .unwrap();
        draw_frame(&mut cx);
    });
    assert_eq!(
        page.read_with(&cx, |p, _| p.scroll_anchor().row),
        home_deep_row,
        "outer Home ZoomOrigin must survive intermediate zoom_out"
    );
    page.update(&mut cx, |p, cx| p.scroll_to_top(cx));
    draw_frame(&mut cx);

    // 11. Discussion #34 7-line `aligned` LaTeX display math render, live preview, and tolerant repair.
    let aligned_formula = r"$$\begin{aligned}\frac1{1-\frac13\mathrm{e}^{\mathrm{i}\theta}}& =\frac1{1-\frac13\cos(\theta)-\mathrm{i}\frac13\sin(\theta)}  \\&=\frac1{1-\frac13\cos(\theta)-\mathrm{i}\frac13\sin(\theta)}\cdot\frac{1-\frac13\cos(\theta)+\mathrm{i}\frac13\sin(\theta)}{1-\frac13\cos(\theta)+\mathrm{i}\frac13\sin(\theta)} \\&=\frac{1-\frac13\cos(\theta)+\mathrm{i}\frac13\sin(\theta)}{\left(1-\frac13\cos(\theta)\right)^2+\left(\frac13\sin(\theta)\right)^2} \\&=\frac{1-\frac13\cos(\theta)+\mathrm{i}\frac13\sin(\theta)}{1-\frac23\cos(\theta)+\frac19\cos^2(\theta)+\frac19\sin^2(\theta)} \\&=\frac{1-\frac13\cos(\theta)+\mathrm{i}\frac13\sin(\theta)}{1-\frac23\cos(\theta)+\frac19} \\&=\frac{9-3\cos(\theta)+\mathrm{i}3\sin(\theta)}{10-6\cos(\theta)} \\&=\frac{9-3\cos(\theta)}{10-6\cos(\theta)}+\mathrm{i}\frac{3\sin(\theta)}{10-6\cos(\theta)}.\end{aligned}$$";
    let math_node = r.step("7-line aligned LaTeX formula: display layout + render", || {
        let id = page.update(&mut cx, |p, cx| {
            let id = p.session.update(cx, |s, _| s.ws.tree.create_after(top_leaf, aligned_formula));
            p.set_edit_only(None, cx);
            p.commit_structure(None, false, cx);
            id
        });
        draw_frame(&mut cx);
        id
    });
    r.step("7-line aligned LaTeX formula: active edit + live preview render", || {
        cx.update_window(window, |_, window, cx| {
            page.update(cx, |p, cx| p.start_edit(Target::Text(math_node), 18, window, cx));
        })
        .unwrap();
        draw_frame(&mut cx);
    });
    r.step("7-line aligned LaTeX formula: tolerant malformed edit + preview render", || {
        page.update(&mut cx, |p, cx| p.replace_edit_text(18..18, r"\frac{1}{", false, cx));
        draw_frame(&mut cx);
    });
    page.update(&mut cx, |p, cx| {
        p.set_edit_only(Some(Edit::new(Target::Text(math_node), 0)), cx);
        p.delete_node(cx);
    });
    draw_frame(&mut cx);

    // 11b. Drag-move hit-testing & drop reorder right after bulk expand near row ~247k.
    page.update(&mut cx, |p, cx| {
        p.set_edit_only(Some(Edit::new(Target::Text(wiki_id), 0)), cx);
        p.set_fold(true, cx);
        p.anims.clear();
    });
    draw_frame(&mut cx);
    page.update(&mut cx, |p, cx| {
        p.set_edit_only(Some(Edit::new(Target::Text(wiki_id), 0)), cx);
        p.set_fold(false, cx);
        p.anims.clear();
        p.list.scroll_to_end();
        cx.notify();
    });
    // Draw a single frame so `DisplayPos` stays unindexed with a 247k `hint_range` and off-screen
    // row heights remain mid-refinement during drag hit-testing.
    cx.update_window(window, |_, window, cx| {
        window.refresh();
        window.draw(cx).clear(cx);
    })
    .unwrap();

    let (over_bounds, (dragged_id, dragged_bounds, drag_bullet_center)) = page.read_with(&cx, |p, cx| {
        let view = p.list.viewport_bounds();
        let list_w = f32::from(view.size.width);
        let max_w = p.config.read(cx).config().content_width.max_px();
        let col_left = match max_w {
            Some(max) if list_w > max => f32::from(view.left()) + (list_w - max) * 0.5,
            _ => f32::from(view.left()),
        };
        let row_end = p.display.len() + HEAD;
        let mut ix = p.list.logical_scroll_top().item_ix.max(HEAD);
        let mut mounted = Vec::new();
        while ix < row_end {
            let Some(bounds) = p.list.bounds_for_item(ix) else { break };
            let dr = &p.display[ix - HEAD];
            if !dr.leaving {
                mounted.push((dr.row.id, bounds, dr.row.depth));
            }
            ix += 1;
        }
        assert!(mounted.len() >= 2, "expected at least two mounted trailing rows");
        let over = mounted[mounted.len() - 2];
        let dragged = mounted[mounted.len() - 1];
        let bullet_x = col_left + flowie_app::pages::PAD_X + dragged.2 as f32 * flowie_app::pages::INDENT + 9.0;
        let bullet_center = gpui::point(px(bullet_x), dragged.1.center().y);
        (over.1, (dragged.0, dragged.1, bullet_center))
    });
    let drag_parent = session.read_with(&cx, |s, _| s.ws.tree.parent(dragged_id));
    let orig_drag_siblings = session.read_with(&cx, |s, _| s.ws.tree.children(drag_parent).to_vec());

    let mut vcx = gpui::VisualTestContext::from_window(window, &cx);
    vcx.simulate_mouse_down(drag_bullet_center, gpui::MouseButton::Left, gpui::Modifiers::none());
    vcx.simulate_mouse_move(drag_bullet_center + gpui::point(px(10.), px(0.)), gpui::MouseButton::Left, gpui::Modifiers::none());
    assert!(cx.update(|cx| cx.has_active_drag()), "expected active GPUI drag before drag-move benchmark");

    r.step("drag-move 20 pointer events after bulk expand near row ~247k (hit-test)", || {
        page.update(&mut cx, |p, cx| {
            for step in 0..20usize {
                if step == 6 {
                    let over_footer = gpui::point(over_bounds.left() + px(64.), dragged_bounds.bottom() + px(24.));
                    p.update_drop_at_point(over_footer, &[dragged_id], cx);
                    assert!(p.drop.is_none(), "footer hover must clear drop target");
                } else if step == 13 {
                    let outside = gpui::point(px(-10.), over_bounds.center().y);
                    p.update_drop_at_point(outside, &[dragged_id], cx);
                    assert!(p.drop.is_none(), "outside-viewport pointer must clear drop target");
                } else {
                    let upper_half = step == 19 || step % 2 == 0;
                    let x = over_bounds.left() + px(72.0 + (step % 4) as f32 * 22.0);
                    let y = if upper_half { over_bounds.top() + px(3.) } else { over_bounds.bottom() - px(3.) };
                    let pos = gpui::point(x, y);
                    p.update_drop_at_point(pos, &[dragged_id], cx);
                    assert!(p.drop.is_some(), "visible row hover must resolve drop target");
                }
            }
        });
    });
    r.step("drag-move drop indicator frame render near row ~247k (mid-refinement)", || {
        cx.update_window(window, |_, window, cx| {
            window.refresh();
            window.draw(cx).clear(cx);
        })
        .unwrap();
    });
    r.step("drag perform_drop reorder near row ~247k + render", || {
        page.update(&mut cx, |p, cx| p.perform_drop_nodes(None, &[dragged_id], cx));
        draw_frame(&mut cx);
    });
    cx.update_window(window, |_, window, cx| {
        cx.stop_active_drag(window);
    })
    .unwrap();
    assert_ne!(
        session.read_with(&cx, |s, _| s.ws.tree.children(drag_parent).to_vec()),
        orig_drag_siblings,
        "perform_drop must reorder dragged bullet above sibling"
    );
    cx.update_window(window, |_, window, cx| {
        page.update(cx, |p, cx| p.handle_command(&CommandId::new("edit.undo"), &json!({}), window, cx).unwrap());
    })
    .unwrap();
    assert_eq!(session.read_with(&cx, |s, _| s.ws.tree.children(drag_parent).to_vec()), orig_drag_siblings);
    page.update(&mut cx, |p, cx| p.scroll_to_top(cx));
    draw_frame(&mut cx);

    // 12. Virtualized Outline Sidebar (`PageHost` + `OutlineSidebar`) with ~19k qualifying articles.
    let sidebar_rows = session.read_with(&cx, |s, _| {
        let mut expanded = std::collections::HashSet::new();
        expanded.insert(wiki_id);
        visible_outline_rows(&s.ws.tree, &expanded).len()
    });
    r.note("qualifying sidebar rows (Wikipedia expanded)", sidebar_rows.to_string());
    let mut sb_cfg = AppConfig::default();
    sb_cfg.sidebar_open = true;
    let sb_config = cx.new(|_| ConfigStore::new(sb_cfg));
    let (_tx, rx) = futures::channel::mpsc::unbounded();
    let settings_tmp = std::env::temp_dir().join(format!("flowie_bench_settings_{}.json", std::process::id()));
    let file_service = cx.new(|cx| FileService::new(settings_tmp.clone(), None, sb_config.clone(), rx, cx));
    let host_win = r.step("PageHost::new + open ~19k-item virtualized sidebar + render", || {
        let win = cx.update(|cx| {
            cx.open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(gpui::Bounds::new(gpui::point(px(0.), px(0.)), size(px(1280.), px(800.))))),
                    ..Default::default()
                },
                |_, cx| {
                    cx.new(|cx| {
                        let mut host =
                            PageHost::new(session.clone(), sb_config.clone(), file_service, mid_article, HashMap::new(), false, None, cx);
                        host.navigate(PageRoute::Node(ROOT), None, cx);
                        host
                    })
                },
            )
            .unwrap()
        });
        let any_win: gpui::AnyWindowHandle = win.into();
        cx.run_until_parked();
        cx.update_window(any_win, |_, w, cx| {
            w.refresh();
            w.draw(cx).clear(cx);
        })
        .unwrap();
        win
    });
    let host_entity = cx.update(|cx| host_win.entity(cx).unwrap());
    let host_any: gpui::AnyWindowHandle = host_win.into();
    r.step("warm render with ~19k-item virtualized sidebar open", || {
        host_entity.update(&mut cx, |_, cx| cx.notify());
        cx.run_until_parked();
        cx.update_window(host_any, |_, w, cx| {
            w.refresh();
            w.draw(cx).clear(cx);
        })
        .unwrap();
    });
    r.step("typing edit while ~19k-item virtualized sidebar open + render", || {
        let host_page = host_entity.read_with(&cx, |h, _| h.node_page.clone());
        cx.update_window(host_any, |_, w, cx| {
            host_page.update(cx, |p, cx| {
                p.start_edit(Target::Text(top_leaf), 0, w, cx);
                p.replace_edit_text(0..0, "s", false, cx);
            });
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(host_any, |_, w, cx| {
            w.refresh();
            w.draw(cx).clear(cx);
        })
        .unwrap();
    });
    let _ = std::fs::remove_file(&settings_tmp);

    r.print();
    let _ = std::fs::remove_file(&db_path);
}
