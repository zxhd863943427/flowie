//! Main outline editing page (`NodePage`): zoomed subtree view, inline editor,
//! block selection, virtualized height-mapped list, search filter, and drag-and-drop.

pub mod backlinks;
pub mod blocks;
pub mod capsule;
pub mod clipboard;
pub mod display;
pub mod editing;
pub mod editor_view;
pub mod footer;
pub mod header;
pub mod heights;
pub mod images;
pub mod inline;
pub mod navigation;
pub mod popover;
pub mod rows;
pub mod selection;
pub mod structure;
#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};
use std::ops::Range;

use flowie_core::{io, Caret, DisplayRow, Node, NodeId, NodeIdMap, NodeIdSet, Row, ROOT};
use gpui::{
    canvas, div, list, prelude::*, px, AnyElement, App, Bounds, Context, DispatchPhase, Entity, EventEmitter, FocusHandle, HitboxBehavior,
    KeyDownEvent, ListAlignment, ListState, MouseButton, MouseDownEvent, Pixels, Point, Render, ScrollEvent, ScrollHandle, Window,
};

use crate::command_schema::{CommandArgs, CommandId};
use crate::commands::builtin::parse_block_kind;
use crate::commands::CommandState;
use crate::components::{TextField, TextFieldEvent};
use crate::config::{ConfigEvent, ConfigStore};
use crate::i18n::t;
use crate::pages::{in_content_column, Page, PageEvent, PageKeyContext, PageRoute, PageViewState};
use crate::services::session::{DocumentSession, SessionEvent};
use crate::ui::anim::{Anims, Tween};
use crate::ui::theme::ActiveTheme;

use flowie_editor::reconcile::{self, EditSpan};
pub use flowie_editor::{BlockSel, Target};
use heights::Heights;
use inline::Inline;
use navigation::{PageScroll, WheelScroll};
use popover::PopoverState;
use structure::DropTarget;

pub const HEAD: usize = 1;

/// Commands that mutate outline content or structure and are locked during Reading Mode.
/// Folding (`outline.collapse`/`expand`/`expand_all`/`expand_level`), display toggles,
/// navigation, and search remain enabled.
pub(crate) fn is_mutating_outline_command(id: &str) -> bool {
    matches!(
        id,
        "edit.newline"
            | "edit.line_break"
            | "edit.note"
            | "edit.indent"
            | "edit.outdent"
            | "edit.backspace"
            | "edit.delete"
            | "edit.delete_word"
            | "edit.kill_line"
            | "edit.yank"
            | "edit.cut"
            | "edit.paste"
            | "edit.undo"
            | "edit.redo"
            | "format.wrap"
            | "format.color_cycle"
            | "format.color"
            | "format.block_kind"
            | "format.link"
            | "format.link_to_bullet"
            | "outline.complete"
            | "outline.move_up"
            | "outline.move_down"
            | "outline.delete"
            | "outline.duplicate"
            | "outline.move_to"
            | "outline.mirror"
            | "outline.toggle_template"
    )
}

pub struct Edit {
    pub target: Target,
    pub sel: Range<usize>,
    pub reversed: bool,
    pub marked: Option<Range<usize>>,
    pub layout: Option<crate::text::editor::EditLayout>,
    pub bounds: Option<Bounds<Pixels>>,
    pub cached_map: Option<(u64, Range<usize>, bool, crate::text::rich::EditMap)>,
    pub selecting_with_mouse: bool,
    pub mouse_anchor: Option<usize>,
    pub selected_atom_on_press: Option<Range<usize>>,
}

impl Edit {
    pub fn new(target: Target, offset: usize) -> Edit {
        Edit {
            target,
            sel: offset..offset,
            reversed: false,
            marked: None,
            layout: None,
            bounds: None,
            cached_map: None,
            selecting_with_mouse: false,
            mouse_anchor: None,
            selected_atom_on_press: None,
        }
    }

    pub fn caret(&self) -> usize {
        if self.reversed {
            self.sel.start
        } else {
            self.sel.end
        }
    }
}

pub struct NodePage {
    pub session: Entity<DocumentSession>,
    pub config: Entity<ConfigStore>,
    pub focus: FocusHandle,
    pub zoom: NodeId,
    pub page_scrolls: HashMap<NodeId, PageScroll>,
    prepared_zoom: Option<navigation::PreparedZoom>,
    zoom_origin: Option<std::rc::Rc<navigation::ZoomOrigin>>,
    child_placement: Option<navigation::ChildPlacement>,
    /// Suppress title snapping at a restored offset until the viewport moves.
    restored_top: Option<gpui::ListOffset>,
    title_settle_suppressed: std::rc::Rc<std::cell::Cell<bool>>,
    pub query: String,
    pub search_expanded: HashSet<NodeId>,
    pub search_sticky_nodes: NodeIdSet,
    pub search_field: Entity<TextField>,
    search_task: Option<gpui::Task<()>>,
    /// Refines a large page's height estimates between frames (`refine_when_idle`).
    refine_task: Option<gpui::Task<()>>,
    /// Numbers of the numbered-list rows drawn at this revision.
    numbering: flowie_doc::numbering::Numbering,
    last_completed_search: Option<navigation::CompletedSearch>,
    submit_search_when_ready: bool,
    pub search_open: bool,
    pub search_tween: Option<(Tween, f32)>,
    pub rows: Vec<Row>,
    pub display: Vec<DisplayRow>,
    /// Sorted display indices of rows animating out. The other display rows correspond 1:1 to `rows`.
    pub(crate) leaving_indices: Vec<usize>,
    /// Projected rows inside mirrors may share a source with an edited row.
    virtual_rows: Vec<NodeId>,
    /// How many times the page read all its rows again (tests tell splices from refreshes).
    #[cfg(test)]
    full_refreshes: usize,
    pub(crate) display_pos: display::DisplayPos,
    pub list: ListState,
    pub edit: Option<Edit>,
    /// Last non-empty default `(stem, full)` link labels of the edited text source, so renaming a
    /// target updates unaliased backlinks even across an empty intermediate edit (`⌘A` → `⌫`).
    pending_rename_base: Option<(NodeId, String, String)>,
    pub block: Option<BlockSel>,
    pub mouse_block: bool,
    pub anims: Anims,
    pub zoom_tween: Option<Tween>,
    pub title_scroll: f32,
    pub title_collapsed: f32,
    pub title_settle: Option<gpui::Task<()>>,
    pub drop: Option<DropTarget>,
    pub(crate) drag_state: Option<structure::ActiveDragState>,
    pub highlight_terms: Vec<String>,
    pub inline: Option<Inline>,
    inline_link_search: Option<inline::InlineLinkSearch>,
    pub inline_entries_len: usize,
    pub popup_scroll: ScrollHandle,
    pub ghosts: NodeIdMap<Node>,
    pub popover: PopoverState,
    pub popover_scroll: ScrollHandle,
    pub capsule_menu: Option<capsule::CapsuleMenu>,
    pub alias_editor: Option<capsule::AliasEditor>,
    pub expanded_backlinks: HashSet<NodeId>,
    /// How many backlinks, and how many mirrors, the footer lists; "Show more" adds
    /// [`footer::FOOTER_PAGE`].
    pub(crate) footer_shown: usize,
    /// The bullet the caret went into while it showed in the search results: it stays in them
    /// while edited, though edits make it stop matching. A bullet the caret was already in when
    /// the query changed gets no such pass.
    pub(crate) search_keep: Option<NodeId>,
    /// The footer's backlinks and mirrors in outline order, for the page and outline revision
    /// they were read at.
    footer_refs: Option<(footer::FooterKey, std::rc::Rc<footer::FooterRefs>)>,
    pub expanded_backlink_texts: HashSet<NodeId>,
    pub(crate) inline_query_pages: HashMap<NodeId, usize>,
    pub kill_buffer: String,
    pub wheel: WheelScroll,
    pub heights: Heights,
    pub follow_edit: u8,
    /// A row to bring into view over the next frames, and how many frames are left: see
    /// [`NodePage::reveal_followed`].
    pub(crate) follow_row: Option<(NodeId, u8)>,
    /// Request the edited line once it has been laid out after text input.
    reveal_input_caret: bool,
    pub reading_mode: bool,
    pub ephemeral: bool,
    pub compact_capture: bool,
    pub reference_session: Option<Entity<DocumentSession>>,
    pub root_title: Option<gpui::SharedString>,
    /// Live sidebar width override during drag resize (in scaled pixels).
    pub sidebar_inset_override: Option<f32>,
    /// The latest `HistoryApplied` seq this page applied itself (its event is then skipped).
    history_seen: u64,
    /// Bumped whenever `rows` is rebuilt (`refresh`), for caches derived from it.
    rows_gen: u64,
    /// True when `rows` was built while `tree.journal()` still held uncommitted entries,
    /// so the next commit's journal contains edits already reflected in `rows`.
    rows_had_uncommitted_journal: bool,
    /// Bumped whenever `display` is spliced (`install_splice`), for display-range caches.
    display_gen: u64,
    /// `targets()` for one state of the tree, rows and selection (`selection::TargetsKey`).
    targets_cache: std::cell::RefCell<Option<selection::TargetsMemo>>,
    /// Pre-resolved row/display index spans for `self.block`.
    block_range_cache: std::cell::RefCell<selection::BlockRangeCache>,
    /// Active inline completion popup entries keyed by `(tree_id, content_rev, kind, node, start, query)`.
    inline_cache: std::cell::RefCell<inline::InlineCache>,
    /// Cached `{{query …}}` evaluations keyed by `(node_id, trimmed_expr)`.
    inline_query_cache: std::cell::RefCell<rows::InlineQueryCache>,
    _subscriptions: Vec<gpui::Subscription>,
}

