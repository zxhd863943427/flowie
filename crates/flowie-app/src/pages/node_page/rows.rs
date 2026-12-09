//! Outline row rendering: bullets, checkboxes, numbers, fold chevrons, and ghost rows.

use std::collections::HashMap;
use std::rc::Rc;

use flowie_core::{markup, search::OutlineCursor, BlockKind, NodeId, NodeIdSet, SearchRole, ROOT};
use gpui::{
    div, prelude::*, px, radians, svg, AnyElement, App, Context, FontWeight, MouseButton, MouseDownEvent, MouseMoveEvent, Render,
    SharedString, Transformation, Window,
};

use crate::components::Checkbox;
use crate::i18n::t;
use crate::pages::{bullet_dot, bullet_row_with, indent_guides, row_metrics_with, PageEvent, INDENT, PAD_X};
use crate::ui::anim::{ease_in_out, ease_out, Channel};
use crate::ui::icons::{icon, SM};
use crate::ui::theme::{ActiveTheme, Theme};

use super::popover::PopoverKind;
use super::{BlockSel, NodePage, Target, HEAD};

pub(super) const INLINE_QUERY_LIMIT: usize = 20;
const INLINE_QUERY_CACHE_CAP: usize = 64;

#[derive(Default)]
pub(super) struct InlineQueryCache {
    entries: HashMap<(NodeId, String), InlineQueryMemo>,
    pub(super) full_scans: u64,
}

impl InlineQueryCache {
    pub(super) fn clear(&mut self) {
        self.entries.clear();
    }
}

struct InlineQueryMemo {
    tree_id: u64,
    structure_rev: u64,
    content_rev: u64,
    hide_completed: bool,
    time_bucket: i64,
    unread: Vec<NodeId>,
    templates: Vec<NodeId>,
    all_matches: Rc<Vec<NodeId>>,
    match_set: std::cell::OnceCell<NodeIdSet>,
}

impl InlineQueryMemo {
    fn contains_match(&self, id: NodeId) -> bool {
        if self.all_matches.len() <= 64 {
            return self.all_matches.contains(&id);
        }
        self.match_set.get_or_init(|| self.all_matches.iter().copied().collect()).contains(&id)
    }
}

fn is_inline_query_candidate(tree: &flowie_core::Tree, query_row: NodeId, self_src: NodeId, nid: NodeId, hide_completed: bool) -> bool {
    if nid == ROOT || !tree.contains(nid) {
        return false;
    }
    if tree.is_inline_query(nid) {
        return false;
    }
    let mut cur = nid;
    while cur != ROOT {
        let node = tree.node(cur);
        if cur == query_row || cur == self_src || node.mirror != ROOT {
            return false;
        }
        if hide_completed && node.completed {
            return false;
        }
        cur = node.parent;
    }
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct InlineQueryMetrics {
    pub expanded: bool,
    pub result_count: usize,
    pub has_more: bool,
}

pub(super) struct InlineQueryPageView {
    pub all: Rc<Vec<NodeId>>,
    pub page: usize,
    pub page_count: usize,
    pub start: usize,
    pub end: usize,
}

struct DragPreview {
    label: SharedString,
    count: usize,
    theme: Theme,
}

impl Render for DragPreview {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .px_3()
            .py_1()
            .rounded(self.theme.radius.md)
            .bg(self.theme.colors.bg)
            .border_1()
            .border_color(self.theme.colors.border)
            .shadow(self.theme.popover_shadow())
            .text_color(self.theme.colors.text)
            .text_size(px(self.theme.content.body.size))
            .flex()
            .items_center()
            .gap_2()
            .child(self.label.clone())
            .when(self.count > 1, |d| {
                d.child(
                    div()
                        .px_1p5()
                        .py(px(1.))
                        .rounded_full()
                        .bg(self.theme.colors.accent.opacity(0.14))
                        .border_1()
                        .border_color(self.theme.colors.accent.opacity(0.35))
                        .text_size(self.theme.font_size.xs)
                        .text_color(self.theme.colors.accent)
                        .child(format!("+{}", self.count - 1)),
                )
            })
    }
}

