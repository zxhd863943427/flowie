//! `NodePage` + `DocumentSession` together in a headless `TestAppContext`: the page must stay
//! consistent with the tree when it changes underneath it (undo/redo, sync, an agent), including
//! in the window between the change and the session event reaching the page.

use flowie_core::{NodeId, Tree, ROOT};
use flowie_doc::Workspace;
use gpui::{AppContext as _, Context, Entity, IntoElement, Render, TestAppContext, Window};
use serde_json::json;

use super::{BlockSel, Edit, NodePage, Target};
use crate::command_schema::CommandId;
use crate::config::{AppConfig, ConfigStore};
use crate::pages::Page;
use crate::services::session::DocumentSession;

struct Root;

impl Render for Root {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        gpui::Empty
    }
}

struct Harness {
    session: Entity<DocumentSession>,
    page: Entity<NodePage>,
    window: gpui::WindowHandle<Root>,
    /// Home > `zoomed` > [`a`, `b`], created by one undo step.
    zoomed: NodeId,
    a: NodeId,
    b: NodeId,
}

impl Harness {
    fn new(cx: &mut TestAppContext) -> Self {
        let session = cx.new(|_| DocumentSession::new(Workspace::new(Tree::new()), None, &[], None));
        let (zoomed, a, b) = session.update(cx, |s, cx| {
            let zoomed = s.ws.tree.create_at(ROOT, 0, "page");
            let a = s.ws.tree.create_at(zoomed, 0, "héllo wörld");
            let b = s.ws.tree.create_at(zoomed, 1, "second");
            s.commit_structure(None, None, None, false, false, cx);
            (zoomed, a, b)
        });
        let config = cx.new(|_| ConfigStore::new(AppConfig::default()));
        let page = cx.new(|cx| NodePage::new(session.clone(), config, zoomed, Default::default(), cx));
        let window = cx.add_window(|_, _| Root);
        cx.run_until_parked();
        Self { session, page, window, zoomed, a, b }
    }

    fn command(&self, cx: &mut TestAppContext, id: &str) {
        let page = self.page.clone();
        self.window
            .update(cx, |_, window, cx| page.update(cx, |p, cx| p.handle_command(&CommandId::new(id), &json!({}), window, cx)))
            .unwrap()
            .unwrap();
    }

    fn edit(&self, cx: &mut TestAppContext, target: Target, sel: std::ops::Range<usize>) {
        self.page.update(cx, |p, cx| p.set_edit_only(Some(Edit { sel, ..Edit::new(target, 0) }), cx));
    }

    /// Everything native menus and the window title read after a command, before events arrive.
    fn query_like_menus(page: &NodePage, session: &DocumentSession, cx: &gpui::App) {
        for (id, args) in [
            ("format.color", json!({ "color": "red" })),
            ("format.block_kind", json!({ "kind": "h1" })),
            ("edit.copy", json!({})),
            ("search.save", json!({})),
        ] {
            page.command_state(&CommandId::new(id), &args, cx);
        }
        page.title(session);
        page.targets(cx);
    }
}

#[gpui::test]
fn search_latest_input_and_submit_share_the_same_results(cx: &mut TestAppContext) {
    let session = cx.new(|_| DocumentSession::new(Workspace::new(crate::search_work::large_test_tree()), None, &[], None));
    let config = cx.new(|_| ConfigStore::new(AppConfig::default()));
    let page = cx.new(|cx| NodePage::new(session.clone(), config, ROOT, Default::default(), cx));
    page.update(cx, |p, cx| {
        p.set_query("item 1".into(), cx);
        p.submit_search(cx);
        p.set_query("item 4096".into(), cx);
        assert!(p.search_task.is_some());
        assert!(!p.submit_search_when_ready);
        p.submit_search(cx);
    });
    // A mutation between dispatch and completion invalidates even a partially scanned subtree.
    session.update(cx, |s, _| s.ws.tree.set_text(NodeId(10), "item 4096 updated"));
    cx.run_until_parked();
    page.read_with(cx, |p, _| {
        assert_eq!(p.rows.iter().map(|r| r.id).collect::<Vec<_>>(), [NodeId(10), NodeId(4096)]);
        assert_eq!(p.editing_node(), Some(NodeId(10)));
        assert!(p.search_task.is_none());
    });
}

/// The 1.1.5 crash: undo the step that created the page you are zoomed into and editing in.
#[gpui::test]
fn undoing_the_zoomed_page_returns_home_without_crashing(cx: &mut TestAppContext) {
    let h = Harness::new(cx);
    h.edit(cx, Target::Text(h.a), 2..5);

    h.command(cx, "edit.undo");
    cx.update(|cx| Harness::query_like_menus(h.page.read(cx), h.session.read(cx), cx));
    cx.run_until_parked();

    h.page.read_with(cx, |p, cx| {
        assert_eq!(p.zoom, ROOT);
        assert!(p.edit.is_none());
        assert_eq!(h.session.read(cx).editing_node(), None);
        assert!(p.rows.iter().all(|r| r.id != h.a), "rows no longer list removed bullets");
    });

    h.command(cx, "edit.redo");
    cx.run_until_parked();
    assert!(h.session.read_with(cx, |s, _| s.ws.tree.contains(h.zoomed)));
}

/// Menus and the title are read in the same update as the undo, before the page has heard
/// about it: queries must tolerate the stale ids rather than panic. Covers the edit-only and the
/// block-selection paths of `targets()`.
#[gpui::test]
fn queries_between_an_undo_and_its_event_do_not_panic(cx: &mut TestAppContext) {
    for with_block in [false, true] {
        let h = Harness::new(cx);
        h.edit(cx, Target::Text(h.a), 0..0);
        if with_block {
            h.page.update(cx, |p, _| p.block = Some(BlockSel { anchor: h.a, head: h.b }));
        }

        cx.update(|cx| {
            h.session.update(cx, |s, cx| s.undo(cx));
            Harness::query_like_menus(h.page.read(cx), h.session.read(cx), cx);
        });
        cx.run_until_parked();
        h.page.read_with(cx, |p, _| {
            assert_eq!(p.zoom, ROOT);
            assert!(p.block.is_none() && p.edit.is_none());
        });
    }
}

/// An outside change (an agent, sync) removing selected bullets and then the zoomed page.
#[gpui::test]
fn outside_removals_clear_the_selection_and_then_the_zoom(cx: &mut TestAppContext) {
    let h = Harness::new(cx);
    h.page.update(cx, |p, _| p.block = Some(BlockSel { anchor: h.a, head: h.b }));

    h.session.update(cx, |s, cx| {
        s.ws.tree.trash(h.b);
        s.commit_structure(None, None, None, false, false, cx);
    });
    cx.run_until_parked();
    h.page.read_with(cx, |p, _| {
        assert!(p.block.is_none());
        assert_eq!(p.zoom, h.zoomed);
    });

    h.edit(cx, Target::Text(h.a), 1..1);
    h.session.update(cx, |s, cx| {
        s.ws.tree.trash(h.zoomed);
        s.commit_structure(None, None, None, false, false, cx);
    });
    cx.run_until_parked();
    h.page.read_with(cx, |p, cx| {
        assert_eq!(p.zoom, ROOT);
        assert!(p.edit.is_none());
        assert_eq!(h.session.read(cx).editing_node(), None);
    });
}

/// Shortening the edited text elsewhere keeps the caret inside it, on a char boundary.
#[gpui::test]
fn an_outside_edit_clamps_the_caret(cx: &mut TestAppContext) {
    let h = Harness::new(cx);
    h.edit(cx, Target::Text(h.a), 9..13);
    h.session.update(cx, |s, cx| {
        s.ws.tree.set_text(h.a, "hé");
        s.commit_structure(None, None, None, false, false, cx);
    });
    cx.run_until_parked();
    h.page.read_with(cx, |p, _| assert_eq!(p.edit.as_ref().map(|e| e.sel.clone()), Some(3..3)));
}

/// The page applies its own undo at once and skips the session's event for it; an undo the
/// page did not run (another caller) still reaches it.
#[gpui::test]
fn history_events_apply_once_each(cx: &mut TestAppContext) {
    let h = Harness::new(cx);
    h.command(cx, "edit.undo");
    cx.run_until_parked();
    let seen = h.page.read_with(cx, |p, _| p.history_seen);
    assert_eq!(seen, h.session.read_with(cx, |s, _| s.history_seq()));

    h.session.update(cx, |s, cx| s.redo(cx));
    cx.run_until_parked();
    h.page.read_with(cx, |p, cx| {
        assert_eq!(p.history_seen, h.session.read(cx).history_seq());
        assert_eq!(p.history_seen, seen + 1);
    });
}

#[gpui::test]
fn folding_selected_subtrees_refreshes_each_page_once(cx: &mut TestAppContext) {
    let h = Harness::new(cx);
    let other = cx.new(|cx| NodePage::new(h.session.clone(), h.page.read(cx).config.clone(), h.zoomed, Default::default(), cx));
    let kids = h.session.update(cx, |s, cx| {
        let kids = [h.a, h.b].map(|id| s.ws.tree.create_at(id, 0, "child"));
        s.commit_structure(None, None, None, false, false, cx);
        kids
    });
    cx.run_until_parked();
    let before = [h.page.clone(), other.clone()].map(|p| p.read_with(cx, |p, _| p.rows_gen));
    h.page.update(cx, |p, cx| p.show_subtree_levels(&[h.a], 1, cx));
    cx.run_until_parked();
    for (p, old) in [h.page.clone(), other].into_iter().zip(before) {
        p.read_with(cx, |p, _| {
            assert_eq!(p.rows_gen, old + 1);
            assert!(p.row_index(kids[0]).is_none() && p.row_index(kids[1]).is_some());
        });
    }
    h.command(cx, "edit.undo");
    assert!(h.page.read_with(cx, |p, _| p.row_index(kids[0]).is_some()));
}

/// "Move to → new page" creates the page only when something moves into it, and the page plus
/// the move are one undo step.
#[gpui::test]
fn move_to_a_new_page_is_one_step_or_nothing(cx: &mut TestAppContext) {
    use super::structure::MoveTarget;

    let h = Harness::new(cx);
    let home = |cx: &mut TestAppContext| h.session.read_with(cx, |s, _| s.ws.tree.children(ROOT).to_vec());
    let before = home(cx);

    // A bullet that is gone can't move: no page appears and nothing waits in the journal.
    let gone = h.session.update(cx, |s, cx| {
        let id = s.ws.tree.create_at(h.zoomed, 2, "gone");
        s.commit_structure(None, None, None, false, false, cx);
        s.ws.tree.delete(id);
        s.commit_structure(None, None, None, false, false, cx);
        id
    });
    let moved = h.page.update(cx, |p, cx| p.move_nodes_to(&[gone], MoveTarget::NewPage("Inbox".into()), cx));
    assert_eq!(moved, 0);
    assert_eq!(home(cx), before);
    assert_eq!(h.session.read_with(cx, |s, _| s.ws.tree.journal_mark()), 0);

    let moved = h.page.update(cx, |p, cx| p.move_nodes_to(&[h.a], MoveTarget::NewPage("Inbox".into()), cx));
    cx.run_until_parked();
    assert_eq!(moved, 1);
    let inbox = *home(cx).last().unwrap();
    h.session.read_with(cx, |s, _| {
        assert_eq!(s.ws.tree.node(inbox).text, "Inbox");
        assert_eq!(s.ws.tree.parent(h.a), inbox);
    });

    h.session.update(cx, |s, cx| s.undo(cx));
    cx.run_until_parked();
    assert_eq!(home(cx), before);
    h.session.read_with(cx, |s, _| assert_eq!(s.ws.tree.parent(h.a), h.zoomed));
}

/// Menu checkmarks come from a cache of the targets; it must follow tree edits, the block
/// selection and the edited bullet without the page refreshing.
#[gpui::test]
fn menu_checkmarks_follow_the_tree_and_the_selection(cx: &mut TestAppContext) {
    let h = Harness::new(cx);
    let h1 = |cx: &mut TestAppContext| {
        h.page.read_with(cx, |p, cx| p.command_state(&CommandId::new("format.block_kind"), &json!({ "kind": "h1" }), cx).checked)
    };
    let red = |cx: &mut TestAppContext| {
        h.page.read_with(cx, |p, cx| p.command_state(&CommandId::new("format.color"), &json!({ "color": "red" }), cx).checked)
    };

    h.page.update(cx, |p, _| p.block = Some(BlockSel { anchor: h.a, head: h.b }));
    assert!(!h1(cx));
    h.session.update(cx, |s, _| s.ws.tree.set_kind(h.a, flowie_core::BlockKind::H1));
    assert!(!h1(cx), "only one of the two selected bullets is a heading");
    h.session.update(cx, |s, _| s.ws.tree.set_kind(h.b, flowie_core::BlockKind::H1));
    assert!(h1(cx), "a tree edit alone refreshes the cached answer");

    h.page.update(cx, |p, _| p.block = Some(BlockSel { anchor: h.a, head: h.a }));
    assert!(h1(cx));
    assert!(!red(cx));
    h.session.update(cx, |s, _| s.ws.tree.set_text(h.a, "{red}all red{/}"));
    assert!(red(cx));
    h.session.update(cx, |s, _| s.ws.tree.set_text(h.a, "{red}half{/} plain"));
    assert!(!red(cx), "partly colored text is not checked");

    // From a block selection to editing `b`: the target follows the edit.
    h.page.update(cx, |p, _| p.block = None);
    h.session.update(cx, |s, _| s.ws.tree.set_kind(h.b, flowie_core::BlockKind::Bullet));
    h.edit(cx, Target::Text(h.b), 0..0);
    assert_eq!(h.page.read_with(cx, |p, cx| p.targets(cx)), vec![h.b]);
    assert!(!h1(cx));
}

#[gpui::test]
fn typing_in_one_row_leaves_other_row_heights_and_scroll_alone(cx: &mut TestAppContext) {
    let h = Harness::new(cx);
    let kids: Vec<NodeId> = h.session.update(cx, |s, cx| {
        let kids = (0..200).map(|i| s.ws.tree.create_at(h.zoomed, 2 + i, &format!("row {i}"))).collect();
        s.commit_structure(None, None, None, false, false, cx);
        kids
    });
    h.page.update(cx, |p, cx| p.refresh(true, cx));
    let sync = |cx: &mut TestAppContext| {
        let page = h.page.clone();
        h.window.update(cx, |_, window, cx| page.update(cx, |p, cx| p.sync_heights(600., window, cx))).unwrap();
    };
    sync(cx);
    let cached = |cx: &mut TestAppContext, id: NodeId| h.page.read_with(cx, |p, _| p.heights.cached_height(id, 0));
    let total =
        |cx: &mut TestAppContext| h.page.read_with(cx, |p, _| p.heights.item_span(p.display.len() + super::HEAD).map(|(top, _)| top));
    let before_other = cached(cx, kids[150]);
    let before_total = total(cx);
    assert!(before_other.is_some());
    let scroll = h.page.update(cx, |p, _| {
        p.list.scroll_to(gpui::ListOffset { item_ix: 100, offset_in_item: gpui::px(3.) });
        p.list.logical_scroll_top()
    });

    // Typing a long, wrapping line into row 10 only changes that row's height.
    let long = "word ".repeat(200);
    h.session.update(cx, |s, _| s.ws.tree.set_text(kids[10], &long));
    h.page.update(cx, |p, cx| p.commit_typing(kids[10], None, cx));
    assert!(h.page.read_with(cx, |p, _| !p.heights.dirty), "typing must not invalidate the whole table");
    sync(cx);

    assert_eq!(cached(cx, kids[150]), before_other);
    assert!(cached(cx, kids[10]).unwrap() > 100., "the typed row was re-predicted");
    assert!(total(cx).unwrap() > before_total.unwrap());
    let after = h.page.update(cx, |p, _| p.list.logical_scroll_top());
    assert_eq!((after.item_ix, after.offset_in_item), (scroll.item_ix, scroll.offset_in_item));
}

#[gpui::test]
fn editing_only_expands_the_active_markup_and_keeps_external_links_folded_until_entered(cx: &mut TestAppContext) {
    let h = Harness::new(cx);
    let raw = "see **bold** and [docs](https://example.com/guide) end";
    h.session.update(cx, |s, cx| {
        s.ws.tree.set_text(h.a, raw);
        s.commit_structure(None, None, None, false, false, cx);
    });
    cx.run_until_parked();

    // Caret at start: both bold markers and external link URL are folded.
    h.edit(cx, Target::Text(h.a), 0..0);
    let disp_len = h.page.read_with(cx, |p, cx| p.edit_map(cx).to_display(raw.len()));
    assert_eq!(disp_len, "see bold and docs end".len());

    // A caret right before `[` already touches the link, so its address shows.
    let link_start = raw.find("[docs]").unwrap();
    h.edit(cx, Target::Text(h.a), link_start - 1..link_start - 1);
    assert_eq!(h.page.read_with(cx, |p, cx| p.edit_map(cx).to_display(raw.len())), "see bold and docs end".len());
    h.command(cx, "edit.right");
    assert_eq!(
        h.page.read_with(cx, |p, cx| p.edit_map(cx).to_display(raw.len())),
        "see bold and [docs](https://example.com/guide) end".len()
    );

    // Moving past the end of the line folds the external link back; word-left skips the hidden URL.
    h.edit(cx, Target::Text(h.a), raw.len()..raw.len());
    assert_eq!(h.page.read_with(cx, |p, cx| p.edit_map(cx).to_display(raw.len())), "see bold and docs end".len());
    h.command(cx, "edit.word_left"); // before "end"
    h.command(cx, "edit.word_left"); // skips folded external link to link_start
    h.page.read_with(cx, |p, _| {
        assert_eq!(p.edit.as_ref().map(|e| e.sel.clone()), Some(link_start..link_start));
    });

    // Inserting a markdown link via ⌘K selects `https://`, keeping the new link expanded for editing.
    h.session.update(cx, |s, cx| {
        s.ws.tree.set_text(h.a, "read docs");
        s.commit_structure(None, None, None, false, false, cx);
    });
    h.edit(cx, Target::Text(h.a), 5..9);
    h.page.update(cx, |p, cx| p.insert_markdown_link(cx));
    h.page.read_with(cx, |p, cx| {
        let text = p.edit_text(cx);
        assert_eq!(text, "read [docs](https://)");
        assert_eq!(p.edit_map(cx).to_display(text.len()), text.len());
    });
}

#[gpui::test]
fn backspace_at_a_spans_outer_edge_deletes_visible_syntax(cx: &mut TestAppContext) {
    let h = Harness::new(cx);
    let raw = "and [docs](https://example.com) end";
    h.session.update(cx, |s, cx| {
        s.ws.tree.set_text(h.a, raw);
        s.commit_structure(None, None, None, false, false, cx);
    });
    cx.run_until_parked();
    let link_end = raw.find(" end").unwrap();
    h.edit(cx, Target::Text(h.a), link_end..link_end);
    // The caret sits on the link's outer edge, so the `)` about to be deleted is shown.
    assert_eq!(h.page.read_with(cx, |p, cx| p.edit_map(cx).to_display(raw.len())), raw.len());
}

#[test]
fn double_click_beside_markup_selects_the_wrapped_word() {
    use super::editor_view::word_range;
    let raw = "see **bold** end";
    assert_eq!(word_range(raw, 4), 6..10);
    assert_eq!(word_range(raw, 5), 6..10);
    assert_eq!(word_range(raw, 12), 6..10);
    assert_eq!(word_range(raw, 1), 0..3);
    assert_eq!(word_range("{red}co{/}", 0), 5..7);
    assert_eq!(word_range("a +++ b", 3), 2..3);
}

#[gpui::test]
fn pasting_multiline_code_into_code_block_stays_in_one_node(cx: &mut TestAppContext) {
    cx.update(|cx| crate::platform::install_platform(crate::platform::create_host(), cx));
    let h = Harness::new(cx);
    let child = h.session.update(cx, |s, cx| {
        s.ws.tree.set_kind(h.a, flowie_core::BlockKind::Code);
        s.ws.tree.set_text(h.a, "x;");
        s.ws.tree.set_note(h.a, "existing note");
        let child = s.ws.tree.create_at(h.a, 0, "existing child");
        s.commit_structure(None, None, None, false, false, cx);
        child
    });
    cx.run_until_parked();
    h.edit(cx, Target::Text(h.a), 0..0);
    h.page.update(cx, |p, cx| p.replace_edit_text(0..0, "é = ", false, cx));
    let start = "é = ".len();
    h.edit(cx, Target::Text(h.a), start..start + 1);

    let code = "{\r\n\t# comment  \r\n\r    - α\n}";
    let item = gpui::ClipboardItem::new_string(format!("{code}\r\n"));
    h.page.update(cx, |p, cx| p.paste_clipboard_item(&item, cx));
    let expected = "é = {\n\t# comment  \n\n    - α\n};";
    let caret = expected.len() - 1;
    let check = |cx: &mut TestAppContext, text: &str, offset: usize| {
        h.page.read_with(cx, |p, cx| {
            let tree = &h.session.read(cx).ws.tree;
            assert_eq!(tree.children(h.zoomed), &[h.a, h.b]);
            assert_eq!(tree.children(h.a), &[child]);
            assert_eq!(tree.node(h.a).note, "existing note");
            assert_eq!(tree.node(h.a).text, text);
            assert_eq!(p.caret(), Some(flowie_core::Caret::text(h.a, offset)));
        });
    };
    check(cx, expected, caret);
    h.page.update(cx, |p, cx| p.replace_edit_text(caret..caret, "!", false, cx));
    h.command(cx, "edit.undo");
    check(cx, expected, caret);
    h.command(cx, "edit.undo");
    check(cx, "é = x;", start + 1);
    h.command(cx, "edit.redo");
    check(cx, expected, caret);
}

#[gpui::test]
fn pasting_copied_outline_into_code_block_keeps_its_structure(cx: &mut TestAppContext) {
    cx.update(|cx| crate::platform::install_platform(crate::platform::create_host(), cx));
    let h = Harness::new(cx);
    let item = h.session.update(cx, |s, cx| {
        s.ws.tree.set_kind(h.a, flowie_core::BlockKind::Code);
        s.ws.tree.create_at(h.b, 0, "nested");
        s.commit_structure(None, None, None, false, false, cx);
        let items = s.ws.tree.to_items(&[h.b]);
        gpui::ClipboardItem::new_string_with_json_metadata(flowie_core::io::to_markdown(&items), items)
    });
    cx.run_until_parked();
    h.edit(cx, Target::Text(h.a), 0..0);
    h.page.update(cx, |p, cx| p.paste_clipboard_item(&item, cx));
    h.session.read_with(cx, |s, _| {
        let tree = &s.ws.tree;
        let &[first, pasted, last] = tree.children(h.zoomed) else { panic!("expected one new sibling") };
        assert_eq!((first, last), (h.a, h.b));
        assert_eq!(tree.node(h.a).text, "héllo wörld");
        assert_eq!(tree.node(pasted).text, "second");
        assert_eq!(tree.node(tree.children(pasted)[0]).text, "nested");
    });
}

#[gpui::test]
fn wheel_scroll_near_bottom_of_large_outline_moves_same_distance_as_top(cx: &mut TestAppContext) {
    use gpui::{div, list, prelude::*, px, size, ListAlignment, ListOffset, ListState};

    struct ListView(ListState);
    impl Render for ListView {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().size_full().child(list(self.0.clone(), |_, _, _| div().h(px(60.)).into_any_element()).size_full())
        }
    }

    let list_state = ListState::new(0, ListAlignment::Top, px(200.));
    let (view, cx) = cx.add_window_view(|_, _| ListView(list_state.clone()));
    cx.simulate_resize(size(px(800.), px(600.)));
    cx.run_until_parked();
    // Simulate zoom-in/zoom-out after initial layout so uniform height hints stay intact.
    list_state.reset_with_uniform_height(300_000, px(60.));

    let mut map = scrollmap::HeightMap::default();
    map.reset(vec![60.; 300_000]);
    let top = || {
        let anchor = list_state.logical_scroll_top();
        // Independent oracle, without GPUI's rounded absolute pixel coordinate.
        anchor.item_ix as f64 * 60. + f64::from(anchor.offset_in_item)
    };
    let mut run_wheel = |start_ix: usize, distance: f32, dt: f32| -> f64 {
        view.update(cx, |v, cx| {
            v.0.scroll_to(ListOffset { item_ix: start_ix, offset_in_item: px(0.) });
            cx.notify();
        });
        cx.run_until_parked();

        let before = top();
        let mut wheel = super::navigation::WheelScroll::default();
        wheel.push(px(distance));
        for _ in 0..120 {
            if !wheel.running() {
                break;
            }
            wheel.step_dt(&list_state, &map, dt);
        }
        assert!(!wheel.running());
        top() - before
    };

    for distance in [60., -61.25, 0.25] {
        for start in [10, 280_000] {
            let moved = run_wheel(start, distance, 1. / 120.);
            assert!((moved - f64::from(distance)).abs() < 0.001, "row {start}: requested {distance}, moved {moved}");
        }
    }

    // Resolving the end sentinel before layout must not swallow an immediate reversal.
    list_state.scroll_to_end();
    let max = map.max_scroll(f64::from(list_state.viewport_bounds().size.height));
    assert!(super::heights::scroll_by(&map, &list_state, px(-0.25)));
    assert_eq!(top(), max - 0.25);
    assert!(!super::heights::scroll_by(&map, &list_state, px(0.5)));
    assert_eq!(list_state.logical_scroll_top().item_ix, 300_000);
    view.update(cx, |_, cx| cx.notify());
    cx.run_until_parked();
    assert_eq!(top(), max);
}

#[gpui::test]
fn precise_and_unsmoothed_scrolling_apply_each_event_immediately(cx: &mut TestAppContext) {
    use gpui::{point, px, size, ListOffset, ScrollDelta, ScrollEvent};

    let session = cx.new(|_| DocumentSession::new(Workspace::new(Tree::new()), None, &[], None));
    session.update(cx, |s, cx| {
        for i in 0..100 {
            s.ws.tree.create_at(ROOT, i, "row");
        }
        s.commit_structure(None, None, None, false, false, cx);
    });
    let config = cx.new(|_| {
        let mut config = AppConfig::default();
        config.smooth_scroll = false;
        ConfigStore::new(config)
    });
    let (page, cx) = cx.add_window_view(|_, cx| NodePage::new(session.clone(), config.clone(), ROOT, Default::default(), cx));
    cx.simulate_resize(size(px(800.), px(600.)));
    page.update(cx, |p, cx| {
        p.list.scroll_to(ListOffset { item_ix: 21, offset_in_item: px(1.) });
        cx.notify();
    });
    cx.run_until_parked();
    let top = |p: &NodePage| {
        let at = p.list.logical_scroll_top();
        p.heights.current_map(ROOT).unwrap().scroll_px(at.item_ix, at.offset_in_item.into())
    };
    for (delta, expected) in [(ScrollDelta::Pixels(point(px(0.), px(-0.25))), 0.25), (ScrollDelta::Lines(point(0., -1.)), 20.)] {
        let before = page.read_with(cx, |p, _| top(p));
        cx.simulate_event(ScrollEvent { position: point(px(400.), px(300.)), delta, ..Default::default() });
        page.read_with(cx, |p, _| {
            assert_eq!(top(p) - before, expected);
            assert!(!p.wheel.running());
        });
    }
}

#[gpui::test]
fn navigation_zoom_out_keeps_the_child_at_its_measured_height(cx: &mut TestAppContext) {
    let session = cx.new(|_| DocumentSession::new(Workspace::new(Tree::new()), None, &[], None));
    let (wiki, kids) = session.update(cx, |s, cx| {
        let wiki = s.ws.tree.create_at(ROOT, 0, "Wikipedia");
        let mut kids = Vec::with_capacity(500);
        for i in 0..500 {
            let text = if i < 5 { format!("paragraph {i} {}", "word ".repeat(55)) } else { format!("short {i}") };
            kids.push(s.ws.tree.create_at(wiki, i, &text));
        }
        s.commit_structure(None, None, None, false, false, cx);
        (wiki, kids)
    });
    let config = cx.new(|_| ConfigStore::new(AppConfig::default()));
    let (page, cx) =
        cx.add_window_view(|_, cx| NodePage::new(session.clone(), config, wiki, Default::default(), cx).with_ephemeral("Home"));
    cx.simulate_resize(gpui::size(gpui::px(800.), gpui::px(600.)));
    cx.run_until_parked();

    // Scroll right past the Wikipedia header so item 1 (row 0) is at the top of the viewport,
    // and pick the last visible child near the bottom of the viewport.
    page.update(cx, |p, cx| {
        p.list.scroll_to(gpui::ListOffset { item_ix: super::HEAD, offset_in_item: gpui::px(0.) });
        cx.notify();
    });
    cx.run_until_parked();

    let target = page.read_with(cx, |p, _| kids.iter().copied().rev().find(|&id| p.row_on_screen(id)).unwrap());
    let relative_y = |p: &NodePage| {
        let b = p.list.bounds_for_item(p.list_item(target).unwrap()).expect("target is laid out");
        b.top() - p.list.viewport_bounds().top()
    };
    let before = page.read_with(cx, |p, _| relative_y(p));
    assert!(before > gpui::px(400.));
    cx.update(|window, cx| {
        page.update(cx, |p, cx| {
            let generation = p.rows_gen;
            p.prepare_zoom(target, cx);
            p.open_zoom(target, true, window, cx);
            assert_eq!(p.rows_gen, generation + 1);
        });
    });
    cx.run_until_parked();
    session.update(cx, |s, cx| {
        s.ws.tree.create_at(wiki, 2, &"inserted paragraph ".repeat(90));
        s.commit_structure(None, None, None, false, false, cx);
    });
    cx.update(|window, cx| {
        page.update(cx, |p, cx| {
            p.prepare_zoom(wiki, cx);
            p.open_zoom(wiki, true, window, cx);
        });
    });
    cx.run_until_parked();
    let after = page.read_with(cx, |p, _| relative_y(p));
    assert!((after - before).abs() < gpui::px(1.), "child moved from {before:?} to {after:?}");
    page.update(cx, |p, cx| p.scroll_to_top(cx));
    cx.run_until_parked();
    assert_eq!(page.read_with(cx, |p, _| p.list.logical_scroll_top().item_ix), 0);
}