impl NodePage {
    pub fn new(
        session: Entity<DocumentSession>,
        config: Entity<ConfigStore>,
        initial_zoom: NodeId,
        initial_scrolls: HashMap<NodeId, PageScroll>,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus = cx.focus_handle();
        let find_shortcut = crate::commands::keymap::keys_for("find", config.read(cx).config()).into_iter().next().unwrap_or_default();
        let search_field = {
            let submit_focus = focus.clone();
            let escape_focus = focus.clone();
            cx.new(move |cx| {
                let _ = find_shortcut;
                TextField::new(cx)
                    .with_placeholder_fn(|| t!("common.search").into())
                    .with_leading_icon("search")
                    .with_clear_button(true)
                    .with_width(240.)
                    .on_submit(move |_, window, cx| window.focus(&submit_focus, cx))
                    .on_escape(move |window, cx| window.focus(&escape_focus, cx))
            })
        };

        let sub_search = cx.subscribe(&search_field, |this, _, event: &TextFieldEvent, cx| match event {
            TextFieldEvent::Changed(next) => {
                this.set_query(next.clone(), cx);
            }
            TextFieldEvent::Submitted(_) => this.submit_search(cx),
            TextFieldEvent::Escape => {
                this.set_query(String::new(), cx);
                if !this.reading_mode {
                    if let Some(first) = this.rows.first().map(|r| r.id) {
                        this.set_edit_only(Some(Edit::new(Target::Text(first), 0)), cx);
                    }
                }
                cx.emit(PageEvent::StateInvalidated);
                cx.notify();
            }
            TextFieldEvent::Blurred => {}
        });

        let sub_session = cx.subscribe(&session, |this, _, event: &SessionEvent, cx| match event {
            SessionEvent::TreeChanged { origin, outcome, animate, follow } => {
                if *origin == Some(cx.entity_id()) {
                    return;
                }
                this.on_external_tree_change(outcome, *animate, *follow, cx);
            }
            SessionEvent::HistoryApplied { caret, outcome, seq } => {
                if *seq > this.history_seen {
                    this.history_seen = *seq;
                    this.on_history_applied(*caret, outcome, None, cx);
                }
            }
            SessionEvent::DisplayPrefChanged => {
                let hide = this.session.read(cx).hide_completed;
                if hide {
                    if let Some(id) = this.editing_node() {
                        let tree = &this.session.read(cx).ws.tree;
                        if !tree.contains(id) || tree.content(id).completed {
                            this.set_edit_only(None, cx);
                        }
                    }
                }
                let query_sources: Vec<NodeId> = {
                    let tree = &this.session.read(cx).ws.tree;
                    if tree.has_inline_queries() {
                        tree.inline_query_sources().collect()
                    } else {
                        Vec::new()
                    }
                };
                for qid in query_sources {
                    this.heights.invalidate_row(qid);
                }
                this.refilter(true, cx);
                cx.notify();
            }
            SessionEvent::WorkspaceReset => {
                this.ghosts.clear();
                this.anims.clear();
                this.drop = None;
                this.drag_state = None;
                this.zoom = ROOT;
                this.prepared_zoom = None;
                this.zoom_origin = None;
                this.child_placement = None;
                this.restored_top = None;
                this.title_settle_suppressed.set(false);
                this.page_scrolls.clear();
                this.popover.close();
                this.capsule_menu = None;
                this.alias_editor = None;
                this.expanded_backlinks.clear();
                this.footer_shown = footer::FOOTER_PAGE;
                this.expanded_backlink_texts.clear();
                this.inline_query_pages.clear();
                this.block = None;
                this.set_edit_only(None, cx);
                this.clear_pending_rename();
                this.close_inline();
                this.inline_cache.borrow_mut().clear();
                this.inline_query_cache.borrow_mut().clear();
                this.query.clear();
                this.search_expanded.clear();
                this.search_sticky_nodes.clear();
                this.search_field.update(cx, |f, cx| f.set_text("", false, cx));
                this.refresh_reset(cx);
                cx.notify();
            }
            SessionEvent::TemplatesChanged => {
                if !this.query.is_empty() && this.parse_query(&this.query, cx).needs_templates() {
                    this.filter_rows(cx);
                }
                let query_sources: Vec<NodeId> = {
                    let tree = &this.session.read(cx).ws.tree;
                    if tree.has_inline_queries() {
                        tree.inline_query_sources().collect()
                    } else {
                        Vec::new()
                    }
                };
                for qid in query_sources {
                    this.heights.invalidate_row(qid);
                }
                cx.notify();
            }
            _ => {}
        });

        let sub_config = cx.subscribe(&config, |this, _, event: &ConfigEvent, cx| {
            if matches!(event, ConfigEvent::Changed { .. } | ConfigEvent::ReloadedFromDisk) {
                this.heights.edges.1 = None;
                this.heights.bounds_stale = true;
                this.heights.invalidate();
                let footer_ix = this.display.len() + HEAD;
                if footer_ix < this.list.item_count() {
                    this.list.remeasure_items(footer_ix..footer_ix + 1);
                }
                cx.notify();
            }
        });

        let mut page = Self {
            session,
            config,
            focus,
            zoom: initial_zoom,
            page_scrolls: initial_scrolls,
            prepared_zoom: None,
            zoom_origin: None,
            child_placement: None,
            restored_top: None,
            title_settle_suppressed: std::rc::Rc::new(std::cell::Cell::new(false)),
            query: String::new(),
            search_expanded: HashSet::new(),
            search_sticky_nodes: NodeIdSet::default(),
            search_field,
            search_task: None,
            refine_task: None,
            numbering: Default::default(),
            last_completed_search: None,
            submit_search_when_ready: false,
            search_open: false,
            search_tween: None,
            rows: Vec::new(),
            display: Vec::new(),
            leaving_indices: Vec::new(),
            virtual_rows: Vec::new(),
            #[cfg(test)]
            full_refreshes: 0,
            display_pos: display::DisplayPos::default(),
            list: ListState::new(0, ListAlignment::Top, px(200.)),
            edit: None,
            pending_rename_base: None,
            block: None,
            mouse_block: false,
            anims: Anims::default(),
            zoom_tween: None,
            title_scroll: 0.,
            title_collapsed: 0.,
            title_settle: None,
            drop: None,
            drag_state: None,
            highlight_terms: Vec::new(),
            inline: None,
            inline_link_search: None,
            inline_entries_len: 0,
            popup_scroll: ScrollHandle::new(),
            ghosts: NodeIdMap::default(),
            popover: PopoverState::default(),
            popover_scroll: ScrollHandle::new(),
            capsule_menu: None,
            alias_editor: None,
            expanded_backlinks: HashSet::new(),
            footer_shown: footer::FOOTER_PAGE,
            search_keep: None,
            footer_refs: None,
            expanded_backlink_texts: HashSet::new(),
            inline_query_pages: HashMap::new(),
            kill_buffer: String::new(),
            wheel: WheelScroll::default(),
            heights: Heights::default(),
            follow_edit: 0,
            follow_row: None,
            reveal_input_caret: false,
            reading_mode: false,
            ephemeral: false,
            compact_capture: false,
            reference_session: None,
            root_title: None,
            sidebar_inset_override: None,
            history_seen: 0,
            rows_gen: 0,
            rows_had_uncommitted_journal: false,
            display_gen: 0,
            targets_cache: Default::default(),
            block_range_cache: Default::default(),
            inline_cache: Default::default(),
            inline_query_cache: Default::default(),
            _subscriptions: vec![sub_search, sub_session, sub_config],
        };
        page.refresh_reset(cx);
        page.restore_scroll();
        page
    }