impl NodePage {
    pub(super) fn eval_inline_query_all(&self, id: NodeId, expr: &str, cx: &App) -> Rc<Vec<NodeId>> {
        let trimmed = expr.trim();
        if trimmed.is_empty() {
            return Rc::new(Vec::new());
        }
        let query = self.parse_query(trimmed, cx);
        if query.is_empty() {
            return Rc::new(Vec::new());
        }
        let s = self.session.read(cx);
        let tree = &s.ws.tree;
        let tree_id = tree.instance_id();
        let structure_rev = tree.structure_rev();
        let content_rev = tree.content_rev();
        let hide_completed = s.hide_completed && !query.wants_completed();
        let self_src = tree.source(id);
        let now = flowie_core::tree::now_millis();
        let lower = trimmed.to_ascii_lowercase();
        let uses_time = lower.contains("changed:") || lower.contains("today");
        let time_bucket = if uses_time { now / 15_000 } else { 0 };
        let unread = if query.needs_new() {
            let mut ids: Vec<NodeId> = s.unread_roots().into_iter().collect();
            ids.sort_by_key(|n| n.0);
            ids
        } else {
            Vec::new()
        };
        let templates = if query.needs_templates() { s.active_templates() } else { Vec::new() };

        let key = (id, trimmed.to_string());
        {
            let mut cache = self.inline_query_cache.borrow_mut();
            if let Some(memo) = cache.entries.get_mut(&key) {
                if memo.tree_id == tree_id
                    && memo.hide_completed == hide_completed
                    && memo.time_bucket == time_bucket
                    && memo.unread == unread
                    && memo.templates == templates
                {
                    if memo.structure_rev == structure_rev && memo.content_rev == content_rev {
                        return Rc::clone(&memo.all_matches);
                    }
                    if let Some(changed_ids) = tree.recent_records_since(memo.content_rev) {
                        let structure_changed = memo.structure_rev != structure_rev;
                        let mut seen = NodeIdSet::with_capacity_and_hasher(changed_ids.len(), Default::default());
                        let mut scratch = flowie_core::search::SearchScratch::default();
                        let mut invariant = true;
                        for nid in changed_ids {
                            if !seen.insert(nid) {
                                continue;
                            }
                            if !tree.contains(nid) {
                                if memo.contains_match(nid) {
                                    invariant = false;
                                    break;
                                }
                                continue;
                            }
                            if (structure_changed || hide_completed) && tree.has_children(nid) {
                                invariant = false;
                                break;
                            }
                            let was_in = memo.contains_match(nid);
                            let matches_now = is_inline_query_candidate(tree, id, self_src, nid, hide_completed)
                                && query.matches_with(tree.node(nid), now, &mut scratch);
                            if structure_changed {
                                if was_in || matches_now {
                                    invariant = false;
                                    break;
                                }
                            } else if was_in != matches_now {
                                invariant = false;
                                break;
                            }
                        }
                        if invariant {
                            memo.structure_rev = structure_rev;
                            memo.content_rev = content_rev;
                            return Rc::clone(&memo.all_matches);
                        }
                    }
                }
            }
        }

        let other_query_sources: Vec<NodeId> =
            tree.inline_query_sources().filter(|&qid| qid != self_src && qid != id && tree.node(qid).kind != BlockKind::Code).collect();
        let other_query_set: Option<NodeIdSet> = (other_query_sources.len() > 8).then(|| other_query_sources.iter().copied().collect());

        let mut cursor = OutlineCursor::below(ROOT);
        let mut scratch = flowie_core::search::SearchScratch::default();
        let mut matches = Vec::new();
        while let Some((nid, _)) = cursor.next(tree) {
            let node = tree.node(nid);
            if nid == id || nid == self_src {
                cursor.skip_children();
                continue;
            }
            if node.mirror != ROOT {
                cursor.skip_children();
                continue;
            }
            if hide_completed && node.completed {
                cursor.skip_children();
                continue;
            }
            if !other_query_sources.is_empty()
                && other_query_set.as_ref().map_or_else(|| other_query_sources.contains(&nid), |set| set.contains(&nid))
            {
                continue;
            }
            if query.matches_with(node, now, &mut scratch) {
                matches.push(nid);
            }
        }
        let all_matches = Rc::new(matches);

        let mut cache = self.inline_query_cache.borrow_mut();
        cache.full_scans += 1;
        if cache.entries.len() >= INLINE_QUERY_CACHE_CAP && !cache.entries.contains_key(&key) {
            cache.entries.clear();
        }
        cache.entries.insert(
            key,
            InlineQueryMemo {
                tree_id,
                structure_rev,
                content_rev,
                hide_completed,
                time_bucket,
                unread,
                templates,
                all_matches: Rc::clone(&all_matches),
                match_set: std::cell::OnceCell::new(),
            },
        );
        all_matches
    }

    #[cfg(test)]
    pub(super) fn eval_inline_query(&self, id: NodeId, expr: &str, cx: &App) -> (Rc<[NodeId]>, bool) {
        let view = self.eval_inline_query_page(id, expr, cx);
        let has_more = view.all.len() > INLINE_QUERY_LIMIT;
        let shown: Rc<[NodeId]> = Rc::from(&view.all[view.start..view.end]);
        (shown, has_more)
    }