#[gpui::test]
fn navigation_history_visits_restore_reading_and_editing_independently(cx: &mut TestAppContext) {
    use crate::pages::{PageRoute, PageViewState};
    use crate::shell::page_host::PageHistory;
    use gpui::{px, ListOffset};

    let session = cx.new(|_| DocumentSession::new(Workspace::new(Tree::new()), None, &[], None));
    let (page_id, other, note, reader) = session.update(cx, |s, _| {
        let page = s.ws.tree.create_at(ROOT, 0, "Notes");
        let other = s.ws.tree.create_at(ROOT, 1, "Linked page");
        let ids: Vec<_> = (0..250).map(|i| s.ws.tree.create_at(page, i, "short row")).collect();
        s.ws.tree.set_note(ids[20], "abcde");
        s.ws.tree.set_text(ids[200], &"long wrapped paragraph ".repeat(650));
        (page, other, ids[20], ids[200])
    });
    let config = cx.new(|_| ConfigStore::new(AppConfig::default()));
    let (page, cx) = cx.add_window_view(|_, cx| NodePage::new(session.clone(), config, page_id, Default::default(), cx));
    cx.simulate_resize(gpui::size(px(640.), px(400.)));
    let mut history = PageHistory::default();
    let capture = |p: &NodePage, cx: &gpui::App| p.capture_view_state(cx);
    let restore = |p: &mut NodePage, state: &PageViewState, window: &mut Window, cx: &mut Context<NodePage>| {
        p.open_zoom(page_id, false, window, cx);
        p.restore_view_state(state, window, cx);
    };
    let first = ListOffset { item_ix: 200 + super::HEAD, offset_in_item: px(210.) };
    let second = ListOffset { offset_in_item: px(680.), ..first };
    page.update(cx, |p, cx| {
        p.set_edit_only(Some(Edit { sel: 1..4, reversed: true, ..Edit::new(Target::Note(note), 1) }), cx);
        p.list.scroll_to(first);
        cx.notify();
    });
    cx.run_until_parked();
    cx.update(|window, cx| {
        page.update(cx, |p, cx| {
            assert!(!p.row_on_screen(note));
            assert!(p.list.bounds_for_item(first.item_ix).unwrap().size.height > px(1080.));
            history.push(PageRoute::Node(page_id), capture(p, cx));
            p.open_zoom(other, true, window, cx);
            history.push(PageRoute::Node(other), capture(p, cx));
            p.open_zoom(page_id, true, window, cx);
            p.list.scroll_to(second);
            cx.notify();
        })
    });
    cx.run_until_parked();
    cx.update(|window, cx| {
        page.update(cx, |p, cx| {
            let other_entry = history.go_back(PageRoute::Node(page_id), capture(p, cx)).unwrap();
            let entry = history.go_back(other_entry.route, other_entry.view_state).unwrap();
            restore(p, &entry.view_state, window, cx);
        })
    });
    cx.run_until_parked();
    page.read_with(cx, |p, _| {
        let edit = p.edit.as_ref().unwrap();
        assert_eq!((edit.target, edit.sel.clone(), edit.reversed), (Target::Note(note), 1..4, true));
        assert_eq!(p.list.logical_scroll_top(), first);
        assert!(p.row_on_screen(reader));
        assert!(!p.row_on_screen(note));
    });
    page.update(cx, |p, cx| {
        p.list.scroll_by(px(36.));
        cx.notify();
    });
    cx.run_until_parked();
    assert_eq!(page.read_with(cx, |p, _| p.list.logical_scroll_top()), ListOffset { offset_in_item: px(246.), ..first });
    cx.simulate_keystrokes("x");
    cx.run_until_parked();
    assert_eq!(session.read_with(cx, |s, _| s.ws.tree.node(note).note.clone()), "axe");
    assert!(page.read_with(cx, |p, _| p.row_on_screen(note)));
    cx.update(|window, cx| {
        page.update(cx, |p, cx| {
            let other_entry = history.go_forward(PageRoute::Node(page_id), capture(p, cx)).unwrap();
            let entry = history.go_forward(other_entry.route, other_entry.view_state).unwrap();
            restore(p, &entry.view_state, window, cx);
        })
    });
    cx.run_until_parked();
    assert_eq!(page.read_with(cx, |p, _| p.list.logical_scroll_top()), second);
    // On this visit the default caret is at the far end of the tall reading row.
    cx.simulate_keystrokes("z");
    cx.run_until_parked();
    page.read_with(cx, |p, cx| {
        let edit = p.edit.as_ref().unwrap();
        assert_eq!(edit.target, Target::Text(reader));
        let layout = edit.layout.as_ref().unwrap();
        let (caret_pos, lh) = layout.position_for_raw(edit.caret(), &p.edit_map(cx)).unwrap();
        let view = p.list.viewport_bounds();
        assert!(caret_pos.y >= view.top() && caret_pos.y + lh <= view.bottom() + px(1.));
    });
}

#[gpui::test]
fn navigation_restores_near_a_removed_or_collapsed_anchor(cx: &mut TestAppContext) {
    let h = Harness::new(cx);
    let child = h.session.update(cx, |s, cx| {
        let id = s.ws.tree.create_at(h.a, 0, "deep row");
        s.commit_structure(None, None, None, false, false, cx);
        id
    });
    let state = h.page.update(cx, |p, cx| {
        let ix = p.list_item(child).unwrap();
        p.list.scroll_to(gpui::ListOffset { item_ix: ix, offset_in_item: gpui::px(8.) });
        p.set_edit_only(Some(Edit::new(Target::Text(child), 4)), cx);
        p.capture_view_state(cx)
    });
    for deleted in [false, true] {
        h.session.update(cx, |s, cx| {
            if deleted {
                s.ws.tree.delete(h.a);
            } else {
                s.ws.tree.set_collapsed(h.a, true);
            }
            s.commit_structure(None, None, None, false, false, cx);
        });
        h.window
            .update(cx, |_, window, cx| {
                h.page.update(cx, |p, cx| {
                    p.refresh_reset(cx);
                    p.restore_view_state(&state, window, cx);
                    let next = if deleted { h.b } else { h.a };
                    assert_eq!(
                        p.list.logical_scroll_top(),
                        gpui::ListOffset { item_ix: p.list_item(next).unwrap(), offset_in_item: gpui::px(0.) }
                    );
                    if deleted {
                        assert!(p.edit.is_none());
                    }
                })
            })
            .unwrap();
    }
}

#[gpui::test]
fn navigation_keyboard_zoom_out_reveals_an_offscreen_occurrence_inside_a_mirror(cx: &mut TestAppContext) {
    use gpui::{px, ListOffset};
    let session = cx.new(|_| DocumentSession::new(Workspace::new(Tree::new()), None, &[], None));
    let (mirror, real) = session.update(cx, |s, _| {
        let source = s.ws.tree.create_at(ROOT, 0, "Original");
        let ids: Vec<_> = (0..250).map(|_| s.ws.tree.create_at(source, usize::MAX, "Child")).collect();
        (s.ws.tree.create_mirror(source, ROOT, 1).unwrap(), ids[20])
    });
    let config = cx.new(|_| ConfigStore::new(AppConfig::default()));
    let (page, cx) =
        cx.add_window_view(|_, cx| NodePage::new(session.clone(), config, mirror, Default::default(), cx).with_ephemeral("Home"));
    cx.simulate_resize(gpui::size(px(640.), px(400.)));
    let occurrence = page.read_with(cx, |p, _| p.rows[20].id);
    assert_ne!(occurrence, real);
    let reading = ListOffset { item_ix: 200 + super::HEAD, offset_in_item: px(3.) };
    page.update(cx, |p, cx| {
        p.set_edit_only(Some(Edit::new(Target::Text(occurrence), 2)), cx);
        p.list.scroll_to(reading);
        cx.notify();
    });
    cx.run_until_parked();
    let visit = page.read_with(cx, |p, cx| p.capture_view_state(cx));
    cx.update(|window, cx| {
        page.update(cx, |p, cx| {
            p.zoom_in(window, cx);
            assert_eq!(p.zoom, occurrence);
            p.open_zoom(mirror, false, window, cx);
            p.restore_view_state(&visit, window, cx);
        })
    });
    cx.run_until_parked();
    assert_eq!(page.read_with(cx, |p, _| p.list.logical_scroll_top()), reading);
    cx.update(|window, cx| {
        page.update(cx, |p, cx| {
            p.zoom_in(window, cx);
            p.zoom_out(window, cx);
        })
    });
    cx.run_until_parked();
    page.read_with(cx, |p, _| {
        assert_eq!(p.zoom, mirror);
        assert!(p.row_on_screen(occurrence));
        let bounds = p.list.bounds_for_item(p.list_item(occurrence).unwrap()).unwrap();
        let view = p.list.viewport_bounds();
        assert!((bounds.top() - view.top() - view.size.height / 3.).abs() < px(1.));
    });
}

#[gpui::test]
fn navigation_restart_restores_header_and_first_row(cx: &mut TestAppContext) {
    use super::navigation::PageScroll;
    use gpui::{px, ListOffset};

    let h = Harness::new(cx);
    for top in [ListOffset { item_ix: 0, offset_in_item: px(14.) }, ListOffset { item_ix: super::HEAD, offset_in_item: px(0.) }] {
        let encoded = h.page.update(cx, |p, _| {
            p.list.scroll_to(top);
            p.remember_scroll();
            p.page_scrolls[&h.zoomed].encode(h.zoomed)
        });
        let scrolls = PageScroll::decode(&encoded).into_iter().collect();
        let page = cx.new(|cx| NodePage::new(h.session.clone(), h.page.read(cx).config.clone(), h.zoomed, scrolls, cx));
        assert_eq!(page.read_with(cx, |p, _| p.list.logical_scroll_top()), top);
    }
}

#[gpui::test]
fn navigation_breadcrumb_zoom_out_across_levels_preserves_outer_origins(cx: &mut TestAppContext) {
    use gpui::{px, size, ListOffset};

    let session = cx.new(|_| DocumentSession::new(Workspace::new(Tree::new()), None, &[], None));
    let (a, b, c) = session.update(cx, |s, cx| {
        for i in 0..40 {
            s.ws.tree.create_at(ROOT, i, &format!("root {i}"));
        }
        let a = s.ws.tree.create_at(ROOT, 40, "A");
        for i in 0..40 {
            s.ws.tree.create_at(a, i, &format!("a-child {i}"));
        }
        let b = s.ws.tree.create_at(a, 40, "B");
        let c = s.ws.tree.create_at(b, 0, "C");
        s.ws.tree.create_at(c, 0, "leaf");
        s.commit_structure(None, None, None, false, false, cx);
        (a, b, c)
    });
    let config = cx.new(|_| ConfigStore::new(AppConfig::default()));
    let (page, cx) =
        cx.add_window_view(|_, cx| NodePage::new(session.clone(), config, ROOT, Default::default(), cx).with_ephemeral("Home"));
    cx.simulate_resize(size(px(800.), px(600.)));
    cx.run_until_parked();

    // Scroll ROOT so A sits near the lower half, then zoom into A.
    page.update(cx, |p, cx| {
        p.list.scroll_to(ListOffset { item_ix: p.list_item(a).unwrap() - 10, offset_in_item: px(0.) });
        cx.notify();
    });
    cx.run_until_parked();
    let y_a = page.read_with(cx, |p, _| p.list.bounds_for_item(p.list_item(a).unwrap()).unwrap().top() - p.list.viewport_bounds().top());
    assert!(y_a > px(200.));
    cx.update(|w, cx| page.update(cx, |p, cx| p.open_zoom(a, true, w, cx)));
    cx.run_until_parked();

    // Scroll A so B sits in the lower half, then zoom into B -> C.
    page.update(cx, |p, cx| {
        p.list.scroll_to(ListOffset { item_ix: p.list_item(b).unwrap() - 12, offset_in_item: px(0.) });
        cx.notify();
    });
    cx.run_until_parked();
    let y_b = page.read_with(cx, |p, _| p.list.bounds_for_item(p.list_item(b).unwrap()).unwrap().top() - p.list.viewport_bounds().top());
    assert!(y_b > px(250.));
    cx.update(|w, cx| page.update(cx, |p, cx| p.open_zoom(b, true, w, cx)));
    cx.run_until_parked();
    cx.update(|w, cx| page.update(cx, |p, cx| p.open_zoom(c, true, w, cx)));
    cx.run_until_parked();

    // Breadcrumb jump directly from C back to A must restore B at y_b and keep ROOT's origin intact.
    cx.update(|w, cx| page.update(cx, |p, cx| p.open_zoom(a, true, w, cx)));
    cx.run_until_parked();
    page.read_with(cx, |p, _| {
        assert_eq!(p.zoom, a);
        assert_eq!(p.editing_node(), Some(b));
        let after_b = p.list.bounds_for_item(p.list_item(b).unwrap()).unwrap().top() - p.list.viewport_bounds().top();
        assert!((after_b - y_b).abs() < px(1.), "B moved from {y_b:?} to {after_b:?}");
    });

    // Zooming out from A to ROOT must still restore A at y_a.
    cx.update(|w, cx| page.update(cx, |p, cx| p.zoom_out(w, cx)));
    cx.run_until_parked();
    page.read_with(cx, |p, _| {
        assert_eq!(p.zoom, ROOT);
        assert_eq!(p.editing_node(), Some(a));
        let after_a = p.list.bounds_for_item(p.list_item(a).unwrap()).unwrap().top() - p.list.viewport_bounds().top();
        assert!((after_a - y_a).abs() < px(1.), "A moved from {y_a:?} to {after_a:?}");
    });
}

#[gpui::test]
fn navigation_zoom_out_through_unvisited_intermediate_ancestor_keeps_outer_origin(cx: &mut TestAppContext) {
    use gpui::{px, size, ListOffset};

    let session = cx.new(|_| DocumentSession::new(Workspace::new(Tree::new()), None, &[], None));
    let (wiki, article) = session.update(cx, |s, cx| {
        let wiki = s.ws.tree.create_at(ROOT, 0, "维基语料");
        let mut articles = Vec::new();
        for i in 0..200 {
            articles.push(s.ws.tree.create_at(wiki, i, &format!("Article {i}")));
        }
        s.ws.tree.create_at(articles[120], 0, "body");
        s.commit_structure(None, None, None, false, false, cx);
        (wiki, articles[120])
    });
    let config = cx.new(|_| ConfigStore::new(AppConfig::default()));
    let (page, cx) =
        cx.add_window_view(|_, cx| NodePage::new(session.clone(), config, ROOT, Default::default(), cx).with_ephemeral("Home"));
    cx.simulate_resize(size(px(800.), px(600.)));
    cx.run_until_parked();

    // Scroll ROOT so A sits near the lower half, then zoom into A.
    cx.simulate_resize(size(px(800.), px(600.)));
    cx.run_until_parked();

    // Scroll ROOT to middle of expanded wiki and enter article directly.
    page.update(cx, |p, cx| {
        p.list.scroll_to(ListOffset { item_ix: p.list_item(article).unwrap() - 10, offset_in_item: px(0.) });
        cx.notify();
    });
    cx.run_until_parked();
    let y_in_root =
        page.read_with(cx, |p, _| p.list.bounds_for_item(p.list_item(article).unwrap()).unwrap().top() - p.list.viewport_bounds().top());
    assert!(y_in_root > px(200.));
    cx.update(|w, cx| page.update(cx, |p, cx| p.open_zoom(article, true, w, cx)));
    cx.run_until_parked();

    // First zoom_out lands on unvisited intermediate parent `wiki`, placing article near upper third.
    cx.update(|w, cx| page.update(cx, |p, cx| p.zoom_out(w, cx)));
    cx.run_until_parked();
    page.read_with(cx, |p, _| {
        assert_eq!(p.zoom, wiki);
        let bounds = p.list.bounds_for_item(p.list_item(article).unwrap()).unwrap();
        let view = p.list.viewport_bounds();
        assert!((bounds.top() - view.top() - view.size.height / 3.).abs() < px(1.));
    });

    // Second zoom_out returns to ROOT and still restores article at its original y_in_root.
    cx.update(|w, cx| page.update(cx, |p, cx| p.zoom_out(w, cx)));
    cx.run_until_parked();
    page.read_with(cx, |p, _| {
        assert_eq!(p.zoom, ROOT);
        let after = p.list.bounds_for_item(p.list_item(article).unwrap()).unwrap().top() - p.list.viewport_bounds().top();
        assert!((after - y_in_root).abs() < px(1.), "article moved from {y_in_root:?} to {after:?}");
    });
}

#[gpui::test]
fn navigation_unvisited_zoom_out_normalizes_collapsed_branch_and_keeps_visible_saved_scroll(cx: &mut TestAppContext) {
    use gpui::{px, size, ListOffset};

    let session = cx.new(|_| DocumentSession::new(Workspace::new(Tree::new()), None, &[], None));
    let (a, b, c) = session.update(cx, |s, cx| {
        let a = s.ws.tree.create_at(ROOT, 0, "A");
        for i in 0..80 {
            s.ws.tree.create_at(a, i, &format!("before {i}"));
        }
        let b = s.ws.tree.create_at(a, 80, "B");
        s.ws.tree.set_collapsed(b, true);
        let c = s.ws.tree.create_at(b, 0, "C");
        for i in 81..115 {
            s.ws.tree.create_at(a, i, &format!("after {i}"));
        }
        s.commit_structure(None, None, None, false, false, cx);
        (a, b, c)
    });
    let config = cx.new(|_| ConfigStore::new(AppConfig::default()));
    let (page, cx) = cx.add_window_view(|_, cx| NodePage::new(session.clone(), config, c, Default::default(), cx));
    cx.simulate_resize(size(px(800.), px(600.)));
    cx.run_until_parked();

    // Direct zoom-out from C to unvisited A (where B is collapsed) normalizes to B at upper third.
    cx.update(|w, cx| page.update(cx, |p, cx| p.open_zoom(a, true, w, cx)));
    cx.run_until_parked();
    page.read_with(cx, |p, _| {
        assert_eq!(p.zoom, a);
        assert_eq!(p.editing_node(), Some(b));
        let bounds = p.list.bounds_for_item(p.list_item(b).unwrap()).unwrap();
        let view = p.list.viewport_bounds();
        assert!((bounds.top() - view.top() - view.size.height / 3.).abs() < px(1.));
    });

    // Save a scroll position in A where B sits near the bottom (still fully visible), jump elsewhere,
    // then jump to C and zoom out to A: A must keep its saved viewport steady without moving B.
    page.update(cx, |p, cx| {
        p.list.scroll_to(ListOffset { item_ix: p.list_item(b).unwrap() - 15, offset_in_item: px(0.) });
        cx.notify();
    });
    cx.run_until_parked();
    let saved_top = page.read_with(cx, |p, _| p.list.logical_scroll_top());
    let b_y_before =
        page.read_with(cx, |p, _| p.list.bounds_for_item(p.list_item(b).unwrap()).unwrap().top() - p.list.viewport_bounds().top());
    assert!(b_y_before > px(320.));
    cx.update(|w, cx| page.update(cx, |p, cx| p.open_zoom(c, true, w, cx)));
    cx.run_until_parked();
    cx.update(|w, cx| page.update(cx, |p, cx| p.open_zoom(a, true, w, cx)));
    cx.run_until_parked();
    page.read_with(cx, |p, _| {
        assert_eq!(p.list.logical_scroll_top(), saved_top);
        let b_y_after = p.list.bounds_for_item(p.list_item(b).unwrap()).unwrap().top() - p.list.viewport_bounds().top();
        assert!((b_y_after - b_y_before).abs() < px(1.));
    });
}

#[gpui::test]
fn navigation_zoom_out_near_top_does_not_trigger_title_settle_drift(cx: &mut TestAppContext) {
    use gpui::{px, size, ListOffset};
    use std::time::Duration;

    let session = cx.new(|_| DocumentSession::new(Workspace::new(Tree::new()), None, &[], None));
    let (wiki, child) = session.update(cx, |s, cx| {
        let wiki = s.ws.tree.create_at(ROOT, 0, "Wiki");
        let mut kids = Vec::new();
        for i in 0..80 {
            kids.push(s.ws.tree.create_at(wiki, i, &format!("row {i}")));
        }
        s.commit_structure(None, None, None, false, false, cx);
        (wiki, kids[4])
    });
    let config = cx.new(|_| ConfigStore::new(AppConfig::default()));
    let (page, cx) =
        cx.add_window_view(|_, cx| NodePage::new(session.clone(), config, wiki, Default::default(), cx).with_ephemeral("Home"));
    cx.simulate_resize(size(px(800.), px(600.)));
    cx.run_until_parked();

    // Scroll to 28px into the header (inside 22..44px where settle_title snaps to 44px on user scroll).
    page.update(cx, |p, cx| {
        p.list.scroll_to(ListOffset { item_ix: 0, offset_in_item: px(28.) });
        cx.notify();
    });
    cx.run_until_parked();
    let before =
        page.read_with(cx, |p, _| p.list.bounds_for_item(p.list_item(child).unwrap()).unwrap().top() - p.list.viewport_bounds().top());
    cx.update(|w, cx| page.update(cx, |p, cx| p.open_zoom(child, true, w, cx)));
    cx.run_until_parked();
    cx.update(|w, cx| page.update(cx, |p, cx| p.zoom_out(w, cx)));
    cx.run_until_parked();

    // Advance past the 180ms settle_title timer and verify the child didn't snap upward.
    cx.background_executor.advance_clock(Duration::from_millis(250));
    cx.run_until_parked();
    page.read_with(cx, |p, _| {
        let after = p.list.bounds_for_item(p.list_item(child).unwrap()).unwrap().top() - p.list.viewport_bounds().top();
        assert!((after - before).abs() < px(1.), "child drifted from {before:?} to {after:?}");
    });
}

#[gpui::test]
fn upward_scroll_across_unmeasured_nonuniform_rows_moves_exact_distance(cx: &mut TestAppContext) {
    use gpui::{point, px, size, ListOffset, ScrollDelta, ScrollEvent};

    let session = cx.new(|_| DocumentSession::new(Workspace::new(Tree::new()), None, &[], None));
    let (wiki, anchor) = session.update(cx, |s, cx| {
        let wiki = s.ws.tree.create_at(ROOT, 0, "Wiki");
        let mut kids = Vec::new();
        for i in 0..320 {
            let text = match i % 4 {
                0 => format!("short {i}"),
                1 => format!("medium {i} {}", "word ".repeat(28)),
                2 => format!("tall {i} {}", "wrapped paragraph ".repeat(55)),
                _ => format!("two line {i} {}", "token ".repeat(14)),
            };
            kids.push(s.ws.tree.create_at(wiki, i, &text));
        }
        s.commit_structure(None, None, None, false, false, cx);
        (wiki, kids[220])
    });
    let config = cx.new(|_| {
        let mut cfg = AppConfig::default();
        cfg.smooth_scroll = false;
        ConfigStore::new(cfg)
    });
    let (page, cx) =
        cx.add_window_view(|_, cx| NodePage::new(session.clone(), config, wiki, Default::default(), cx).with_ephemeral("Home"));
    cx.simulate_resize(size(px(800.), px(600.)));
    cx.run_until_parked();

    // Jump straight to row 220 with a fresh Heights cache so rows 210..219 above it start unmeasured.
    page.update(cx, |p, cx| {
        let ix = p.list_item(anchor).unwrap();
        p.heights = super::heights::Heights::default();
        p.list.reset_with_uniform_height(p.display.len() + super::HEAD + 1, px(40.));
        p.list.scroll_to(ListOffset { item_ix: ix, offset_in_item: px(10.) });
        cx.notify();
    });
    cx.run_until_parked();

    // Consecutive 25px upward scroll events across non-uniform wrapped paragraphs must move 25px each time.
    let mut checked = 0;
    for step in 0..10 {
        let before = page.read_with(cx, |p, _| p.list.bounds_for_item(p.list_item(anchor).unwrap()).map(|b| b.top()));
        cx.simulate_event(ScrollEvent {
            position: point(px(400.), px(300.)),
            delta: ScrollDelta::Pixels(point(px(0.), px(25.))),
            ..Default::default()
        });
        cx.run_until_parked();
        let after = page.read_with(cx, |p, _| p.list.bounds_for_item(p.list_item(anchor).unwrap()).map(|b| b.top()));
        if let (Some(b), Some(a)) = (before, after) {
            let moved = a - b;
            assert!((moved - px(25.)).abs() < px(1.), "step {step}: expected 25px downward shift, got {moved:?}");
            checked += 1;
        }
    }
    assert!(checked >= 5, "expected at least 5 visible upward steps, got {checked}");
}

#[gpui::test]
fn local_structural_edits_update_active_search_incrementally_and_keep_new_rows(cx: &mut TestAppContext) {
    let h = Harness::new(cx);
    let (folder, hit, sibling) = h.session.update(cx, |s, cx| {
        let folder = s.ws.tree.create_at(h.zoomed, 2, "container");
        let hit = s.ws.tree.create_at(folder, 0, "needle alpha");
        let sibling = s.ws.tree.create_at(folder, 1, "unrelated");
        s.commit_structure(None, None, None, false, false, cx);
        (folder, hit, sibling)
    });
    cx.run_until_parked();

    h.page.update(cx, |p, cx| p.set_query("needle".into(), cx));
    cx.run_until_parked();
    h.page.read_with(cx, |p, _| {
        assert_eq!(p.rows.iter().map(|r| (r.id, r.depth)).collect::<Vec<_>>(), [(folder, 0), (hit, 1)]);
        assert!(!p.rows.iter().any(|r| r.id == sibling));
    });

    // Pressing Enter at the end of `hit` creates an empty bullet that stays visible under active search.
    let len = "needle alpha".len();
    h.edit(cx, Target::Text(hit), len..len);
    h.command(cx, "edit.newline");
    let created = h.page.read_with(cx, |p, _| p.editing_node().unwrap());
    assert_ne!(created, hit);
    h.page.read_with(cx, |p, _| {
        assert_eq!(p.rows.iter().map(|r| (r.id, r.depth)).collect::<Vec<_>>(), [(folder, 0), (hit, 1), (created, 1)]);
    });

    // Indenting and outdenting the newly created empty bullet updates its depth without losing it.
    h.command(cx, "edit.indent");
    h.page.read_with(cx, |p, _| {
        assert_eq!(p.rows.iter().map(|r| (r.id, r.depth)).collect::<Vec<_>>(), [(folder, 0), (hit, 1), (created, 2)]);
    });
    h.command(cx, "edit.outdent");
    h.page.read_with(cx, |p, _| {
        assert_eq!(p.rows.iter().map(|r| (r.id, r.depth)).collect::<Vec<_>>(), [(folder, 0), (hit, 1), (created, 1)]);
    });

    // Deleting both `created` and `hit` also prunes the non-matching `folder` ancestor from search results.
    h.command(cx, "outline.delete");
    h.edit(cx, Target::Text(hit), 0..0);
    h.command(cx, "outline.delete");
    h.page.read_with(cx, |p, _| {
        assert!(p.rows.is_empty(), "expected folder to prune once its last match was deleted: {:?}", p.rows);
    });
}

#[gpui::test]
fn inline_completion_caches_entries_across_render_move_and_confirm(cx: &mut TestAppContext) {
    use gpui::{px, size};

    let session = cx.new(|_| DocumentSession::new(Workspace::new(Tree::new()), None, &[], None));
    let (zoomed, draft) = session.update(cx, |s, cx| {
        let zoomed = s.ws.tree.create_at(ROOT, 0, "First");
        s.ws.tree.create_at(zoomed, 0, "Tagged #roadmap #rust @alice");
        s.ws.tree.create_at(zoomed, 1, "More #rust @bob");
        let draft = s.ws.tree.create_at(zoomed, 2, "");
        s.commit_structure(None, None, None, false, false, cx);
        (zoomed, draft)
    });
    let config = cx.new(|_| ConfigStore::new(AppConfig::default()));
    let (page, cx) = cx.add_window_view(|_, cx| NodePage::new(session.clone(), config, zoomed, Default::default(), cx));
    cx.simulate_resize(size(px(800.), px(600.)));
    cx.run_until_parked();

    let type_char = |ch: &str, page: &Entity<NodePage>, cx: &mut gpui::VisualTestContext| {
        page.update_in(cx, |p, _, cx| {
            let caret = p.edit.as_ref().unwrap().caret();
            p.replace_edit_text(caret..caret, ch, false, cx);
            p.check_inline(ch, cx);
            cx.notify();
        });
        cx.run_until_parked();
    };

    // Start editing `draft` and type `#`: `check_inline` computes once, and `render_inline` + `inline_move` + `inline_confirm` reuse it.
    page.update_in(cx, |p, window, cx| p.start_edit(Target::Text(draft), 0, window, cx));
    cx.run_until_parked();

    type_char("#", &page, cx);
    let computes_after_open = page.read_with(cx, |p, app| {
        assert_eq!(
            p.inline_entries(app).iter().map(|e| (&e.label[..], &e.detail[..])).collect::<Vec<_>>(),
            [("#rust", "2"), ("#roadmap", "1")]
        );
        p.inline_cache.borrow().computes
    });
    assert_eq!(computes_after_open, 1);

    page.update_in(cx, |p, _, cx| {
        assert!(p.inline_move(1, cx));
    });
    cx.run_until_parked();
    assert_eq!(page.read_with(cx, |p, _| p.inline_cache.borrow().computes), 1, "inline_move + render_inline must not rescan");

    page.update_in(cx, |p, window, cx| {
        assert!(p.inline_confirm(None, window, cx));
    });
    cx.run_until_parked();
    assert_eq!(page.read_with(cx, |p, _| p.inline_cache.borrow().computes), 1, "inline_confirm must reuse cached entries");
    assert_eq!(session.read_with(cx, |s, _| s.ws.tree.node(draft).text.clone()), "#roadmap ");

    // `[[` suppresses "New Page" when a bullet's plain-text label already matches (case-insensitively).
    type_char("[", &page, cx);
    type_char("[", &page, cx);
    for ch in ["f", "i", "r", "s", "t"] {
        type_char(ch, &page, cx);
    }
    page.read_with(cx, |p, app| {
        let entries = p.inline_entries(app);
        assert!(!entries.iter().any(|e| matches!(e.exec, super::inline::InlineExec::LinkNewPage(_))));
    });

    for ch in ["n", "e", "w"] {
        type_char(ch, &page, cx);
    }
    page.read_with(cx, |p, app| {
        let entries = p.inline_entries(app);
        assert!(entries.iter().any(|e| matches!(&e.exec, super::inline::InlineExec::LinkNewPage(name) if name == "firstnew")));
    });
}

#[gpui::test]
fn edit_map_cache_seeds_on_render_and_invalidates_on_edit_or_kind_change(cx: &mut TestAppContext) {
    use gpui::{px, size};

    let session = cx.new(|_| DocumentSession::new(Workspace::new(Tree::new()), None, &[], None));
    let raw = "see **bold** and [docs](https://example.com) end";
    let (zoomed, row) = session.update(cx, |s, cx| {
        let zoomed = s.ws.tree.create_at(ROOT, 0, "page");
        let row = s.ws.tree.create_at(zoomed, 0, raw);
        s.commit_structure(None, None, None, false, false, cx);
        (zoomed, row)
    });
    let config = cx.new(|_| ConfigStore::new(AppConfig::default()));
    let (page, cx) = cx.add_window_view(|_, cx| NodePage::new(session.clone(), config, zoomed, Default::default(), cx));
    cx.simulate_resize(size(px(800.), px(600.)));
    page.update(cx, |p, cx| p.begin_edit(Target::Text(row), 0, false, cx));
    cx.run_until_parked();

    // Render seeded cached_map; edit_map borrows it directly without reparsing.
    page.read_with(cx, |p, cx| {
        assert!(p.edit.as_ref().and_then(|e| e.cached_map.as_ref()).is_some());
        assert!(matches!(p.edit_map(cx), std::borrow::Cow::Borrowed(_)));
    });

    // Moving into **bold** changes sel and refreshes cached_map on the next render.
    let bold_in = raw.find("bold").unwrap() + 1;
    page.update(cx, |p, cx| p.move_caret(bold_in, false, cx));
    cx.run_until_parked();
    page.read_with(cx, |p, cx| {
        let map = p.edit_map(cx);
        assert!(matches!(map, std::borrow::Cow::Borrowed(_)));
        assert_eq!(map.to_display(raw.len()), "see **bold** and docs end".len());
    });

    // Switching the row to Code invalidates the cached non-code map immediately, even before render.
    session.update(cx, |s, cx| {
        s.ws.tree.set_kind(row, flowie_core::BlockKind::Code);
        s.commit_structure(None, None, None, false, false, cx);
    });
    page.read_with(cx, |p, cx| {
        let map = p.edit_map(cx);
        assert_eq!(map.to_display(raw.len()), raw.len());
    });
}