    pub fn with_ephemeral(mut self, root_title: impl Into<gpui::SharedString>) -> Self {
        self.ephemeral = true;
        self.root_title = Some(root_title.into());
        self
    }

    /// Configure this `NodePage` as a compact embedded Quick Capture editor backed by its scratch
    /// `session` while consulting `reference_session` read-only for completion and link previews.
    pub fn with_compact_capture(mut self, reference_session: Entity<DocumentSession>) -> Self {
        self.ephemeral = true;
        self.compact_capture = true;
        self.reference_session = Some(reference_session);
        self
    }

    /// Session queried read-only for cross-outline autocomplete (`[[`, `#`, `@`, `/templates`)
    /// and internal-link hover previews.
    pub(super) fn lookup_session(&self) -> &Entity<DocumentSession> {
        self.reference_session.as_ref().unwrap_or(&self.session)
    }

    pub fn is_transient_popup_open(&self) -> bool {
        self.inline.is_some() || self.popover.any_open() || self.alias_editor.is_some() || self.capsule_menu.is_some()
    }

    pub fn is_editing_note(&self) -> bool {
        matches!(self.edit_target(), Some(Target::Note(_)))
    }

    pub fn clear_block_to_edit(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(b) = self.block.take() else {
            return false;
        };
        let target_id = {
            let tree = &self.session.read(cx).ws.tree;
            if tree.contains(b.head) {
                Some(b.head)
            } else {
                self.rows.first().map(|r| r.id)
            }
        };
        if let Some(id) = target_id {
            let len = self.session.read(cx).ws.tree.content(id).text.len();
            self.begin_edit(Target::Text(id), len, false, cx);
        }
        cx.emit(PageEvent::StateInvalidated);
        cx.notify();
        true
    }

    pub fn caret(&self) -> Option<Caret> {
        self.edit.as_ref().map(|e| Caret { node: e.target.node(), offset: e.caret(), in_note: matches!(e.target, Target::Note(_)) })
    }

    pub fn request_caret_reveal(&mut self) {
        if self.edit.is_some() {
            self.reveal_input_caret = true;
        }
    }

    pub fn set_reading_mode(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if self.reading_mode == enabled {
            return;
        }
        self.reading_mode = enabled;
        if enabled {
            self.set_edit_only(None, cx);
            self.block = None;
            self.close_inline();
            self.capsule_menu = None;
            self.alias_editor = None;
            self.drop = None;
            self.drag_state = None;
        }
        cx.emit(PageEvent::StateInvalidated);
        cx.notify();
    }

    pub fn set_edit_only(&mut self, edit: Option<Edit>, cx: &mut App) {
        let edit = if self.reading_mode { None } else { edit };
        let prev = self.edit.as_ref().map(|e| e.target);
        let next = edit.as_ref().map(|e| e.target);
        let node = edit.as_ref().map(|e| e.target.node());
        self.reveal_input_caret = false;
        if node.is_some() && !self.query.is_empty() {
            self.search_keep = node;
        }
        self.edit = edit;
        if self.edit.is_some() {
            self.block = None;
        }
        if prev != next {
            self.invalidate_query_row_if_needed(prev, cx);
            self.invalidate_query_row_if_needed(next, cx);
            self.seed_pending_rename(next, cx);
        }
        self.session.update(cx, |s, _| s.set_editing_node(node));
    }

    pub(super) fn seed_pending_rename(&mut self, target: Option<Target>, cx: &App) {
        self.pending_rename_base = match target {
            Some(Target::Text(id)) => {
                let s = self.session.read(cx);
                if s.ws.tree.contains(id) {
                    let src = s.ws.tree.source(id);
                    let (stem, full) = flowie_core::markup::default_link_labels_for_text(&s.ws.tree.content(id).text);
                    (!stem.is_empty() || !full.is_empty()).then_some((src, stem, full))
                } else {
                    None
                }
            }
            _ => None,
        };
    }

    pub(super) fn clear_pending_rename(&mut self) {
        self.pending_rename_base = None;
    }

    pub(super) fn seal_history(&mut self, cx: &mut App) {
        self.session.update(cx, |s, _| s.ws.history.seal());
        self.clear_pending_rename();
    }