    pub(super) fn eval_inline_query_page(&self, id: NodeId, expr: &str, cx: &App) -> InlineQueryPageView {
        let all = self.eval_inline_query_all(id, expr, cx);
        let total = all.len();
        let page_count = total.div_ceil(INLINE_QUERY_LIMIT).max(1);
        let page = self.inline_query_pages.get(&id).copied().unwrap_or(0).min(page_count - 1);
        let start = page * INLINE_QUERY_LIMIT;
        let end = (start + INLINE_QUERY_LIMIT).min(total);
        InlineQueryPageView { all, page, page_count, start, end }
    }

    pub(super) fn set_inline_query_page(&mut self, id: NodeId, page: usize, cx: &mut Context<Self>) {
        if page == 0 {
            self.inline_query_pages.remove(&id);
        } else {
            self.inline_query_pages.insert(id, page);
        }
        let src = self.session.read(cx).ws.tree.source(id);
        self.heights.invalidate_row(src);
        self.heights.invalidate_row(id);
        cx.notify();
    }

    #[cfg(feature = "debug-api")]
    pub fn shot_query_page(&mut self, id: NodeId, page: usize, cx: &mut Context<Self>) -> Result<(usize, usize, usize, usize), String> {
        let (expr, tree_nodes) = {
            let s = self.session.read(cx);
            let src = s.ws.tree.node(s.ws.tree.source(id));
            let expr = markup::parse_inline_query(&src.text).ok_or_else(|| "bullet is not an inline query".to_string())?.to_string();
            (expr, s.ws.tree.len())
        };
        self.set_inline_query_page(id, page, cx);
        let view = self.eval_inline_query_page(id, &expr, cx);
        Ok((view.page, view.page_count, view.all.len(), tree_nodes))
    }

    pub(super) fn inline_query_metrics(&self, id: NodeId, cx: &App) -> Option<InlineQueryMetrics> {
        let (collapsed, expr) = {
            let s = self.session.read(cx);
            let node = s.ws.tree.get(id)?;
            if s.ws.tree.kind(id) == BlockKind::Code {
                return None;
            }
            let src = s.ws.tree.node(s.ws.tree.source(id));
            if !src.text.contains("{{") {
                return None;
            }
            let expr = markup::parse_inline_query(&src.text)?;
            (node.collapsed, expr.to_string())
        };
        let editing_text = self.edit.as_ref().is_some_and(|e| e.target == Target::Text(id));
        if editing_text || collapsed || expr.is_empty() {
            return Some(InlineQueryMetrics { expanded: false, result_count: 0, has_more: false });
        }
        let view = self.eval_inline_query_page(id, &expr, cx);
        let shown_count = view.end - view.start;
        let has_footer = view.all.len() > INLINE_QUERY_LIMIT;
        Some(InlineQueryMetrics { expanded: true, result_count: shown_count, has_more: has_footer })
    }

    pub(super) fn inline_query_extra_height(m: InlineQueryMetrics, note_line_h: f32) -> f32 {
        if !m.expanded {
            return 0.0;
        }
        if m.result_count == 0 {
            return note_line_h + 6.0;
        }
        let row_step = note_line_h + 6.0;
        4.0 + m.result_count as f32 * row_step + if m.has_more { note_line_h + 4.0 } else { 0.0 }
    }

    pub(super) fn locate_query_match(&mut self, hit_id: NodeId, window: &mut Window, cx: &mut Context<Self>) {
        let (exists, has_kids, parent) = {
            let s = self.session.read(cx);
            let src = s.ws.tree.source(hit_id);
            (s.ws.tree.contains(hit_id), s.ws.tree.has_children(src), s.ws.tree.parent(hit_id))
        };
        if !exists {
            return;
        }
        if has_kids || parent == ROOT {
            self.zoom_to(hit_id, window, cx);
        } else {
            cx.emit(PageEvent::FocusRestoreAndOpen { parent, focus_node: hit_id });
        }
    }