#[gpui::test]
fn copy_plain_strips_markup_for_selections_whole_bullet_and_blocks(cx: &mut TestAppContext) {
    cx.update(|cx| crate::platform::install_platform(crate::platform::create_host(), cx));
    let h = Harness::new(cx);
    let raw = "see **bold** and {red}[docs](https://example.com){/} end";
    h.session.update(cx, |s, cx| {
        s.ws.tree.set_kind(h.a, flowie_core::BlockKind::Todo);
        s.ws.tree.set_text(h.a, raw);
        s.ws.tree.set_note(h.a, "note *detail*");
        s.ws.tree.create_at(h.a, 0, "hidden child");
        s.ws.tree.create_at(h.a, 1, "shown **child**");
        s.commit_structure(None, None, None, false, false, cx);
    });
    cx.run_until_parked();

    // Empty selection while editing copies the whole stripped bullet text, and command_state is enabled.
    h.edit(cx, Target::Text(h.a), 0..0);
    assert!(h.page.read_with(cx, |p, cx| p.command_state(&CommandId::new("edit.copy_plain"), &json!({}), cx).enabled));
    h.command(cx, "edit.copy_plain");
    assert_eq!(cx.read_from_clipboard().and_then(|c| c.text()), Some("see bold and docs end".to_string()));

    // Partial selection inside `**bold**` strips enclosing markers cleanly.
    let b = raw.find("**bold**").unwrap();
    h.edit(cx, Target::Text(h.a), b + 1..b + 6);
    h.command(cx, "edit.copy_plain");
    assert_eq!(cx.read_from_clipboard().and_then(|c| c.text()), Some("bold".to_string()));

    // Block selection respects search filter (`filter_shown`) and includes stripped notes.
    h.page.update(cx, |p, cx| {
        p.set_query("shown".into(), cx);
    });
    cx.run_until_parked();
    h.page.update(cx, |p, cx| p.set_block_only(Some(BlockSel { anchor: h.a, head: h.a }), cx));
    h.command(cx, "edit.copy_plain");
    assert_eq!(cx.read_from_clipboard().and_then(|c| c.text()), Some("see bold and docs end\nnote detail\n\tshown child\n".to_string()));
}

#[gpui::test]
fn math_editing_unfolds_on_arrow_edges_selection_click_utf16_and_backspace(cx: &mut TestAppContext) {
    use crate::text::editor::EditLayout;
    use gpui::{point, px, size, Bounds, EntityInputHandler};

    let session = cx.new(|_| DocumentSession::new(Workspace::new(Tree::new()), None, &[], None));
    let raw = "前😀$x^2$后";
    // "前" = 0..3 (1 UTF-16), "😀" = 3..7 (2 UTF-16), "$x^2$" = 7..12 (5 UTF-16), "后" = 12..15 (1 UTF-16)
    let (zoomed, row, stay_row, bs_display_row, bs_esc_row) = session.update(cx, |s, cx| {
        let zoomed = s.ws.tree.create_at(ROOT, 0, "page");
        let row = s.ws.tree.create_at(zoomed, 0, raw);
        let stay_row = s.ws.tree.create_at(zoomed, 1, "x $$ y $$$$ z $$   $$ w $\\frac{1$ end");
        let bs_display_row = s.ws.tree.create_at(zoomed, 2, "a$$b$$c");
        let bs_esc_row = s.ws.tree.create_at(zoomed, 3, "a\\$b");
        s.commit_structure(None, None, None, false, false, cx);
        (zoomed, row, stay_row, bs_display_row, bs_esc_row)
    });
    let config = cx.new(|_| ConfigStore::new(AppConfig::default()));
    let (page, cx) = cx.add_window_view(|_, cx| NodePage::new(session.clone(), config, zoomed, Default::default(), cx));
    cx.simulate_resize(size(px(800.), px(600.)));

    let run_cmd = |page: &Entity<NodePage>, cx: &mut gpui::VisualTestContext, id: &str| {
        cx.update(|window, cx| {
            page.update(cx, |p, cx| p.handle_command(&CommandId::new(id), &json!({}), window, cx)).unwrap();
        });
        cx.run_until_parked();
    };

    // 1. Caret at 0: `$x^2$` is folded and rendered via `EditLayout::Segmented`.
    page.update(cx, |p, cx| p.begin_edit(Target::Text(row), 0, false, cx));
    cx.run_until_parked();
    page.read_with(cx, |p, _| {
        assert!(matches!(p.edit.as_ref().unwrap().layout, Some(EditLayout::Segmented(_))));
    });

    // 2. Clicking left half vs right half of folded `$x^2$` snaps to `raw_range.start` (7) vs `raw_range.end` (12).
    page.read_with(cx, |p, cx| {
        let layout = p.edit.as_ref().unwrap().layout.as_ref().unwrap();
        let map = p.edit_map(cx);
        let (left_pt, lh) = layout.position_for_raw(7, &map).unwrap();
        let (right_pt, _) = layout.position_for_raw(12, &map).unwrap();
        assert!(right_pt.x > left_pt.x + px(2.));
        let mid_y = left_pt.y + lh * 0.5;
        assert_eq!(p.index_for_point(point(left_pt.x + px(0.5), mid_y), cx), Some(7));
        assert_eq!(p.index_for_point(point(right_pt.x - px(0.5), mid_y), cx), Some(12));
    });

    // 3. UTF-16 `EntityInputHandler` queries work accurately while `$x^2$` is folded next to emoji.
    cx.update(|window, cx| {
        page.update(cx, |p, cx| {
            let sel16 = p.selected_text_range(false, window, cx).unwrap();
            assert_eq!(sel16.range, 0..0);
            let mut actual = None;
            assert_eq!(p.text_for_range(0..9, &mut actual, window, cx).as_deref(), Some("前😀$x^2$后"));
            assert_eq!(actual, Some(0..9));
            let b_emoji = p.bounds_for_range(1..3, Bounds::default(), window, cx).unwrap();
            let b_tail = p.bounds_for_range(8..9, Bounds::default(), window, cx).unwrap();
            assert!(b_tail.origin.x > b_emoji.origin.x);
            let end_utf16 = p.character_index_for_point(point(b_tail.right() + px(20.), b_tail.center().y), window, cx);
            assert_eq!(end_utf16, Some(9));
            // Replace trailing "后" (UTF-16 8..9) via IME `replace_text_in_range` and restore it.
            p.replace_text_in_range(Some(8..9), "末", window, cx);
            assert_eq!(p.edit_text(cx), "前😀$x^2$末");
            p.replace_text_in_range(Some(8..9), "后", window, cx);
            p.move_caret(0, false, cx);
        });
    });
    cx.run_until_parked();

    // 4. Right arrow steps onto 3 ("😀"), then 7 (left edge of `$x^2$`) which unfolds into `Plain`.
    run_cmd(&page, cx, "edit.right");
    assert_eq!(page.read_with(cx, |p, _| p.edit.as_ref().unwrap().sel.clone()), 3..3);
    assert!(page.read_with(cx, |p, _| matches!(p.edit.as_ref().unwrap().layout, Some(EditLayout::Segmented(_)))));

    run_cmd(&page, cx, "edit.right");
    assert_eq!(page.read_with(cx, |p, _| p.edit.as_ref().unwrap().sel.clone()), 7..7);
    assert!(page.read_with(cx, |p, _| matches!(p.edit.as_ref().unwrap().layout, Some(EditLayout::Plain { .. }))));

    // Step across `$x^2$` (`7 -> 8 -> 9 -> 10 -> 11 -> 12`): stays unfolded on right outer edge (12), refolds at 15.
    for expected in 8..=12 {
        run_cmd(&page, cx, "edit.right");
        assert_eq!(page.read_with(cx, |p, _| p.edit.as_ref().unwrap().sel.clone()), expected..expected);
        assert!(page.read_with(cx, |p, _| matches!(p.edit.as_ref().unwrap().layout, Some(EditLayout::Plain { .. }))));
    }
    run_cmd(&page, cx, "edit.right");
    assert_eq!(page.read_with(cx, |p, _| p.edit.as_ref().unwrap().sel.clone()), 15..15);
    assert!(page.read_with(cx, |p, _| matches!(p.edit.as_ref().unwrap().layout, Some(EditLayout::Segmented(_)))));

    // Left arrow from 15 steps onto 12 (right outer edge) and immediately unfolds `$x^2$` again.
    run_cmd(&page, cx, "edit.left");
    assert_eq!(page.read_with(cx, |p, _| p.edit.as_ref().unwrap().sel.clone()), 12..12);
    assert!(page.read_with(cx, |p, _| matches!(p.edit.as_ref().unwrap().layout, Some(EditLayout::Plain { .. }))));

    // 5. Shift-selection and Select All unfold touched math; collapsing away refolds it.
    page.update(cx, |p, cx| p.move_caret(3, false, cx));
    cx.run_until_parked();
    assert!(page.read_with(cx, |p, _| matches!(p.edit.as_ref().unwrap().layout, Some(EditLayout::Segmented(_)))));
    run_cmd(&page, cx, "edit.select_right");
    assert_eq!(page.read_with(cx, |p, _| p.edit.as_ref().unwrap().sel.clone()), 3..7);
    assert!(page.read_with(cx, |p, _| matches!(p.edit.as_ref().unwrap().layout, Some(EditLayout::Plain { .. }))));

    page.update(cx, |p, cx| p.move_caret(0, false, cx));
    cx.run_until_parked();
    run_cmd(&page, cx, "edit.select_all");
    assert_eq!(page.read_with(cx, |p, _| p.edit.as_ref().unwrap().sel.clone()), 0..15);
    assert!(page.read_with(cx, |p, _| matches!(p.edit.as_ref().unwrap().layout, Some(EditLayout::Plain { .. }))));

    // 6. Empty `$$`, `$$$$`, whitespace `$$   $$`, escaped `\$`, and LaTeX nested beyond the hard limit
    // stay expanded (`Plain`). Merely malformed LaTeX like `$\frac{1$` folds and renders with red fragments.
    let too_deep = format!("x ${}y{}$ z", "{".repeat(40), "}".repeat(40));
    for stay_text in ["x $$ y", "x $$$$ y", "x $$   $$ y", "x \\$y$ z", too_deep.as_str()] {
        session.update(cx, |s, cx| {
            s.ws.tree.set_text(stay_row, stay_text);
            s.commit_structure(None, None, None, false, false, cx);
        });
        page.update(cx, |p, cx| p.begin_edit(Target::Text(stay_row), 0, false, cx));
        cx.run_until_parked();
        assert!(
            page.read_with(cx, |p, _| matches!(p.edit.as_ref().unwrap().layout, Some(EditLayout::Plain { .. }))),
            "{stay_text:?} should stay expanded as Plain"
        );
    }

    // 7. Backspace at `$`, `$$`, and `\$` boundaries removes the visible syntax byte cleanly.
    page.update(cx, |p, cx| p.begin_edit(Target::Text(row), 12, false, cx));
    cx.run_until_parked();
    run_cmd(&page, cx, "edit.backspace");
    assert_eq!(session.read_with(cx, |s, _| s.ws.tree.node(row).text.clone()), "前😀$x^2后");

    page.update(cx, |p, cx| p.begin_edit(Target::Text(bs_display_row), 6, false, cx));
    cx.run_until_parked();
    run_cmd(&page, cx, "edit.backspace");
    assert_eq!(session.read_with(cx, |s, _| s.ws.tree.node(bs_display_row).text.clone()), "a$$b$c");

    page.update(cx, |p, cx| p.begin_edit(Target::Text(bs_esc_row), 3, false, cx));
    cx.run_until_parked();
    run_cmd(&page, cx, "edit.backspace");
    assert_eq!(session.read_with(cx, |s, _| s.ws.tree.node(bs_esc_row).text.clone()), "a\\b");
}

#[gpui::test]
fn segmented_multiline_and_display_math_vertical_navigation_and_heights(cx: &mut TestAppContext) {
    use crate::text::editor::EditLayout;
    use gpui::{px, size};

    let session = cx.new(|_| DocumentSession::new(Workspace::new(Tree::new()), None, &[], None));
    let raw = "alpha $\\frac{a}{b}$ beta\n$$\\int_0^1 x\\,dx$$\ngamma $\\sqrt{y}$ delta";
    let (zoomed, plain_row, math_row) = session.update(cx, |s, cx| {
        let zoomed = s.ws.tree.create_at(ROOT, 0, "page");
        let plain_row = s.ws.tree.create_at(zoomed, 0, "single line");
        let math_row = s.ws.tree.create_at(zoomed, 1, raw);
        s.commit_structure(None, None, None, false, false, cx);
        (zoomed, plain_row, math_row)
    });
    let config = cx.new(|_| ConfigStore::new(AppConfig::default()));
    let (page, cx) = cx.add_window_view(|_, cx| NodePage::new(session.clone(), config, zoomed, Default::default(), cx));
    cx.simulate_resize(size(px(800.), px(600.)));
    cx.run_until_parked();

    // Height prediction accounts for `$$…$$` display math blocks.
    let (plain_h, math_h) = cx.update(|window, cx| {
        page.update(cx, |p, cx| {
            let spacing = p.config.read(cx).config().line_spacing;
            let h0 = p.predict_row_height(plain_row, 1, None, spacing, window, cx);
            let h1 = p.predict_row_height(math_row, 1, None, spacing, window, cx);
            (h0, h1)
        })
    });
    assert!(math_h > plain_h * 2.2, "display math + 2 text lines ({math_h}) must exceed 2 plain lines ({plain_h})");

    let run_cmd = |page: &Entity<NodePage>, cx: &mut gpui::VisualTestContext, id: &str| {
        cx.update(|window, cx| {
            page.update(cx, |p, cx| p.handle_command(&CommandId::new(id), &json!({}), window, cx)).unwrap();
        });
        cx.run_until_parked();
    };

    // Start on line 1 ("alpha $\frac{a}{b}$ beta", indices 0..24).
    page.update(cx, |p, cx| p.begin_edit(Target::Text(math_row), 0, false, cx));
    cx.run_until_parked();
    assert!(page.read_with(cx, |p, _| matches!(p.edit.as_ref().unwrap().layout, Some(EditLayout::Segmented(_)))));

    // `edit.end` and `edit.home` span the full `VisualLine` containing folded inline math.
    run_cmd(&page, cx, "edit.end");
    assert_eq!(page.read_with(cx, |p, _| p.edit.as_ref().unwrap().sel.clone()), 24..24);
    run_cmd(&page, cx, "edit.home");
    assert_eq!(page.read_with(cx, |p, _| p.edit.as_ref().unwrap().sel.clone()), 0..0);

    // Word motion skips across folded inline math `$\frac{a}{b}$` (6..19) as a single unit.
    run_cmd(&page, cx, "edit.word_right");
    assert_eq!(page.read_with(cx, |p, _| p.edit.as_ref().unwrap().caret()), 5);
    run_cmd(&page, cx, "edit.word_right");
    assert_eq!(page.read_with(cx, |p, _| p.edit.as_ref().unwrap().caret()), 19);
    page.update(cx, |p, cx| p.move_caret(0, false, cx));
    cx.run_until_parked();

    // `edit.down` moves from line 1 onto line 2 (`$$\int_0^1 x\,dx$$`, indices 25..43), unfolding it while inline math stays folded.
    run_cmd(&page, cx, "edit.down");
    let on_display_math = page.read_with(cx, |p, _| p.edit.as_ref().unwrap().caret());
    assert!((25..=43).contains(&on_display_math), "expected caret on display math line, got {on_display_math}");
    assert!(page.read_with(cx, |p, _| matches!(p.edit.as_ref().unwrap().layout, Some(EditLayout::Segmented(_)))));

    // `edit.down` again moves onto line 3 ("gamma $\sqrt{y}$ delta", indices 44..66).
    run_cmd(&page, cx, "edit.down");
    let on_line3 = page.read_with(cx, |p, _| p.edit.as_ref().unwrap().caret());
    assert!(on_line3 >= 44, "expected caret on line 3, got {on_line3}");

    // `edit.up` twice returns back to line 1.
    run_cmd(&page, cx, "edit.up");
    run_cmd(&page, cx, "edit.up");
    let back_on_line1 = page.read_with(cx, |p, _| p.edit.as_ref().unwrap().caret());
    assert!(back_on_line1 <= 24, "expected caret back on line 1, got {back_on_line1}");
}

#[gpui::test]
fn internal_link_zooms_parents_and_top_level_but_locates_nested_leaves(cx: &mut TestAppContext) {
    use std::cell::RefCell;
    use std::rc::Rc;

    use crate::pages::{PageEvent, PageRoute};

    let session = cx.new(|_| DocumentSession::new(Workspace::new(Tree::new()), None, &[], None));
    let (top_leaf, folder, nested_parent, nested_leaf) = session.update(cx, |s, cx| {
        let top_leaf = s.ws.tree.create_at(ROOT, 0, "Top level leaf");
        let folder = s.ws.tree.create_at(ROOT, 1, "Folder");
        let nested_parent = s.ws.tree.create_at(folder, 0, "Nested parent");
        let _grandchild = s.ws.tree.create_at(nested_parent, 0, "Grandchild");
        let nested_leaf = s.ws.tree.create_at(folder, 1, "Nested leaf");
        s.commit_structure(None, None, None, false, false, cx);
        (top_leaf, folder, nested_parent, nested_leaf)
    });

    session.read_with(cx, |s, _| {
        assert!(super::navigation::should_zoom_internal_link(&s.ws.tree, top_leaf));
        assert!(super::navigation::should_zoom_internal_link(&s.ws.tree, nested_parent));
        assert!(!super::navigation::should_zoom_internal_link(&s.ws.tree, nested_leaf));
    });

    let config = cx.new(|_| ConfigStore::new(AppConfig::default()));
    let page = cx.new(|cx| NodePage::new(session.clone(), config, top_leaf, Default::default(), cx));
    let events: Rc<RefCell<Vec<PageEvent>>> = Rc::new(RefCell::new(Vec::new()));
    let events_sink = events.clone();
    let _sub = cx.update(|cx| {
        cx.subscribe(&page, move |_, ev: &PageEvent, _| {
            events_sink.borrow_mut().push(ev.clone());
        })
    });
    let window = cx.add_window(|_, _| Root);
    cx.run_until_parked();

    window
        .update(cx, |_, window, cx| {
            page.update(cx, |p, cx| {
                p.open_internal_link(nested_parent, window, cx);
                p.open_internal_link(nested_leaf, window, cx);
            });
        })
        .unwrap();
    cx.run_until_parked();

    let evs = events.borrow();
    assert!(matches!(evs.first(), Some(PageEvent::Navigate(PageRoute::Node(id))) if *id == nested_parent));
    assert!(matches!(
        evs.get(1),
        Some(PageEvent::FocusRestoreAndOpen { parent, focus_node }) if *parent == folder && *focus_node == nested_leaf
    ));
}

#[gpui::test]
fn open_and_locate_expands_collapsed_ancestors_and_flashes_target(cx: &mut TestAppContext) {
    use crate::ui::anim::Channel;

    let session = cx.new(|_| DocumentSession::new(Workspace::new(Tree::new()), None, &[], None));
    let (other, folder, mid, leaf) = session.update(cx, |s, cx| {
        let other = s.ws.tree.create_at(ROOT, 0, "Other page");
        let folder = s.ws.tree.create_at(ROOT, 1, "Folder");
        let mid = s.ws.tree.create_at(folder, 0, "Collapsed middle");
        let leaf = s.ws.tree.create_at(mid, 0, "Target leaf");
        s.ws.tree.set_collapsed(mid, true);
        s.commit_structure(None, None, None, false, false, cx);
        (other, folder, mid, leaf)
    });
    let config = cx.new(|_| ConfigStore::new(AppConfig::default()));
    let page = cx.new(|cx| NodePage::new(session.clone(), config, other, Default::default(), cx));
    let window = cx.add_window(|_, _| Root);
    cx.run_until_parked();

    window
        .update(cx, |_, window, cx| {
            page.update(cx, |p, cx| p.open_and_locate(folder, leaf, window, cx));
        })
        .unwrap();
    cx.run_until_parked();

    page.read_with(cx, |p, cx| {
        assert_eq!(p.zoom, folder);
        assert!(!session.read(cx).ws.tree.node(mid).collapsed, "collapsed ancestor must be expanded");
        assert!(p.display_index(leaf).is_some(), "located leaf must be visible in display rows");
        assert_eq!(p.editing_node(), Some(leaf));
        assert!(p.anims.t(leaf, Channel::Flash).is_some(), "located leaf must pulse with Channel::Flash");
    });
}

#[gpui::test]
fn search_inline_expansion_does_not_mutate_collapsed_and_clears_on_query_clear_or_zoom(cx: &mut TestAppContext) {
    use flowie_core::SearchRole;

    let session = cx.new(|_| DocumentSession::new(Workspace::new(Tree::new()), None, &[], None));
    let (proj, hit, child_a, child_b) = session.update(cx, |s, cx| {
        let proj = s.ws.tree.create_at(ROOT, 0, "Project");
        let hit = s.ws.tree.create_at(proj, 0, "target item");
        let child_a = s.ws.tree.create_at(hit, 0, "sub detail a");
        let child_b = s.ws.tree.create_at(hit, 1, "sub detail b");
        s.ws.tree.set_collapsed(hit, true);
        s.commit_structure(None, None, None, false, false, cx);
        (proj, hit, child_a, child_b)
    });
    let config = cx.new(|_| ConfigStore::new(AppConfig::default()));
    let page = cx.new(|cx| NodePage::new(session.clone(), config, ROOT, Default::default(), cx));
    let window = cx.add_window(|_, _| Root);
    cx.run_until_parked();

    page.update(cx, |p, cx| p.set_query("target".into(), cx));
    page.read_with(cx, |p, _| {
        assert_eq!(p.rows.iter().map(|r| (r.id, r.role)).collect::<Vec<_>>(), vec![(proj, SearchRole::Ancestor), (hit, SearchRole::Match)]);
    });

    // Expanding in search reveals children inline without touching persistent collapsed state.
    page.update(cx, |p, cx| p.toggle_fold(hit, cx));
    assert!(session.read_with(cx, |s, _| s.ws.tree.node(hit).collapsed));
    page.read_with(cx, |p, _| {
        assert_eq!(
            p.rows.iter().map(|r| (r.id, r.role)).collect::<Vec<_>>(),
            vec![
                (proj, SearchRole::Ancestor),
                (hit, SearchRole::Match),
                (child_a, SearchRole::ExpandedDescendant),
                (child_b, SearchRole::ExpandedDescendant),
            ]
        );
    });

    // Collapsing in search hides them again without touching collapsed state.
    page.update(cx, |p, cx| p.toggle_fold(hit, cx));
    assert!(session.read_with(cx, |s, _| s.ws.tree.node(hit).collapsed));
    page.read_with(cx, |p, _| {
        assert_eq!(p.rows.iter().map(|r| r.id).collect::<Vec<_>>(), vec![proj, hit]);
    });

    // Clearing query clears search_expanded and restores normal outline collapsed view.
    page.update(cx, |p, cx| p.toggle_fold(hit, cx));
    assert!(!page.read_with(cx, |p, _| p.search_expanded.is_empty()));
    page.update(cx, |p, cx| p.set_query(String::new(), cx));
    page.read_with(cx, |p, _| {
        assert!(p.search_expanded.is_empty());
        assert_eq!(p.rows.iter().map(|r| r.id).collect::<Vec<_>>(), vec![proj, hit]);
    });

    // Changing zoom clears search_expanded.
    page.update(cx, |p, cx| {
        p.set_query("target".into(), cx);
        p.toggle_fold(hit, cx);
    });
    assert!(!page.read_with(cx, |p, _| p.search_expanded.is_empty()));
    window.update(cx, |_, window, cx| page.update(cx, |p, cx| p.open_zoom(proj, false, window, cx))).unwrap();
    page.read_with(cx, |p, _| {
        assert!(p.search_expanded.is_empty());
        assert_eq!(p.rows.iter().map(|r| r.id).collect::<Vec<_>>(), vec![hit]);
    });
}

#[gpui::test]
fn the_footer_lists_backlinks_a_page_at_a_time_and_reads_them_once_per_revision(cx: &mut TestAppContext) {
    use super::footer::FOOTER_PAGE;

    let session = cx.new(|_| DocumentSession::new(Workspace::new(Tree::new()), None, &[], None));
    let (target, other, linkers) = session.update(cx, |s, cx| {
        let target = s.ws.tree.create_at(ROOT, 0, "Target");
        let other = s.ws.tree.create_at(ROOT, 1, "Other");
        let linkers: Vec<_> = (0..120).map(|i| s.ws.tree.create_at(other, i, &format!("link {i} to [Target](flowie:{target})"))).collect();
        s.commit_structure(None, None, None, false, false, cx);
        (target, other, linkers)
    });
    let config = cx.new(|_| ConfigStore::new(AppConfig::default()));
    let page = cx.new(|cx| NodePage::new(session.clone(), config, target, Default::default(), cx));
    let window = cx.add_window(|_, _| Root);
    cx.run_until_parked();

    let first = page.update(cx, |p, cx| {
        let (links, mirrors, refs) = p.footer_listed(cx);
        assert_eq!((links, mirrors), (FOOTER_PAGE, 0));
        assert_eq!(refs.links, linkers, "in outline order");
        assert!(std::rc::Rc::ptr_eq(&refs, &p.footer_listed(cx).2), "read once while the outline stays the same");
        refs
    });

    // An edit elsewhere reads them again; Show more lists the next page and remeasures.
    session.update(cx, |s, cx| {
        s.ws.tree.set_text(other, "Other, edited");
        s.commit_structure(None, None, None, false, false, cx);
    });
    page.update(cx, |p, cx| {
        assert!(!std::rc::Rc::ptr_eq(&first, &p.footer_listed(cx).2));
        p.heights.edges.1 = Some(300.);
        p.show_more_footer_refs(cx);
        assert!(p.heights.edges.1.is_none(), "the footer's height is measured again");
        assert_eq!(p.footer_listed(cx).0, 2 * FOOTER_PAGE);
        p.show_more_footer_refs(cx);
        assert_eq!(p.footer_listed(cx).0, linkers.len());
    });

    // Another page starts from the first page again.
    window.update(cx, |_, window, cx| page.update(cx, |p, cx| p.open_zoom(other, false, window, cx))).unwrap();
    window.update(cx, |_, window, cx| page.update(cx, |p, cx| p.open_zoom(target, false, window, cx))).unwrap();
    page.update(cx, |p, cx| assert_eq!(p.footer_listed(cx).0, FOOTER_PAGE));
}

#[gpui::test]
fn backlink_inline_expansion_is_local_clears_on_zoom_and_invalidates_footer(cx: &mut TestAppContext) {
    let session = cx.new(|_| DocumentSession::new(Workspace::new(Tree::new()), None, &[], None));
    let (target, linker, child, other) = session.update(cx, |s, cx| {
        let target = s.ws.tree.create_at(ROOT, 0, "Target");
        let linker = s.ws.tree.create_at(ROOT, 1, &format!("Links to [Target](flowie:{target})"));
        let child = s.ws.tree.create_at(linker, 0, "Child detail");
        s.ws.tree.set_collapsed(linker, true);
        let other = s.ws.tree.create_at(ROOT, 2, "Other");
        s.commit_structure(None, None, None, false, false, cx);
        (target, linker, child, other)
    });
    let config = cx.new(|_| ConfigStore::new(AppConfig::default()));
    let page = cx.new(|cx| NodePage::new(session.clone(), config, target, Default::default(), cx));
    let window = cx.add_window(|_, _| Root);
    cx.run_until_parked();

    page.update(cx, |p, cx| {
        p.heights.edges.1 = Some(300.);
        p.toggle_backlink_expanded(linker, cx);
        assert!(p.expanded_backlinks.contains(&linker));
        assert!(p.heights.edges.1.is_none(), "footer cached height must be invalidated on toggle");
        assert!(session.read(cx).ws.tree.node(linker).collapsed, "tree collapsed flag must not be mutated");
    });

    // Zooming to another page clears expanded backlinks.
    window
        .update(cx, |_, window, cx| {
            page.update(cx, |p, cx| p.open_zoom(other, false, window, cx));
        })
        .unwrap();
    cx.run_until_parked();
    page.read_with(cx, |p, _| assert!(p.expanded_backlinks.is_empty()));

    // Expanding again and deleting the child externally prunes expanded_backlinks in reconcile_with_tree.
    page.update(cx, |p, cx| p.toggle_backlink_expanded(linker, cx));
    assert!(page.read_with(cx, |p, _| p.expanded_backlinks.contains(&linker)));
    session.update(cx, |s, cx| {
        s.ws.tree.trash(child);
        s.commit_structure(None, None, None, false, false, cx);
    });
    cx.run_until_parked();
    page.read_with(cx, |p, _| assert!(!p.expanded_backlinks.contains(&linker)));
}

#[gpui::test]
fn typewriter_mode_centers_active_line_and_allows_free_wheel_scroll(cx: &mut TestAppContext) {
    use gpui::{point, px, size, Bounds, ScrollDelta, ScrollEvent};

    assert_eq!(super::footer::footer_min_height(800., false, false), 240.);
    assert!((super::footer::footer_min_height(800., false, true) - 440.).abs() < 0.1);
    let view = Bounds::new(point(px(40.), px(40.)), size(px(800.), px(600.)));
    let delta = super::navigation::typewriter_scroll_delta(px(450.), view).unwrap();
    // 40 + 600 * 0.45 = 310 -> 450 - 310 = +140
    assert!((delta - px(140.)).abs() < px(0.5));

    let session = cx.new(|_| DocumentSession::new(Workspace::new(Tree::new()), None, &[], None));
    let (wiki, target_row) = session.update(cx, |s, cx| {
        let wiki = s.ws.tree.create_at(ROOT, 0, "Long doc");
        let mut target = ROOT;
        for i in 0..80 {
            let id = s.ws.tree.create_at(wiki, i, &format!("Bullet line number {i}"));
            if i == 70 {
                target = id;
            }
        }
        s.commit_structure(None, None, None, false, false, cx);
        (wiki, target)
    });
    let config = cx.new(|_| {
        let mut cfg = AppConfig::default();
        cfg.smooth_scroll = false;
        cfg.typewriter_mode = true;
        ConfigStore::new(cfg)
    });
    let (page, cx) =
        cx.add_window_view(|_, cx| NodePage::new(session.clone(), config.clone(), wiki, Default::default(), cx).with_ephemeral("Home"));
    cx.simulate_resize(size(px(800.), px(600.)));
    cx.run_until_parked();

    // Begin editing row 70 (near the bottom) and type a character -> should center around 45% of viewport.
    page.update(cx, |p, cx| {
        p.begin_edit(Target::Text(target_row), 0, true, cx);
        p.replace_edit_text(0..0, "X", false, cx);
    });
    cx.run_until_parked();

    let centered_top = page.read_with(cx, |p, cx| {
        let view = p.list.viewport_bounds();
        let ix = p.list_item(target_row).unwrap();
        let b = p.list.bounds_for_item(ix).expect("edited row must be visible");
        let center_y = b.top() + b.size.height * 0.5 - view.top();
        let target_y = view.size.height * 0.45;
        assert!((center_y - target_y).abs() < px(8.), "expected caret row at 45% ({target_y:?}), got {center_y:?}");
        p.scroll_px(cx)
    });

    // Free wheel scroll must NOT snap back to the caret.
    cx.simulate_event(ScrollEvent {
        position: point(px(400.), px(300.)),
        delta: ScrollDelta::Pixels(point(px(0.), px(120.))),
        ..Default::default()
    });
    cx.run_until_parked();
    let after_wheel = page.read_with(cx, |p, cx| p.scroll_px(cx));
    assert!(
        (after_wheel - centered_top).abs() > 40.,
        "free wheel scroll should move away from centered position ({centered_top} -> {after_wheel})"
    );

    // Smooth scroll + typewriter mode (including segmented math bullets) must schedule wheel motion via notify without panicking outside paint.
    config.update(cx, |store, cx| store.update(cx, |c| c.smooth_scroll = true));
    let math_row = session.update(cx, |s, cx| {
        let id = s.ws.tree.create_at(wiki, 0, "Formula $x^2$ row");
        s.commit_structure(None, None, None, false, false, cx);
        id
    });
    page.update(cx, |p, cx| {
        p.begin_edit(Target::Text(math_row), 0, true, cx);
        p.replace_edit_text(0..0, "Y", false, cx);
    });
    cx.run_until_parked();
    page.read_with(cx, |p, _| assert!(p.wheel.running(), "smooth_scroll typewriter should arm wheel animation cleanly"));

    // Toggling typewriter_mode invalidates the cached footer height.
    page.update(cx, |p, _| p.heights.edges.1 = Some(500.));
    config.update(cx, |store, cx| store.update(cx, |c| c.typewriter_mode = false));
    cx.run_until_parked();
    page.read_with(cx, |p, _| assert!(p.heights.edges.1.is_none_or(|h| (h - 500.).abs() > 1.)));
}