    pub(super) fn invalidate_query_row_if_needed(&mut self, target: Option<Target>, cx: &App) {
        let Some(Target::Text(id)) = target else { return };
        let src = {
            let s = self.session.read(cx);
            s.ws.tree.is_inline_query(id).then(|| s.ws.tree.source(id))
        };
        if let Some(src) = src {
            self.heights.invalidate_row(src);
        }
    }

    pub fn set_block_only(&mut self, block: Option<BlockSel>, cx: &mut App) {
        let block = if self.reading_mode { None } else { block };
        self.block = block;
        if self.block.is_some() {
            self.edit = None;
            self.clear_pending_rename();
            self.close_inline();
            self.session.update(cx, |s, _| s.set_editing_node(None));
        }
    }

    pub fn commit_structure(&mut self, before: Option<Caret>, keep_caret: bool, cx: &mut Context<Self>) {
        let (removed, local_changes) = self.session.update(cx, |s, _| {
            let removed = s.ws.tree.journal_removed();
            let local_changes = (self.search_task.is_none() && s.ws.tree.journal().len() <= display::MAX_SPLICED_CHANGES)
                .then(|| s.ws.tree.journal().to_vec());
            (removed, local_changes)
        });
        for n in removed {
            self.ghosts.insert(n.id, n);
        }
        let after = self.caret();
        let follow = after != before || (keep_caret && before.is_some_and(|c| self.row_on_screen(c.node)));
        let origin = cx.entity_id();
        self.session.update(cx, |s, cx| {
            s.commit_edit(Some(origin), true, follow, cx, |ws| ws.commit_with_imports(before, after, None));
        });
        if !self.query.is_empty() {
            if let Some(changes) = local_changes {
                if !self.try_incremental_search_refresh(&changes, &[], true, cx) {
                    self.refresh(true, cx);
                }
            } else if self.search_task.is_some() {
                self.filter_rows(cx);
            } else {
                self.refresh(true, cx);
            }
        } else if let Some(changes) = local_changes {
            if !self.try_incremental_outline_refresh(&changes, true, cx) {
                self.refresh(true, cx);
            }
        } else {
            self.refresh(true, cx);
        }
        if follow {
            self.follow_edit();
            if self.edit.is_some() {
                self.reveal_input_caret = true;
            }
        }
        cx.notify();
    }

    pub fn commit_typing(&mut self, src: NodeId, before: Option<Caret>, cx: &mut Context<Self>) {
        let after = self.caret();
        let origin = cx.entity_id();
        self.session.update(cx, |s, cx| s.commit_typing(origin, src, before, after, cx));
        self.heights.invalidate_row(src);
        let (rev, content_rev) = {
            let tree = &self.session.read(cx).ws.tree;
            (tree.revision(), tree.content_rev())
        };
        self.heights.sync_revision(rev, content_rev);
        self.reveal_input_caret = self.edit.is_some();
        if let Some(id) = self.editing_node() {
            let item_ix = {
                let tree = &self.session.read(cx).ws.tree;
                self.list_item_in(id, tree)
            };
            if let Some(item_ix) = item_ix {
                let view = self.list.viewport_bounds();
                let on_screen = self.list.bounds_for_item(item_ix).is_some_and(|b| b.top() < view.bottom() && b.bottom() > view.top());
                if !on_screen {
                    // Start layout at the unmounted row, independent of its estimated height.
                    self.list.scroll_to(gpui::ListOffset { item_ix, offset_in_item: px(0.) });
                    self.display_pos.set_scroll_top_row(item_ix.saturating_sub(HEAD));
                }
            }
        }
        cx.notify();
    }

    /// Bring every piece of page state that names a bullet back in line with the tree: the zoomed
    /// page, the edited text and its selection, the block selection, the inline popup, popovers and
    /// the drop target. Changes the page did not make itself (undo/redo, sync, an agent, a macro
    /// that rolled back) can remove or shorten any of them before the page hears about it.
    /// Returns whether the zoomed page was gone (the zoom is then Home and the list needs a reset).
    pub(crate) fn reconcile_with_tree(&mut self, cx: &mut App) -> bool {
        let session = self.session.clone();
        let ref_session = self.reference_session.clone();
        let mut dummy_popover = PopoverState::default();
        let out = reconcile::reconcile(
            &session.read(cx).ws.tree,
            reconcile::PageIds {
                zoom: &mut self.zoom,
                edit: self.edit.as_mut().map(|e| EditSpan { target: e.target, sel: &mut e.sel, marked: &mut e.marked }),
                block: &mut self.block,
                inline: &mut self.inline,
                drop: &mut self.drop,
                popover: if ref_session.is_some() { &mut dummy_popover } else { &mut self.popover },
            },
        );
        if let Some(ref_sess) = ref_session {
            let local_tree = &session.read(cx).ws.tree;
            let ref_tree = &ref_sess.read(cx).ws.tree;
            self.popover.close_if_gone_split(&|id| local_tree.contains(id), &|id| ref_tree.contains(id) || local_tree.contains(id));
        }
        if out.edit_dropped {
            self.set_edit_only(None, cx);
        }
        if self.inline.is_none() {
            self.inline_link_search = None;
        }
        if let Some(d) = self.drag_state.as_mut() {
            d.last_key = None;
        }
        self.reconcile_capsule_overlays(cx);
        {
            let tree = &session.read(cx).ws.tree;
            self.expanded_backlinks.retain(|&id| tree.contains(id) && tree.has_children(tree.source(id)));
            self.expanded_backlink_texts.retain(|&id| tree.contains(id));
            self.inline_query_pages.retain(|&id, _| tree.contains(id));
            self.search_sticky_nodes.retain(|&id| tree.contains(id));
        }
        out.zoom_gone
    }

    /// Apply an undo/redo step this page ran itself right away, so menus and the window title
    /// synced before the session's event arrives already see it; the event is then skipped.
    fn apply_own_history(
        &mut self,
        caret: Option<Caret>,
        outcome: &flowie_doc::Outcome,
        applied_changes: Option<&[flowie_core::tree::Change]>,
        cx: &mut Context<Self>,
    ) {
        self.history_seen = self.session.read(cx).history_seq();
        self.on_history_applied(caret, outcome, applied_changes, cx);
    }