    fn render_inline_query_chip(
        &self,
        id: NodeId,
        expr: &str,
        raw_len: usize,
        line_h: f32,
        count_label: Option<String>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let label = if expr.is_empty() {
            div().text_size(px(theme.content.note.size)).text_color(theme.colors.muted).child(t!("outline.query_empty"))
        } else {
            div()
                .min_w_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .text_size(px(theme.content.note.size))
                .text_color(theme.colors.text)
                .child(expr.to_string())
        };
        div()
            .id(("inline-query-chip", id.as_usize()))
            .min_h(px(line_h))
            .flex()
            .items_center()
            .max_w_full()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .max_w_full()
                    .px_2()
                    .py(px(1.))
                    .line_height(px(20.))
                    .rounded_md()
                    .bg(theme.colors.input_bg)
                    .border_1()
                    .border_color(theme.colors.divider)
                    .cursor_text()
                    .child(icon("search", SM, theme.colors.muted))
                    .child(label)
                    .children(count_label.map(|count| {
                        div().flex_none().text_size(theme.font_size.xs).text_color(theme.colors.muted).child(format!("· {count}"))
                    })),
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, ev: &MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    if ev.modifiers.shift {
                        this.shift_click(id, cx);
                        return;
                    }
                    this.begin_edit(Target::Text(id), raw_len, false, cx);
                    window.focus(&this.focus, cx);
                }),
            )
            .into_any_element()
    }

    fn render_inline_query_results(&self, id: NodeId, expr: &str, view: &InlineQueryPageView, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let res_line_h = self.config.read(cx).config().line_spacing.scale_line_h(theme.content.note.line_height);
        let matches = &view.all[view.start..view.end];
        let total = view.all.len();
        let has_footer = total > INLINE_QUERY_LIMIT;
        let rows: Vec<AnyElement> = if matches.is_empty() {
            vec![div()
                .py(px(2.))
                .text_size(theme.font_size.xs)
                .line_height(px(res_line_h))
                .text_color(theme.colors.muted)
                .child(t!("outline.query_no_matches"))
                .into_any_element()]
        } else {
            let items: Vec<(NodeId, BlockKind, bool, String, String)> = {
                let s = self.session.read(cx);
                let tree = &s.ws.tree;
                matches
                    .iter()
                    .copied()
                    .map(|hit_id| {
                        let kind = tree.kind(hit_id);
                        let src = tree.content(hit_id);
                        let snippet = s.node_label(hit_id);
                        let parent = tree.parent(hit_id);
                        let crumb = s.crumb_label(parent);
                        (hit_id, kind, src.completed, snippet, crumb)
                    })
                    .collect()
            };
            items
                .into_iter()
                .map(|(hit_id, hit_kind, hit_done, snippet, crumb)| {
                    let marker = if hit_kind == BlockKind::Todo {
                        div()
                            .id(("query-hit-cb", id.as_usize() ^ hit_id.as_usize()))
                            .flex_none()
                            .w(px(16.))
                            .h(px(res_line_h))
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .child(Checkbox::new(hit_done))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.toggle_checkbox(hit_id, cx);
                            }))
                            .into_any_element()
                    } else {
                        div()
                            .flex_none()
                            .w(px(16.))
                            .h(px(res_line_h))
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(div().size(px(5.)).rounded_full().bg(if hit_done { theme.colors.faint } else { theme.colors.muted }))
                            .into_any_element()
                    };
                    div()
                        .id(("query-hit", id.as_usize() ^ hit_id.as_usize()))
                        .w_full()
                        .min_w_0()
                        .flex()
                        .items_center()
                        .gap_2()
                        .py(px(2.))
                        .px(px(4.))
                        .rounded_sm()
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.colors.hover))
                        .child(marker)
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .text_size(px(theme.content.note.size))
                                .line_height(px(res_line_h))
                                .text_color(if hit_done { theme.colors.muted } else { theme.colors.text })
                                .child(snippet),
                        )
                        .child(
                            div()
                                .flex_none()
                                .max_w(px(140.))
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .text_size(theme.font_size.xs)
                                .line_height(px(res_line_h))
                                .text_color(theme.colors.muted)
                                .child(crumb),
                        )
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            this.locate_query_match(hit_id, window, cx);
                        }))
                        .into_any_element()
                })
                .collect()
        };

        let more_btn = has_footer.then(|| {
            let expr_owned = expr.to_string();
            let cur_page = view.page;
            let has_prev = cur_page > 0;
            let has_next = cur_page + 1 < view.page_count;
            let range_label = t!("outline.query_page_range", start = view.start + 1, end = view.end, total = total);

            let prev_btn = div()
                .id(("query-prev", id.as_usize()))
                .px(px(4.))
                .rounded_sm()
                .text_size(theme.font_size.xs)
                .line_height(px(res_line_h))
                .when(has_prev, |d| {
                    d.cursor_pointer()
                        .text_color(theme.colors.link)
                        .hover(|s| s.bg(theme.colors.hover))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.set_inline_query_page(id, cur_page.saturating_sub(1), cx);
                        }))
                })
                .when(!has_prev, |d| d.text_color(theme.colors.faint))
                .child(t!("outline.query_prev"));

            let next_btn = div()
                .id(("query-next", id.as_usize()))
                .px(px(4.))
                .rounded_sm()
                .text_size(theme.font_size.xs)
                .line_height(px(res_line_h))
                .when(has_next, |d| {
                    d.cursor_pointer()
                        .text_color(theme.colors.link)
                        .hover(|s| s.bg(theme.colors.hover))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.set_inline_query_page(id, cur_page + 1, cx);
                        }))
                })
                .when(!has_next, |d| d.text_color(theme.colors.faint))
                .child(t!("outline.query_next"));

            let show_all_btn = div()
                .id(("query-more", id.as_usize()))
                .px(px(4.))
                .rounded_sm()
                .cursor_pointer()
                .text_size(theme.font_size.xs)
                .line_height(px(res_line_h))
                .text_color(theme.colors.link)
                .hover(|s| s.bg(theme.colors.hover))
                .child(t!("outline.query_show_all"))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |this, _, window, cx| {
                    cx.stop_propagation();
                    this.search_for(&expr_owned, window, cx);
                }));

            div()
                .py(px(2.))
                .flex()
                .items_center()
                .gap_1()
                .child(prev_btn)
                .child(div().text_size(theme.font_size.xs).line_height(px(res_line_h)).text_color(theme.colors.muted).child(range_label))
                .child(next_btn)
                .child(div().text_size(theme.font_size.xs).line_height(px(res_line_h)).text_color(theme.colors.faint).child("·"))
                .child(show_all_btn)
        });

        div()
            .mt_1()
            .pl_2()
            .border_l_1()
            .border_color(theme.colors.guide)
            .flex()
            .flex_col()
            .gap(px(2.))
            .children(rows)
            .children(more_btn)
            .into_any_element()
    }

    fn render_marker(
        &mut self,
        id: NodeId,
        role: SearchRole,
        leaving: bool,
        selected: bool,
        line_h: f32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let searching = !self.query.is_empty();
        let can_drag = !self.reading_mode && self.query.is_empty() && self.search_task.is_none() && !leaving;
        let ancestor = role == SearchRole::Ancestor;
        let (kind, is_mirror, completed, has_kids, collapsed, number, unread) = {
            let s = self.session.read(cx);
            let node = s.ws.tree.node(id);
            let src_id = s.ws.tree.source(id);
            let src = s.ws.tree.node(src_id);
            let kind = src.kind;
            let number = if kind == BlockKind::Numbered {
                let real = s.ws.tree.resolve(id);
                let parent = s.ws.tree.parent(real);
                let sibs = s.ws.tree.children(parent);
                let ix = s.ws.tree.index_in_parent(real);
                let mut n = 1;
                for prev in sibs[..ix].iter().rev() {
                    if s.hide_completed && s.ws.tree.content(*prev).completed {
                        continue;
                    }
                    if s.ws.tree.kind(*prev) == BlockKind::Numbered {
                        n += 1;
                    } else {
                        break;
                    }
                }
                Some(n)
            } else {
                None
            };
            (kind, node.mirror != ROOT, src.completed, s.ws.tree.has_children(src_id), node.collapsed, number, s.unread(id).is_some())
        };
        let base = div()
            .id(("bullet", id.as_usize()))
            .flex_none()
            .w(px(18.))
            .h(px(line_h))
            .when(kind == BlockKind::Code, |d| d.mt(px(4.)))
            .flex()
            .items_center()
            .when(number.is_some(), |d| d.justify_end().pr(px(2.)))
            .when(number.is_none(), |d| d.justify_center())
            .cursor_pointer();
        if kind == BlockKind::Todo {
            let todo = base
                .child(Checkbox::new(completed))
                .on_click(cx.listener(move |this, _, _, cx| this.toggle_checkbox(id, cx)))
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                        cx.stop_propagation();
                        if !this.compact_capture {
                            this.open_bullet_menu(id, ev.position, cx);
                        }
                    }),
                );
            return if !can_drag {
                todo.into_any_element()
            } else {
                let page = cx.weak_entity();
                todo.on_drag(self.make_lazy_drag_node(id, selected), move |drag, _, _, cx| {
                    let (label, count) = page
                        .read_with(cx, |p, cx| {
                            let ids = drag.resolve_ids_in(p, cx);
                            let label = drag.resolve_label_in(p, cx);
                            (label, ids.len())
                        })
                        .unwrap_or_else(|_| (SharedString::default(), 1));
                    cx.new(|_| DragPreview { label, count, theme })
                })
                .into_any_element()
            };
        }
        let folded_dot = !searching && collapsed && has_kids;
        let inner = if let Some(n) = number {
            div()
                .whitespace_nowrap()
                .font_family(theme.fonts.content)
                .text_size(px(theme.content.note.size))
                .text_color(theme.colors.muted)
                .child(format!("{n}."))
                .into_any_element()
        } else if kind == BlockKind::Paragraph {
            div().size(px(5.)).rounded_full().bg(theme.colors.faint).opacity(0.).group_hover("row", |s| s.opacity(1.)).into_any_element()
        } else {
            let dot = bullet_dot(theme, folded_dot, is_mirror, completed || ancestor);
            let dot = if kind == BlockKind::Quote && !folded_dot && !is_mirror {
                dot.opacity(0.).group_hover("row", |s| s.opacity(1.))
            } else {
                dot
            };
            dot.into_any_element()
        };
        let base = if unread {
            self.popover_anchor(
                base.relative()
                    .child(div().absolute().top(px(line_h / 2. - 9.)).right(px(-3.)).size(px(7.)).rounded_full().bg(theme.colors.accent)),
                PopoverKind::Import(id),
                false,
                cx,
            )
        } else {
            base
        };
        let dot = base
            .child(inner)
            .on_click(cx.listener(move |this, _, window, cx| {
                if this.compact_capture {
                    if !this.reading_mode {
                        let len = {
                            let s = this.session.read(cx);
                            if !s.ws.tree.contains(id) {
                                return;
                            }
                            s.ws.tree.content(id).text.len()
                        };
                        this.start_edit(Target::Text(id), len, window, cx);
                    }
                } else {
                    this.zoom_to(id, window, cx);
                }
            }))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    if !this.compact_capture {
                        this.open_bullet_menu(id, ev.position, cx);
                    }
                }),
            );
        if !can_drag {
            dot.into_any_element()
        } else {
            let page = cx.weak_entity();
            dot.on_drag(self.make_lazy_drag_node(id, selected), move |drag, _, _, cx| {
                let (label, count) = page
                    .read_with(cx, |p, cx| {
                        let ids = drag.resolve_ids_in(p, cx);
                        let label = drag.resolve_label_in(p, cx);
                        (label, ids.len())
                    })
                    .unwrap_or_else(|_| (SharedString::default(), 1));
                cx.new(|_| DragPreview { label, count, theme })
            })
            .into_any_element()
        }
    }

    fn render_ghost(&self, ix: usize, cx: &App) -> AnyElement {
        let d = self.display[ix];
        let real = self.session.read(cx).ws.tree.resolve(d.row.id);
        let Some(node) = self.ghosts.get(&real) else { return div().into_any_element() };
        let theme = cx.theme();
        let spacing = self.config.read(cx).config().line_spacing;
        let p = 1.0 - ease_out(self.anims.t(d.row.id, Channel::Leave).unwrap_or(1.0));
        let left = PAD_X + d.row.depth as f32 * INDENT;
        let line_h = spacing.line_h();
        let pad_v = 3.0 + spacing.extra_row_pad();
        let est_h = line_h * (1.0 + (node.text.len() as f32 / 90.0).floor()) + 2.0 * pad_v;
        div()
            .w_full()
            .opacity(p)
            .max_h(px(est_h * p))
            .overflow_hidden()
            .child(
                div()
                    .flex()
                    .items_start()
                    .pl(px(left))
                    .pr(px(PAD_X))
                    .py(px(pad_v))
                    .child(
                        div()
                            .w(px(18.))
                            .h(px(line_h))
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(div().size(px(6.)).rounded_full().bg(theme.colors.faint)),
                    )
                    .child(div().pl(px(6.)).text_color(theme.colors.muted).child(markup::plain_text(&node.text))),
            )
            .into_any_element()
    }

    pub(super) fn render_row(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let Some(ix) = ix.checked_sub(HEAD) else { return self.render_page_header(window, cx) };
        if ix >= self.display.len() {
            return self.render_footer(window, cx);
        }
        let d = self.display[ix];
        let id = d.row.id;
        let Some((src_id, kind, collapsed, has_kids, completed, has_note, text_len, inline_query)) = ({
            let s = self.session.read(cx);
            s.ws.tree.get(id).map(|node| {
                let src_id = s.ws.tree.source(id);
                let has_kids = s.ws.tree.has_children(src_id);
                let src = s.ws.tree.node(src_id);
                let kind = src.kind;
                let inline_query = (kind != BlockKind::Code).then(|| markup::parse_inline_query(&src.text).map(str::to_string)).flatten();
                (src_id, kind, node.collapsed, has_kids, src.completed, !src.note.is_empty(), src.text.len(), inline_query)
            })
        }) else {
            return self.render_ghost(ix, cx);
        };

        let theme = cx.theme();
        let depth = d.row.depth as f32;
        let editing_text = self.edit.as_ref().is_some_and(|e| e.target == Target::Text(id));
        let editing_note = self.edit.as_ref().is_some_and(|e| e.target == Target::Note(id));
        let selected = !d.leaving && self.is_display_row_block_selected(ix, cx);
        let editing_row = editing_text || editing_note;
        let spacing = self.config.read(cx).config().line_spacing;
        let (font_size, line_h, top_pad) = row_metrics_with(kind, spacing, &theme.content);
        let bottom_pad = 3.0 + spacing.extra_row_pad();
        let note_line_h = spacing.scale_line_h(theme.content.note.line_height);

        let mut p = 1.0;
        if d.leaving {
            p = 1.0 - ease_out(self.anims.t(id, Channel::Leave).unwrap_or(1.0));
        } else if let Some(t) = self.anims.t(id, Channel::Enter) {
            p = ease_out(t);
        }
        let est_lines = 1.0 + (text_len as f32 / 90.0).floor();
        let image_h =
            self.row_image(id, cx).map_or(0., |(_, info)| Self::scaled_image_frame(info, self.heights.column, d.row.depth).1 + 6.);
        let est_h = line_h * est_lines + top_pad + bottom_pad + if has_note { note_line_h + 2.0 } else { 0.0 } + image_h;

        let done_p = self.anims.t(id, Channel::Complete).map(ease_out).unwrap_or(1.0);
        let text_opacity = if completed { 1.0 - 0.45 * done_p } else { 0.55 + 0.45 * done_p };
        let fold_p = self.anims.t(id, Channel::Fold).map(ease_in_out).unwrap_or(1.0);
        let angle = if collapsed { 90.0 * (1.0 - fold_p) } else { 90.0 * fold_p };

        let left = PAD_X + depth * INDENT;
        let searching = !self.query.is_empty();
        let is_expanded_in_search = searching && (self.search_expanded.contains(&id) || self.search_expanded.contains(&src_id));
        let foldable = has_kids || inline_query.is_some();
        let picture = self.render_row_image(id, d.row.depth, window, cx);
        let has_picture = picture.is_some();
        let hide_empty_caption = has_picture && inline_query.is_none() && text_len == 0 && !editing_text;
        let (text_el, query_results_el) = if let (Some(expr), false) = (inline_query.as_deref(), editing_text) {
            if !collapsed && !expr.is_empty() {
                let view = self.eval_inline_query_page(id, expr, cx);
                let count = view.all.len().to_string();
                let chip = self.render_inline_query_chip(id, expr, text_len, line_h, Some(count), cx);
                let results = self.render_inline_query_results(id, expr, &view, cx);
                (Some(chip), Some(results))
            } else {
                let chip = self.render_inline_query_chip(id, expr, text_len, line_h, None, cx);
                (Some(chip), None)
            }
        } else if hide_empty_caption {
            (None, None)
        } else {
            (Some(self.render_row_text(id, d.row.role, window, cx)), None)
        };
        let note_el = (has_note || editing_note).then(|| self.render_text(id, true, window, cx));
        let marker = self.render_marker(id, d.row.role, d.leaving, selected, line_h, cx);
        let template_badge = self.render_template_badge(id, cx);
        let references = self.render_reference_count(id, cx);

        let drop_line = (!d.leaving).then(|| self.drop.filter(|t| t.node == id)).flatten().map(|t| {
            let el = div()
                .absolute()
                .left(px(PAD_X + t.depth as f32 * INDENT))
                .right(px(PAD_X))
                .h(px(2.))
                .rounded_full()
                .bg(theme.colors.accent);
            if t.below {
                el.bottom(px(-1.))
            } else {
                el.top(px(-1.))
            }
        });

        let gutter_offset = if kind == BlockKind::Code { 4. } else { 0. };
        let chevron = div()
            .id(("chevron", id.as_usize()))
            .absolute()
            .left(px(left - 20.))
            .top(px(top_pad + gutter_offset))
            .w(px(18.))
            .h(px(line_h))
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .when(!searching, |d| d.opacity(0.).when(foldable, |d| d.group_hover("row", |s| s.opacity(1.))))
            .when(searching && !has_kids, |d| d.opacity(0.))
            .child(if searching {
                svg()
                    .path(crate::ui::icons::path(if is_expanded_in_search { "chevron-down" } else { "chevron-right" }))
                    .size(px(10.))
                    .text_color(theme.colors.muted)
            } else {
                svg()
                    .path(crate::ui::icons::path("chevron-right"))
                    .size(px(10.))
                    .text_color(theme.colors.muted)
                    .with_transformation(Transformation::rotate(radians(angle.to_radians())))
            })
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.toggle_fold(id, cx);
                }),
            );

        let is_caption_style = has_picture && inline_query.is_none();
        let text_row = if let Some(text_el) = text_el {
            Some(
                div()
                    .flex()
                    .items_start()
                    .when(is_caption_style, |d| {
                        d.text_size(px(theme.content.note.size)).line_height(px(note_line_h)).text_color(theme.colors.muted)
                    })
                    .child(div().flex_1().min_w_0().child(text_el))
                    .children(template_badge)
                    .children(references),
            )
        } else if template_badge.is_some() || references.is_some() {
            Some(div().flex().items_center().children(template_badge).children(references))
        } else {
            None
        };

        let content = div()
            .flex_1()
            .min_w_0()
            .pl(px(6.))
            .opacity(text_opacity)
            .flex()
            .flex_col()
            .font_family(theme.fonts.content)
            .text_size(px(font_size))
            .line_height(px(line_h))
            .when(matches!(kind, BlockKind::H1 | BlockKind::H2 | BlockKind::H3), |d| d.font_weight(FontWeight::BOLD))
            .when(kind == BlockKind::Quote, |d| d.border_l_2().border_color(theme.colors.quote_bar).pl(px(10.)))
            .when(kind == BlockKind::Code, |d| d.ml(px(6.)).bg(theme.colors.code_bg).rounded_md().px_2().py(px(4.)))
            .children(picture)
            .children(text_row)
            .children(note_el.map(|n| div().pt(px(2.)).text_size(px(theme.content.note.size)).line_height(px(note_line_h)).child(n)))
            .children(query_results_el);

        let rest_bg = if selected {
            Some(theme.colors.row_selected)
        } else if editing_row {
            Some(theme.colors.row_selected.opacity(0.35))
        } else {
            None
        };
        let row_bg = match self.anims.t(id, Channel::Flash) {
            Some(t) => {
                let k = (1.0 - ease_in_out(t)).clamp(0.0, 1.0);
                let flash = gpui::Rgba::from(theme.colors.accent.opacity(0.18));
                let rest = rest_bg.map(gpui::Rgba::from).unwrap_or(gpui::Rgba { r: flash.r, g: flash.g, b: flash.b, a: 0.0 });
                let a = rest.a + (flash.a - rest.a) * k;
                (a > 1e-4).then(|| {
                    let r = (rest.r * rest.a * (1.0 - k) + flash.r * flash.a * k) / a;
                    let g = (rest.g * rest.a * (1.0 - k) + flash.g * flash.a * k) / a;
                    let b = (rest.b * rest.a * (1.0 - k) + flash.b * flash.a * k) / a;
                    gpui::Hsla::from(gpui::Rgba { r, g, b, a })
                })
            }
            None => rest_bg,
        };
        let highlight_underlay =
            row_bg.map(|bg| div().absolute().top_0().bottom_0().left(px(8.)).right(px(8.)).rounded(theme.radius.sm).bg(bg));

        let row = div()
            .id(("row", id.as_usize()))
            .group("row")
            .relative()
            .w_full()
            .children(highlight_underlay)
            .children(indent_guides(d.row.depth, theme))
            .child(bullet_row_with(d.row.depth, top_pad, bottom_pad).child(chevron).child(marker).child(content))
            .children(drop_line)
            .when(!d.leaving, |el| {
                el.on_drop(cx.listener(move |this, paths: &gpui::ExternalPaths, _, cx| {
                    if this.reading_mode {
                        return;
                    }
                    let images: Vec<std::path::PathBuf> =
                        paths.paths().iter().filter(|p| crate::image::is_image_path(p)).cloned().collect();
                    let (parent, index) = {
                        let s = this.session.read(cx);
                        (s.ws.tree.parent(id), s.ws.tree.index_in_parent(id) + 1)
                    };
                    this.insert_image_files(&images, Some((parent, index)), cx);
                }))
            })
            .on_mouse_move(cx.listener(move |this, ev: &MouseMoveEvent, _, cx| {
                if this.reading_mode || ev.pressed_button != Some(MouseButton::Left) {
                    return;
                }
                if let Some(e) = this.edit.as_ref() {
                    if e.selecting_with_mouse {
                        if let Target::Text(from) = e.target {
                            if from != id && from != this.zoom && this.row_index(from).is_some() {
                                this.set_block_only(Some(BlockSel { anchor: from, head: id }), cx);
                                this.mouse_block = true;
                                cx.notify();
                            }
                        }
                    }
                } else if this.mouse_block {
                    if let Some(b) = this.block.as_mut() {
                        if b.head != id {
                            b.head = id;
                            cx.notify();
                        }
                    }
                }
            }));

        let row = if p < 1.0 { row.opacity(p).max_h(px(est_h * p)).overflow_hidden() } else { row };
        row.into_any_element()
    }
}