#[gpui::test]
fn reading_mode_locks_edits_while_keeping_folding_todos_links_and_search_working(cx: &mut TestAppContext) {
    use flowie_core::BlockKind;
    use gpui::EntityInputHandler as _;

    let h = Harness::new(cx);
    let child_of_a = h.session.update(cx, |s, cx| {
        let c = s.ws.tree.create_at(h.a, 0, "Nested child");
        s.ws.tree.set_kind(h.b, BlockKind::Todo);
        s.commit_structure(None, None, None, false, false, cx);
        c
    });
    cx.run_until_parked();

    // Start editing h.a, then toggle Reading Mode on via command.
    h.edit(cx, Target::Text(h.a), 0..2);
    assert!(h.page.read_with(cx, |p, _| p.edit.is_some()));

    h.command(cx, "outline.reading_mode");
    cx.run_until_parked();

    h.page.read_with(cx, |p, cx| {
        assert!(p.reading_mode);
        assert!(p.edit.is_none(), "reading mode must clear active edit");
        assert!(p.block.is_none(), "reading mode must clear block selection");
        assert!(p.inline.is_none(), "reading mode must clear inline popup");

        let rm_state = p.command_state(&CommandId::new("outline.reading_mode"), &json!({}), cx);
        assert!(rm_state.enabled && rm_state.checked);

        // Mutating commands must be disabled.
        for cmd in [
            "edit.newline",
            "edit.indent",
            "edit.outdent",
            "edit.backspace",
            "edit.delete",
            "edit.undo",
            "edit.redo",
            "format.wrap",
            "format.color",
            "format.block_kind",
            "outline.complete",
            "outline.move_up",
            "outline.delete",
            "outline.duplicate",
            "outline.move_to",
            "outline.mirror",
        ] {
            let st = p.command_state(&CommandId::new(cmd), &json!({}), cx);
            assert!(!st.enabled, "{cmd} must be disabled in reading mode");
        }

        // Folding commands stay enabled.
        for cmd in ["outline.collapse", "outline.expand", "outline.expand_all", "outline.expand_level"] {
            let st = p.command_state(&CommandId::new(cmd), &json!({}), cx);
            assert!(st.enabled, "{cmd} must stay enabled in reading mode");
        }
    });

    // Attempting to edit, append, replace text via EntityInputHandler, or run mutating commands must not change the tree.
    let rev_before = h.session.read_with(cx, |s, _| s.ws.tree.revision());
    h.window
        .update(cx, |_, window, cx| {
            h.page.update(cx, |p, cx| {
                p.begin_edit(Target::Text(h.a), 0, true, cx);
                p.append_child_and_edit(window, cx);
                p.replace_text_in_range(None, "blocked", window, cx);
                p.perform_drop(h.b, cx);
            });
        })
        .unwrap();
    h.command(cx, "edit.newline");
    h.command(cx, "outline.delete");
    cx.run_until_parked();

    assert_eq!(h.session.read_with(cx, |s, _| s.ws.tree.revision()), rev_before, "tree must remain unchanged");
    assert!(h.page.read_with(cx, |p, _| p.edit.is_none()));

    // Kept-enabled actions still work: folding chevron, todo checkbox completion, search, and locating.
    h.page.update(cx, |p, cx| {
        p.toggle_fold(h.a, cx);
        p.toggle_checkbox(h.b, cx);
    });
    cx.run_until_parked();
    h.session.read_with(cx, |s, _| {
        assert!(s.ws.tree.node(h.a).collapsed, "folding chevron must work in reading mode");
        assert!(s.ws.tree.node(h.b).completed, "todo checkbox must still toggle in reading mode");
    });

    // Locating a nested node expands collapsed ancestor and pulses without entering edit mode.
    h.window
        .update(cx, |_, window, cx| {
            h.page.update(cx, |p, cx| p.open_and_locate(h.zoomed, child_of_a, window, cx));
        })
        .unwrap();
    cx.run_until_parked();
    h.page.read_with(cx, |p, cx| {
        assert!(!h.session.read(cx).ws.tree.node(h.a).collapsed);
        assert!(p.edit.is_none(), "locating in reading mode must not start editing");
        assert!(p.anims.t(child_of_a, crate::ui::anim::Channel::Flash).is_some());
    });

    // Exiting reading mode restores editing.
    h.command(cx, "outline.reading_mode");
    cx.run_until_parked();
    h.page.update(cx, |p, cx| {
        assert!(!p.reading_mode);
        p.begin_edit(Target::Text(h.a), 0, false, cx);
        assert_eq!(p.editing_node(), Some(h.a));
    });
}

#[gpui::test]
fn a_new_search_leaves_out_the_bullet_the_caret_was_in_unless_it_matches(cx: &mut TestAppContext) {
    let session = cx.new(|_| DocumentSession::new(Workspace::new(Tree::new()), None, &[], None));
    let (plain, hit) = session.update(cx, |s, cx| {
        let plain = s.ws.tree.create_at(ROOT, 0, "plain words");
        let hit = s.ws.tree.create_at(ROOT, 1, "a needle here");
        s.commit_structure(None, None, None, false, false, cx);
        (plain, hit)
    });
    let config = cx.new(|_| ConfigStore::new(AppConfig::default()));
    let page = cx.new(|cx| NodePage::new(session.clone(), config, ROOT, Default::default(), cx));
    cx.run_until_parked();
    let rows = |cx: &mut TestAppContext| page.read_with(cx, |p, _| p.rows.iter().map(|r| r.id).collect::<Vec<_>>());

    // The caret sits in a bullet that doesn't match: the search leaves it out, and the edit ends.
    page.update(cx, |p, cx| {
        p.set_edit_only(Some(Edit::new(Target::Text(plain), 0)), cx);
        p.set_query("needle".into(), cx);
    });
    cx.run_until_parked();
    assert_eq!(rows(cx), [hit]);
    assert_eq!(page.read_with(cx, |p, _| p.editing_node()), None);

    // The caret sits in one that matches: it stays, and stays while edits make it stop matching.
    page.update(cx, |p, cx| {
        p.set_query(String::new(), cx);
        p.set_edit_only(Some(Edit::new(Target::Text(hit), 0)), cx);
        p.set_query("needle".into(), cx);
    });
    cx.run_until_parked();
    assert_eq!(rows(cx), [hit]);
    assert_eq!(page.read_with(cx, |p, _| p.editing_node()), Some(hit));
    session.update(cx, |s, _| s.ws.tree.set_text(hit, "a pin here"));
    page.update(cx, |p, cx| p.refresh(false, cx));
    cx.run_until_parked();
    assert_eq!(rows(cx), [hit], "the bullet being edited in the results stays");

    // A different query starts over: the edited bullet no longer matches, so it goes.
    page.update(cx, |p, cx| p.set_query("needles".into(), cx));
    cx.run_until_parked();
    assert!(rows(cx).is_empty());
    assert_eq!(page.read_with(cx, |p, _| p.editing_node()), None);
}

#[gpui::test]
fn search_keeps_edited_row_visible_and_expands_parent_on_newline_and_indent(cx: &mut TestAppContext) {
    let session = cx.new(|_| DocumentSession::new(Workspace::new(Tree::new()), None, &[], None));
    let (proj, hit, sib) = session.update(cx, |s, cx| {
        let proj = s.ws.tree.create_at(ROOT, 0, "Project");
        let hit = s.ws.tree.create_at(proj, 0, "target alpha");
        let sib = s.ws.tree.create_at(proj, 1, "target beta");
        s.commit_structure(None, None, None, false, false, cx);
        (proj, hit, sib)
    });
    let config = cx.new(|_| ConfigStore::new(AppConfig::default()));
    let page = cx.new(|cx| NodePage::new(session.clone(), config, ROOT, Default::default(), cx));
    let window = cx.add_window(|_, _| Root);
    cx.run_until_parked();

    page.update(cx, |p, cx| {
        p.set_query("target".into(), cx);
        p.set_edit_only(Some(Edit::new(Target::Text(hit), 12)), cx);
    });
    // Editing text so it no longer matches keeps it visible while actively edited.
    session.update(cx, |s, _| s.ws.tree.set_text(hit, "renamed item"));
    page.update(cx, |p, cx| p.refresh(false, cx));
    page.read_with(cx, |p, _| {
        assert!(p.rows.iter().any(|r| r.id == hit), "active edited row must stay visible during search");
        assert!(p.rows.iter().any(|r| r.id == proj), "ancestor of active edited row must stay visible");
    });

    // Indenting `sib` under `hit` while searching adds `hit` to search_expanded so `sib` stays visible.
    session.update(cx, |s, _| s.ws.tree.set_text(hit, "target alpha"));
    page.update(cx, |p, cx| {
        p.refresh(false, cx);
        p.set_edit_only(Some(Edit::new(Target::Text(sib), 0)), cx);
    });
    window.update(cx, |_, window, cx| page.update(cx, |p, cx| p.indent(window, cx))).unwrap();
    page.read_with(cx, |p, _| {
        assert!(p.search_expanded.contains(&hit));
        assert!(p.rows.iter().any(|r| r.id == sib));
    });

    // Newline at the end of `sib` creates a new sibling under `hit`; `hit` is expanded and the new child stays visible.
    page.update(cx, |p, cx| {
        p.search_expanded.clear();
        p.refresh(false, cx);
        p.set_edit_only(Some(Edit::new(Target::Text(sib), "target beta".len())), cx);
    });
    window.update(cx, |_, window, cx| page.update(cx, |p, cx| p.newline(window, cx))).unwrap();
    let created = page.read_with(cx, |p, _| p.editing_node().unwrap());
    assert_ne!(created, sib);
    page.update(cx, |p, cx| {
        p.set_edit_only(None, cx);
        p.refresh(false, cx);
    });
    page.read_with(cx, |p, _| {
        assert!(p.search_expanded.contains(&hit));
        assert!(p.rows.iter().any(|r| r.id == created), "newly added child should remain visible via search_expanded");
    });
}

#[gpui::test]
fn templates_toggle_command_persists_in_prefs_and_filters_deleted(cx: &mut TestAppContext) {
    let h = Harness::new(cx);
    h.edit(cx, Target::Text(h.a), 0..0);

    // Initially not a template.
    let st0 = h.page.read_with(cx, |p, cx| p.command_state(&CommandId::new("outline.toggle_template"), &json!({}), cx));
    assert!(st0.enabled && !st0.checked);

    // Toggle on via command.
    h.command(cx, "outline.toggle_template");
    cx.run_until_parked();
    h.session.read_with(cx, |s, _| {
        assert!(s.is_template(h.a));
        assert_eq!(s.active_templates(), vec![h.a]);
        assert_eq!(s.ws.pref("templates"), Some(h.a.to_string().as_str()));
    });
    let st1 = h.page.read_with(cx, |p, cx| p.command_state(&CommandId::new("outline.toggle_template"), &json!({}), cx));
    assert!(st1.enabled && st1.checked);

    // Trashing the node dynamically hides it from active_templates without crashing.
    h.session.update(cx, |s, cx| {
        s.ws.tree.trash(h.a);
        s.commit_structure(None, None, None, false, false, cx);
    });
    h.session.read_with(cx, |s, _| {
        assert!(s.active_templates().is_empty());
        assert!(!s.is_template(h.a));
    });

    // Restoring brings it back; toggling off removes it from PREFS["templates"].
    h.session.update(cx, |s, cx| {
        s.restore_trash(h.a, cx);
    });
    h.edit(cx, Target::Text(h.a), 0..0);
    h.command(cx, "outline.toggle_template");
    h.session.read_with(cx, |s, _| {
        assert!(!s.is_template(h.a));
        assert!(s.active_templates().is_empty());
        assert_eq!(s.ws.pref("templates"), Some(""));
    });
}

#[gpui::test]
fn slash_menu_lists_and_ranks_templates_and_inserts_in_single_undo_step(cx: &mut TestAppContext) {
    use super::inline::InlineExec;

    let session = cx.new(|_| DocumentSession::new(Workspace::new(Tree::new()), None, &[], None));
    let (daily, sig, empty_target, inline_target) = session.update(cx, |s, cx| {
        let daily = s.ws.tree.create_at(ROOT, 0, "Daily Note");
        let h = s.ws.tree.create_at(daily, 0, "Log {{date}}");
        s.ws.tree.create_at(h, 0, "");
        let sig = s.ws.tree.create_at(ROOT, 1, "Sig");
        s.ws.tree.set_note(sig, "note {{today}}");
        let empty_target = s.ws.tree.create_at(ROOT, 2, "");
        let inline_target = s.ws.tree.create_at(ROOT, 3, "Hello ");
        s.commit_structure(None, None, None, false, false, cx);
        s.toggle_template(daily, cx);
        s.toggle_template(sig, cx);
        (daily, sig, empty_target, inline_target)
    });
    let config = cx.new(|_| ConfigStore::new(AppConfig::default()));
    let page = cx.new(|cx| NodePage::new(session.clone(), config, ROOT, Default::default(), cx));
    let window = cx.add_window(|_, _| Root);
    cx.run_until_parked();

    // Typing `/` shows built-ins followed by templates as a trailing section.
    page.update(cx, |p, cx| {
        p.set_edit_only(Some(Edit::new(Target::Text(empty_target), 0)), cx);
        p.replace_edit_text(0..0, "/", false, cx);
    });
    let all_entries = page.read_with(cx, |p, cx| p.inline_entries(cx));
    assert!(matches!(all_entries.last().map(|e| &e.exec), Some(InlineExec::InsertTemplate(id)) if *id == sig));
    assert!(matches!(all_entries[all_entries.len() - 2].exec, InlineExec::InsertTemplate(id) if id == daily));

    // Filtering `/daily` ranks "Daily Note" first.
    page.update(cx, |p, cx| {
        p.replace_edit_text(1..1, "daily", false, cx);
    });
    let filtered = page.read_with(cx, |p, cx| p.inline_entries(cx));
    assert!(!filtered.is_empty());
    assert!(matches!(filtered[0].exec, InlineExec::InsertTemplate(id) if id == daily));

    // Confirming inserts the cloned children, expands {{date}}, places caret on the empty child, and is 1 undo step.
    session.update(cx, |s, _| s.ws.history.seal());
    let today = flowie_core::search::today();
    window.update(cx, |_, window, cx| page.update(cx, |p, cx| assert!(p.inline_confirm(Some(0), window, cx)))).unwrap();
    let expected_heading = format!("Log {today}");
    session.read_with(cx, |s, _| {
        assert_eq!(s.ws.tree.node(empty_target).text, expected_heading);
        assert_eq!(s.ws.tree.children(empty_target).len(), 1);
    });
    let empty_child = session.read_with(cx, |s, _| s.ws.tree.children(empty_target)[0]);
    assert_eq!(page.read_with(cx, |p, _| p.editing_node()), Some(empty_child));

    // One undo reverts the entire template insertion cleanly.
    window
        .update(cx, |_, window, cx| page.update(cx, |p, cx| p.handle_command(&CommandId::new("edit.undo"), &json!({}), window, cx)))
        .unwrap()
        .unwrap();
    session.read_with(cx, |s, _| {
        assert_eq!(s.ws.tree.node(empty_target).text, "/daily");
        assert!(s.ws.tree.children(empty_target).is_empty());
    });

    // Leaf snippet on non-empty bullet inserts inline at caret.
    page.update(cx, |p, cx| {
        p.set_edit_only(Some(Edit::new(Target::Text(inline_target), 6)), cx);
        p.replace_edit_text(6..6, "/", false, cx);
        p.replace_edit_text(7..7, "sig", false, cx);
    });
    window.update(cx, |_, window, cx| page.update(cx, |p, cx| assert!(p.inline_confirm(Some(0), window, cx)))).unwrap();
    session.read_with(cx, |s, _| {
        assert_eq!(s.ws.tree.node(inline_target).text, "Hello Sig");
    });
}

#[gpui::test]
fn inline_query_excludes_self_descendants_other_queries_and_caps_at_20(cx: &mut TestAppContext) {
    use flowie_core::BlockKind;

    let session = cx.new(|_| DocumentSession::new(Workspace::new(Tree::new()), None, &[], None));
    let (q1, desc_todo, q2, code_q, todos) = session.update(cx, |s, cx| {
        let q1 = s.ws.tree.create_at(ROOT, 0, "{{query is:todo is:open}}");
        s.ws.tree.set_kind(q1, BlockKind::Todo);
        let desc_todo = s.ws.tree.create_at(q1, 0, "Nested todo inside query");
        s.ws.tree.set_kind(desc_todo, BlockKind::Todo);
        let q2 = s.ws.tree.create_at(ROOT, 1, "{{query is:todo is:open}}");
        s.ws.tree.set_kind(q2, BlockKind::Todo);
        let code_q = s.ws.tree.create_at(ROOT, 2, "{{query is:todo is:open}}");
        s.ws.tree.set_kind(code_q, BlockKind::Code);
        let folder = s.ws.tree.create_at(ROOT, 3, "Tasks");
        let mut todos = Vec::new();
        for i in 0..22 {
            let t = s.ws.tree.create_at(folder, i, &format!("Task {i}"));
            s.ws.tree.set_kind(t, BlockKind::Todo);
            todos.push(t);
        }
        s.commit_structure(None, None, None, false, false, cx);
        (q1, desc_todo, q2, code_q, todos)
    });
    let config = cx.new(|_| ConfigStore::new(AppConfig::default()));
    let page = cx.new(|cx| NodePage::new(session.clone(), config, ROOT, Default::default(), cx));

    page.read_with(cx, |p, cx| {
        let (matches, has_more) = p.eval_inline_query(q1, "is:todo is:open", cx);
        assert_eq!(matches.len(), super::rows::INLINE_QUERY_LIMIT);
        assert!(has_more);
        assert!(!matches.contains(&q1));
        assert!(!matches.contains(&desc_todo));
        assert!(!matches.contains(&q2));
        assert_eq!(matches.as_ref(), &todos[..20]);
        assert!(p.inline_query_metrics(code_q, cx).is_none(), "code blocks must not evaluate as inline queries");
    });
}

#[gpui::test]
fn inline_query_height_cache_invalidates_on_distant_edits_and_fold_and_slash_wraps(cx: &mut TestAppContext) {
    use flowie_core::BlockKind;
    use gpui::{px, size};

    let session = cx.new(|_| DocumentSession::new(Workspace::new(Tree::new()), None, &[], None));
    let (dashboard, q_node, other, t1, t2, t3) = session.update(cx, |s, cx| {
        let dashboard = s.ws.tree.create_at(ROOT, 0, "Dashboard");
        let q_node = s.ws.tree.create_at(dashboard, 0, "{{query is:todo is:open}}");
        let other = s.ws.tree.create_at(ROOT, 1, "Backlog");
        let t1 = s.ws.tree.create_at(other, 0, "Ship feature");
        let t2 = s.ws.tree.create_at(other, 1, "Write docs");
        let t3 = s.ws.tree.create_at(other, 2, "Review PR");
        for t in [t1, t2, t3] {
            s.ws.tree.set_kind(t, BlockKind::Todo);
        }
        s.commit_structure(None, None, None, false, false, cx);
        (dashboard, q_node, other, t1, t2, t3)
    });
    let config = cx.new(|_| ConfigStore::new(AppConfig::default()));
    let (page, cx) = cx.add_window_view(|_, cx| NodePage::new(session.clone(), config, dashboard, Default::default(), cx));
    cx.simulate_resize(size(px(800.), px(600.)));
    cx.run_until_parked();

    let (key_3, height_3) = page.read_with(cx, |p, cx| {
        let ix = p.list_item(q_node).unwrap();
        let (k, _) = p.row_key(q_node, 0, cx).unwrap();
        let (_, h) = p.heights.item_span(ix).unwrap();
        (k, h)
    });
    assert!(height_3 > 80.0, "expanded query with 3 results should be taller than a single line, got {height_3}");

    // Checking off a distant todo invalidates row_key and shrinks HeightMap.
    page.update(cx, |p, cx| p.toggle_checkbox(t1, cx));
    cx.run_until_parked();
    let (key_2, height_2) = page.read_with(cx, |p, cx| {
        let ix = p.list_item(q_node).unwrap();
        let (k, _) = p.row_key(q_node, 0, cx).unwrap();
        let (_, h) = p.heights.item_span(ix).unwrap();
        (k, h)
    });
    assert_ne!(key_3, key_2, "row_key must invalidate when a distant matching todo is completed");
    assert!(height_2 < height_3 - 10.0, "height must shrink when result count drops ({height_3} -> {height_2})");

    // Adding a new distant open todo grows HeightMap again.
    session.update(cx, |s, cx| {
        let t4 = s.ws.tree.create_at(other, 3, "Extra task");
        s.ws.tree.set_kind(t4, BlockKind::Todo);
        let t5 = s.ws.tree.create_at(other, 4, "Another task");
        s.ws.tree.set_kind(t5, BlockKind::Todo);
        s.commit_structure(None, None, None, false, false, cx);
    });
    cx.run_until_parked();
    let height_4 = page.read_with(cx, |p, _| p.heights.item_span(p.list_item(q_node).unwrap()).unwrap().1);
    assert!(height_4 > height_3 + 10.0, "height must grow when new distant matching todos are added ({height_3} -> {height_4})");

    // Collapsing the query bullet works even without tree children and shrinks HeightMap.
    page.update(cx, |p, cx| p.toggle_fold(q_node, cx));
    cx.run_until_parked();
    assert!(session.read_with(cx, |s, _| s.ws.tree.node(q_node).collapsed));
    let height_collapsed = page.read_with(cx, |p, _| p.heights.item_span(p.list_item(q_node).unwrap()).unwrap().1);
    assert!(height_collapsed < height_2 - 20.0, "collapsed query should shrink to chip height ({height_collapsed} vs {height_2})");

    // Verify /query slash command inserts `{{query }}` with caret between delimiters.
    let blank = session.update(cx, |s, cx| {
        let b = s.ws.tree.create_at(dashboard, 1, "");
        s.commit_structure(None, None, None, false, false, cx);
        b
    });
    page.update(cx, |p, cx| {
        p.set_edit_only(Some(Edit::new(Target::Text(blank), 0)), cx);
        p.replace_edit_text(0..0, "/", false, cx);
        p.replace_edit_text(1..1, "query", false, cx);
    });
    page.update_in(cx, |p, window, cx| assert!(p.inline_confirm(Some(0), window, cx)));
    session.read_with(cx, |s, _| assert_eq!(s.ws.tree.node(blank).text, "{{query }}"));
    assert_eq!(page.read_with(cx, |p, _| p.caret()), Some(flowie_core::Caret::text(blank, "{{query ".len())));

    let _ = (t2, t3);
}

#[gpui::test]
fn inline_query_locate_match_navigates_or_restores_focus_in_parent(cx: &mut TestAppContext) {
    use crate::pages::{PageEvent, PageRoute};
    use std::cell::RefCell;
    use std::rc::Rc;

    let session = cx.new(|_| DocumentSession::new(Workspace::new(Tree::new()), None, &[], None));
    let (top, leaf, with_kids) = session.update(cx, |s, cx| {
        let top = s.ws.tree.create_at(ROOT, 0, "Top");
        let leaf = s.ws.tree.create_at(top, 0, "Leaf item");
        let with_kids = s.ws.tree.create_at(top, 1, "Branch");
        s.ws.tree.create_at(with_kids, 0, "Child");
        s.commit_structure(None, None, None, false, false, cx);
        (top, leaf, with_kids)
    });
    let config = cx.new(|_| ConfigStore::new(AppConfig::default()));
    let page = cx.new(|cx| NodePage::new(session.clone(), config, ROOT, Default::default(), cx));
    let events: Rc<RefCell<Vec<PageEvent>>> = Rc::new(RefCell::new(Vec::new()));
    let events_sub = events.clone();
    let _sub = cx.update(|cx| {
        cx.subscribe(&page, move |_, ev: &PageEvent, _| {
            events_sub.borrow_mut().push(ev.clone());
        })
    });
    let window = cx.add_window(|_, _| Root);

    window.update(cx, |_, window, cx| page.update(cx, |p, cx| p.locate_query_match(top, window, cx))).unwrap();
    window.update(cx, |_, window, cx| page.update(cx, |p, cx| p.locate_query_match(with_kids, window, cx))).unwrap();
    window.update(cx, |_, window, cx| page.update(cx, |p, cx| p.locate_query_match(leaf, window, cx))).unwrap();
    cx.run_until_parked();

    let evs = events.borrow();
    assert!(matches!(evs[0], PageEvent::Navigate(PageRoute::Node(id)) if id == top));
    assert!(matches!(evs[1], PageEvent::Navigate(PageRoute::Node(id)) if id == with_kids));
    assert!(matches!(evs[2], PageEvent::FocusRestoreAndOpen { parent, focus_node } if parent == top && focus_node == leaf));
}

#[gpui::test]
fn journal_date_title_image_caption_heights_and_proportional_scaling(cx: &mut TestAppContext) {
    use flowie_core::images::BlobInfo;
    use flowie_core::BlockKind;
    use gpui::{px, size};

    assert!(super::editor_view::is_standalone_iso_date("2026-12-07"));
    assert!(super::editor_view::is_standalone_iso_date("  2026-12-07\n"));
    assert!(!super::editor_view::is_standalone_iso_date("Sprint 2026-12-07"));
    assert!(!super::editor_view::is_standalone_iso_date("2026-12-7"));
    assert!(!super::editor_view::is_standalone_iso_date("abcd-ef-gh"));

    let info = BlobInfo { name: "wide.png".into(), mime: "image/png".into(), width: 1120, height: 560, size: 1024 };
    let (wide_w, wide_h) = NodePage::scaled_image_frame(Some(&info), 800., 0);
    assert_eq!((wide_w, wide_h), (564., 284.));
    let (narrow_w, narrow_h) = NodePage::scaled_image_frame(Some(&info), 368., 0);
    // avail_w = 368 - 40 - 24 = 304 -> max_inner_w = 300 -> 300x150 inner + 4px frame = 304x154
    assert_eq!((narrow_w, narrow_h), (304., 154.));

    let session = cx.new(|_| DocumentSession::new(Workspace::new(Tree::new()), None, &[], None));
    let img_node = session.update(cx, |s, cx| {
        let n = s.ws.tree.create_at(ROOT, 0, "");
        let mut rec = s.ws.tree.node(n).clone();
        rec.kind = BlockKind::Image;
        rec.image = "wide.png".into();
        s.ws.tree.put(rec);
        s.ws.blobs.insert("wide.png".into(), info.clone());
        s.commit_structure(None, None, None, false, false, cx);
        n
    });
    let mut cfg = AppConfig::default();
    cfg.typewriter_mode = true;
    let config = cx.new(|_| ConfigStore::new(cfg));
    let (page, cx) = cx.add_window_view(|_, cx| NodePage::new(session.clone(), config, ROOT, Default::default(), cx));
    cx.simulate_resize(size(px(800.), px(600.)));

    // Cold typewriter sync seeds footer height at >= 55% of viewport, and empty unedited image skips caption line.
    let (unedit_h, edit_h, captioned_h) = cx.update(|window, cx| {
        page.update(cx, |p, cx| {
            p.heights = super::heights::Heights::default();
            p.sync_heights(800., window, cx);
            let footer_ix = p.display.len() + super::HEAD;
            let (_, footer_seed) = p.heights.item_span(footer_ix).unwrap();
            assert!(footer_seed >= 300., "expected typewriter footer seed >= 300px, got {footer_seed}");

            let spacing = p.config.read(cx).config().line_spacing;
            let frame = Some((564., 284.));
            let h0 = p.predict_row_height(img_node, 0, frame, spacing, window, cx);
            p.set_edit_only(Some(Edit::new(Target::Text(img_node), 0)), cx);
            let h1 = p.predict_row_height(img_node, 0, frame, spacing, window, cx);
            p.set_edit_only(None, cx);
            session.update(cx, |s, _| s.ws.tree.set_text(img_node, "Diagram caption"));
            let h2 = p.predict_row_height(img_node, 0, frame, spacing, window, cx);
            (h0, h1, h2)
        })
    });
    assert!((edit_h - unedit_h - 20.).abs() < 0.5, "editing empty caption adds one note-sized line ({unedit_h} -> {edit_h})");
    assert!((captioned_h - edit_h).abs() < 0.5);
}

#[gpui::test]
fn inline_query_caches_across_renders_folds_and_unrelated_typing(cx: &mut TestAppContext) {
    use flowie_core::BlockKind;
    use gpui::{px, size};

    let session = cx.new(|_| DocumentSession::new(Workspace::new(Tree::new()), None, &[], None));
    let (dashboard, q_work, q_todos, branch, draft) = session.update(cx, |s, cx| {
        let dashboard = s.ws.tree.create_at(ROOT, 0, "Dashboard");
        let q_work = s.ws.tree.create_at(dashboard, 0, "{{query #work}}");
        let q_todos = s.ws.tree.create_at(dashboard, 1, "{{query is:todo is:open}}");
        let branch = s.ws.tree.create_at(dashboard, 2, "Collapsible branch");
        s.ws.tree.create_at(branch, 0, "Hidden child");
        let draft = s.ws.tree.create_at(dashboard, 3, "");

        let backlog = s.ws.tree.create_at(ROOT, 1, "Backlog");
        s.ws.tree.create_at(backlog, 0, "Quarterly plan #work");
        s.ws.tree.create_at(backlog, 1, "Client follow-up #work");
        for i in 0..22 {
            let t = s.ws.tree.create_at(backlog, i + 2, &format!("Open task {i}"));
            s.ws.tree.set_kind(t, BlockKind::Todo);
        }
        s.commit_structure(None, None, None, false, false, cx);
        (dashboard, q_work, q_todos, branch, draft)
    });
    let config = cx.new(|_| ConfigStore::new(AppConfig::default()));
    let (page, cx) = cx.add_window_view(|_, cx| NodePage::new(session.clone(), config, dashboard, Default::default(), cx));
    cx.simulate_resize(size(px(800.), px(600.)));
    cx.run_until_parked();

    let (scans_initial, work_len, todos_len, todos_more) = page.read_with(cx, |p, cx| {
        let scans = p.inline_query_cache.borrow().full_scans;
        let (work_m, _) = p.eval_inline_query(q_work, "#work", cx);
        let (todos_m, todos_more) = p.eval_inline_query(q_todos, "is:todo is:open", cx);
        (scans, work_m.len(), todos_m.len(), todos_more)
    });
    assert_eq!(scans_initial, 2, "each visible query should scan once on initial render");
    assert_eq!(work_len, 2);
    assert_eq!(todos_len, super::rows::INLINE_QUERY_LIMIT);
    assert!(todos_more);

    // Folding/unfolding an unrelated branch and typing plain text must reuse cached query results.
    page.update(cx, |p, cx| p.toggle_fold(branch, cx));
    cx.run_until_parked();
    page.update(cx, |p, cx| p.toggle_fold(branch, cx));
    cx.run_until_parked();

    page.update_in(cx, |p, window, cx| {
        p.start_edit(Target::Text(draft), 0, window, cx);
        p.replace_edit_text(0..0, "hello world", false, cx);
    });
    cx.run_until_parked();
    let scans_after_edit = page.read_with(cx, |p, _| p.inline_query_cache.borrow().full_scans);
    assert_eq!(scans_after_edit, 2, "folding and unrelated typing must reuse cached queries");

    // Creating a blank bullet (`Enter` / `structure_rev` bump) and deleting an unrelated leaf must ALSO reuse cached queries!
    let temp_leaf = session.update(cx, |s, cx| {
        let leaf = s.ws.tree.create_at(dashboard, 4, "");
        s.commit_structure(None, None, None, false, false, cx);
        leaf
    });
    cx.run_until_parked();
    let scans_after_create = page.read_with(cx, |p, cx| {
        let _ = p.eval_inline_query(q_work, "#work", cx);
        let _ = p.eval_inline_query(q_todos, "is:todo is:open", cx);
        p.inline_query_cache.borrow().full_scans
    });
    assert_eq!(scans_after_create, 2, "creating an empty bullet must not trigger full inline query scans");

    session.update(cx, |s, cx| {
        s.ws.tree.trash(temp_leaf);
        s.commit_structure(None, None, None, false, false, cx);
    });
    cx.run_until_parked();
    let scans_after_trash = page.read_with(cx, |p, cx| {
        let _ = p.eval_inline_query(q_work, "#work", cx);
        let _ = p.eval_inline_query(q_todos, "is:todo is:open", cx);
        p.inline_query_cache.borrow().full_scans
    });
    assert_eq!(scans_after_trash, 2, "trashing an unrelated leaf must not trigger full inline query scans");

    // Appending `#work` matches `q_work` without invalidating `q_todos`.
    page.update_in(cx, |p, _, cx| {
        let caret = p.edit.as_ref().unwrap().caret();
        p.replace_edit_text(caret..caret, " #work", false, cx);
    });
    cx.run_until_parked();
    let (scans_after_tag, work_matches) = page.read_with(cx, |p, cx| {
        let scans = p.inline_query_cache.borrow().full_scans;
        let (work_m, _) = p.eval_inline_query(q_work, "#work", cx);
        (scans, work_m)
    });
    assert_eq!(scans_after_tag, 3, "only the invalidated #work query should rescan");
    assert_eq!(work_matches.len(), 3);
    assert!(work_matches.contains(&draft));
}