    fn on_external_tree_change(&mut self, outcome: &flowie_doc::Outcome, animate: bool, _follow: bool, cx: &mut Context<Self>) {
        let old_zoom = self.zoom;
        let zoom_gone = self.reconcile_with_tree(cx);
        let follow_focus = outcome
            .focus
            .filter(|focus| self.config.read(cx).config().agent_follow_edits && self.session.read(cx).ws.tree.contains(focus.node));
        if let Some(focus) = follow_focus {
            let target_zoom = {
                let s = self.session.read(cx);
                if focus.node == self.zoom || s.ws.tree.is_ancestor(self.zoom, focus.node) {
                    None
                } else {
                    Some(s.ws.tree.parent(focus.node))
                }
            };
            if let Some(z) = target_zoom {
                if z != self.zoom {
                    self.zoom = z;
                    self.search_expanded.clear();
                    self.search_sticky_nodes.clear();
                }
            }
            let (target, off) = {
                let s = self.session.read(cx);
                let content = s.ws.tree.content(focus.node);
                let text = if focus.in_note { &content.note } else { &content.text };
                let off = text.floor_char_boundary(focus.offset.min(text.len()));
                let target = if focus.in_note { Target::Note(focus.node) } else { Target::Text(focus.node) };
                (target, off)
            };
            self.set_edit_only(Some(Edit::new(target, off)), cx);
            self.anims.start(focus.node, crate::ui::anim::Channel::Flash, crate::ui::anim::FLASH);
        }
        let hide_completed = self.session.read(cx).hide_completed;
        let focus_needs_refresh = follow_focus.is_some_and(|focus| focus.node != self.zoom && self.row_index(focus.node).is_none());
        let can_fast_content = !zoom_gone
            && self.zoom == old_zoom
            && !outcome.structure_changed
            && !(hide_completed && outcome.completed_changed)
            && self.query.is_empty()
            && !focus_needs_refresh;

        if zoom_gone || self.zoom != old_zoom {
            self.search_expanded.clear();
            self.search_sticky_nodes.clear();
            self.refresh_reset(cx);
        } else if can_fast_content {
            let (rev, content_rev, query_sources) = {
                let s = self.session.read(cx);
                let tree = &s.ws.tree;
                let q = if tree.has_inline_queries() { tree.inline_query_sources().collect::<Vec<_>>() } else { Vec::new() };
                (tree.revision(), tree.content_rev(), q)
            };
            for &id in &outcome.changed_ids {
                self.heights.invalidate_row(id);
            }
            for qid in query_sources {
                self.heights.invalidate_row(qid);
            }
            self.heights.sync_revision(rev, content_rev);
            cx.emit(PageEvent::StateInvalidated);
        } else if !self.query.is_empty() && !outcome.structure_changed && !focus_needs_refresh && self.zoom == old_zoom {
            // In search results a text change can make a row match or stop matching.
            for &id in &outcome.changed_ids {
                self.heights.invalidate_row(id);
            }
            self.refresh_search_rows(&outcome.changed_ids, animate, cx);
        } else if focus_needs_refresh || !self.splice_external(outcome, animate, cx) {
            self.refilter(animate, cx);
        }
        if follow_focus.is_some() {
            self.follow_edit();
        }
        self.seed_pending_rename(self.edit_target(), cx);
        cx.notify();
    }

    /// Splice in rows another page, the agent, an import or another device changed, from the
    /// changes the outcome lists, rather than read the whole page again. Returns whether it did.
    fn splice_external(&mut self, outcome: &flowie_doc::Outcome, animate: bool, cx: &mut Context<Self>) -> bool {
        let Some(changes) = outcome.changes.as_deref() else { return false };
        let spliced = if self.query.is_empty() {
            self.try_incremental_outline_refresh(changes, animate, cx)
        } else {
            self.search_task.is_none() && self.try_incremental_search_refresh(changes, &outcome.changed_ids, false, cx)
        };
        if spliced {
            for &id in &outcome.changed_ids {
                self.heights.invalidate_row(id);
            }
        }
        spliced
    }

    fn on_history_applied(
        &mut self,
        caret: Option<Caret>,
        outcome: &flowie_doc::Outcome,
        applied_changes: Option<&[flowie_core::tree::Change]>,
        cx: &mut Context<Self>,
    ) {
        let old_zoom = self.zoom;
        let zoom_gone = self.reconcile_with_tree(cx);
        self.block = None;
        self.close_inline();
        self.clear_pending_rename();

        if let Some(c) = caret {
            let zoom_target = {
                let s = self.session.read(cx);
                if s.ws.tree.contains(c.node) {
                    let zoom_src = if self.zoom == ROOT { ROOT } else { s.ws.tree.source(self.zoom) };
                    let needs_zoom =
                        c.node != self.zoom && s.ws.tree.source(c.node) != zoom_src && !s.ws.tree.is_ancestor(zoom_src, c.node);
                    needs_zoom.then(|| s.ws.tree.parent(c.node))
                } else {
                    None
                }
            };
            if let Some(parent) = zoom_target {
                self.zoom = parent;
            }
        }

        let hide_completed = self.session.read(cx).hide_completed;
        let fast_path = !zoom_gone
            && self.zoom == old_zoom
            && self.query.is_empty()
            && !outcome.structure_changed
            && !(hide_completed && outcome.completed_changed);

        if self.zoom != old_zoom || zoom_gone {
            self.search_expanded.clear();
            self.search_sticky_nodes.clear();
            self.refresh_reset(cx);
        } else if fast_path {
            let (rev, content_rev, query_sources) = {
                let s = self.session.read(cx);
                let tree = &s.ws.tree;
                let q = if tree.has_inline_queries() { tree.inline_query_sources().collect::<Vec<_>>() } else { Vec::new() };
                (tree.revision(), tree.content_rev(), q)
            };
            for &id in &outcome.changed_ids {
                self.heights.invalidate_row(id);
            }
            for qid in query_sources {
                self.heights.invalidate_row(qid);
            }
            self.heights.sync_revision(rev, content_rev);
        } else if !self.query.is_empty() {
            let spliced = self.search_task.is_none()
                && applied_changes.is_some_and(|changes| self.try_incremental_search_refresh(changes, &outcome.changed_ids, true, cx));
            if !spliced {
                self.filter_rows_keeping(false, cx);
            }
        } else if let Some(changes) = applied_changes {
            if !self.try_incremental_outline_refresh(changes, true, cx) {
                self.refresh(true, cx);
            }
        } else if !self.splice_external(outcome, true, cx) {
            self.refresh(true, cx);
        }

        match caret {
            Some(c) => {
                let resolved = {
                    let s = self.session.read(cx);
                    let tree = &s.ws.tree;
                    if tree.contains(c.node) {
                        let zoom_src = if self.zoom == ROOT { ROOT } else { tree.source(self.zoom) };
                        let target_node = if self.zoom != ROOT && tree.source(c.node) == zoom_src {
                            Some(self.zoom)
                        } else if self.row_index(c.node).is_some() {
                            Some(c.node)
                        } else {
                            let real = tree.resolve(c.node);
                            self.rows.iter().find(|r| tree.resolve(r.id) == real).map(|r| r.id)
                        };
                        target_node.map(|target_node| {
                            let content = tree.content(target_node);
                            let body = if c.in_note { &content.note } else { &content.text };
                            let off = body.floor_char_boundary(c.offset.min(body.len()));
                            let target = if c.in_note { Target::Note(target_node) } else { Target::Text(target_node) };
                            Edit::new(target, off)
                        })
                    } else {
                        None
                    }
                };
                self.set_edit_only(resolved, cx);
            }
            None => {
                let still_visible =
                    self.editing_node().is_some_and(|id| (self.zoom != ROOT && id == self.zoom) || self.row_index(id).is_some());
                if !still_visible {
                    self.set_edit_only(None, cx);
                }
            }
        }

        self.seed_pending_rename(self.edit_target(), cx);
        self.follow_edit();
        cx.notify();
    }

    fn can_recolor(&self, cx: &App) -> bool {
        if self.edit.is_some() {
            return self.edit_allows_inline_formatting(cx);
        }
        self.target_summary(cx).has_non_code
    }

    pub fn template_target(&self) -> Option<NodeId> {
        self.block
            .map(|b| b.head)
            .or_else(|| self.editing_node())
            .or_else(|| (self.zoom != ROOT).then_some(self.zoom))
            .filter(|&id| id != ROOT)
    }

    pub fn toggle_template_target(&mut self, cx: &mut Context<Self>) {
        if let Some(id) = self.template_target() {
            self.session.update(cx, |s, cx| {
                s.toggle_template(id, cx);
            });
            cx.notify();
        }
    }

    pub fn open_bullet_menu(&mut self, id: NodeId, anchor: Point<Pixels>, cx: &mut Context<Self>) {
        self.popover.close();
        let selected = self.block_ids();
        let (root, ids) = if selected.contains(&id) { (id, self.block_roots(cx).unwrap_or_else(|| vec![id])) } else { (id, vec![id]) };
        cx.emit(PageEvent::OpenContextMenu { anchor, root, ids });
    }

    pub fn export_items(&self, opml: bool, cx: &App) -> (String, Vec<io::Item>) {
        let s = self.session.read(cx);
        let title = s.node_label(self.zoom);
        let ids = self.targets(cx);
        let ids = if !ids.is_empty() {
            ids
        } else if self.zoom != ROOT && !opml {
            vec![self.zoom]
        } else {
            s.ws.tree.children(self.zoom).to_vec()
        };
        let items = match self.filter_shown(cx) {
            Some(shown) => s.ws.tree.to_items_where(&ids, &|id| shown.contains(&id)),
            None => s.ws.tree.to_items(&ids),
        };
        (title, items)
    }

    pub fn save_scroll_meta(&mut self, cx: &mut Context<Self>) {
        self.remember_scroll();
        if let Some(s) = self.page_scrolls.get(&self.zoom) {
            self.session.update(cx, |sess, _| sess.ws.set_meta("scroll", &s.encode(self.zoom)));
        }
    }

    fn handle_mouse_down(&mut self, ev: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if ev.button == MouseButton::Left {
            self.popover.close();
            self.capsule_menu = None;
            self.alias_editor = None;
            self.close_inline();
            window.focus(&self.focus, cx);
            cx.notify();
        }
    }

    fn handle_key_down(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.reading_mode {
            return;
        }
        if self.edit.is_some() {
            if ev.keystroke.key == "f2" && !ev.keystroke.modifiers.modified() {
                if let Some(cap) = self.selected_capsule(cx).filter(capsule::CapsuleSpan::is_link) {
                    let fallback = self.edit.as_ref().and_then(|e| e.bounds.map(|b| b.origin)).unwrap_or_default();
                    self.open_alias_editor(cap, fallback, window, cx);
                    cx.stop_propagation();
                    return;
                }
            }
            if let Some(ch) = ev.keystroke.key_char.as_deref() {
                if !ev.keystroke.modifiers.control && !ev.keystroke.modifiers.platform && !ev.keystroke.modifiers.alt && ch == " " {
                    if let Some(id) = self.editing_node() {
                        if let Some(sel) = self.edit.as_ref().map(|e| e.sel.clone()) {
                            let _ = id;
                            self.replace_edit_text(sel, " ", false, cx);
                            cx.stop_propagation();
                        }
                    }
                }
            }
            return;
        }
        if ev.keystroke.key == "space" && !ev.keystroke.modifiers.modified() && self.block.is_some() && self.preview_selected_image(cx) {
            cx.stop_propagation();
            let _ = window;
        }
    }
}

impl EventEmitter<PageEvent> for NodePage {}

impl Page for NodePage {
    fn route(&self) -> PageRoute {
        PageRoute::Node(self.zoom)
    }

    fn title(&self, session: &DocumentSession) -> String {
        if self.zoom == ROOT {
            "Flowie".to_string()
        } else {
            format!("{} — Flowie", session.node_label(self.zoom))
        }
    }

    fn key_contexts(&self, cx: &App) -> PageKeyContext {
        let _ = cx;
        let mut names = vec!["Outline"];
        if self.edit.is_some() {
            names.push("editing");
        }
        if self.block.is_some() {
            names.push("selecting");
        }
        if self.inline.is_some() {
            names.push("InlinePopup");
        }
        PageKeyContext::new(names).with_var("Page", "Node")
    }

    fn render_header(&mut self, _can_back: bool, _can_forward: bool, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        self.render_outline_top_bar(window, cx)
    }

    fn capture_view_state(&self, cx: &App) -> PageViewState {
        PageViewState {
            scroll_y: self.scroll_px(cx),
            anchor: Some(self.scroll_anchor()),
            edit: self.edit.as_ref().map(|e| crate::pages::SavedEdit { target: e.target, selection: e.sel.clone(), reversed: e.reversed }),
            zoom_origin: self.zoom_origin.clone(),
            ..Default::default()
        }
    }

    fn restore_view_state(&mut self, state: &PageViewState, window: &mut Window, cx: &mut Context<Self>) {
        self.zoom_origin = state.zoom_origin.clone();
        if let Some(anchor) = state.anchor.as_ref() {
            self.restore_top(self.resolve_anchor(anchor));
        } else {
            self.heights.scroll_to_px(&self.list, state.scroll_y);
        }
        let tree = &self.session.read(cx).ws.tree;
        let edit = state.edit.as_ref().and_then(|saved| {
            let id = saved.target.node();
            if !tree.contains(id) || (id != self.zoom && self.row_index(id).is_none()) {
                return None;
            }
            let src = tree.node(tree.source(id));
            let text = match saved.target {
                Target::Note(_) => &src.note,
                Target::Text(_) => &src.text,
            };
            let clamp = |offset: usize| text.floor_char_boundary(offset.min(text.len()));
            let mut edit = Edit::new(saved.target, 0);
            edit.sel = clamp(saved.selection.start)..clamp(saved.selection.end);
            edit.reversed = saved.reversed;
            Some(edit)
        });
        self.set_edit_only(edit, cx);
        self.focus_in(window, cx);
    }