#[gpui::test]
fn chinese_link_trigger_normalizes_and_consumes_closing_brackets_and_uses_concept_stem(cx: &mut TestAppContext) {
    let h = Harness::new(cx);
    let concept = h.session.update(cx, |s, cx| {
        let id = s.ws.tree.create_at(
            ROOT,
            2,
            "资本主义经济危机：本质特征是生产相对过剩（相对于劳动人民有支付能力的需求），根源是资本主义基本矛盾",
        );
        s.commit_structure(None, None, None, false, false, cx);
        id
    });
    h.page.update(cx, |p, cx| p.refresh(false, cx));

    // Sequential Chinese `【`, `【`, `】` normalizes to `[[]`, keeps popup open at caret `[[|]`,
    // and confirms cleanly to `[资本主义经济危机](flowie:<id>)`.
    let page = h.page.clone();
    h.window
        .update(cx, |_, window, cx| {
            page.update(cx, |p, cx| {
                p.start_edit(Target::Text(h.a), 0, window, cx);
                p.replace_edit_text(0..0, "【", false, cx);
                assert!(p.inline.is_none());
                p.replace_edit_text(3..3, "【", false, cx);
                assert_eq!(p.edit_text(cx), "[[héllo wörld");
                assert!(matches!(p.inline.as_ref().map(|i| i.kind), Some(super::inline::InlineKind::Link)));
                assert_eq!(p.edit.as_ref().unwrap().caret(), 2);

                // Reflexive closing `】` normalizes to `]` and keeps popup open inside `[[|]`.
                p.replace_edit_text(2..2, "】", false, cx);
                assert_eq!(p.edit_text(cx), "[[]héllo wörld");
                assert_eq!(p.edit.as_ref().unwrap().caret(), 2);
                assert!(p.inline.is_some());

                // Filtering then confirming consumes the trailing `]` and uses concept stem.
                let caret = p.edit.as_ref().unwrap().caret();
                p.replace_edit_text(caret..caret, "资本", false, cx);
                let ix = p
                    .inline_entries(cx)
                    .iter()
                    .position(|e| matches!(e.exec, super::inline::InlineExec::LinkNode(id) if id == concept))
                    .expect("concept node should appear in inline link entries");
                assert!(p.inline_confirm(Some(ix), window, cx));
            });
        })
        .unwrap();
    cx.run_until_parked();
    let expected_a = format!("[资本主义经济危机](flowie:{concept})héllo wörld");
    let text_after_seq = h.page.read_with(cx, |p, cx| p.edit_text(cx));
    assert_eq!(text_after_seq, expected_a);

    // One-shot IME commit `【【】】` normalizes to `[[]]` with caret inside `[[|]]`.
    h.window
        .update(cx, |_, window, cx| {
            page.update(cx, |p, cx| {
                p.start_edit(Target::Text(h.b), 0, window, cx);
                p.replace_edit_text(0..0, "【【】】", false, cx);
                assert_eq!(p.edit_text(cx), "[[]]second");
                assert_eq!(p.edit.as_ref().unwrap().caret(), 2);
                assert!(matches!(p.inline.as_ref().map(|i| i.kind), Some(super::inline::InlineKind::Link)));
                let ix = p
                    .inline_entries(cx)
                    .iter()
                    .position(|e| matches!(e.exec, super::inline::InlineExec::LinkNode(id) if id == concept))
                    .unwrap();
                assert!(p.inline_confirm(Some(ix), window, cx));
            });
        })
        .unwrap();
    let expected_b = format!("[资本主义经济危机](flowie:{concept})second");
    let text_after_ime = h.page.read_with(cx, |p, cx| p.edit_text(cx));
    assert_eq!(text_after_ime, expected_b);
}

#[gpui::test]
fn capsule_selection_copy_two_stage_delete_alias_edit_and_unlink(cx: &mut TestAppContext) {
    use super::capsule::{capsule_at_raw, CapsuleKind};
    cx.update(|cx| crate::platform::install_platform(crate::platform::create_host(), cx));
    let h = Harness::new(cx);
    let target = h.session.update(cx, |s, cx| {
        let id = s.ws.tree.create_at(ROOT, 2, "资本主义经济危机：本质特征是生产相对过剩");
        s.ws.tree.set_text(h.a, &format!("见 [资本主义经济危机](flowie:{id}) 与 [Docs](https://example.com) #tag `cargo` 2026-12-07"));
        s.commit_structure(None, None, None, false, false, cx);
        id
    });
    h.page.update(cx, |p, cx| p.refresh(false, cx));

    let raw_a = h.session.read_with(cx, |s, _| s.ws.tree.node(h.a).text.clone());
    let internal_start = raw_a.find("[资本主义").unwrap();
    let internal_end = raw_a.find(" 与").unwrap();
    assert_eq!(
        capsule_at_raw(&raw_a, Target::Text(h.a), internal_start + 1, false, false),
        Some(super::capsule::CapsuleSpan {
            target: Target::Text(h.a),
            raw_range: internal_start..internal_end,
            kind: CapsuleKind::InternalLink { target, label: "资本主义经济危机".into() },
        })
    );
    let web_start = raw_a.find("[Docs]").unwrap();
    let tag_start = raw_a.find("#tag").unwrap();
    let code_start = raw_a.find("`cargo`").unwrap();
    let date_start = raw_a.find("2026-12-07").unwrap();
    assert!(matches!(
        capsule_at_raw(&raw_a, Target::Text(h.a), web_start + 1, false, false).unwrap().kind,
        CapsuleKind::ExternalLink { bare: false, .. }
    ));
    assert!(matches!(capsule_at_raw(&raw_a, Target::Text(h.a), tag_start, false, false).unwrap().kind, CapsuleKind::Tag(_)));
    assert!(matches!(capsule_at_raw(&raw_a, Target::Text(h.a), code_start, false, false).unwrap().kind, CapsuleKind::Code(_)));
    assert!(matches!(capsule_at_raw(&raw_a, Target::Text(h.a), date_start, false, false).unwrap().kind, CapsuleKind::Date(_)));

    // Two-stage Backspace: 1st press right after internal link selects atom; 2nd press deletes it.
    let page = h.page.clone();
    h.window
        .update(cx, |_, window, cx| {
            page.update(cx, |p, cx| {
                p.start_edit(Target::Text(h.a), internal_end, window, cx);
                p.backspace(cx);
                assert_eq!(p.edit.as_ref().unwrap().sel, internal_start..internal_end);
                assert_eq!(p.edit_text(cx), raw_a);

                // Copy raw capsule (`⌘C`) and verify clipboard contents.
                p.copy(cx);
            });
        })
        .unwrap();
    let expected_raw_cap = format!("[资本主义经济危机](flowie:{target})");
    assert_eq!(cx.read_from_clipboard().and_then(|c| c.text()), Some(expected_raw_cap));

    h.window
        .update(cx, |_, window, cx| {
            page.update(cx, |p, cx| {
                // Copy plain label (`⌘⇧C`) when capsule is selected.
                p.copy_plain(cx);
                let _ = window;
            });
        })
        .unwrap();
    assert_eq!(cx.read_from_clipboard().and_then(|c| c.text()), Some("资本主义经济危机".to_string()));

    h.window
        .update(cx, |_, window, cx| {
            page.update(cx, |p, cx| {
                // Alias editing rewrites `[alias](flowie:target)` in place and keeps it selected.
                let cap = p.selected_capsule(cx).unwrap();
                p.open_alias_editor(cap, gpui::point(gpui::px(20.), gpui::px(20.)), window, cx);
                let field = p.alias_editor.as_ref().unwrap().field.clone();
                field.update(cx, |f, cx| f.set_text("经济[危机]简称", false, cx));
                p.commit_alias_editor(None, false, window, cx);
                let renamed = format!("[经济危机简称](flowie:{target})");
                assert!(p.edit_text(cx).contains(&renamed));
                assert_eq!(p.edit.as_ref().unwrap().sel, internal_start..internal_start + renamed.len());

                // Unlink replaces the capsule with plain text only.
                let updated_cap = p.selected_capsule(cx).unwrap();
                p.unlink_capsule(&updated_cap, window, cx);
                assert!(!p.edit_text(cx).contains(&format!("flowie:{target}")));
                assert!(p.edit_text(cx).contains("经济危机简称"));
            });
        })
        .unwrap();

    // Two-stage Delete before an internal link: 1st press selects, 2nd press deletes.
    h.session.update(cx, |s, cx| {
        s.ws.tree.set_text(h.b, &format!("前置[名称](flowie:{target})后缀"));
        s.commit_structure(None, None, None, false, false, cx);
    });
    h.window
        .update(cx, |_, window, cx| {
            page.update(cx, |p, cx| {
                p.start_edit(Target::Text(h.b), "前置".len(), window, cx);
                p.delete(cx);
                let atom_end = "前置".len() + format!("[名称](flowie:{target})").len();
                assert_eq!(p.edit.as_ref().unwrap().sel, "前置".len()..atom_end);
                p.delete(cx);
                assert_eq!(p.edit_text(cx), "前置后缀");
            });
        })
        .unwrap();
}

#[gpui::test]
fn backlink_text_expansion_is_local_clears_on_zoom_and_invalidates_footer(cx: &mut TestAppContext) {
    let session = cx.new(|_| DocumentSession::new(Workspace::new(Tree::new()), None, &[], None));
    let (target, linker, other) = session.update(cx, |s, cx| {
        let target = s.ws.tree.create_at(ROOT, 0, "资本主义经济危机");
        let long_prefix =
            "这是一段很长的辨析内容，用于验证页面底部反向链接可以多行完整换行并在超过四行时默认折叠、点击展开全部。".repeat(4);
        let linker = s.ws.tree.create_at(ROOT, 1, &format!("{long_prefix} 见 [资本主义经济危机](flowie:{target})"));
        let other = s.ws.tree.create_at(ROOT, 2, "Other");
        s.commit_structure(None, None, None, false, false, cx);
        (target, linker, other)
    });
    let config = cx.new(|_| ConfigStore::new(AppConfig::default()));
    let page = cx.new(|cx| NodePage::new(session.clone(), config, target, Default::default(), cx));
    let window = cx.add_window(|_, _| Root);
    cx.run_until_parked();

    page.update(cx, |p, cx| {
        p.heights.edges.1 = Some(300.);
        p.toggle_backlink_text_expanded(linker, cx);
        assert!(p.expanded_backlink_texts.contains(&linker));
        assert!(p.heights.edges.1.is_none());
        p.toggle_backlink_text_expanded(linker, cx);
        assert!(!p.expanded_backlink_texts.contains(&linker));
        p.toggle_backlink_text_expanded(linker, cx);
    });

    window
        .update(cx, |_, window, cx| {
            page.update(cx, |p, cx| p.open_zoom(other, false, window, cx));
        })
        .unwrap();
    cx.run_until_parked();
    page.read_with(cx, |p, _| assert!(p.expanded_backlink_texts.is_empty()));

    // Trashing the backlink externally prunes expanded_backlink_texts during reconcile_with_tree.
    page.update(cx, |p, cx| p.toggle_backlink_text_expanded(linker, cx));
    assert!(page.read_with(cx, |p, _| p.expanded_backlink_texts.contains(&linker)));
    session.update(cx, |s, cx| {
        s.ws.tree.trash(linker);
        s.commit_structure(None, None, None, false, false, cx);
    });
    cx.run_until_parked();
    page.read_with(cx, |p, _| assert!(!p.expanded_backlink_texts.contains(&linker)));
}

#[gpui::test]
fn large_outline_block_selection_and_search_never_reenter_list_state_or_dangle(cx: &mut TestAppContext) {
    use flowie_core::Item;
    use gpui::{px, size};

    // > 4096 rows triggers DisplayPos lazy mode (`ready == false`).
    let items: Vec<Item> = (0..5000).map(|i| Item { text: format!("Row {i} payload"), ..Default::default() }).collect();
    let mut tree = Tree::new();
    let ids = tree.insert_items(ROOT, 0, &items);
    let session = cx.new(|_| DocumentSession::new(Workspace::new(tree), None, &[], None));
    let config = cx.new(|_| ConfigStore::new(AppConfig::default()));
    let (page, cx) = cx.add_window_view(|_, cx| NodePage::new(session.clone(), config, ROOT, Default::default(), cx));
    cx.simulate_resize(size(px(900.), px(720.)));
    cx.run_until_parked();

    // 1. Typing 1 char then pressing Esc selects 1 row as BlockSel and draws > 20 visible rows.
    page.update_in(cx, |p, window, cx| {
        p.start_edit(Target::Text(ids[0]), 0, window, cx);
        p.replace_edit_text(0..0, "X", false, cx);
        p.escape(window, cx);
    });
    cx.run_until_parked();
    assert_eq!(page.read_with(cx, |p, _| p.block), Some(BlockSel { anchor: ids[0], head: ids[0] }));

    // 2. Multi-hundred-row selection (offscreen anchor + scrolled head) & select-all draw cleanly.
    page.update(cx, |p, cx| {
        p.set_block_only(Some(BlockSel { anchor: ids[5], head: ids[600] }), cx);
        assert_eq!(p.block_roots(cx).unwrap().len(), 596);
        cx.notify();
    });
    cx.run_until_parked();

    page.update(cx, |p, cx| p.select_all(cx));
    cx.run_until_parked();
    assert_eq!(page.read_with(cx, |p, _| p.block), Some(BlockSel { anchor: ids[0], head: ids[4999] }));

    // 3. Filtering via set_query immediately clears stale BlockSel without crashing.
    page.update(cx, |p, cx| p.set_query("Row 42".into(), cx));
    cx.run_until_parked();
    assert_eq!(page.read_with(cx, |p, _| p.block), None);
}

#[gpui::test]
fn invalid_multiline_display_math_blur_renders_without_panicking(cx: &mut TestAppContext) {
    use gpui::{px, size};

    let session = cx.new(|_| DocumentSession::new(Workspace::new(Tree::new()), None, &[], None));
    let (first, second) = session.update(cx, |s, cx| {
        let a = s.ws.tree.create_at(ROOT, 0, "$$\n\\begin{aligned}\na &= \\frac{1\nb &= 2\n$$");
        let b = s.ws.tree.create_at(ROOT, 1, "Next bullet");
        s.commit_structure(None, None, None, false, false, cx);
        (a, b)
    });
    let config = cx.new(|_| ConfigStore::new(AppConfig::default()));
    let (page, cx) = cx.add_window_view(|_, cx| NodePage::new(session.clone(), config, ROOT, Default::default(), cx));
    cx.simulate_resize(size(px(800.), px(600.)));
    cx.run_until_parked();

    // Blurring `first` folds its invalid multi-line `$$...$$` into MathElement::Err across lines.
    page.update_in(cx, |p, window, cx| {
        p.start_edit(Target::Text(first), 3, window, cx);
        p.start_edit(Target::Text(second), 0, window, cx);
    });
    cx.run_until_parked();
}

#[gpui::test]
fn inline_query_in_place_pagination_slices_clamps_and_updates_row_metrics_without_mutating_text(cx: &mut TestAppContext) {
    use gpui::{px, size};

    let session = cx.new(|_| DocumentSession::new(Workspace::new(Tree::new()), None, &[], None));
    let (query_id, hit_ids) = session.update(cx, |s, cx| {
        let q = s.ws.tree.create_at(ROOT, 0, "{{query #paged}}");
        let mut hits = Vec::new();
        for i in 0..45 {
            hits.push(s.ws.tree.create_at(ROOT, i + 1, &format!("Item {i} #paged")));
        }
        s.commit_structure(None, None, None, false, false, cx);
        (q, hits)
    });
    let config = cx.new(|_| ConfigStore::new(AppConfig::default()));
    let (page, cx) = cx.add_window_view(|_, cx| NodePage::new(session.clone(), config, ROOT, Default::default(), cx));
    cx.simulate_resize(size(px(800.), px(600.)));
    cx.run_until_parked();

    // Page 0: items 0..20, total 45, metrics result_count == 20.
    page.read_with(cx, |p, cx| {
        let v0 = p.eval_inline_query_page(query_id, "#paged", cx);
        assert_eq!((v0.page, v0.page_count, v0.start, v0.end, v0.all.len()), (0, 3, 0, 20, 45));
        assert_eq!(v0.all[v0.start], hit_ids[0]);
        assert_eq!(p.inline_query_metrics(query_id, cx).unwrap().result_count, 20);
    });

    // Flip to page 2 (last page): items 40..45 (5 rows), height key changes, node text untouched.
    page.update(cx, |p, cx| p.set_inline_query_page(query_id, 2, cx));
    cx.run_until_parked();
    page.read_with(cx, |p, cx| {
        let v2 = p.eval_inline_query_page(query_id, "#paged", cx);
        assert_eq!((v2.page, v2.start, v2.end), (2, 40, 45));
        assert_eq!(v2.all[v2.start], hit_ids[40]);
        assert_eq!(p.inline_query_metrics(query_id, cx).unwrap().result_count, 5);
        assert_eq!(p.session.read(cx).ws.tree.node(query_id).text, "{{query #paged}}");
    });

    // Trashing 10 items shrinks total to 35 (2 pages) -> clamps page 2 down to page 1 (20..35).
    session.update(cx, |s, cx| {
        for &hid in &hit_ids[35..] {
            s.ws.tree.trash(hid);
        }
        s.commit_structure(None, None, None, false, false, cx);
    });
    cx.run_until_parked();
    page.read_with(cx, |p, cx| {
        let v_clamped = p.eval_inline_query_page(query_id, "#paged", cx);
        assert_eq!((v_clamped.page, v_clamped.page_count, v_clamped.start, v_clamped.end), (1, 2, 20, 35));
        assert_eq!(p.inline_query_metrics(query_id, cx).unwrap().result_count, 15);
    });
}

#[gpui::test]
fn multiline_paste_preserves_quotes_paragraphs_and_display_math_while_lists_still_split(cx: &mut TestAppContext) {
    use flowie_core::BlockKind;
    use gpui::ClipboardItem;

    cx.update(|cx| crate::platform::install_platform(crate::platform::create_host(), cx));
    let session = cx.new(|_| DocumentSession::new(Workspace::new(Tree::new()), None, &[], None));
    let (quote_id, para_id, math_wrap_id, bullet_math_id, list_target_id) = session.update(cx, |s, cx| {
        let q = s.ws.tree.create_at(ROOT, 0, "");
        s.ws.tree.set_kind(q, BlockKind::Quote);
        let p = s.ws.tree.create_at(ROOT, 1, "");
        s.ws.tree.set_kind(p, BlockKind::Paragraph);
        let m = s.ws.tree.create_at(ROOT, 2, "$$$$");
        let bm = s.ws.tree.create_at(ROOT, 3, "");
        let lt = s.ws.tree.create_at(ROOT, 4, "");
        s.commit_structure(None, None, None, false, false, cx);
        (q, p, m, bm, lt)
    });
    let config = cx.new(|_| ConfigStore::new(AppConfig::default()));
    let (page, cx) = cx.add_window_view(|_, cx| NodePage::new(session.clone(), config, ROOT, Default::default(), cx));

    // 1. Pasting multi-line prose into an empty Quote keeps Quote kind and internal newlines.
    page.update_in(cx, |p, window, cx| {
        p.start_edit(Target::Text(quote_id), 0, window, cx);
        p.paste_clipboard_item(&ClipboardItem::new_string("First quote line\nSecond quote line".into()), cx);
    });
    session.read_with(cx, |s, _| {
        assert_eq!(s.ws.tree.node(quote_id).kind, BlockKind::Quote);
        assert_eq!(s.ws.tree.node(quote_id).text, "First quote line\nSecond quote line");
    });

    // 2. Pasting multi-line prose into an empty Paragraph keeps Paragraph kind and internal newlines.
    page.update_in(cx, |p, window, cx| {
        p.start_edit(Target::Text(para_id), 0, window, cx);
        p.paste_clipboard_item(&ClipboardItem::new_string("Para line 1\n\nPara line 3\n".into()), cx);
    });
    session.read_with(cx, |s, _| {
        assert_eq!(s.ws.tree.node(para_id).kind, BlockKind::Paragraph);
        assert_eq!(s.ws.tree.node(para_id).text, "Para line 1\n\nPara line 3");
    });

    // 3. Pasting multi-line aligned LaTeX inside `$$|$$` (`/math` display wrapper) keeps 1 node.
    let aligned = "\\begin{aligned}\na &= 1 \\\\\nb &= 2\n\\end{aligned}";
    page.update_in(cx, |p, window, cx| {
        p.start_edit(Target::Text(math_wrap_id), 2, window, cx);
        p.paste_clipboard_item(&ClipboardItem::new_string(aligned.into()), cx);
    });
    session.read_with(cx, |s, _| {
        assert_eq!(s.ws.tree.node(math_wrap_id).text, format!("$${aligned}$$"));
    });

    // 4. Pasting a full multi-line `$$...$$` block onto a regular Bullet keeps 1 node.
    let wrapped_math = format!("$$\n{aligned}\n$$");
    page.update_in(cx, |p, window, cx| {
        p.start_edit(Target::Text(bullet_math_id), 0, window, cx);
        p.paste_clipboard_item(&ClipboardItem::new_string(wrapped_math.clone()), cx);
    });
    session.read_with(cx, |s, _| {
        assert_eq!(s.ws.tree.node(bullet_math_id).text, wrapped_math);
    });

    // 5. Pasting a Markdown bullet list onto an ordinary Bullet still splits into structured bullets.
    page.update_in(cx, |p, window, cx| {
        p.start_edit(Target::Text(list_target_id), 0, window, cx);
        p.paste_clipboard_item(&ClipboardItem::new_string("- Item A\n  - Sub A1\n- Item B".into()), cx);
    });
    session.read_with(cx, |s, _| {
        assert_eq!(s.ws.tree.children(ROOT).len(), 6);
    });

    // 6. Non-pure `$$...$$` containing `- ` list markers splits into parent + child bullets on paste.
    let split_math_id = session.update(cx, |s, cx| {
        let id = s.ws.tree.create_at(ROOT, 6, "");
        s.commit_structure(None, None, None, false, false, cx);
        id
    });
    page.update_in(cx, |p, window, cx| {
        p.start_edit(Target::Text(split_math_id), 0, window, cx);
        p.paste_clipboard_item(&ClipboardItem::new_string("- $$var = 1\n  - sub 1\n  - sub 2$$".into()), cx);
    });
    session.read_with(cx, |s, _| {
        let inserted = *s.ws.tree.children(ROOT).last().unwrap();
        assert_eq!(s.ws.tree.node(inserted).text, "$$var = 1");
        assert_eq!(s.ws.tree.children(inserted).len(), 2);
    });
}

#[gpui::test]
fn template_custom_name_abbr_slash_trigger_and_is_template_search_work(cx: &mut TestAppContext) {
    let session = cx.new(|_| DocumentSession::new(Workspace::new(Tree::new()), None, &[], None));
    let (eq_tpl, plain_row, query_row, draft_row) = session.update(cx, |s, cx| {
        let eq = s.ws.tree.create_at(ROOT, 0, "$$\\begin{aligned}\nx &= {{date}}\n\\end{aligned}$$");
        let plain = s.ws.tree.create_at(ROOT, 1, "Regular note");
        let q = s.ws.tree.create_at(ROOT, 2, "{{query is:template}}");
        let draft = s.ws.tree.create_at(ROOT, 3, "");
        s.commit_structure(None, None, None, false, false, cx);
        s.set_template_meta(eq, "Aligned Math Block", "/align", cx);
        (eq, plain, q, draft)
    });

    let config = cx.new(|_| ConfigStore::new(AppConfig::default()));
    let (page, cx) = cx.add_window_view(|_, cx| NodePage::new(session.clone(), config, ROOT, Default::default(), cx));
    cx.run_until_parked();

    // 1. `{{query is:template}}` matches `eq_tpl` and updates reactively when `plain_row` is toggled.
    page.read_with(cx, |p, cx| {
        let (hits, _) = p.eval_inline_query(query_row, "is:template", cx);
        assert_eq!(&*hits, &[eq_tpl]);
    });
    session.update(cx, |s, cx| {
        s.toggle_template(plain_row, cx);
    });
    cx.run_until_parked();
    page.read_with(cx, |p, cx| {
        let (hits, _) = p.eval_inline_query(query_row, "is:template", cx);
        assert_eq!(hits.len(), 2);
    });
    session.update(cx, |s, cx| {
        s.toggle_template(plain_row, cx);
    });

    // 2. Page search `is:template` and `-is:template` filter rows accurately.
    page.update(cx, |p, cx| p.set_query("is:template".into(), cx));
    page.read_with(cx, |p, _| {
        let ids: Vec<NodeId> = p.rows.iter().map(|r| r.id).collect();
        assert_eq!(ids, vec![eq_tpl]);
    });
    page.update(cx, |p, cx| p.set_query("-is:template".into(), cx));
    page.read_with(cx, |p, _| {
        assert!(!p.rows.iter().any(|r| r.id == eq_tpl));
        assert!(p.rows.iter().any(|r| r.id == plain_row));
    });
    page.update(cx, |p, cx| p.set_query(String::new(), cx));

    // 3. Typing `/align` in `draft_row` puts the custom-named template at rank 0 and inserts the multi-line formula.
    page.update_in(cx, |p, window, cx| {
        p.start_edit(Target::Text(draft_row), 0, window, cx);
        p.replace_edit_text(0..0, "/", false, cx);
        p.replace_edit_text(1..1, "align", false, cx);
        let entries = p.inline_entries(cx);
        assert!(!entries.is_empty());
        assert_eq!(entries[0].label, "Aligned Math Block");
        assert!(entries[0].detail.starts_with("/align"));
        assert!(p.inline_confirm(None, window, cx));
    });
    session.read_with(cx, |s, _| {
        let inserted = &s.ws.tree.node(draft_row).text;
        assert!(inserted.starts_with("$$\\begin{aligned}\nx &= 20"));
        assert!(inserted.ends_with("\n\\end{aligned}$$"));
    });
}

#[gpui::test]
fn async_inline_link_completion_scans_incrementally_keeps_cache_and_finishes_on_confirm(cx: &mut TestAppContext) {
    let mut tree = crate::search_work::large_test_tree();
    let draft = tree.create_at(ROOT, 0, "");
    let session = cx.new(|_| DocumentSession::new(Workspace::new(tree), None, &[], None));
    let config = cx.new(|_| ConfigStore::new(AppConfig::default()));
    let (page, cx) = cx.add_window_view(|_, cx| NodePage::new(session.clone(), config, ROOT, Default::default(), cx));
    cx.run_until_parked();

    page.update_in(cx, |p, window, cx| {
        p.start_edit(Target::Text(draft), 0, window, cx);
        p.replace_edit_text(0..0, "[", false, cx);
        p.replace_edit_text(1..1, "[", false, cx);
        assert!(p.inline.is_some());
        assert!(p.inline_link_search.is_some(), "large outline [[ must scan asynchronously");
    });
    cx.run_until_parked();

    let initial_entries = page.read_with(cx, |p, cx| {
        assert!(p.inline_link_search.is_none());
        p.inline_entries(cx)
    });
    assert!(!initial_entries.is_empty());

    // Typing a query keeps prior cached entries visible until the new async scan completes.
    page.update_in(cx, |p, _, cx| {
        p.replace_edit_text(2..2, "item 4096", false, cx);
        assert!(p.inline_link_search.is_some());
        assert_eq!(p.inline_entries(cx).len(), initial_entries.len(), "previous entries stay visible while scanning");
    });
    cx.run_until_parked();

    page.read_with(cx, |p, cx| {
        let entries = p.inline_entries(cx);
        assert!(entries.iter().any(|e| matches!(e.exec, super::inline::InlineExec::LinkNode(id) if id == NodeId(4096))));
        let has_new_page = entries.iter().any(|e| matches!(e.exec, super::inline::InlineExec::LinkNewPage(_)));
        assert!(!has_new_page, "exact plain-label match must suppress New Page without building FindIndex");
    });

    // Confirming while a new query scan is still in flight finishes the tail synchronously on the spot.
    let before_roots = session.read_with(cx, |s, _| s.ws.tree.children(ROOT).len());
    page.update_in(cx, |p, window, cx| {
        let end = p.edit_text(cx).len();
        p.replace_edit_text(end..end, " fresh", false, cx);
        assert!(p.inline_link_search.is_some());
        assert!(p.inline_confirm(None, window, cx));
        assert!(p.inline.is_none());
        assert!(p.inline_link_search.is_none());
    });
    session.read_with(cx, |s, _| {
        assert_eq!(s.ws.tree.children(ROOT).len(), before_roots + 1);
        let new_page = *s.ws.tree.children(ROOT).last().unwrap();
        assert_eq!(s.ws.tree.node(new_page).text, "item 4096 fresh");
        assert_eq!(s.ws.tree.node(draft).text, format!("[item 4096 fresh](flowie:{new_page})"));
    });
}