    fn focus_in(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus, cx);
    }

    fn on_deactivate(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.popover.close();
        self.capsule_menu = None;
        self.alias_editor = None;
        self.close_inline();
        self.drop = None;
        self.drag_state = None;
        self.remember_scroll();
        self.seal_history(cx);
    }

    fn command_state(&self, id: &CommandId, args: &CommandArgs, cx: &App) -> CommandState {
        if id.as_str() == "outline.reading_mode" {
            return CommandState { enabled: true, checked: self.reading_mode, label_override: None };
        }
        if self.reading_mode && is_mutating_outline_command(id.as_str()) {
            return CommandState { enabled: false, checked: false, label_override: None };
        }
        let s = self.session.read(cx);
        match id.as_str() {
            "format.wrap" => CommandState { enabled: self.edit_allows_inline_formatting(cx), checked: false, label_override: None },
            "format.color_cycle" => CommandState { enabled: self.can_recolor(cx), checked: false, label_override: None },
            "format.color" => {
                let target_color = args.get("color").and_then(|v| v.as_str());
                let want = target_color.and_then(|name| {
                    if name == "none" {
                        None
                    } else {
                        flowie_core::markup::COLORS.iter().position(|c| *c == name).map(|i| i as u8)
                    }
                });
                let enabled = self.can_recolor(cx);
                let checked = enabled && self.target_summary(cx).color == Some(want);
                CommandState { enabled, checked, label_override: None }
            }
            "format.block_kind" => {
                let kind = args.get("kind").and_then(|v| v.as_str()).and_then(parse_block_kind);
                let summary = self.target_summary(cx);
                let checked = kind.is_some() && summary.kind == kind;
                let enabled = summary.has_targets || self.editing_node().is_some();
                CommandState { enabled, checked, label_override: None }
            }
            "edit.copy" | "edit.cut" => CommandState {
                enabled: self.block.is_some() || self.edit.as_ref().is_some_and(|e| !e.sel.is_empty()),
                ..CommandState::default()
            },
            "edit.copy_plain" => CommandState {
                enabled: self.block.is_some() || (self.edit.is_some() && !self.edit_text(cx).is_empty()),
                ..CommandState::default()
            },
            "search.save" => CommandState {
                enabled: !self.ephemeral && !self.query.trim().is_empty(),
                checked: !self.ephemeral && !self.query.trim().is_empty() && s.saved_searches.iter().any(|q| q == self.query.trim()),
                label_override: None,
            },
            "outline.toggle_template" => {
                let target = self.template_target();
                let checked = target.is_some_and(|id| s.is_template(id));
                CommandState { enabled: !self.ephemeral && target.is_some(), checked, label_override: None }
            }
            _ => CommandState::default(),
        }
    }

    fn handle_command(&mut self, id: &CommandId, args: &CommandArgs, window: &mut Window, cx: &mut Context<Self>) -> Result<bool, String> {
        // A command can run before the session's event for the last outside change arrives
        // (a key in the same frame, the next step of a macro).
        if self.reconcile_with_tree(cx) {
            self.refresh_reset(cx);
        }
        if id.as_str() == "outline.reading_mode" {
            let next = !self.reading_mode;
            self.set_reading_mode(next, cx);
            return Ok(true);
        }
        if self.reading_mode && is_mutating_outline_command(id.as_str()) {
            return Ok(true);
        }
        match id.as_str() {
            "edit.newline" => self.newline(window, cx),
            "edit.line_break" => self.line_break(cx),
            "edit.note" => self.toggle_note(window, cx),
            "edit.indent" => self.indent(window, cx),
            "edit.outdent" => self.outdent(cx),
            "edit.backspace" => self.backspace(cx),
            "edit.delete" => self.delete(cx),
            "edit.delete_word" => self.delete_word_left(cx),
            "edit.kill_line" => self.kill_line(cx),
            "edit.yank" => self.yank(cx),
            "edit.left" => self.left(window, cx),
            "edit.right" => self.right(window, cx),
            "edit.up" => self.up(window, cx),
            "edit.down" => self.down(window, cx),
            "edit.word_left" => self.word_left(cx),
            "edit.word_right" => self.word_right(cx),
            "edit.select_left" => self.select_left(cx),
            "edit.select_right" => self.select_right(cx),
            "edit.select_word_left" => self.select_word_left(cx),
            "edit.select_word_right" => self.select_word_right(cx),
            "edit.select_up" => self.select_up(cx),
            "edit.select_down" => self.select_down(cx),
            "edit.select_page_up" => self.page_move(-1, true, cx),
            "edit.select_page_down" => self.page_move(1, true, cx),
            "edit.home" => self.move_to_line_edge(false, false, cx),
            "edit.end" => self.move_to_line_edge(true, false, cx),
            "edit.select_home" => self.move_to_line_edge(false, true, cx),
            "edit.select_end" => self.move_to_line_edge(true, true, cx),
            "edit.select_all" => self.select_all(cx),
            "edit.copy" => self.copy(cx),
            "edit.copy_plain" => self.copy_plain(cx),
            "edit.cut" => self.cut(cx),
            "edit.paste" => self.paste(cx),
            "edit.undo" => {
                if let Some((caret, outcome)) = self.session.update(cx, |s, cx| s.undo(cx)) {
                    let applied = {
                        let s = self.session.read(cx);
                        let ch = s.ws.history.redo_changes();
                        (ch.len() <= display::MAX_SPLICED_CHANGES).then(|| ch.to_vec())
                    };
                    self.apply_own_history(caret, &outcome, applied.as_deref(), cx);
                }
            }
            "edit.redo" => {
                if let Some((caret, outcome)) = self.session.update(cx, |s, cx| s.redo(cx)) {
                    let applied = {
                        let s = self.session.read(cx);
                        let ch = s.ws.history.undo_changes();
                        (ch.len() <= display::MAX_SPLICED_CHANGES).then(|| ch.to_vec())
                    };
                    self.apply_own_history(caret, &outcome, applied.as_deref(), cx);
                }
            }
            "format.wrap" => {
                let open = args.get("open").and_then(|v| v.as_str()).unwrap_or("");
                let close = args.get("close").and_then(|v| v.as_str()).unwrap_or("");
                self.wrap(open, close, cx);
            }
            "format.color_cycle" => self.cycle_color(cx),
            "format.color" => {
                let color = args.get("color").and_then(|v| v.as_str()).and_then(|name| {
                    if name == "none" {
                        None
                    } else {
                        flowie_core::markup::COLORS.iter().position(|c| *c == name).map(|i| i as u8)
                    }
                });
                self.set_color(color, cx);
            }
            "format.block_kind" => {
                if let Some(kind) = args.get("kind").and_then(|v| v.as_str()).and_then(parse_block_kind) {
                    self.set_kind_of_targets(kind, cx);
                }
            }
            "outline.complete" => self.toggle_complete(window, cx),
            "outline.collapse" => self.set_fold(true, cx),
            "outline.expand" => self.set_fold(false, cx),
            "outline.expand_all" => self.show_levels(usize::MAX, cx),
            "outline.expand_level" => {
                if let Some(level) = args.get("level").and_then(|v| v.as_u64()) {
                    self.show_levels(level as usize, cx);
                }
            }
            "outline.move_up" => self.move_up(cx),
            "outline.move_down" => self.move_down(cx),
            "outline.delete" => self.delete_node(cx),
            "outline.duplicate" => self.duplicate_nodes(cx),
            "outline.toggle_template" => self.toggle_template_target(cx),
            "nav.zoom_in" => self.zoom_in(window, cx),
            "nav.zoom_out" => self.zoom_out(window, cx),
            "nav.scroll_top" => self.scroll_to_top(cx),
            "nav.scroll_bottom" => self.scroll_to_bottom(cx),
            "nav.page_up" => self.page_move(-1, false, cx),
            "nav.page_down" => self.page_move(1, false, cx),
            "search.find" => self.find(window, cx),
            "search.next_match" => self.jump_match(1, window, cx),
            "search.prev_match" => self.jump_match(-1, window, cx),
            "search.escape" => self.escape(window, cx),
            _ => return Ok(false),
        }
        Ok(true)
    }
}

impl Render for NodePage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let stale_drag = !cx.has_active_drag() && self.drag_state.as_ref().is_none_or(|s| s.saw_active_drag);
        if (stale_drag || !self.query.is_empty() || self.search_task.is_some() || self.reading_mode)
            && (self.drop.is_some() || self.drag_state.is_some())
        {
            self.drop = None;
            self.drag_state = None;
        }
        self.sync_scroll_top_row();
        self.tick(cx);
        let theme = cx.theme();
        self.update_heights(window, cx);
        let mut drag_scrolled = false;
        if self.wheel.running() {
            let mut wheel = std::mem::take(&mut self.wheel);
            let mut moved = false;
            wheel.step_with(|step| {
                moved = true;
                self.scroll_by_pixels(step, window, cx)
            });
            self.wheel = wheel;
            if moved {
                drag_scrolled = true;
                self.on_user_scroll();
            }
        }
        if cx.has_active_drag() && self.step_drag_auto_scroll(window, cx) {
            drag_scrolled = true;
            self.on_user_scroll();
        }
        if drag_scrolled {
            if let Some((last_pos, dragged)) = self.drag_state.as_mut().map(|s| {
                s.last_key = None;
                (s.last_pos, s.dragged.clone())
            }) {
                self.sync_drop_at_point(last_pos, &dragged, cx);
            }
        }
        self.watch_title_scroll(cx);
        self.sync_scroll_top_row();
        self.warm_block_selection(cx);
        let max_width = self.config.read(cx).config().content_width.max_px();

        let entity = cx.entity();
        let wheel_target = entity.clone();
        let placement_target = entity.clone();
        let placement = canvas(
            move |bounds, window, cx| {
                placement_target.update(cx, |page, cx| {
                    page.place_returned_child(bounds.size, window, cx);
                    page.premeasure_above_viewport(f32::from(bounds.size.width), window, cx);
                });
            },
            |_, _, _, _| {},
        )
        .absolute()
        .size_full();
        // An offscreen editor is virtualized away. Keep the page's text input handler active
        // so the very first keystroke (including IME input) reaches the saved selection.
        let input = self.edit.as_ref().map(|_| {
            let page = entity.clone();
            let focus = self.focus.clone();
            canvas(
                |_, _, _| {},
                move |bounds, _, window, cx| {
                    let editor_bounds = page.read(cx).edit.as_ref().and_then(|e| e.bounds).unwrap_or(bounds);
                    window.handle_input(&focus, gpui::ElementInputHandler::new(editor_bounds, page.clone()), cx);
                },
            )
            .absolute()
            .size_full()
        });

        let list_body = div()
            .id("outline-scroll")
            .size_full()
            .on_scroll(cx.listener(|this, _, _, cx| {
                let closed = this.popover.close() | this.capsule_menu.take().is_some() | this.alias_editor.take().is_some();
                if closed {
                    cx.notify();
                }
            }))
            .child(
                list(self.list.clone(), move |ix, window, cx| {
                    entity.update(cx, |this, cx| {
                        let item = this.render_row(ix, window, cx);
                        in_content_column(max_width, item)
                    })
                })
                .size_full(),
            );

        let wheel_catcher = canvas(
            |bounds, window, _| window.insert_hitbox(bounds, HitboxBehavior::Normal),
            move |_, hitbox, window, _| {
                window.on_mouse_event(move |e: &ScrollEvent, phase, window, cx| {
                    if phase != DispatchPhase::Capture || !hitbox.should_handle_scroll(window) {
                        return;
                    }
                    let dy = e.delta.pixel_delta(px(20.)).y;
                    let taken = dy != Pixels::ZERO
                        && wheel_target.update(cx, |this, cx| {
                            this.on_user_scroll();
                            if !e.delta.precise() && this.config.read(cx).config().smooth_scroll {
                                this.wheel.push(-dy);
                            } else {
                                this.wheel.stop();
                                if !this.scroll_by_pixels(-dy, window, cx) && this.heights.current_map(this.zoom).is_none() {
                                    return false;
                                }
                            }
                            this.popover.close();
                            this.capsule_menu = None;
                            this.alias_editor = None;
                            if cx.has_active_drag() {
                                if let Some((last_pos, dragged)) = this.drag_state.as_mut().map(|s| {
                                    s.last_key = None;
                                    (s.last_pos, s.dragged.clone())
                                }) {
                                    this.sync_drop_at_point(last_pos, &dragged, cx);
                                }
                            }
                            cx.notify();
                            true
                        });
                    if taken {
                        cx.stop_propagation();
                    }
                });
            },
        )
        .absolute()
        .top_0()
        .left_0()
        .size_full();

        let inline_el = self.render_inline(cx);
        let popover_el = self.render_popover(window, cx);
        let capsule_menu_el = self.render_capsule_menu(window, cx);
        let alias_editor_el = self.render_alias_editor(cx);

        let root = div()
            .id("node-page")
            .track_focus(&self.focus)
            .relative()
            .size_full()
            .when(!self.compact_capture, |d| d.bg(theme.colors.bg))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::handle_mouse_down))
            .capture_any_mouse_down(cx.listener(|this, ev: &MouseDownEvent, window, cx| {
                if ev.button == MouseButton::Right && cx.has_active_drag() {
                    cx.stop_active_drag(window);
                    this.clear_active_drag_state(cx);
                    cx.stop_propagation();
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, _| {
                    if let Some(e) = this.edit.as_mut() {
                        e.selecting_with_mouse = false;
                        e.mouse_anchor = None;
                        e.selected_atom_on_press = None;
                    }
                    this.mouse_block = false;
                }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.clear_active_drag_state(cx);
                }),
            )
            .on_key_down(cx.listener(Self::handle_key_down))
            .on_drop(cx.listener(|this, paths: &gpui::ExternalPaths, _, cx| {
                if this.reading_mode {
                    return;
                }
                let images: Vec<std::path::PathBuf> = paths.paths().iter().filter(|p| crate::image::is_image_path(p)).cloned().collect();
                if !images.is_empty() {
                    this.insert_image_files(&images, None, cx);
                }
            }))
            .on_drag_move(cx.listener(|this, ev: &gpui::DragMoveEvent<structure::DragNode>, _, cx| {
                let drag = ev.drag(cx).clone();
                this.update_drop_for_drag(&drag, ev.event.position, cx);
            }))
            .on_drop(cx.listener(|this, dragged: &structure::DragNode, _, cx| {
                this.perform_drop_drag(dragged, cx);
            }))
            .child(placement)
            .child(wheel_catcher)
            .child(list_body)
            .children(input)
            .child(crate::ui::scrollbar::scrollbar(
                "outline-bar",
                self.heights.scroll_model(&self.list, self.title_settle_suppressed.clone()),
                theme,
            ))
            .child(self.render_top_fade(cx))
            .children(inline_el)
            .children(popover_el)
            .children(capsule_menu_el)
            .children(alias_editor_el);

        let is_anim = self.is_animating() || self.is_drag_auto_scrolling(cx);
        if is_anim {
            window.request_animation_frame();
        }
        self.follow_edit_frame();
        self.follow_row_frame();
        root
    }
}