#[gpui::test]
fn undo_fast_path_note_caret_virtual_id_and_none_caret_focus_preservation(cx: &mut TestAppContext) {
    let h = Harness::new(cx);
    // 1. Typing in a note -> undo uses fast path (rows_gen unchanged) and restores Target::Note caret.
    h.session.update(cx, |s, cx| {
        s.ws.tree.set_note(h.a, "initial");
        s.commit_structure(None, None, None, false, false, cx);
    });
    cx.run_until_parked();
    let gen_before = h.page.read_with(cx, |p, _| p.rows_gen);
    h.window
        .update(cx, |_, window, cx| {
            h.page.update(cx, |p, cx| {
                p.start_edit(Target::Note(h.a), 7, window, cx);
                p.replace_edit_text(7..7, " note", false, cx);
            });
        })
        .unwrap();
    h.command(cx, "edit.undo");
    h.page.read_with(cx, |p, cx| {
        assert_eq!(p.rows_gen, gen_before, "content-only undo must skip full row refresh");
        assert_eq!(p.edit_target(), Some(Target::Note(h.a)));
        assert_eq!(p.edit.as_ref().unwrap().caret(), 7);
        assert_eq!(h.session.read(cx).ws.tree.node(h.a).note, "initial");
    });

    // 2. Undoing a step with `caret == None` preserves existing visible focus.
    h.window
        .update(cx, |_, window, cx| {
            h.page.update(cx, |p, cx| {
                p.start_edit(Target::Text(h.b), 3, window, cx);
            });
        })
        .unwrap();
    h.session.update(cx, |s, cx| {
        let cap = s.ws.tree.create_at(ROOT, 1, "quick captured");
        s.commit_structure(None, None, None, false, false, cx);
        let _ = cap;
    });
    cx.run_until_parked();
    h.command(cx, "edit.undo");
    h.page.read_with(cx, |p, _| {
        assert_eq!(p.edit_target(), Some(Target::Text(h.b)), "None caret undo must keep visible focus");
        assert_eq!(p.edit.as_ref().unwrap().caret(), 3);
    });

    // 3. Inside a zoomed mirror, undoing an edit recorded on the real child resolves to its virtual row ID,
    //    and undoing an edit inside a collapsed parent clears the invisible caret instead of blind typing.
    let (mirror, src_child, folded_parent, folded_child) = h.session.update(cx, |s, cx| {
        let src = s.ws.tree.create_at(ROOT, 1, "Source");
        let src_child = s.ws.tree.create_at(src, 0, "before");
        let folded_parent = s.ws.tree.create_at(src, 1, "Folded");
        let folded_child = s.ws.tree.create_at(folded_parent, 0, "hidden");
        let mirror = s.ws.tree.create_mirror(src, ROOT, 2).unwrap();
        s.commit_structure(None, None, None, false, false, cx);
        (mirror, src_child, folded_parent, folded_child)
    });
    h.window.update(cx, |_, window, cx| h.page.update(cx, |p, cx| p.open_zoom(mirror, false, window, cx))).unwrap();
    let v_child = h.page.read_with(cx, |p, cx| {
        let tree = &h.session.read(cx).ws.tree;
        p.rows.iter().find(|r| tree.resolve(r.id) == src_child).unwrap().id
    });
    assert!(v_child.is_virtual());
    h.session.update(cx, |s, cx| {
        s.ws.tree.set_text(src_child, "after");
        s.commit_structure(
            Some(flowie_core::Caret::text(src_child, 6)),
            Some(flowie_core::Caret::text(src_child, 5)),
            None,
            false,
            false,
            cx,
        );
    });
    cx.run_until_parked();
    h.command(cx, "edit.undo");
    h.page.read_with(cx, |p, _| {
        assert_eq!(p.zoom, mirror, "must stay zoomed into the mirror");
        assert_eq!(p.edit_target(), Some(Target::Text(v_child)), "real caret must resolve to visible virtual row");
    });

    h.session.update(cx, |s, cx| {
        s.ws.tree.set_text(folded_child, "hidden edit");
        s.commit_structure(
            Some(flowie_core::Caret::text(folded_child, 2)),
            Some(flowie_core::Caret::text(folded_child, 11)),
            None,
            false,
            false,
            cx,
        );
        s.ws.tree.set_collapsed(folded_parent, true);
        s.ws.tree.take_journal();
    });
    h.page.update(cx, |p, cx| p.refresh(false, cx));
    h.command(cx, "edit.undo");
    h.page.read_with(cx, |p, _| {
        assert!(p.edit.is_none(), "collapsed invisible caret must be cleared rather than allowing blind typing");
    });
}

#[gpui::test]
fn atomic_link_to_new_page_target_rename_sync_and_alias_editor_callbacks(cx: &mut TestAppContext) {
    let cfg = AppConfig::default();
    let host_plat = crate::platform::create_host();
    cx.update(|cx| {
        crate::platform::install_platform(host_plat.clone(), cx);
        crate::commands::keymap::KeymapEngine::install(&cfg, host_plat.as_ref(), cx);
    });
    let h = Harness::new(cx);
    // 1. `[[FreshPage` confirm creates the page and inserts the link in ONE undo step.
    let home_before = h.session.read_with(cx, |s, _| s.ws.tree.children(ROOT).len());
    h.window
        .update(cx, |_, window, cx| {
            h.page.update(cx, |p, cx| {
                p.start_edit(Target::Text(h.a), 0, window, cx);
                p.replace_edit_text(0..0, "[[", false, cx);
                p.replace_edit_text(2..2, "FreshPage", false, cx);
                assert!(p.inline_confirm(None, window, cx));
            });
        })
        .unwrap();
    let created_page = h.session.read_with(cx, |s, _| {
        assert_eq!(s.ws.tree.children(ROOT).len(), home_before + 1);
        let p = *s.ws.tree.children(ROOT).last().unwrap();
        assert_eq!(s.ws.tree.node(p).text, "FreshPage");
        assert!(s.ws.tree.node(h.a).text.starts_with(&format!("[FreshPage](flowie:{p})")));
        p
    });
    h.command(cx, "edit.undo");
    h.session.read_with(cx, |s, _| {
        assert!(!s.ws.tree.contains(created_page), "one undo must remove the newly created page");
        assert!(s.ws.tree.node(h.a).text.starts_with("[[FreshPage"));
    });
    h.command(cx, "edit.redo");
    h.session.read_with(cx, |s, _| {
        assert!(s.ws.tree.contains(created_page));
        assert!(s.ws.tree.node(h.a).text.starts_with(&format!("[FreshPage](flowie:{created_page})")));
    });

    // 2. Renaming a target syncs default stem/full backlinks (even across empty intermediate text)
    //    while keeping custom aliases intact, and reverts atomically on undo.
    let (target, b_stem, b_full, b_alias) = h.session.update(cx, |s, cx| {
        let target = s.ws.tree.create_at(h.zoomed, 2, "Alpha: details");
        let b_stem = s.ws.tree.create_at(h.zoomed, 3, &format!("ref [Alpha](flowie:{target})"));
        let b_full = s.ws.tree.create_at(h.zoomed, 4, &format!("ref [Alpha: details](flowie:{target})"));
        let b_alias = s.ws.tree.create_at(h.zoomed, 5, &format!("ref [My Custom](flowie:{target})"));
        s.commit_structure(None, None, None, false, false, cx);
        (target, b_stem, b_full, b_alias)
    });
    cx.run_until_parked();
    h.window
        .update(cx, |_, window, cx| {
            h.page.update(cx, |p, cx| {
                p.start_edit(Target::Text(target), 0, window, cx);
                let len = p.edit_text(cx).len();
                // Clearing to empty must NOT rewrite backlinks to Untitled.
                p.replace_edit_text(0..len, "", false, cx);
            });
        })
        .unwrap();
    h.session.read_with(cx, |s, _| {
        assert_eq!(s.ws.tree.node(b_stem).text, format!("ref [Alpha](flowie:{target})"));
        assert_eq!(s.ws.tree.node(b_full).text, format!("ref [Alpha: details](flowie:{target})"));
    });
    h.page.update(cx, |p, cx| {
        p.replace_edit_text(0..0, "Beta: revised", false, cx);
    });
    h.session.read_with(cx, |s, _| {
        assert_eq!(s.ws.tree.node(b_stem).text, format!("ref [Beta](flowie:{target})"));
        assert_eq!(s.ws.tree.node(b_full).text, format!("ref [Beta: revised](flowie:{target})"));
        assert_eq!(s.ws.tree.node(b_alias).text, format!("ref [My Custom](flowie:{target})"));
    });
    h.command(cx, "edit.undo");
    h.session.read_with(cx, |s, _| {
        assert_eq!(s.ws.tree.node(target).text, "Alpha: details");
        assert_eq!(s.ws.tree.node(b_stem).text, format!("ref [Alpha](flowie:{target})"));
        assert_eq!(s.ws.tree.node(b_full).text, format!("ref [Alpha: details](flowie:{target})"));
    });

    // 3. Alias editor Enter submit and deferred Cmd+Enter via real keystrokes must not re-entrantly read TextField.
    let (alias_page, vcx) =
        cx.add_window_view(|_, cx| NodePage::new(h.session.clone(), h.page.read(cx).config.clone(), h.zoomed, Default::default(), cx));
    vcx.simulate_resize(gpui::size(gpui::px(800.), gpui::px(600.)));
    vcx.run_until_parked();
    alias_page.update_in(vcx, |p, window, cx| {
        let raw = format!("ref [Alpha](flowie:{target})");
        p.start_edit(Target::Text(b_stem), 4, window, cx);
        if let Some(e) = p.edit.as_mut() {
            e.sel = 4..raw.len();
        }
        let cap = p.selected_capsule(cx).unwrap();
        p.open_alias_editor(cap, gpui::point(gpui::px(10.), gpui::px(10.)), window, cx);
        let field = p.alias_editor.as_ref().unwrap().field.clone();
        field.update(cx, |f, cx| f.set_text("ShortAlias", false, cx));
    });
    vcx.run_until_parked();
    vcx.simulate_keystrokes("enter");
    vcx.run_until_parked();
    alias_page.read_with(vcx, |p, cx| {
        assert!(p.alias_editor.is_none());
        assert_eq!(h.session.read(cx).ws.tree.node(b_stem).text, format!("ref [ShortAlias](flowie:{target})"));
    });

    // Cmd+Enter commits via deferred callback without re-entrancy panic and activates the link.
    alias_page.update_in(vcx, |p, window, cx| {
        let cap = p.selected_capsule(cx).unwrap();
        p.open_alias_editor(cap, gpui::point(gpui::px(10.), gpui::px(10.)), window, cx);
        let field = p.alias_editor.as_ref().unwrap().field.clone();
        field.update(cx, |f, cx| f.set_text("CmdAlias", false, cx));
    });
    vcx.run_until_parked();
    let sec_enter = if cfg!(target_os = "macos") { "cmd-enter" } else { "ctrl-enter" };
    vcx.simulate_keystrokes(sec_enter);
    vcx.run_until_parked();
    alias_page.read_with(vcx, |p, cx| {
        assert!(p.alias_editor.is_none());
        assert_eq!(h.session.read(cx).ws.tree.node(b_stem).text, format!("ref [CmdAlias](flowie:{target})"));
    });
}

#[gpui::test]
fn mirror_content_kind_block_roots_iso_date_and_image_preview_caption(cx: &mut TestAppContext) {
    use flowie_core::BlockKind;

    assert!(super::editor_view::is_standalone_iso_date("2026-12-08"));
    assert!(!super::editor_view::is_standalone_iso_date("2026-99-99"));
    assert!(!super::editor_view::is_standalone_iso_date("2026-13-01"));
    assert!(!super::editor_view::is_standalone_iso_date("2026-00-01"));

    cx.update(|cx| crate::platform::install_platform(crate::platform::create_host(), cx));
    let h = Harness::new(cx);
    let (src, child, mirror) = h.session.update(cx, |s, cx| {
        let src = s.ws.tree.create_at(h.zoomed, 2, "let x = 1;");
        let child = s.ws.tree.create_at(src, 0, "projected child");
        s.ws.tree.set_kind(src, BlockKind::Code);
        let mirror = s.ws.tree.create_mirror(src, h.zoomed, 3).unwrap();
        // Simulate stale mirror record kind while source is Code.
        let mut stale = s.ws.tree.node(mirror).clone();
        stale.kind = BlockKind::Bullet;
        s.ws.tree.put(stale);
        s.commit_structure(None, None, None, false, false, cx);
        (src, child, mirror)
    });
    cx.run_until_parked();

    // Mirror resolves source kind (Code) and content; pasting multiline onto mirror does NOT delete it!
    h.edit(cx, Target::Text(mirror), 0..0);
    h.page.read_with(cx, |p, cx| {
        assert_eq!(p.edit_body_kind(cx), Some(BlockKind::Code));
        assert!(!p.edit_allows_inline_formatting(cx));
    });
    let clip = gpui::ClipboardItem::new_string("- one\n- two".to_string());
    h.page.update(cx, |p, cx| p.paste_clipboard_item(&clip, cx));
    assert!(h.session.read_with(cx, |s, _| s.ws.tree.contains(mirror)), "pasting multiline onto mirror must not delete it");

    // Block selection spanning a mirror and its projected child yields only `[mirror]` as root.
    let v_child = h.page.read_with(cx, |p, cx| {
        let tree = &h.session.read(cx).ws.tree;
        p.rows.iter().find(|r| r.id.is_virtual() && tree.resolve(r.id) == child).unwrap().id
    });
    h.page.update(cx, |p, cx| p.set_block_only(Some(BlockSel { anchor: mirror, head: v_child }), cx));
    assert_eq!(h.page.read_with(cx, |p, cx| p.block_roots(cx)), Some(vec![mirror]));

    // Toggle complete on mirror updates source completion.
    h.command(cx, "outline.complete");
    assert!(h.session.read_with(cx, |s, _| s.ws.tree.node(src).completed));

    // ImagePreviewModal resolves caption via source(mirror).
    let (img_src, img_mirror) = h.session.update(cx, |s, cx| {
        let img = s.ws.tree.create_at(h.zoomed, 4, "**Caption**");
        let mut n = s.ws.tree.node(img).clone();
        n.kind = BlockKind::Image;
        n.image = "fake.png".into();
        s.ws.tree.put(n);
        let m = s.ws.tree.create_mirror(img, h.zoomed, 5).unwrap();
        s.commit_structure(None, None, None, false, false, cx);
        (img, m)
    });
    let src_resolved = h.session.read_with(cx, |s, _| s.ws.tree.source(img_mirror));
    assert_eq!(src_resolved, img_src);
    assert_eq!(h.session.read_with(cx, |s, _| flowie_core::markup::plain_text(&s.ws.tree.content(img_mirror).text)), "Caption");
}

#[gpui::test]
fn multi_select_boundary_prechecks_prevent_partial_mutations(cx: &mut TestAppContext) {
    let h = Harness::new(cx);
    let (c, a1, a2) = h.session.update(cx, |s, cx| {
        let c = s.ws.tree.create_at(h.zoomed, 2, "third");
        let a1 = s.ws.tree.create_at(h.a, 0, "a1");
        let a2 = s.ws.tree.create_at(h.a, 1, "a2");
        s.commit_structure(None, None, None, false, false, cx);
        (c, a1, a2)
    });
    cx.run_until_parked();

    // 1. Indent `[a, b]` when `a` has no prev sibling -> complete no-op (`b` stays sibling of `a`).
    h.page.update(cx, |p, cx| p.set_block_only(Some(BlockSel { anchor: h.a, head: h.b }), cx));
    h.command(cx, "edit.indent");
    assert_eq!(h.session.read_with(cx, |s, _| s.ws.tree.children(h.zoomed).to_vec()), vec![h.a, h.b, c]);

    // 2. Outdent `[a2, b]` when `b` is at zoom floor -> complete no-op (`a2` stays under `a`).
    h.page.update(cx, |p, cx| p.set_block_only(Some(BlockSel { anchor: a2, head: h.b }), cx));
    h.command(cx, "edit.outdent");
    assert_eq!(h.session.read_with(cx, |s, _| s.ws.tree.children(h.a).to_vec()), vec![a1, a2]);

    // 3. Move up `[a, b]` at top of zoom -> no-op (`b` does NOT jump above `a`).
    h.page.update(cx, |p, cx| p.set_block_only(Some(BlockSel { anchor: h.a, head: h.b }), cx));
    h.command(cx, "outline.move_up");
    assert_eq!(h.session.read_with(cx, |s, _| s.ws.tree.children(h.zoomed).to_vec()), vec![h.a, h.b, c]);

    // 4. Move down `[b, c]` at bottom of zoom -> no-op (`b` does NOT jump below `c`).
    h.page.update(cx, |p, cx| p.set_block_only(Some(BlockSel { anchor: h.b, head: c }), cx));
    h.command(cx, "outline.move_down");
    assert_eq!(h.session.read_with(cx, |s, _| s.ws.tree.children(h.zoomed).to_vec()), vec![h.a, h.b, c]);

    // 5. Move down `[a1, a2]` across parent boundary into next sibling `b` moves both in order.
    h.page.update(cx, |p, cx| p.set_block_only(Some(BlockSel { anchor: a1, head: a2 }), cx));
    h.command(cx, "outline.move_down");
    assert_eq!(h.session.read_with(cx, |s, _| s.ws.tree.children(h.a).to_vec()), Vec::<NodeId>::new());
    assert_eq!(h.session.read_with(cx, |s, _| s.ws.tree.children(h.b).to_vec()), vec![a1, a2]);

    // 6. Move up `[a1, a2]` across parent boundary back into `a` moves both in order.
    h.page.update(cx, |p, cx| p.set_block_only(Some(BlockSel { anchor: a1, head: a2 }), cx));
    h.command(cx, "outline.move_up");
    assert_eq!(h.session.read_with(cx, |s, _| s.ws.tree.children(h.a).to_vec()), vec![a1, a2]);
    assert_eq!(h.session.read_with(cx, |s, _| s.ws.tree.children(h.b).to_vec()), Vec::<NodeId>::new());
}

#[gpui::test]
fn title_note_motion_code_guards_history_sealing_and_styled_word_edits(cx: &mut TestAppContext) {
    use flowie_core::BlockKind;

    cx.update(|cx| crate::platform::install_platform(crate::platform::create_host(), cx));
    let h = Harness::new(cx);

    // 1. Title note Down & PageUp / PageDown.
    h.session.update(cx, |s, cx| {
        s.ws.tree.set_note(h.zoomed, "page note");
        s.commit_structure(None, None, None, false, false, cx);
    });
    cx.run_until_parked();
    h.edit(cx, Target::Note(h.zoomed), 5..5);
    h.command(cx, "nav.page_up");
    assert_eq!(h.page.read_with(cx, |p, _| p.edit.as_ref().map(|e| (e.target, e.caret()))), Some((Target::Note(h.zoomed), 0)));
    h.command(cx, "edit.down");
    assert_eq!(h.page.read_with(cx, |p, _| p.edit_target()), Some(Target::Text(h.a)));
    h.edit(cx, Target::Note(h.zoomed), 2..2);
    h.command(cx, "nav.page_down");
    assert!(matches!(h.page.read_with(cx, |p, _| p.edit_target()), Some(Target::Text(id)) if id != h.zoomed));

    // 2. Code block guards: Text formatting blocked, Note formatting allowed.
    h.session.update(cx, |s, cx| {
        s.ws.tree.set_kind(h.a, BlockKind::Code);
        s.ws.tree.set_text(h.a, "fn main() {}");
        s.ws.tree.set_note(h.a, "code note");
        s.commit_structure(None, None, None, false, false, cx);
    });
    cx.run_until_parked();
    h.edit(cx, Target::Text(h.a), 3..7);
    h.page.read_with(cx, |p, cx| {
        assert!(!p.command_state(&CommandId::new("format.wrap"), &json!({"open": "**", "close": "**"}), cx).enabled);
        assert!(!p.command_state(&CommandId::new("format.color"), &json!({"color": "red"}), cx).enabled);
        assert!(!p.command_state(&CommandId::new("format.color_cycle"), &json!({}), cx).enabled);
    });
    h.page.update(cx, |p, cx| {
        p.wrap("**", "**", cx);
        p.insert_markdown_link(cx);
        p.set_color(Some(0), cx);
        p.cycle_color(cx);
    });
    assert_eq!(h.session.read_with(cx, |s, _| s.ws.tree.node(h.a).text.clone()), "fn main() {}");

    // Block-selected Code block ignores set_color.
    h.page.update(cx, |p, cx| p.set_block_only(Some(BlockSel { anchor: h.a, head: h.a }), cx));
    h.page.update(cx, |p, cx| p.set_color(Some(0), cx));
    assert_eq!(h.session.read_with(cx, |s, _| s.ws.tree.node(h.a).text.clone()), "fn main() {}");

    // Code block's Note still allows formatting!
    h.edit(cx, Target::Note(h.a), 0..4);
    h.page.read_with(cx, |p, cx| {
        assert!(p.command_state(&CommandId::new("format.wrap"), &json!({"open": "**", "close": "**"}), cx).enabled);
        assert!(p.command_state(&CommandId::new("format.color"), &json!({"color": "red"}), cx).enabled);
    });
    h.page.update(cx, |p, cx| p.wrap("**", "**", cx));
    assert_eq!(h.session.read_with(cx, |s, _| s.ws.tree.node(h.a).note.clone()), "**code** note");

    // FormatMenu consumes FormatMenuAllowsFormatting(false) and resets the one-shot flag.
    let cfg = h.page.read_with(cx, |p, _| p.config.clone());
    h.window
        .update(cx, |_, window, cx| {
            cx.set_global(crate::overlays::format_menu::FormatMenuAllowsFormatting(false));
            let code_menu = cx.new(|cx| {
                crate::overlays::format_menu::FormatMenu::new(cfg.clone(), gpui::point(gpui::px(0.), gpui::px(0.)), true, window, cx)
            });
            assert!(!code_menu.read(cx).allow_formatting);
            let default_menu = cx.new(|cx| {
                crate::overlays::format_menu::FormatMenu::new(cfg.clone(), gpui::point(gpui::px(0.), gpui::px(0.)), true, window, cx)
            });
            assert!(default_menu.read(cx).allow_formatting);
        })
        .unwrap();

    // 3. History sealing: typing immediately followed by wrap / cut / single-line paste never coalesces!
    h.session.update(cx, |s, cx| {
        s.ws.tree.set_text(h.b, "");
        s.commit_structure(None, None, None, false, false, cx);
    });
    h.window
        .update(cx, |_, window, cx| {
            h.page.update(cx, |p, cx| {
                p.start_edit(Target::Text(h.b), 0, window, cx);
                p.replace_edit_text(0..0, "hello", false, cx);
                if let Some(e) = p.edit.as_mut() {
                    e.sel = 0..5;
                }
                p.wrap("**", "**", cx);
            });
        })
        .unwrap();
    assert_eq!(h.session.read_with(cx, |s, _| s.ws.tree.node(h.b).text.clone()), "**hello**");
    h.command(cx, "edit.undo");
    assert_eq!(h.session.read_with(cx, |s, _| s.ws.tree.node(h.b).text.clone()), "hello", "wrap must be its own undo step");

    // Single-line paste must also seal from prior typing.
    h.page.update(cx, |p, cx| {
        p.replace_edit_text(5..5, " ", false, cx);
        p.paste_clipboard_item(&gpui::ClipboardItem::new_string("world".into()), cx);
    });
    assert_eq!(h.session.read_with(cx, |s, _| s.ws.tree.node(h.b).text.clone()), "hello world");
    h.command(cx, "edit.undo");
    assert_eq!(h.session.read_with(cx, |s, _| s.ws.tree.node(h.b).text.clone()), "hello ");

    // 4. Word motion skips `{red}` / `{/}` markers and styled delete_word_left preserves balance.
    h.session.update(cx, |s, cx| {
        s.ws.tree.set_text(h.b, "foo {red}bar{/} baz");
        s.commit_structure(None, None, None, false, false, cx);
    });
    let bar_start = "foo {red}".len();
    h.edit(cx, Target::Text(h.b), bar_start..bar_start);
    h.command(cx, "edit.word_left");
    assert_eq!(h.page.read_with(cx, |p, _| p.edit.as_ref().unwrap().caret()), 0, "word_left must skip {{red}}");
    h.command(cx, "edit.word_right"); // end of "foo"
    h.command(cx, "edit.word_right"); // end of "bar"
    assert_eq!(h.page.read_with(cx, |p, _| p.edit.as_ref().unwrap().caret()), "foo {red}bar".len());

    // delete_word_left at `{red}|bar{/}` at start of line -> no-op.
    h.session.update(cx, |s, cx| {
        s.ws.tree.set_text(h.b, "{red}bar{/}");
        s.commit_structure(None, None, None, false, false, cx);
    });
    h.edit(cx, Target::Text(h.b), 5..5);
    h.command(cx, "edit.delete_word");
    assert_eq!(h.session.read_with(cx, |s, _| s.ws.tree.node(h.b).text.clone()), "{red}bar{/}");

    // delete_word_left at `foo {red}|bar{/}` -> deletes `foo `, keeps `{red}|bar{/}`.
    h.session.update(cx, |s, cx| {
        s.ws.tree.set_text(h.b, "foo {red}bar{/}");
        s.commit_structure(None, None, None, false, false, cx);
    });
    h.edit(cx, Target::Text(h.b), 9..9);
    h.command(cx, "edit.delete_word");
    h.page.read_with(cx, |p, cx| {
        assert_eq!(h.session.read(cx).ws.tree.node(h.b).text, "{red}bar{/}");
        assert_eq!(p.edit.as_ref().unwrap().caret(), 5);
    });

    // delete_word_left at `foo {red}bar{/}|` -> removes entire `{red}bar{/}` leaving `foo `.
    h.session.update(cx, |s, cx| {
        s.ws.tree.set_text(h.b, "foo {red}bar{/}");
        s.commit_structure(None, None, None, false, false, cx);
    });
    let len = "foo {red}bar{/}".len();
    h.edit(cx, Target::Text(h.b), len..len);
    h.command(cx, "edit.delete_word");
    assert_eq!(h.session.read_with(cx, |s, _| s.ws.tree.node(h.b).text.clone()), "foo ");

    // delete_word_left at `foo {red}one two{/}|` -> deletes `two`, keeps `{/}` balanced.
    h.session.update(cx, |s, cx| {
        s.ws.tree.set_text(h.b, "foo {red}one two{/}");
        s.commit_structure(None, None, None, false, false, cx);
    });
    let len = "foo {red}one two{/}".len();
    h.edit(cx, Target::Text(h.b), len..len);
    h.command(cx, "edit.delete_word");
    assert_eq!(h.session.read_with(cx, |s, _| s.ws.tree.node(h.b).text.clone()), "foo {red}one {/}");
}

#[gpui::test]
fn zoom_clears_search_sticky_outdent_and_hide_completed_consistency(cx: &mut TestAppContext) {
    let h = Harness::new(cx);
    let (parent, child, sibling, completed_parent, completed_hit, q_row) = h.session.update(cx, |s, cx| {
        let parent = s.ws.tree.create_at(h.zoomed, 2, "target parent");
        let child = s.ws.tree.create_at(parent, 0, "plain child");
        let sibling = s.ws.tree.create_at(h.zoomed, 3, "after parent");
        let completed_parent = s.ws.tree.create_at(h.zoomed, 4, "done folder");
        s.ws.tree.set_completed(completed_parent, true);
        let completed_hit = s.ws.tree.create_at(completed_parent, 0, "target inside done");
        let q_row = s.ws.tree.create_at(h.zoomed, 5, "{{query target}}");
        s.commit_structure(None, None, None, false, false, cx);
        (parent, child, sibling, completed_parent, completed_hit, q_row)
    });
    cx.run_until_parked();

    // 1. Outdenting a non-matching child to depth 0 during search keeps it visible via search_sticky_nodes.
    h.page.update(cx, |p, cx| {
        p.set_query("target".into(), cx);
        p.toggle_fold(parent, cx);
    });
    h.edit(cx, Target::Text(child), 0..0);
    h.command(cx, "edit.outdent");
    h.page.update(cx, |p, cx| {
        p.set_edit_only(None, cx);
        p.refresh(false, cx);
    });
    h.page.read_with(cx, |p, _| {
        assert!(p.search_sticky_nodes.contains(&child));
        assert!(p.rows.iter().any(|r| r.id == child && r.depth == 0), "sticky outdented child stays visible");
    });

    // 2. Switching zoom clears query, search_field, highlight_terms, search_expanded, and search_sticky_nodes.
    h.window.update(cx, |_, window, cx| h.page.update(cx, |p, cx| p.open_zoom(parent, false, window, cx))).unwrap();
    h.page.read_with(cx, |p, cx| {
        assert!(p.query.is_empty());
        assert!(p.search_field.read(cx).text().is_empty());
        assert!(!p.search_open);
        assert!(p.highlight_terms.is_empty());
        assert!(p.search_expanded.is_empty());
        assert!(p.search_sticky_nodes.is_empty());
    });

    // 3. `toggle_complete` with `hide_completed = true` handles Target::Note and skips expanded children.
    h.window.update(cx, |_, window, cx| h.page.update(cx, |p, cx| p.open_zoom(h.zoomed, false, window, cx))).unwrap();
    let sub_child = h.session.update(cx, |s, cx| {
        let sc = s.ws.tree.create_at(parent, 0, "sub child");
        s.ws.tree.set_note(parent, "parent note");
        s.hide_completed = true;
        s.commit_structure(None, None, None, false, false, cx);
        sc
    });
    h.page.update(cx, |p, cx| p.refresh(false, cx));
    h.edit(cx, Target::Note(parent), 0..0);
    h.command(cx, "outline.complete");
    h.page.read_with(cx, |p, _| {
        assert_ne!(p.editing_node(), Some(sub_child), "must skip hidden child subtree");
        assert_eq!(p.editing_node(), Some(child), "must land on next visible sibling after subtree");
    });
    let _ = sibling;

    // 4. Inline query respects `hide_completed` (pruning completed subtrees) and shows them for `is:done`.
    h.page.read_with(cx, |p, cx| {
        let (hits, _) = p.eval_inline_query(q_row, "target", cx);
        assert!(!hits.contains(&completed_hit), "completed ancestor must hide descendant from inline query");
        let (done_hits, _) = p.eval_inline_query(q_row, "is:done", cx);
        assert!(done_hits.contains(&completed_parent));
    });
    h.session.update(cx, |s, cx| {
        s.toggle_hide_completed(cx);
    });
    cx.run_until_parked();
    h.page.read_with(cx, |p, cx| {
        let (hits, _) = p.eval_inline_query(q_row, "target", cx);
        assert!(hits.contains(&completed_hit), "toggling hide_completed off reveals completed subtree in inline query");
    });

    // 5. `save_search` emits no duplicate PageEvent::Toast (SessionEvent::Toast owns it).
    let page_toasts = std::rc::Rc::new(std::cell::Cell::new(0usize));
    let session_toasts = std::rc::Rc::new(std::cell::Cell::new(0usize));
    let pt = page_toasts.clone();
    let st = session_toasts.clone();
    let _subs = cx.update(|cx| {
        let s1 = cx.subscribe(&h.page, move |_, ev: &crate::pages::PageEvent, _| {
            if matches!(ev, crate::pages::PageEvent::Toast(_)) {
                pt.set(pt.get() + 1);
            }
        });
        let s2 = cx.subscribe(&h.session, move |_, ev: &crate::services::session::SessionEvent, _| {
            if matches!(ev, crate::services::session::SessionEvent::Toast(_)) {
                st.set(st.get() + 1);
            }
        });
        (s1, s2)
    });
    h.page.update(cx, |p, cx| {
        p.set_query("target".into(), cx);
        p.save_search(cx);
    });
    cx.run_until_parked();
    assert_eq!(page_toasts.get(), 0, "save_search must not emit a duplicate PageEvent::Toast");
    assert_eq!(session_toasts.get(), 1, "toggle_saved_search emits the single SessionEvent::Toast");
}

#[gpui::test]
fn repaired_math_warning_popover_renders_and_closes_on_delete(cx: &mut TestAppContext) {
    use super::popover::PopoverKind;
    use crate::text::rich::{self, Piece, Style};
    use gpui::{px, size};

    let raw = r"prefix $\frac{a}{b$ suffix".to_string();
    let session = cx.new(|_| DocumentSession::new(Workspace::new(Tree::new()), None, &[], None));
    let bullet = session.update(cx, |s, cx| {
        let id = s.ws.tree.create_at(ROOT, 0, &raw);
        s.commit_structure(None, None, None, false, false, cx);
        id
    });
    let config = cx.new(|_| ConfigStore::new(AppConfig::default()));
    let (page, cx) = cx.add_window_view(|_, cx| NodePage::new(session.clone(), config, ROOT, Default::default(), cx));
    cx.simulate_resize(size(px(900.), px(720.)));
    cx.run_until_parked();

    let (source, diagnostics) = {
        let theme = crate::ui::theme::Theme::light();
        let style = Style {
            theme: &theme,
            font: gpui::font(theme.fonts.content),
            color: theme.colors.text,
            completed: false,
            highlights: &[],
            code: false,
            overdue_before: None,
        };
        let (pieces, _) = rich::build_display(&raw, &style);
        pieces
            .into_iter()
            .find_map(|p| match p {
                Piece::Math { source, diagnostics, .. } => Some((source, diagnostics)),
                Piece::Text { .. } => None,
            })
            .expect("repaired math piece")
    };
    assert!(!diagnostics.is_empty());
    assert!(diagnostics.iter().all(|d| !d.message.trim().is_empty()));

    let kind = PopoverKind::MathError { anchor_node: Some(bullet), source, display: false, diagnostics, hard_error: None };

    page.update_in(cx, |p, window, cx| {
        p.popover.shot_open(kind.clone(), gpui::point(px(120.), px(120.)));
        assert!(p.popover.is_open(&kind));
        assert!(p.render_popover(window, cx).is_some());
        cx.notify();
    });
    cx.run_until_parked();

    session.update(cx, |s, cx| {
        s.ws.tree.trash(bullet);
        s.commit_structure(None, None, None, false, false, cx);
    });
    cx.run_until_parked();
    page.read_with(cx, |p, _| assert!(!p.popover.any_open()));
}

#[gpui::test]
fn compact_capture_bridges_tags_links_and_templates_from_reference_session(cx: &mut TestAppContext) {
    use super::inline::InlineExec;
    use super::popover::PopoverKind;
    use gpui::{px, size};

    let ref_session = cx.new(|_| DocumentSession::new(Workspace::new(Tree::new()), None, &[], None));
    let (project_node, tpl_node, tpl_c1, tpl_c2) = ref_session.update(cx, |s, cx| {
        let project = s.ws.tree.create_at(ROOT, 0, "Project Alpha #work #rust");
        let _child = s.ws.tree.create_at(project, 0, "Milestone 1 #work");
        let tpl = s.ws.tree.create_at(ROOT, 1, "Meeting Notes");
        let c1 = s.ws.tree.create_at(tpl, 0, "Agenda");
        let c2 = s.ws.tree.create_at(tpl, 1, "Action items");
        s.commit_structure(None, None, None, false, false, cx);
        s.toggle_template(tpl, cx);
        s.set_template_meta(tpl, "Meeting Notes", "mtg", cx);
        (project, tpl, c1, c2)
    });
    let (ref_rev_before, ref_len_before) = ref_session.read_with(cx, |s, _| (s.ws.tree.revision(), s.ws.tree.len()));

    let scratch_session = cx.new(|_| DocumentSession::new(Workspace::new(Tree::new()), None, &[], None));
    let (draft, seed_local) = scratch_session.update(cx, |s, cx| {
        let draft = s.ws.tree.create_at(ROOT, 0, "");
        let local = s.ws.tree.create_at(ROOT, 1, "Scratch note #work #localonly");
        s.commit_structure(None, None, None, false, false, cx);
        (draft, local)
    });
    let config = cx.new(|_| ConfigStore::new(AppConfig::default()));
    let (page, cx) = cx.add_window_view(|_, cx| {
        NodePage::new(scratch_session.clone(), config, ROOT, Default::default(), cx).with_compact_capture(ref_session.clone())
    });
    cx.simulate_resize(size(px(640.), px(420.)));
    cx.run_until_parked();

    // 1. `#tag` merges counts from reference_session and scratch session (count desc, tag asc).
    page.update_in(cx, |p, window, cx| {
        p.start_edit(Target::Text(draft), 0, window, cx);
        p.replace_edit_text(0..0, "#", false, cx);
        let entries = p.inline_entries(cx);
        let pairs: Vec<(String, String)> = entries.iter().map(|e| (e.label.clone(), e.detail.clone())).collect();
        assert_eq!(pairs, vec![("#work".into(), "3".into()), ("#localonly".into(), "1".into()), ("#rust".into(), "1".into())]);
        assert!(p.inline_confirm(Some(0), window, cx));
    });
    assert_eq!(scratch_session.read_with(cx, |s, _| s.ws.tree.node(draft).text.clone()), "#work ");

    // 2. `[[link]]` queries reference_session without offering LinkNewPage, and link preview works read-only.
    page.update_in(cx, |p, window, cx| {
        let end = p.edit_text(cx).len();
        p.replace_edit_text(end..end, "[[", false, cx);
        let q_start = p.edit_text(cx).len();
        p.replace_edit_text(q_start..q_start, "BrandNewMissing", false, cx);
        let missing_entries = p.inline_entries(cx);
        let no_new_page = missing_entries.iter().all(|e| !matches!(e.exec, InlineExec::LinkNewPage(_)));
        assert!(no_new_page);

        let cur_len = p.edit_text(cx).len();
        p.replace_edit_text(q_start..cur_len, "Proj", false, cx);
        let entries = p.inline_entries(cx);
        let has_project = entries.iter().any(|e| matches!(e.exec, InlineExec::LinkNode(id) if id == project_node));
        let still_no_new_page = entries.iter().all(|e| !matches!(e.exec, InlineExec::LinkNewPage(_)));
        assert!(has_project && still_no_new_page);
        assert!(p.inline_confirm(Some(0), window, cx));

        let kind = PopoverKind::Link(project_node);
        p.popover.shot_open(kind.clone(), gpui::point(px(100.), px(100.)));
        assert!(p.render_popover(window, cx).is_some());
        p.open_internal_link(project_node, window, cx);
        assert!(!p.popover.any_open());
        assert_eq!(p.zoom, ROOT);
    });
    let expected_link = format!("#work [Project Alpha #work #rust](flowie:{project_node})");
    assert_eq!(scratch_session.read_with(cx, |s, _| s.ws.tree.node(draft).text.clone()), expected_link);

    // 3. `/template` filters non-capture slash commands and expands detached items from reference_session.
    let tpl_slot = scratch_session.update(cx, |s, cx| {
        let id = s.ws.tree.create_at(ROOT, 2, "");
        s.commit_structure(None, None, None, false, false, cx);
        id
    });
    cx.run_until_parked();
    page.update_in(cx, |p, window, cx| {
        p.start_edit(Target::Text(tpl_slot), 0, window, cx);
        p.replace_edit_text(0..0, "/", false, cx);
        let all_slash = p.inline_entries(cx);
        let blocked_absent = all_slash.iter().all(|e| match &e.exec {
            InlineExec::Dispatch(bt) => !matches!(
                bt.simple_command_id(),
                Some(
                    "format.link"
                        | "outline.mirror"
                        | "outline.move_to"
                        | "nav.whats_new"
                        | "file.export_package"
                        | "outline.manage_templates"
                )
            ),
            _ => true,
        });
        assert!(blocked_absent);
        assert!(all_slash.iter().any(|e| matches!(e.exec, InlineExec::InsertTemplate(id) if id == tpl_node)));

        p.replace_edit_text(1..1, "mtg", false, cx);
        let matched = p.inline_entries(cx);
        assert!(matches!(matched.first().map(|e| &e.exec), Some(InlineExec::InsertTemplate(id)) if *id == tpl_node));
        assert!(p.inline_confirm(Some(0), window, cx));
    });
    cx.run_until_parked();

    let (scratch_children, scratch_texts): (Vec<NodeId>, Vec<String>) = scratch_session.read_with(cx, |s, _| {
        let kids = s.ws.tree.children(ROOT).to_vec();
        let texts = kids.iter().map(|&id| s.ws.tree.node(id).text.clone()).collect();
        (kids, texts)
    });
    assert_eq!(scratch_texts, vec![expected_link, "Scratch note #work #localonly".into(), "Agenda".into(), "Action items".into()]);
    assert!(scratch_children.contains(&draft) && scratch_children.contains(&seed_local));
    assert!(scratch_children.iter().all(|&id| id != tpl_node && id != tpl_c1 && id != tpl_c2));

    let (ref_rev_after, ref_len_after) = ref_session.read_with(cx, |s, _| (s.ws.tree.revision(), s.ws.tree.len()));
    assert_eq!(ref_rev_after, ref_rev_before);
    assert_eq!(ref_len_after, ref_len_before);
}

#[gpui::test]
fn newline_below_two_tall_display_formulas_does_not_scroll_upward(cx: &mut TestAppContext) {
    use gpui::{px, size, ListOffset};

    let aligned = r"$$\begin{aligned}\frac1{1-\frac13\mathrm{e}^{\mathrm{i}\theta}}& =\frac1{1-\frac13\cos(\theta)-\mathrm{i}\frac13\sin(\theta)}  \\&=\frac1{1-\frac13\cos(\theta)-\mathrm{i}\frac13\sin(\theta)}\cdot\frac{1-\frac13\cos(\theta)+\mathrm{i}\frac13\sin(\theta)}{1-\frac13\cos(\theta)+\mathrm{i}\frac13\sin(\theta)} \\&=\frac{1-\frac13\cos(\theta)+\mathrm{i}\frac13\sin(\theta)}{\left(1-\frac13\cos(\theta)\right)^2+\left(\frac13\sin(\theta)\right)^2} \\&=\frac{1-\frac13\cos(\theta)+\mathrm{i}\frac13\sin(\theta)}{1-\frac23\cos(\theta)+\frac19\cos^2(\theta)+\frac19\sin^2(\theta)} \\&=\frac{1-\frac13\cos(\theta)+\mathrm{i}\frac13\sin(\theta)}{1-\frac23\cos(\theta)+\frac19} \\&=\frac{9-3\cos(\theta)+\mathrm{i}3\sin(\theta)}{10-6\cos(\theta)} \\&=\frac{9-3\cos(\theta)}{10-6\cos(\theta)}+\mathrm{i}\frac{3\sin(\theta)}{10-6\cos(\theta)}.\end{aligned}$$";

    let mut tree = Tree::new();
    let _intro = tree.create_at(ROOT, 0, "Intro");
    let group = tree.create_at(ROOT, 1, "Formulas");
    let f1 = tree.create_at(group, 0, aligned);
    let _f2 = tree.create_at(group, 1, aligned);
    let b1 = tree.create_at(group, 2, "");
    let b2 = tree.create_at(group, 3, "");
    let _b3 = tree.create_at(group, 4, "");

    let session = cx.new(|_| DocumentSession::new(Workspace::new(tree), None, &[], None));
    let config = cx.new(|_| ConfigStore::new(AppConfig::default()));
    let (page, cx) = cx.add_window_view(|_, cx| NodePage::new(session, config, ROOT, Default::default(), cx));
    cx.simulate_resize(size(px(960.), px(720.)));
    cx.run_until_parked();

    // Measure initial rows and then scroll deep into the first tall formula so `b1` sits in the
    // middle of the viewport while `goal_top` for revealing `b1`/`b2` still falls earlier inside `f1`.
    let f1_ix = page.read_with(cx, |p, _| p.list_item(f1).unwrap());
    let f1_h = page.read_with(cx, |p, _| p.list.bounds_for_item(f1_ix).unwrap().size.height);
    assert!(f1_h > px(200.), "expected tall 7-line aligned formula, got {f1_h:?}");

    let pinned = ListOffset { item_ix: f1_ix, offset_in_item: f1_h - px(48.) };
    page.update(cx, |p, cx| {
        p.list.scroll_to(pinned);
        cx.notify();
    });
    cx.run_until_parked();

    let settled_top = page.read_with(cx, |p, _| {
        let view = p.list.viewport_bounds();
        let b1_bounds = p.list.bounds_for_item(p.list_item(b1).unwrap()).expect("b1 visible");
        assert!(b1_bounds.bottom() + px(80.) < view.bottom(), "b1 should sit well above the viewport bottom: {b1_bounds:?} vs {view:?}");
        p.list.logical_scroll_top()
    });
    assert_eq!(settled_top.item_ix, f1_ix);

    // Moving down across visible bullets and creating a new bullet below the two tall formulas
    // must keep the viewport steady rather than scrolling backward to pin the new row at the bottom.
    page.update_in(cx, |p, window, cx| {
        p.start_edit(Target::Text(b1), 0, window, cx);
    });
    cx.run_until_parked();
    assert_eq!(page.read_with(cx, |p, _| p.list.logical_scroll_top()), settled_top);

    page.update_in(cx, |p, window, cx| {
        p.down(window, cx);
    });
    cx.run_until_parked();
    assert_eq!(page.read_with(cx, |p, _| (p.editing_node(), p.list.logical_scroll_top())), (Some(b2), settled_top));

    page.update_in(cx, |p, window, cx| {
        p.newline(window, cx);
    });
    cx.run_until_parked();
    for _ in 0..10 {
        page.update(cx, |p, cx| {
            p.anims.clear();
            cx.notify();
        });
        cx.run_until_parked();
    }
    let after_newline = page.read_with(cx, |p, _| p.list.logical_scroll_top());
    assert_eq!(after_newline, settled_top, "creating a visible bullet below two tall formulas must not scroll upward");
}

#[gpui::test]
fn segmented_math_and_internal_link_caret_steps_never_skip_following_glyphs(cx: &mut TestAppContext) {
    use crate::text::editor::EditLayout;
    use gpui::{px, size};

    let mut tree = Tree::new();
    let target_a = tree.create_at(ROOT, 0, "测");
    let target_b = tree.create_at(ROOT, 1, "a");
    let link_a = format!("[测](flowie:{target_a})");
    let link_b = format!("[a](flowie:{target_b})");
    let prefix = "有点反直觉$a^{a^{a}}$ ";
    let raw = format!("{prefix}{link_a}222");
    let row = tree.create_at(ROOT, 2, &raw);
    let adj_raw = format!("$x${link_b}{link_a}22");
    let adj_row = tree.create_at(ROOT, 3, &adj_raw);

    let session = cx.new(|_| DocumentSession::new(Workspace::new(tree), None, &[], None));
    let config = cx.new(|_| ConfigStore::new(AppConfig::default()));
    let (page, cx) = cx.add_window_view(|_, cx| NodePage::new(session, config, ROOT, Default::default(), cx));
    cx.simulate_resize(size(px(960.), px(600.)));
    cx.run_until_parked();

    let painted_caret_x = |page: &Entity<NodePage>, cx: &mut gpui::VisualTestContext| -> (usize, gpui::Pixels) {
        page.read_with(cx, |p, app| {
            let e = p.edit.as_ref().expect("active edit");
            assert!(matches!(e.layout, Some(EditLayout::Segmented(_))), "expected folded math SegmentedLayout");
            let caret = e.caret();
            let map = p.edit_map(app);
            let (pt, _) = e.layout.as_ref().unwrap().position_for_raw(caret, &map).expect("caret position");
            (caret, pt.x)
        })
    };

    // Place caret right before `[测](flowie:...)` (past the space after `$a^{a^{a}}$`, so math is folded).
    let link_start = prefix.len();
    let link_end = link_start + link_a.len();
    page.update_in(cx, |p, window, cx| p.start_edit(Target::Text(row), link_start, window, cx));
    cx.run_until_parked();

    let mut positions = vec![painted_caret_x(&page, cx)];
    for _ in 0..4 {
        page.update_in(cx, |p, window, cx| p.right(window, cx));
        cx.run_until_parked();
        positions.push(painted_caret_x(&page, cx));
    }

    let expected_offsets = [link_start, link_end, link_end + 1, link_end + 2, link_end + 3];
    let actual_offsets: Vec<usize> = positions.iter().map(|(off, _)| *off).collect();
    assert_eq!(actual_offsets, expected_offsets);
    for pair in positions.windows(2) {
        assert!(
            pair[1].1 > pair[0].1 + px(2.),
            "painted caret x must strictly advance across link pill and each trailing '2': {positions:?}"
        );
    }

    // Also verify 1-byte link label + back-to-back internal links immediately after folded math.
    let b_start = "$x$".len();
    let b_end = b_start + link_b.len();
    let a_end = b_end + link_a.len();
    page.update_in(cx, |p, window, cx| p.start_edit(Target::Text(adj_row), b_end, window, cx));
    cx.run_until_parked();
    let (_, x_between_links) = painted_caret_x(&page, cx);
    page.update_in(cx, |p, window, cx| p.right(window, cx));
    cx.run_until_parked();
    let (off_after_second, x_after_second) = painted_caret_x(&page, cx);
    assert_eq!(off_after_second, a_end);
    assert!(x_after_second > x_between_links + px(2.));
    page.update_in(cx, |p, window, cx| p.right(window, cx));
    cx.run_until_parked();
    let (off_after_first_two, x_after_first_two) = painted_caret_x(&page, cx);
    assert_eq!(off_after_first_two, a_end + 1);
    assert!(x_after_first_two > x_after_second + px(2.));
}

#[gpui::test]
fn drag_move_after_bulk_expand_on_large_outline_stays_viewport_bounded(cx: &mut TestAppContext) {
    use gpui::{point, px, size};

    let mut tree = Tree::new();
    let bulk = tree.create_at(ROOT, 0, "Bulk");
    for i in 0..6_000 {
        tree.create_at(bulk, i, &format!("bulk row {i}"));
    }
    tree.set_collapsed(bulk, true);
    let journal = tree.create_at(ROOT, 1, "Journal");
    let first = tree.create_at(journal, 0, "first");
    let second = tree.create_at(journal, 1, "second");
    let dragged = tree.create_at(journal, 2, "dragged");

    let session = cx.new(|_| DocumentSession::new(Workspace::new(tree), None, &[], None));
    let config = cx.new(|_| ConfigStore::new(AppConfig::default()));
    let (page, cx) = cx.add_window_view(|_, cx| NodePage::new(session.clone(), config, ROOT, Default::default(), cx));
    cx.simulate_resize(size(px(960.), px(640.)));
    cx.run_until_parked();

    // Bulk-expand 6,000 rows (> LAZY_DISPLAY_POS_THRESHOLD) and draw a single frame at the trailing
    // Journal section so `DisplayPos` is still unindexed AND off-screen heights are still unrefined.
    page.update(cx, |p, cx| {
        p.toggle_fold(bulk, cx);
        p.anims.clear();
        p.list.scroll_to_end();
        cx.notify();
    });
    cx.update(|window, cx| {
        window.refresh();
        let _ = window.draw(cx);
    });

    let (first_bounds, dragged_bounds) = page.read_with(cx, |p, _| {
        assert!(p.display.len() > 6_000);
        assert!(p.heights.refined_count < p.display.len(), "off-screen heights must still be mid-refinement");
        let f_ix = p.list_item(first).expect("trailing visible row resolves in O(1) viewport window");
        let d_ix = p.list_item(dragged).expect("trailing dragged row resolves in O(1) viewport window");
        (p.list.bounds_for_item(f_ix).expect("first row mounted"), p.list.bounds_for_item(d_ix).expect("dragged row mounted"))
    });

    // Hovering inside `first`, moving onto the trailing footer area, and leaving the list viewport must
    // update and clear `drop` via viewport-bounded checks without scanning all 6,000 rows per event.
    let inside = point(first_bounds.left() + px(48.), first_bounds.top() + px(2.));
    page.update(cx, |p, cx| {
        p.update_drop_at_point(inside, &[dragged], cx);
    });
    assert!(page.read_with(cx, |p, _| p.drop.is_some()), "drop target stays active while pointer is over a visible row");

    let over_footer = point(first_bounds.left() + px(48.), dragged_bounds.bottom() + px(40.));
    page.update(cx, |p, cx| p.update_drop_at_point(over_footer, &[dragged], cx));
    assert!(page.read_with(cx, |p, _| p.drop.is_none()), "moving onto footer outside outline rows clears drop target");

    page.update(cx, |p, cx| p.update_drop_at_point(inside, &[dragged], cx));
    assert!(page.read_with(cx, |p, _| p.drop.is_some()));
    let outside_viewport = point(px(-10.), px(10.));
    page.update(cx, |p, cx| p.update_drop_at_point(outside_viewport, &[dragged], cx));
    assert!(page.read_with(cx, |p, _| p.drop.is_none()), "moving outside viewport clears drop target");

    // Re-hover above `first` and drop `dragged` before `first`.
    page.update(cx, |p, cx| {
        p.update_drop_at_point(inside, &[dragged], cx);
        p.perform_drop_nodes(None, &[dragged], cx);
    });
    cx.update(|window, cx| {
        window.refresh();
        let _ = window.draw(cx);
    });
    assert_eq!(session.read_with(cx, |s, _| s.ws.tree.children(journal).to_vec()), vec![dragged, first, second]);
}

#[gpui::test]
fn note_shift_vertical_selection_reaches_note_boundaries_without_block_escalation(cx: &mut TestAppContext) {
    use crate::ui::theme::ThemeRegistry;
    use gpui::{point, px, size, MouseButton};

    cx.update(|cx| {
        crate::platform::install_platform(crate::platform::create_host(), cx);
        ThemeRegistry::with_custom(&[]).install(cx);
    });

    let note_text = "first note line\nsecond note line";
    let mut tree = Tree::new();
    let a = tree.create_at(ROOT, 0, "first bullet");
    tree.set_note(a, note_text);
    let b = tree.create_at(ROOT, 1, "second bullet");

    let session = cx.new(|_| DocumentSession::new(Workspace::new(tree), None, &[], None));
    let config = cx.new(|_| ConfigStore::new(AppConfig::default()));
    let (page, cx) = cx.add_window_view(|_, cx| NodePage::new(session.clone(), config, ROOT, Default::default(), cx));
    cx.simulate_resize(size(px(800.), px(600.)));
    cx.run_until_parked();

    // 1. From line 2 of the note, Shift+Up moves to line 1, a second Shift+Up extends to offset 0,
    //    and a third Shift+Up stays inside the note instead of escalating to BlockSel.
    page.update_in(cx, |p, window, cx| p.start_edit(Target::Note(a), 20, window, cx));
    cx.run_until_parked();

    page.update(cx, |p, cx| p.select_up(cx));
    page.read_with(cx, |p, _| {
        let e = p.edit.as_ref().expect("still editing note");
        assert_eq!(e.target, Target::Note(a));
        assert!(e.layout.is_some(), "real note layout must be active");
        assert!(e.sel.start > 0 && e.sel.start < 15, "first Shift+Up lands on line 1 column: {:?}", e.sel);
        assert_eq!(e.sel.end, 20);
        assert!(e.reversed);
        assert!(p.block.is_none());
    });

    page.update(cx, |p, cx| p.select_up(cx));
    page.read_with(cx, |p, _| {
        let e = p.edit.as_ref().expect("still editing note");
        assert_eq!((e.target, e.sel.clone(), e.reversed), (Target::Note(a), 0..20, true));
        assert!(p.block.is_none());
    });

    page.update(cx, |p, cx| p.select_up(cx));
    page.read_with(cx, |p, _| {
        let e = p.edit.as_ref().expect("third Shift+Up stays in note");
        assert_eq!((e.target, e.sel.clone(), e.reversed), (Target::Note(a), 0..20, true));
        assert!(p.block.is_none());
    });

    // 2. Symmetrically from line 1, Shift+Down moves to line 2, a second Shift+Down extends to
    //    `note_text.len()`, and a third Shift+Down stays bounded inside the note.
    page.update_in(cx, |p, window, cx| p.start_edit(Target::Note(a), 4, window, cx));
    cx.run_until_parked();

    page.update(cx, |p, cx| p.select_down(cx));
    page.read_with(cx, |p, _| {
        let e = p.edit.as_ref().expect("still editing note");
        assert_eq!(e.sel.start, 4);
        assert!(e.sel.end > 16 && e.sel.end < note_text.len(), "first Shift+Down lands on line 2 column: {:?}", e.sel);
        assert!(!e.reversed);
        assert!(p.block.is_none());
    });

    page.update(cx, |p, cx| p.select_down(cx));
    page.read_with(cx, |p, _| {
        let e = p.edit.as_ref().expect("still editing note");
        assert_eq!((e.target, e.sel.clone(), e.reversed), (Target::Note(a), 4..note_text.len(), false));
        assert!(p.block.is_none());
    });

    page.update(cx, |p, cx| p.select_down(cx));
    page.read_with(cx, |p, _| {
        let e = p.edit.as_ref().expect("third Shift+Down stays in note");
        assert_eq!((e.target, e.sel.clone(), e.reversed), (Target::Note(a), 4..note_text.len(), false));
        assert!(p.block.is_none());
    });

    // 3. Mouse-dragging from inside a note across onto a neighbor bullet stays isolated inside the note.
    let (note_start, b_center) = page.read_with(cx, |p, _| {
        let nb = p.edit.as_ref().and_then(|e| e.bounds).expect("note editor bounds");
        let b_ix = p.list_item(b).expect("row b mounted");
        let bb = p.list.bounds_for_item(b_ix).expect("row b bounds");
        (point(nb.left() + px(12.), nb.top() + px(4.)), bb.center())
    });
    cx.simulate_mouse_down(note_start, MouseButton::Left, Default::default());
    cx.simulate_mouse_move(b_center, MouseButton::Left, Default::default());
    cx.simulate_mouse_up(b_center, MouseButton::Left, Default::default());
    page.read_with(cx, |p, _| {
        assert_eq!(p.edit_target(), Some(Target::Note(a)));
        assert!(p.block.is_none(), "mouse drag originating in a note must not escalate to multi-row BlockSel");
    });
}

#[gpui::test]
fn drag_hit_testing_narrow_column_margins_updates_without_freezing(cx: &mut TestAppContext) {
    use crate::config::ContentWidth;
    use gpui::{point, px, size};

    let mut tree = Tree::new();
    let a = tree.create_at(ROOT, 0, "a");
    let a1 = tree.create_at(a, 0, "a1");
    let b = tree.create_at(ROOT, 1, "b");
    let dragged = tree.create_at(ROOT, 2, "dragged");

    let session = cx.new(|_| DocumentSession::new(Workspace::new(tree), None, &[], None));
    let mut cfg = AppConfig::default();
    cfg.content_width = ContentWidth::Narrow;
    let config = cx.new(|_| ConfigStore::new(cfg));
    let (page, cx) = cx.add_window_view(|_, cx| NodePage::new(session.clone(), config, ROOT, Default::default(), cx));
    cx.simulate_resize(size(px(1280.), px(640.)));
    cx.run_until_parked();

    let (a1_bounds, b_bounds) = page.read_with(cx, |p, _| {
        let a1_ix = p.list_item(a1).expect("a1 mounted");
        let b_ix = p.list_item(b).expect("b mounted");
        (p.list.bounds_for_item(a1_ix).unwrap(), p.list.bounds_for_item(b_ix).unwrap())
    });

    // Moving horizontally into the left side margin (x = 40 < col_left = 300) clamps to depth 0.
    let left_margin_below_a1 = point(px(40.), a1_bounds.bottom() - px(2.));
    page.update(cx, |p, cx| p.update_drop_at_point(left_margin_below_a1, &[dragged], cx));
    let drop_left = page.read_with(cx, |p, _| p.drop.expect("drop target in left margin"));
    assert_eq!((drop_left.node, drop_left.below, drop_left.depth), (a1, true, 0));

    // Moving into the right side margin (x = 1200 > col_left + 680 = 980) updates & clamps to depth 2 (child of a1).
    let right_margin_below_a1 = point(px(1200.), a1_bounds.bottom() - px(2.));
    page.update(cx, |p, cx| p.update_drop_at_point(right_margin_below_a1, &[dragged], cx));
    let drop_right = page.read_with(cx, |p, _| p.drop.expect("drop target in right margin"));
    assert_eq!((drop_right.node, drop_right.below, drop_right.depth), (a1, true, 2));

    // Moving vertically onto `b` while still in the right side margin updates to `b` instead of freezing on `a1`.
    let right_margin_over_b = point(px(1200.), b_bounds.top() + px(2.));
    page.update(cx, |p, cx| p.update_drop_at_point(right_margin_over_b, &[dragged], cx));
    let drop_b = page.read_with(cx, |p, _| p.drop.expect("drop target on b from right margin"));
    assert_eq!(drop_b.node, b);
    assert!(!drop_b.below);
}

#[gpui::test]
fn drag_multi_row_block_sel_and_unselected_drag_preserve_invariants(cx: &mut TestAppContext) {
    use gpui::{point, px, size};

    let mut tree = Tree::new();
    let a = tree.create_at(ROOT, 0, "a");
    let b1 = tree.create_at(ROOT, 1, "b1");
    let b2 = tree.create_at(ROOT, 2, "b2");
    let b3 = tree.create_at(ROOT, 3, "b3");
    let c = tree.create_at(ROOT, 4, "c");
    let target = tree.create_at(ROOT, 5, "target");

    let mut ws = Workspace::new(tree);
    ws.commit_with_imports(None, None, None);
    let session = cx.new(|_| DocumentSession::new(ws, None, &[], None));
    let config = cx.new(|_| ConfigStore::new(AppConfig::default()));
    let (page, cx) = cx.add_window_view(|_, cx| NodePage::new(session.clone(), config, ROOT, Default::default(), cx));
    cx.simulate_resize(size(px(960.), px(640.)));
    cx.run_until_parked();

    let a_bounds = page.read_with(cx, |p, _| {
        let ix = p.list_item(a).unwrap();
        p.list.bounds_for_item(ix).unwrap()
    });

    // Select [b1..b3] and verify DragNode payload captures all 3 in order.
    page.update(cx, |p, cx| {
        p.set_block_only(Some(BlockSel { anchor: b1, head: b3 }), cx);
        let drag = p.make_drag_node(b2, "b2".into(), cx);
        assert_eq!(drag.session, p.session.entity_id());
        assert_eq!(drag.ids(), &[b1, b2, b3]);
        assert_eq!(drag.count(), 3);

        let top_of_a = point(px(220.), a_bounds.top() + px(2.));
        p.update_drop_for_drag(&drag, top_of_a, cx);
        p.perform_drop_drag(&drag, cx);
    });
    cx.run_until_parked();

    assert_eq!(session.read_with(cx, |s, _| s.ws.tree.children(ROOT).to_vec()), vec![b1, b2, b3, a, c, target]);
    assert_eq!(page.read_with(cx, |p, _| p.block), Some(BlockSel { anchor: b1, head: b3 }));

    // Single undo step reverts all 3 moved bullets together.
    cx.update(|window, cx| {
        page.update(cx, |p, cx| p.handle_command(&CommandId::new("edit.undo"), &serde_json::json!({}), window, cx).unwrap());
    });
    cx.run_until_parked();
    assert_eq!(session.read_with(cx, |s, _| s.ws.tree.children(ROOT).to_vec()), vec![a, b1, b2, b3, c, target]);

    // Dragging an unselected bullet `c` clears existing `BlockSel` without tearing selection.
    let a_bounds = page.read_with(cx, |p, _| {
        let ix = p.list_item(a).unwrap();
        p.list.bounds_for_item(ix).unwrap()
    });
    page.update(cx, |p, cx| {
        p.set_block_only(Some(BlockSel { anchor: b1, head: b3 }), cx);
        let drag = p.make_drag_node(c, "c".into(), cx);
        assert_eq!(drag.ids(), &[c]);
        assert_eq!(drag.count(), 1);

        let top_of_a = point(px(220.), a_bounds.top() + px(2.));
        p.update_drop_for_drag(&drag, top_of_a, cx);
        p.perform_drop_drag(&drag, cx);
    });
    cx.run_until_parked();

    assert_eq!(session.read_with(cx, |s, _| s.ws.tree.children(ROOT).to_vec()), vec![c, a, b1, b2, b3, target]);
    assert_eq!(page.read_with(cx, |p, _| p.block), None);
}

#[gpui::test]
fn drag_guards_reject_search_foreign_session_and_heal_stale_drop(cx: &mut TestAppContext) {
    use super::structure::DragNode;
    use gpui::{point, px, size, MouseButton};

    let mut tree = Tree::new();
    let a = tree.create_at(ROOT, 0, "alpha");
    let b = tree.create_at(ROOT, 1, "beta");

    let mut ws = Workspace::new(tree);
    ws.commit_with_imports(None, None, None);
    let session = cx.new(|_| DocumentSession::new(ws, None, &[], None));
    let foreign_session = cx.new(|_| DocumentSession::new(Workspace::new(Tree::new()), None, &[], None));
    let config = cx.new(|_| ConfigStore::new(AppConfig::default()));
    let (page, cx) = cx.add_window_view(|_, cx| NodePage::new(session.clone(), config, ROOT, Default::default(), cx));
    cx.simulate_resize(size(px(960.), px(640.)));
    cx.run_until_parked();

    let (a_center, b_bullet) = page.read_with(cx, |p, cx| {
        let view = p.list.viewport_bounds();
        let list_w = f32::from(view.size.width);
        let max_w = p.config.read(cx).config().content_width.max_px();
        let col_left = match max_w {
            Some(max) if list_w > max => f32::from(view.left()) + (list_w - max) * 0.5,
            _ => f32::from(view.left()),
        };
        let a_bounds = p.list.bounds_for_item(p.list_item(a).unwrap()).unwrap();
        let b_bounds = p.list.bounds_for_item(p.list_item(b).unwrap()).unwrap();
        let b_bullet = point(px(col_left + crate::pages::PAD_X + 9.0), b_bounds.center().y);
        (a_bounds.center(), b_bullet)
    });

    // 1. Stale `p.drop` (both bare `p.drop` and cancelled GPUI drag) self-heals to `None` on next render when `!cx.has_active_drag()`.
    page.update(cx, |p, _| {
        p.drop = Some(super::structure::DropTarget { node: a, below: false, depth: 0, parent: ROOT, index: 0 });
    });
    assert!(!cx.read(|cx| cx.has_active_drag()));
    cx.update(|window, cx| {
        window.refresh();
        let _ = window.draw(cx);
    });
    assert!(page.read_with(cx, |p, _| p.drop.is_none() && p.drag_state.is_none()));

    // Start a real GPUI drag on `b`, hover `a`, then stop active drag (simulating Escape / window deactivation).
    cx.simulate_mouse_down(b_bullet, MouseButton::Left, Default::default());
    cx.simulate_mouse_move(b_bullet + point(px(10.), px(0.)), MouseButton::Left, Default::default());
    cx.simulate_mouse_move(a_center, MouseButton::Left, Default::default());
    assert!(cx.read(|cx| cx.has_active_drag()));
    assert!(page.read_with(cx, |p, _| p.drop.is_some()));
    cx.update(|window, cx| {
        cx.stop_active_drag(window);
        window.refresh();
        let _ = window.draw(cx);
    });
    assert!(!cx.read(|cx| cx.has_active_drag()));
    assert!(page.read_with(cx, |p, _| p.drop.is_none() && p.drag_state.is_none()));

    // Right-click during an active drag cancels the drag without triggering `on_drop`.
    let rev_before = session.read_with(cx, |s, _| s.ws.tree.revision());
    cx.simulate_mouse_down(b_bullet, MouseButton::Left, Default::default());
    cx.simulate_mouse_move(b_bullet + point(px(10.), px(0.)), MouseButton::Left, Default::default());
    cx.simulate_mouse_move(a_center, MouseButton::Left, Default::default());
    assert!(cx.read(|cx| cx.has_active_drag()));
    assert!(page.read_with(cx, |p, _| p.drop.is_some()));
    cx.simulate_mouse_down(a_center, MouseButton::Right, Default::default());
    cx.simulate_mouse_up(a_center, MouseButton::Right, Default::default());
    assert!(!cx.read(|cx| cx.has_active_drag()));
    assert!(page.read_with(cx, |p, _| p.drop.is_none() && p.drag_state.is_none()));
    assert_eq!(session.read_with(cx, |s, _| s.ws.tree.revision()), rev_before);

    // 2. Foreign-session `DragNode` guard ignores & clears `p.drop`.
    let foreign_id = foreign_session.entity_id();
    page.update(cx, |p, cx| {
        p.update_drop_at_point(a_center, &[b], cx);
        assert!(p.drop.is_some());
        let foreign_drag = DragNode::eager(foreign_id, b, vec![b], "b");
        p.update_drop_for_drag(&foreign_drag, a_center, cx);
        assert!(p.drop.is_none(), "foreign drag session must clear drop target");

        p.update_drop_at_point(a_center, &[b], cx);
        assert!(p.drop.is_some());
        p.perform_drop_nodes(Some(foreign_id), &[b], cx);
        assert!(p.drop.is_none(), "foreign perform_drop_nodes must clear drop target");
    });
    assert_eq!(session.read_with(cx, |s, _| s.ws.tree.revision()), rev_before);

    // 3. Search-mode guard refuses to set `p.drop`.
    page.update(cx, |p, cx| p.set_query("alpha".into(), cx));
    cx.update(|window, cx| {
        window.refresh();
        let _ = window.draw(cx);
    });
    page.update(cx, |p, cx| {
        p.update_drop_at_point(a_center, &[b], cx);
        assert!(p.drop.is_none(), "search mode must refuse to set drop target");
    });
}

#[gpui::test]
fn external_typing_takes_content_fast_path_and_structural_edit_refreshes(cx: &mut TestAppContext) {
    let mut tree = Tree::new();
    let a = tree.create_at(ROOT, 0, "short a");
    let b = tree.create_at(ROOT, 1, "short b");
    let mut ws = Workspace::new(tree);
    ws.commit_with_imports(None, None, None);

    let session = cx.new(|_| DocumentSession::new(ws, None, &[], None));
    let config = cx.new(|_| ConfigStore::new(AppConfig::default()));
    let page_a = cx.new(|cx| NodePage::new(session.clone(), config.clone(), ROOT, Default::default(), cx));
    let win_b = cx.add_window(|_, cx| NodePage::new(session.clone(), config, ROOT, Default::default(), cx));
    let page_b = cx.update(|cx| win_b.entity(cx).unwrap());
    cx.run_until_parked();

    // Settle heights on page_b and record baseline metrics.
    win_b
        .update(cx, |p, w, cx| {
            p.sync_heights(600., w, cx);
            while p.heights.refined_count < p.display.len() {
                p.sync_heights(600., w, cx);
            }
        })
        .unwrap();
    let rows_gen_before = page_b.read_with(cx, |p, _| p.rows_gen);
    let height_a_before = page_b.read_with(cx, |p, _| p.heights.cached_height(a, 0).expect("a height cached"));
    let height_b_before = page_b.read_with(cx, |p, _| p.heights.cached_height(b, 0).expect("b height cached"));

    // Pure text edit in page_a must update page_b via the O(1) content fast-path without re-flattening.
    let long = "wrapping word ".repeat(80);
    page_a.update(cx, |p, cx| {
        p.set_edit_only(Some(Edit::new(Target::Text(a), 0)), cx);
        p.replace_edit_text(0..0, &long, false, cx);
    });
    cx.run_until_parked();

    page_b.read_with(cx, |p, _| {
        assert_eq!(p.rows_gen, rows_gen_before, "pure content edit must skip full flatten on peer NodePage");
        assert!(!p.heights.dirty, "pure content edit must not invalidate full height table");
    });
    win_b.update(cx, |p, w, cx| p.sync_heights(600., w, cx)).unwrap();
    let height_a_after = page_b.read_with(cx, |p, _| p.heights.cached_height(a, 0).expect("a height re-predicted"));
    let height_b_after = page_b.read_with(cx, |p, _| p.heights.cached_height(b, 0).expect("b height preserved"));
    assert!(height_a_after > height_a_before, "edited row height must grow after invalidation");
    assert_eq!(height_b_after, height_b_before, "unedited sibling height must stay intact");

    // Structural edit in page_a must increment rows_gen on page_b and keep existing rows refined.
    let c = page_a.update(cx, |p, cx| {
        let id = p.session.update(cx, |s, _| s.ws.tree.create_after(a, "created sibling"));
        p.set_edit_only(Some(Edit::new(Target::Text(id), 0)), cx);
        p.commit_structure(None, false, cx);
        id
    });
    cx.run_until_parked();

    page_b.read_with(cx, |p, _| {
        assert!(p.rows_gen > rows_gen_before, "structural edit must refresh rows on peer NodePage");
        assert!(p.row_index(c).is_some(), "newly created sibling must appear in peer NodePage");
        assert!(p.heights.refined_count >= 2, "local structural splice must keep existing rows refined");
    });
}

#[gpui::test]
fn a_mirror_away_from_the_edit_keeps_structural_edits_incremental(cx: &mut TestAppContext) {
    use flowie_core::{flatten_mapped, ViewOptions};

    let mut tree = Tree::new();
    let mut articles = Vec::new();
    for i in 0..4 {
        let a = tree.create_at(ROOT, i, &format!("Article {i}"));
        tree.create_at(a, 0, &format!("Child {i}"));
        articles.push(a);
    }
    // A mirror under a folded article, as the tutorial keeps one: no mirror row shows.
    let holder = articles[3];
    tree.create_mirror(articles[0], holder, 1).unwrap();
    tree.set_collapsed(holder, true);
    let mut ws = Workspace::new(tree);
    ws.commit_with_imports(None, None, None);

    let session = cx.new(|_| DocumentSession::new(ws, None, &[], None));
    let config = cx.new(|_| ConfigStore::new(AppConfig::default()));
    let (page, cx) = cx.add_window_view(|_, cx| NodePage::new(session.clone(), config, ROOT, Default::default(), cx));
    cx.simulate_resize(gpui::size(gpui::px(960.), gpui::px(640.)));
    cx.run_until_parked();
    assert!(page.read_with(cx, |p, _| p.virtual_rows.is_empty()));

    let edit = |cx: &mut gpui::VisualTestContext, change: &dyn Fn(&mut Tree)| {
        session.update(cx, |s, _| {
            change(&mut s.ws.tree);
            let changes = s.ws.tree.journal().to_vec();
            s.ws.commit_with_imports(None, None, None);
            changes
        })
    };
    let matches_flatten = |cx: &mut gpui::VisualTestContext| {
        page.read_with(cx, |p, cx| {
            let s = p.session.read(cx);
            let opts = ViewOptions { hide_completed: s.hide_completed, ..Default::default() };
            p.rows == flatten_mapped(&s.ws.tree, p.zoom, &opts).0
        })
    };

    let child = session.read_with(cx, |s, _| s.ws.tree.children(articles[1])[0]);
    let changes = edit(cx, &|t| {
        t.create_after(child, "new");
    });
    assert!(page.update(cx, |p, cx| p.try_incremental_outline_refresh(&changes, false, cx)), "spliced");
    assert!(matches_flatten(cx));

    // Unfolding the article that holds the mirror would bring its rows in: read the page again.
    let changes = edit(cx, &|t| t.set_collapsed(holder, false));
    assert!(!page.update(cx, |p, cx| p.try_incremental_outline_refresh(&changes, false, cx)));
}

#[gpui::test]
fn edits_from_outside_the_page_splice_its_rows(cx: &mut TestAppContext) {
    use flowie_core::{flatten_mapped, ViewOptions};

    let mut tree = Tree::new();
    let mut articles = Vec::new();
    for i in 0..6 {
        let a = tree.create_at(ROOT, i, &format!("Article {i}"));
        tree.create_at(a, 0, &format!("Child {i}"));
        articles.push(a);
    }
    let mut ws = Workspace::new(tree);
    ws.commit_with_imports(None, None, None);

    let session = cx.new(|_| DocumentSession::new(ws, None, &[], None));
    let config = cx.new(|_| ConfigStore::new(AppConfig::default()));
    let (page, cx) = cx.add_window_view(|_, cx| NodePage::new(session.clone(), config, ROOT, Default::default(), cx));
    cx.simulate_resize(gpui::size(gpui::px(960.), gpui::px(640.)));
    cx.run_until_parked();

    // What the agent and imports do: change the tree, then commit with no page as the origin.
    let external = |cx: &mut gpui::VisualTestContext, label: &str, change: &dyn Fn(&mut Tree)| {
        let before = page.read_with(cx, |p, _| p.full_refreshes);
        session.update(cx, |s, cx| {
            change(&mut s.ws.tree);
            s.commit_structure(None, None, None, false, false, cx);
        });
        cx.run_until_parked();
        page.read_with(cx, |p, cx| {
            let s = p.session.read(cx);
            let opts = ViewOptions { hide_completed: s.hide_completed, ..Default::default() };
            assert_eq!(p.rows, flatten_mapped(&s.ws.tree, p.zoom, &opts).0, "{label}: rows diverged from a fresh flatten");
            assert_eq!(p.full_refreshes, before, "{label}: spliced, not read again");
        });
    };

    let child = session.read_with(cx, |s, _| s.ws.tree.children(articles[2])[0]);
    external(cx, "create", &|t| {
        t.create_after(child, "from the agent");
    });
    external(cx, "move", &|t| {
        t.move_to(child, articles[4], 0);
    });
    external(cx, "fold", &|t| t.set_collapsed(articles[1], true));
    external(cx, "trash", &|t| {
        t.trash(articles[3]);
    });
}

#[gpui::test]
fn incremental_outline_splice_matches_fresh_flatten_and_keeps_leaving_invariants(cx: &mut TestAppContext) {
    use flowie_core::{flatten_mapped, ViewOptions};

    let mut tree = Tree::new();
    let mut articles = Vec::new();
    for i in 0..8 {
        let a = tree.create_at(ROOT, i, &format!("Article {i}"));
        let c1 = tree.create_at(a, 0, &format!("Child {i}.1"));
        let _gc1 = tree.create_at(c1, 0, &format!("Grandchild {i}.1.1"));
        let _c2 = tree.create_at(a, 1, &format!("Child {i}.2"));
        articles.push(a);
    }
    let mut ws = Workspace::new(tree);
    ws.commit_with_imports(None, None, None);

    let session = cx.new(|_| DocumentSession::new(ws, None, &[], None));
    let config = cx.new(|_| ConfigStore::new(AppConfig::default()));
    let (page, cx) = cx.add_window_view(|_, cx| NodePage::new(session.clone(), config, ROOT, Default::default(), cx));
    cx.simulate_resize(gpui::size(gpui::px(960.), gpui::px(640.)));
    cx.run_until_parked();

    let assert_invariants = |cx: &mut gpui::VisualTestContext, label: &str| {
        page.read_with(cx, |p, cx| {
            let s = p.session.read(cx);
            let opts = ViewOptions { hide_completed: s.hide_completed, ..Default::default() };
            let (expected, _) = flatten_mapped(&s.ws.tree, p.zoom, &opts);
            assert_eq!(p.rows, expected, "{label}: rows diverged from fresh flatten_mapped");

            let live_display: Vec<_> = p.display.iter().filter(|d| !d.leaving).map(|d| d.row).collect();
            assert_eq!(live_display, p.rows, "{label}: live display rows diverged from rows");

            let actual_leaving: Vec<usize> = p.display.iter().enumerate().filter(|(_, d)| d.leaving).map(|(i, _)| i).collect();
            assert_eq!(p.leaving_indices, actual_leaving, "{label}: leaving_indices out of sync");
            assert_eq!(p.list.item_count(), p.display.len() + super::HEAD + 1, "{label}: ListState count mismatch");
        });
    };

    assert_invariants(cx, "initial");

    // 1. Create after a mid child.
    let mid = articles[4];
    let mid_c1 = session.read_with(cx, |s, _| s.ws.tree.children(mid)[0]);
    let created = page.update(cx, |p, cx| {
        let id = p.session.update(cx, |s, _| s.ws.tree.create_after(mid_c1, "created"));
        p.set_edit_only(Some(Edit::new(Target::Text(id), 0)), cx);
        p.commit_structure(None, false, cx);
        id
    });
    assert_invariants(cx, "create_after");

    // 2. Move down & move up.
    page.update(cx, |p, cx| {
        p.set_edit_only(Some(Edit::new(Target::Text(created), 0)), cx);
        p.move_down(cx);
    });
    assert_invariants(cx, "move_down");
    page.update(cx, |p, cx| {
        p.move_up(cx);
    });
    assert_invariants(cx, "move_up");

    // 3. Indent & outdent.
    cx.update(|window, cx| {
        page.update(cx, |p, cx| p.indent(window, cx));
    });
    assert_invariants(cx, "indent");
    page.update(cx, |p, cx| p.outdent(cx));
    assert_invariants(cx, "outdent");

    // 4. Rapid collapse -> expand while leaving animations are still active (no duplicate rows).
    page.update(cx, |p, cx| {
        p.set_edit_only(Some(Edit::new(Target::Text(mid), 0)), cx);
        p.set_fold(true, cx);
    });
    assert_invariants(cx, "collapse mid");
    assert!(page.read_with(cx, |p, _| !p.leaving_indices.is_empty()), "collapse should start leave animations");
    page.update(cx, |p, cx| {
        p.set_edit_only(Some(Edit::new(Target::Text(mid), 0)), cx);
        p.set_fold(false, cx);
    });
    assert_invariants(cx, "rapid expand mid while leaving");
    assert!(page.read_with(cx, |p, _| p.leaving_indices.is_empty()), "rapid expand must absorb leaving rows without duplicates");

    // 5. Consecutive deletes in distant regions while earlier leaving rows are still active.
    let first_del = articles[6];
    let second_del = articles[1];
    page.update(cx, |p, cx| {
        p.set_edit_only(Some(Edit::new(Target::Text(first_del), 0)), cx);
        p.delete_node(cx);
    });
    assert_invariants(cx, "first distant delete");
    page.update(cx, |p, cx| {
        p.set_edit_only(Some(Edit::new(Target::Text(second_del), 0)), cx);
        p.delete_node(cx);
    });
    assert_invariants(cx, "second distant delete");
    assert_eq!(page.read_with(cx, |p, _| p.leaving_indices.len()), 2, "both distant leave animations must remain tracked");

    // Also collapse two distant surviving articles to create multi-row leaving runs across a wide gap.
    let far_collapse_a = articles[5];
    let far_collapse_b = articles[0];
    page.update(cx, |p, cx| {
        p.set_edit_only(Some(Edit::new(Target::Text(far_collapse_a), 0)), cx);
        p.set_fold(true, cx);
        p.set_edit_only(Some(Edit::new(Target::Text(far_collapse_b), 0)), cx);
        p.set_fold(true, cx);
    });
    assert_invariants(cx, "two distant multi-row collapses while delete leaves active");
    assert_eq!(page.read_with(cx, |p, _| p.leaving_indices.len()), 8, "all distant leaving rows must stay tracked across splices");

    // Expire leaving animations via tick and verify clean removal across distant runs.
    page.update(cx, |p, cx| {
        p.anims.clear();
        p.tick(cx);
    });
    assert_invariants(cx, "post-tick cleanup");
    assert!(page.read_with(cx, |p, _| p.leaving_indices.is_empty()));

    // Restore collapsed articles before testing undo/redo of the deletes.
    page.update(cx, |p, cx| {
        p.set_edit_only(Some(Edit::new(Target::Text(far_collapse_b), 0)), cx);
        p.set_fold(false, cx);
        p.set_edit_only(Some(Edit::new(Target::Text(far_collapse_a), 0)), cx);
        p.set_fold(false, cx);
    });
    assert_invariants(cx, "expand restored articles");

    // 6. Structural undo & redo.
    cx.update(|window, cx| {
        page.update(cx, |p, cx| p.handle_command(&CommandId::new("edit.undo"), &serde_json::json!({}), window, cx).unwrap());
    });
    assert_invariants(cx, "undo delete");
    cx.update(|window, cx| {
        page.update(cx, |p, cx| p.handle_command(&CommandId::new("edit.redo"), &serde_json::json!({}), window, cx).unwrap());
    });
    assert_invariants(cx, "redo delete");

    // 7. Distant perform_drop (move article 7 before article 0).
    let src_art = articles[7];
    let dst_art = articles[0];
    page.update(cx, |p, cx| {
        p.drop = Some(super::structure::DropTarget { node: dst_art, below: false, depth: 0, parent: ROOT, index: 0 });
        p.perform_drop(src_art, cx);
    });
    assert_invariants(cx, "distant perform_drop");

    // 8. Lazy DragNode stays unresolved across Cmd+A render and resolves on demand.
    page.update(cx, |p, cx| {
        p.select_all(cx);
        if p.block.is_none() {
            p.select_all(cx);
        }
    });
    cx.update(|window, cx| {
        window.refresh();
        window.draw(cx).clear(cx);
    });
    page.read_with(cx, |p, cx| {
        assert!(p.block.is_some(), "Cmd+A must enter BlockSel");
        assert!(p.targets_cache.borrow().is_none(), "rendering selected rows must not eagerly scan block_roots");
        let lazy = p.make_lazy_drag_node(articles[0], true);
        assert!(lazy.ids().is_empty(), "lazy DragNode must start unresolved");
        let resolved = lazy.resolve_ids_in(p, cx);
        assert!(!resolved.is_empty());
        assert_eq!(lazy.count(), resolved.len());
    });
}

#[gpui::test]
fn offscreen_jump_and_typing_does_not_build_pos_index(cx: &mut TestAppContext) {
    let mut tree = Tree::new();
    let mut ids = Vec::with_capacity(5000);
    for i in 0..5000 {
        ids.push(tree.create_at(ROOT, i, &format!("Row {i}")));
    }
    let mut ws = Workspace::new(tree);
    ws.commit_with_imports(None, None, None);

    let session = cx.new(|_| DocumentSession::new(ws, None, &[], None));
    let config = cx.new(|_| ConfigStore::new(AppConfig::default()));
    let (page, cx) = cx.add_window_view(|_, cx| NodePage::new(session.clone(), config, ROOT, Default::default(), cx));
    cx.simulate_resize(gpui::size(gpui::px(960.), gpui::px(640.)));
    cx.run_until_parked();

    // Scroll far down (row 4000), then start editing and type on row 1 without triggering PosIndex build.
    page.update(cx, |p, _| {
        p.list.scroll_to(gpui::ListOffset { item_ix: 4000 + super::HEAD, offset_in_item: gpui::px(0.) });
        p.sync_scroll_top_row();
    });
    cx.update(|window, cx| {
        page.update(cx, |p, cx| {
            p.start_edit(Target::Text(ids[1]), 0, window, cx);
            p.replace_edit_text(0..0, "x", false, cx);
        });
        window.refresh();
        window.draw(cx).clear(cx);
    });

    page.read_with(cx, |p, _| {
        assert!(!p.display_pos.is_ready(), "single off-screen edit must not allocate full 250k PosIndex");
    });
}

#[gpui::test]
fn a_followed_row_far_below_the_drawn_rows_comes_into_view(cx: &mut TestAppContext) {
    // Long wrapped paragraphs the list hasn't drawn yet, then a folded branch an agent
    // writes into: following it unfolds the branch and must scroll all the way to the row.
    let mut tree = Tree::new();
    for i in 0..120 {
        let text = if i % 3 == 0 { format!("paragraph {i} {}", "word ".repeat(60)) } else { format!("short {i}") };
        tree.create_at(ROOT, i, &text);
    }
    let branch = tree.create_at(ROOT, 120, "folded branch");
    for i in 0..5 {
        tree.create_at(branch, i, &format!("hidden {i}"));
    }
    tree.set_collapsed(branch, true);
    let mut ws = Workspace::new(tree);
    ws.commit_with_imports(None, None, None);
    let session = cx.new(|_| DocumentSession::new(ws, None, &[], None));
    let config = cx.new(|_| ConfigStore::new(AppConfig::default()));
    let (page, cx) = cx.add_window_view(|_, cx| NodePage::new(session.clone(), config, ROOT, Default::default(), cx));
    cx.simulate_resize(gpui::size(gpui::px(960.), gpui::px(640.)));
    cx.run_until_parked();

    let target = session.update(cx, |s, cx| {
        let target = s.ws.tree.create_at(branch, 0, "from the agent");
        s.commit_structure(None, None, None, true, true, cx);
        s.ws.tree.set_collapsed(branch, false);
        s.ws.tree.take_journal();
        target
    });
    page.update(cx, |p, cx| {
        p.refresh(false, cx);
        p.reveal_followed(target);
    });
    // The test window draws only when notified; the app asks for animation frames instead.
    for _ in 0..8 {
        page.update(cx, |_, cx| cx.notify());
        cx.run_until_parked();
    }
    page.read_with(cx, |p, _| {
        assert!(p.row_on_screen(target), "followed row is off screen at {:?}", p.list.logical_scroll_top());
        assert!(p.follow_row.is_none(), "following stops once the row shows");
    });
}

#[gpui::test]
fn a_large_page_refines_its_heights_between_frames(cx: &mut TestAppContext) {
    let mut tree = Tree::new();
    for i in 0..3000 {
        let text = if i % 4 == 0 { format!("paragraph {i} {}", "word ".repeat(40)) } else { format!("row {i}") };
        tree.create_at(ROOT, i, &text);
    }
    let session = cx.new(|_| DocumentSession::new(Workspace::new(tree), None, &[], None));
    let config = cx.new(|_| ConfigStore::new(AppConfig::default()));
    let (page, cx) = cx.add_window_view(|_, cx| NodePage::new(session.clone(), config, ROOT, Default::default(), cx));
    cx.simulate_resize(gpui::size(gpui::px(960.), gpui::px(640.)));
    cx.run_until_parked();
    page.read_with(cx, |p, cx| {
        assert!(p.heights.refined_count < p.display.len(), "a large page isn't refined in its first frame");
        assert!(!p.is_animating(), "refinement asks for no frames");
        assert!(p.needs_height_refinement(cx));
    });
    for _ in 0..400 {
        cx.executor().advance_clock(std::time::Duration::from_millis(16));
        cx.run_until_parked();
        if page.read_with(cx, |p, _| p.heights.refined_count >= p.display.len()) {
            break;
        }
    }
    page.read_with(cx, |p, _| {
        assert_eq!(p.heights.refined_count, p.display.len(), "refined between frames");
        assert!(p.refine_task.is_none(), "the task ends with the work");
    });
}

#[gpui::test]
fn search_results_take_edits_from_outside_the_page_and_folds_row_by_row(cx: &mut TestAppContext) {
    use flowie_core::flatten::FilterRows;

    let mut tree = Tree::new();
    let mut notes = Vec::new();
    for i in 0..8 {
        let n = tree.create_at(ROOT, i, &format!("note {i}"));
        tree.create_at(n, 0, &format!("needle under {i}"));
        tree.create_at(n, 1, &format!("hay under {i}"));
        notes.push(n);
    }
    let mut ws = Workspace::new(tree);
    ws.commit_with_imports(None, None, None);
    let session = cx.new(|_| DocumentSession::new(ws, None, &[], None));
    let config = cx.new(|_| ConfigStore::new(AppConfig::default()));
    let (page, cx) = cx.add_window_view(|_, cx| NodePage::new(session.clone(), config, ROOT, Default::default(), cx));
    cx.simulate_resize(gpui::size(gpui::px(960.), gpui::px(640.)));
    page.update(cx, |p, cx| p.set_query("needle".into(), cx));
    cx.run_until_parked();

    let check = |cx: &mut gpui::VisualTestContext, label: &str| {
        page.read_with(cx, |p, cx| {
            let s = p.session.read(cx);
            let opts = p.view_options(cx);
            let mut scan = FilterRows::new(&s.ws.tree, p.zoom, opts.query.clone().unwrap(), opts.hide_completed)
                .with_expansion(opts.search_expanded.clone(), opts.keep_visible);
            scan.advance(&s.ws.tree, usize::MAX);
            assert_eq!(p.rows, scan.finish().0, "{label}: rows differ from a fresh scan");
        });
    };
    let external = |cx: &mut gpui::VisualTestContext, label: &str, change: &dyn Fn(&mut Tree)| {
        let before = page.read_with(cx, |p, _| p.full_refreshes);
        session.update(cx, |s, cx| {
            change(&mut s.ws.tree);
            s.commit_structure(None, None, None, false, false, cx);
        });
        cx.run_until_parked();
        check(cx, label);
        assert_eq!(page.read_with(cx, |p, _| p.full_refreshes), before, "{label}: matched row by row");
    };
    let hay = session.read_with(cx, |s, _| s.ws.tree.children(notes[3])[1]);
    external(cx, "a text change makes a row match", &|t| t.set_text(hay, "needle now"));
    external(cx, "a new row that doesn't match stays out", &|t| {
        t.create_at(notes[5], 0, "plain");
    });
    external(cx, "a new matching row comes in", &|t| {
        t.create_at(notes[6], 0, "another needle");
    });
    external(cx, "a matching row leaves", &|t| {
        let needle = t.children(notes[1])[0];
        t.trash(needle);
    });

    // Opening a result in place shows what is below it, then hides it again.
    let before = page.read_with(cx, |p, _| p.full_refreshes);
    page.update(cx, |p, cx| p.toggle_fold(notes[2], cx));
    check(cx, "opened in the results");
    page.update(cx, |p, cx| p.toggle_fold(notes[2], cx));
    check(cx, "closed in the results");
    assert_eq!(page.read_with(cx, |p, _| p.full_refreshes), before, "folds in the results match row by row");
}

#[gpui::test]
fn edits_of_hundreds_of_bullets_splice_the_rows(cx: &mut TestAppContext) {
    use flowie_core::{flatten_mapped, ViewOptions};

    let mut tree = Tree::new();
    let mut articles = Vec::new();
    for i in 0..20 {
        let a = tree.create_at(ROOT, i, &format!("Article {i}"));
        tree.create_at(a, 0, &format!("Child {i}"));
        articles.push(a);
    }
    let mut ws = Workspace::new(tree);
    ws.commit_with_imports(None, None, None);
    let session = cx.new(|_| DocumentSession::new(ws, None, &[], None));
    let config = cx.new(|_| ConfigStore::new(AppConfig::default()));
    let (page, cx) = cx.add_window_view(|_, cx| NodePage::new(session.clone(), config, ROOT, Default::default(), cx));
    cx.simulate_resize(gpui::size(gpui::px(960.), gpui::px(640.)));
    cx.run_until_parked();

    let check = |cx: &mut gpui::VisualTestContext, label: &str, before: usize| {
        page.read_with(cx, |p, cx| {
            let s = p.session.read(cx);
            let opts = ViewOptions { hide_completed: s.hide_completed, ..Default::default() };
            assert_eq!(p.rows, flatten_mapped(&s.ws.tree, p.zoom, &opts).0, "{label}: rows diverged from a fresh flatten");
            assert_eq!(p.full_refreshes, before, "{label}: spliced, not read again");
        });
    };
    let local = |cx: &mut gpui::VisualTestContext, label: &str, change: &dyn Fn(&mut Tree)| {
        let before = page.read_with(cx, |p, _| p.full_refreshes);
        page.update(cx, |p, cx| {
            p.session.update(cx, |s, _| change(&mut s.ws.tree));
            p.commit_structure(None, false, cx);
        });
        cx.run_until_parked();
        check(cx, label, before);
    };
    let external = |cx: &mut gpui::VisualTestContext, label: &str, change: &dyn Fn(&mut Tree)| {
        let before = page.read_with(cx, |p, _| p.full_refreshes);
        session.update(cx, |s, cx| {
            change(&mut s.ws.tree);
            s.commit_structure(None, None, None, false, false, cx);
        });
        cx.run_until_parked();
        check(cx, label, before);
    };

    let a3 = articles[3];
    local(cx, "paste 500 bullets", &|t| {
        for i in 0..500 {
            t.create_at(ROOT, 4 + i, &format!("pasted {i}"));
        }
    });
    local(cx, "indent 300 of them", &|t| {
        let pasted: Vec<NodeId> = t.children(ROOT)[4..304].to_vec();
        for (i, id) in pasted.into_iter().enumerate() {
            t.move_to(id, a3, 1 + i);
        }
    });
    external(cx, "an import adds 400 under another article", &|t| {
        for i in 0..400 {
            t.create_at(articles[10], i, &format!("imported {i}"));
        }
    });
    external(cx, "an agent trashes the 400", &|t| {
        let imported: Vec<NodeId> = t.children(articles[10])[..400].to_vec();
        for id in imported {
            t.trash(id);
        }
    });
}
