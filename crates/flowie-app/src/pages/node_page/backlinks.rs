//! Shared backlinks grouping, multi-line rich footer rendering with collapse/hover,
//! and link-centered snippets for the references popover.

use std::collections::{HashMap, HashSet};
use std::ops::Range;

use flowie_core::{markup, BlockKind, NodeId, Tree, ROOT};
use gpui::{div, prelude::*, px, AnyElement, Context, MouseButton, StyledText, TextRun, Window};
use mathglyph::math;
use scrollmap::wrap_lines;

use crate::i18n::t;
use crate::text::editor::PilledText;
use crate::text::rich::{self, Click, Piece, MATH_SCALE};
use crate::ui::styled::v_flex;
use crate::ui::theme::{ActiveTheme, Theme};

use super::popover::PopoverKind;
use super::{NodePage, HEAD};

pub(super) const POPOVER_SNIPPET_CHARS: usize = 180;
const FOOTER_MAX_LINES: usize = 4;
const BACKLINK_FONT_SIZE: f32 = 13.;
const BACKLINK_LINE_H: f32 = 20.;
const MAX_BACKLINK_DEPTH: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BacklinkGroup {
    pub parent: NodeId,
    pub items: Vec<NodeId>,
}

/// Group `ids` by `tree.parent(id)` while preserving first-seen outline order.
pub(crate) fn group_by_parent(tree: &Tree, ids: &[NodeId]) -> Vec<BacklinkGroup> {
    let mut groups: Vec<BacklinkGroup> = Vec::new();
    for &id in ids {
        let parent = tree.parent(id);
        if let Some(group) = groups.iter_mut().find(|g| g.parent == parent) {
            group.items.push(id);
        } else {
            groups.push(BacklinkGroup { parent, items: vec![id] });
        }
    }
    groups
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Snippet {
    pub text: String,
    /// Byte range inside `text` of the highlighted target link label, if found.
    pub highlight: Option<Range<usize>>,
}

fn push_collapsed_newlines(out: &mut String, s: &str) {
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            out.push(' ');
        } else if c == '\n' {
            out.push(' ');
        } else {
            out.push(c);
        }
    }
}

/// Flatten `raw` to plain single-line text (collapsing newlines to spaces) and locate
/// the first `[label](flowie:<target>)` span, if `target` is `Some`.
fn plain_with_target_span(raw: &str, target: Option<NodeId>) -> (String, Option<Range<usize>>) {
    let mut out = String::with_capacity(raw.len());
    let mut found: Option<Range<usize>> = None;
    for run in markup::parse(raw) {
        if run.kind == markup::Kind::Marker {
            continue;
        }
        let start = out.len();
        push_collapsed_newlines(&mut out, &raw[run.range]);
        let end = out.len();
        if found.is_none() {
            if let (Some(want), markup::Kind::Link { url }) = (target, &run.kind) {
                if url.strip_prefix("flowie:").and_then(|s| s.parse::<NodeId>().ok()) == Some(want) {
                    found = Some(start..end);
                }
            }
        }
    }
    (out, found)
}

/// Slice a single-line window of up to `max_chars` characters centered around `span`
/// (or from the start when `span` is `None`), adding `"…"` at truncated edges and
/// remapping `span` into the returned string.
fn window_snippet(plain: String, span: Option<Range<usize>>, max_chars: usize) -> Snippet {
    let chars: Vec<(usize, char)> = plain.char_indices().collect();
    let total = chars.len();
    if total <= max_chars || max_chars == 0 {
        return Snippet { text: plain, highlight: span };
    }

    let (win_start, win_end) = match &span {
        Some(r) => {
            let h_start = chars.partition_point(|&(b, _)| b < r.start);
            let h_end = chars.partition_point(|&(b, _)| b < r.end);
            let center = (h_start + h_end) / 2;
            let half = max_chars / 2;
            let mut start = center.saturating_sub(half);
            let mut end = (start + max_chars).min(total);
            if end - start < max_chars {
                start = end.saturating_sub(max_chars);
            }
            // If the full link label fits inside the window, never chop off its start/end.
            if h_end.saturating_sub(h_start) <= max_chars {
                if h_start < start {
                    start = h_start;
                    end = (start + max_chars).min(total);
                } else if h_end > end {
                    end = h_end;
                    start = end.saturating_sub(max_chars);
                }
            }
            (start, end)
        }
        None => (0, max_chars.min(total)),
    };

    let slice_start = chars[win_start].0;
    let slice_end = if win_end < total { chars[win_end].0 } else { plain.len() };
    let mut text = String::with_capacity(slice_end - slice_start + 6);
    let prefix_len = if win_start > 0 {
        text.push('…');
        '…'.len_utf8()
    } else {
        0
    };
    text.push_str(&plain[slice_start..slice_end]);
    if win_end < total {
        text.push('…');
    }
    let highlight = span.and_then(|r| {
        let s = r.start.max(slice_start);
        let e = r.end.min(slice_end);
        (s < e).then(|| (prefix_len + (s - slice_start))..(prefix_len + (e - slice_start)))
    });
    Snippet { text, highlight }
}

pub(crate) fn backlink_source_raw<'a>(raw_text: &'a str, raw_note: &'a str, target: Option<NodeId>) -> &'a str {
    let raw_links_to = |raw: &str, want: NodeId| {
        markup::parse(raw).into_iter().any(|run| match run.kind {
            markup::Kind::Link { url } => url.strip_prefix("flowie:").and_then(|s| s.parse::<NodeId>().ok()) == Some(want),
            _ => false,
        })
    };
    if let Some(want) = target {
        if !raw_links_to(raw_text, want) && !raw_note.is_empty() && raw_links_to(raw_note, want) {
            return raw_note;
        }
    }
    raw_text
}

/// Extract a centered snippet for a backlink item.
/// Notes are hidden by default and only used if `raw_text` does not contain the link
/// to `target` (i.e. when the backlink came solely from `node.note`).
pub(crate) fn extract_snippet(raw_text: &str, raw_note: &str, target: Option<NodeId>, max_chars: usize) -> Snippet {
    let (plain_text, span_text) = plain_with_target_span(raw_text, target);
    let (plain, span) = if target.is_some() && span_text.is_none() && !raw_note.is_empty() {
        let (plain_note, span_note) = plain_with_target_span(raw_note, target);
        if span_note.is_some() {
            (plain_note, span_note)
        } else {
            (plain_text, span_text)
        }
    } else {
        (plain_text, span_text)
    };
    window_snippet(plain, span, max_chars)
}

fn estimate_wrapped_lines(display_text: &str, avail_width: f32, font: &gpui::Font, window: &Window) -> usize {
    if display_text.is_empty() {
        return 1;
    }
    let system = window.text_system();
    let font_id = system.resolve_font(font);
    let mut glyphs: HashMap<char, f32> = HashMap::new();
    wrap_lines(display_text, avail_width.max(120.), |ch| {
        *glyphs
            .entry(ch)
            .or_insert_with(|| system.advance(font_id, px(BACKLINK_FONT_SIZE), ch).map_or(BACKLINK_FONT_SIZE * 0.5, |a| f32::from(a.width)))
    })
}

fn render_snippet_text(snippet: Snippet, theme: Theme, window: &Window) -> AnyElement {
    let font = window.text_style().font();
    if snippet.text.is_empty() {
        return div().flex_1().min_w_0().text_color(theme.colors.muted).child(t!("common.untitled")).into_any_element();
    }
    let base_color = theme.colors.text;
    let total_len = snippet.text.len();
    let runs = match snippet.highlight {
        Some(r) if r.start < r.end && r.end <= total_len => {
            let mut runs = Vec::with_capacity(3);
            if r.start > 0 {
                runs.push(TextRun {
                    len: r.start,
                    font: font.clone(),
                    color: base_color,
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                });
            }
            runs.push(TextRun {
                len: r.end - r.start,
                font: font.clone(),
                color: theme.colors.link,
                background_color: Some(theme.colors.link.opacity(0.08)),
                underline: None,
                strikethrough: None,
            });
            if r.end < total_len {
                runs.push(TextRun {
                    len: total_len - r.end,
                    font,
                    color: base_color,
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                });
            }
            runs
        }
        _ => vec![TextRun { len: total_len, font, color: base_color, background_color: None, underline: None, strikethrough: None }],
    };
    div().w_full().min_w_0().max_h(px(60.)).overflow_hidden().child(StyledText::new(snippet.text).with_runs(runs)).into_any_element()
}

#[derive(Clone, Copy)]
pub(super) struct BacklinkListOpts {
    pub target: Option<NodeId>,
    pub mirror: bool,
    pub max_chars: usize,
    pub path_width: f32,
    pub content_width: f32,
    pub popovers: bool,
    pub in_popover: bool,
}

impl NodePage {
    /// Toggle inline child expansion for `id` inside backlinks without mutating `Tree`.
    pub fn toggle_backlink_expanded(&mut self, id: NodeId, cx: &mut Context<Self>) {
        if !self.expanded_backlinks.remove(&id) {
            let has_kids = {
                let s = self.session.read(cx);
                s.ws.tree.contains(id) && s.ws.tree.has_children(s.ws.tree.source(id))
            };
            if has_kids {
                self.expanded_backlinks.insert(id);
            }
        }
        self.invalidate_footer_height();
        cx.notify();
    }

    /// Toggle multi-line text expansion for a long backlink item in the page footer.
    pub fn toggle_backlink_text_expanded(&mut self, id: NodeId, cx: &mut Context<Self>) {
        if !self.expanded_backlink_texts.remove(&id) && self.session.read(cx).ws.tree.contains(id) {
            self.expanded_backlink_texts.insert(id);
        }
        self.invalidate_footer_height();
        cx.notify();
    }

    pub(super) fn invalidate_footer_height(&mut self) {
        self.heights.edges.1 = None;
        self.heights.bounds_stale = true;
        let footer_ix = self.display.len() + HEAD;
        if footer_ix < self.list.item_count() {
            self.list.remeasure_items(footer_ix..footer_ix + 1);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn render_footer_backlink_body(
        &self,
        src_id: NodeId,
        raw: &str,
        code: bool,
        completed: bool,
        target: Option<NodeId>,
        avail_w: f32,
        text_expanded: bool,
        popovers: bool,
        theme: Theme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> (AnyElement, bool) {
        if raw.trim().is_empty() {
            return (div().w_full().min_w_0().text_color(theme.colors.muted).child(t!("common.untitled")).into_any_element(), false);
        }
        let mut font = window.text_style().font();
        font.family = theme.fonts.content.into();
        let color = if completed { theme.colors.muted } else { theme.colors.text };
        let terms = self.highlight_terms.clone();
        let style = rich::Style { theme: &theme, font: font.clone(), color, completed, highlights: &terms, code, overdue_before: None };
        let (mut pieces, _) = rich::build_display(raw, &style);

        let mut plain_measure = String::new();
        for piece in &mut pieces {
            match piece {
                Piece::Text { text, clicks, pills, .. } => {
                    plain_measure.push_str(text);
                    if let Some(want) = target {
                        for (click_range, click) in clicks.iter() {
                            if matches!(click, Click::Node(n) if *n == want) {
                                for pill in pills.iter_mut() {
                                    if pill.disp_range.start < click_range.end
                                        && click_range.start < pill.disp_range.end
                                        && pill.bg != theme.colors.search_hit
                                    {
                                        pill.bg = theme.colors.link.opacity(0.18);
                                    }
                                }
                            }
                        }
                    }
                }
                Piece::Math { source, display, .. } => {
                    if *display {
                        plain_measure.push('\n');
                        plain_measure.push_str(source);
                        plain_measure.push('\n');
                    } else {
                        plain_measure.push('$');
                        plain_measure.push_str(source);
                        plain_measure.push('$');
                    }
                }
            }
        }

        let overflows = estimate_wrapped_lines(&plain_measure, avail_w, &font, window) > FOOTER_MAX_LINES;
        let has_math = pieces.iter().any(|p| matches!(p, Piece::Math { .. }));
        let body = if !has_math {
            match pieces.into_iter().next() {
                Some(Piece::Text { text, runs, pills, .. }) => {
                    div().w_full().min_w_0().child(PilledText::new(text, runs, pills, theme.radius.sm))
                }
                _ => div().w_full().min_w_0().text_color(theme.colors.muted).child(t!("common.untitled")),
            }
        } else {
            let mfs = BACKLINK_FONT_SIZE * MATH_SCALE;
            let mut inline_children: Vec<AnyElement> = Vec::new();
            for piece in pieces {
                match piece {
                    Piece::Text { text, runs, pills, .. } => {
                        for tok in rich::tokens_preserving_pills(&text, &pills) {
                            let s = text[tok.clone()].to_string();
                            let r = rich::slice_runs(&runs, tok.clone());
                            let p = rich::slice_pills(&pills, tok);
                            inline_children
                                .push(div().h(px(BACKLINK_LINE_H)).child(PilledText::new(s, r, p, theme.radius.sm)).into_any_element());
                        }
                    }
                    Piece::Math { source, display, raw_range, layout, diagnostics } => {
                        let (laid, diagnostics) = match layout {
                            Some(l) => (Ok(l), diagnostics),
                            None => match rich::layout_math_tolerant(&source, display) {
                                Ok(tol) => (Ok(tol.layout), tol.diagnostics),
                                Err(e) => (Err(e), std::sync::Arc::from([])),
                            },
                        };
                        let hard_error = laid.as_ref().err().map(|e| gpui::SharedString::from(e.clone()));
                        let warn_badge = self.render_math_warning_badge(
                            ("backlink-math-warn", src_id.as_usize() ^ raw_range.start),
                            Some(src_id),
                            source.clone(),
                            display,
                            diagnostics,
                            hard_error,
                            popovers,
                            cx,
                        );
                        let m = math(source, display).font_size(px(mfs)).color(color).with_layout(laid);
                        if display {
                            inline_children.push(
                                div().w_full().flex().items_center().gap(px(6.)).py_1().child(m).children(warn_badge).into_any_element(),
                            );
                        } else if let Some(badge) = warn_badge {
                            inline_children
                                .push(div().px(px(1.)).flex().items_center().gap(px(1.)).child(m).child(badge).into_any_element());
                        } else {
                            inline_children.push(div().px(px(1.)).child(m).into_any_element());
                        }
                    }
                }
            }
            div().w_full().min_w_0().flex().flex_wrap().items_end().children(inline_children)
        };

        let clamped =
            if overflows && !text_expanded { body.max_h(px(FOOTER_MAX_LINES as f32 * BACKLINK_LINE_H)).overflow_hidden() } else { body };
        (clamped.into_any_element(), overflows)
    }

    pub(super) fn render_backlink_groups(
        &self,
        ids: &[NodeId],
        opts: BacklinkListOpts,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let theme = cx.theme();
        let groups = {
            let s = self.session.read(cx);
            group_by_parent(&s.ws.tree, ids)
        };
        let mut out = Vec::with_capacity(groups.len());
        for group in groups {
            let header = self.render_parent_path(group.parent, opts.path_width, opts.popovers, theme.font_size.caption, window, cx);
            let mut rows = Vec::with_capacity(group.items.len());
            for id in group.items {
                let mut visited = HashSet::new();
                rows.push(self.render_backlink_item(id, 0, opts, &mut visited, window, cx));
            }
            out.push(div().flex().flex_col().gap(px(2.)).pt_2().pb_1().child(div().px_1().child(header)).children(rows).into_any_element());
        }
        out
    }

    fn render_backlink_item(
        &self,
        id: NodeId,
        depth: usize,
        opts: BacklinkListOpts,
        visited: &mut HashSet<NodeId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let (src_id, source_raw, snippet, is_code, is_mirror, completed, has_kids, folded_kids, children) = {
            let s = self.session.read(cx);
            let node = s.ws.tree.node(id);
            let src_id = s.ws.tree.source(id);
            let src = s.ws.tree.node(src_id);
            let source_raw = backlink_source_raw(&src.text, &src.note, opts.target).to_string();
            let snippet = if opts.in_popover {
                extract_snippet(&src.text, &src.note, opts.target, opts.max_chars)
            } else {
                Snippet { text: String::new(), highlight: None }
            };
            let has_kids = s.ws.tree.has_children(src_id);
            let folded_kids = node.collapsed && has_kids;
            let children = if has_kids && depth < MAX_BACKLINK_DEPTH && self.expanded_backlinks.contains(&id) {
                s.ws.tree.children(src_id).to_vec()
            } else {
                Vec::new()
            };
            (
                src_id,
                source_raw,
                snippet,
                src.kind == BlockKind::Code,
                (depth == 0 && opts.mirror) || node.mirror != ROOT,
                src.completed,
                has_kids,
                folded_kids,
                children,
            )
        };
        let is_expanded = has_kids && self.expanded_backlinks.contains(&id);
        let is_text_expanded = self.expanded_backlink_texts.contains(&id);
        let id_salt = id.as_usize().wrapping_mul(31).wrapping_add(depth).wrapping_add(if opts.mirror { 1_000 } else { 0 });

        let chevron_key = if opts.in_popover { "popover-ref-chevron" } else { "backlink-chevron" };
        let dot_key = if opts.in_popover { "popover-ref-dot" } else { "backlink-dot" };
        let row_key = if opts.in_popover { "popover-ref" } else { "backlink" };
        let text_key = if opts.in_popover { "popover-ref-text" } else { "backlink-text" };

        let chevron = if has_kids {
            div()
                .id((chevron_key, id_salt))
                .flex_none()
                .w(px(16.))
                .h(px(20.))
                .flex()
                .items_center()
                .justify_center()
                .rounded_sm()
                .cursor_pointer()
                .hover(|s| s.bg(theme.colors.hover))
                .child(crate::ui::icons::icon(if is_expanded { "chevron-down" } else { "chevron-right" }, 11.0, theme.colors.muted))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.toggle_backlink_expanded(id, cx);
                }))
                .into_any_element()
        } else {
            div().flex_none().w(px(16.)).h(px(20.)).into_any_element()
        };

        let dot = div()
            .id((dot_key, id_salt))
            .flex_none()
            .w(px(18.))
            .h(px(20.))
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .child(crate::pages::bullet_dot(theme, folded_kids, is_mirror, completed))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |this, _, window, cx| {
                cx.stop_propagation();
                this.zoom_to(id, window, cx);
            }));

        let (body_el, overflows) = if opts.in_popover {
            (render_snippet_text(snippet, theme, window), false)
        } else {
            let avail_w = (opts.content_width - 2. * crate::pages::PAD_X - 52. - depth as f32 * 36.).max(120.);
            self.render_footer_backlink_body(
                src_id,
                &source_raw,
                is_code,
                completed,
                opts.target,
                avail_w,
                is_text_expanded,
                opts.popovers,
                theme,
                window,
                cx,
            )
        };
        let mut text_btn = div()
            .id((text_key, id_salt))
            .w_full()
            .min_w_0()
            .cursor_pointer()
            .child(body_el)
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |this, _, window, cx| this.locate_node(id, window, cx)));
        if opts.popovers {
            text_btn = self.popover_anchor(text_btn, PopoverKind::Link(src_id), false, cx);
        }

        let mut text_col = v_flex().flex_1().min_w_0().items_start().child(text_btn);
        if !opts.in_popover && overflows {
            let label = if is_text_expanded { t!("outline.show_less") } else { t!("outline.show_more") };
            text_col = text_col.child(
                div()
                    .id(("backlink-more", id_salt))
                    .mt(px(2.))
                    .px_1()
                    .rounded_sm()
                    .text_size(px(12.))
                    .line_height(px(16.))
                    .text_color(theme.colors.link)
                    .cursor_pointer()
                    .hover(|s| s.bg(theme.colors.hover))
                    .child(label)
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.toggle_backlink_text_expanded(id, cx);
                    })),
            );
        }

        let row = div()
            .id((row_key, id_salt))
            .flex()
            .items_start()
            .gap(px(4.))
            .w_full()
            .px(px(4.))
            .py(px(3.))
            .rounded(theme.radius.sm)
            .text_size(px(BACKLINK_FONT_SIZE))
            .line_height(px(BACKLINK_LINE_H))
            .hover(|s| s.bg(theme.colors.hover))
            .child(chevron)
            .child(dot)
            .child(text_col);

        if children.is_empty() || !visited.insert(src_id) {
            return row.into_any_element();
        }
        let child_els: Vec<AnyElement> =
            children.into_iter().map(|child_id| self.render_backlink_item(child_id, depth + 1, opts, visited, window, cx)).collect();
        visited.remove(&src_id);

        div()
            .flex()
            .flex_col()
            .w_full()
            .child(row)
            .child(
                div()
                    .ml(px(32.5))
                    .pl(px(3.5))
                    .border_l_1()
                    .border_color(theme.colors.guide)
                    .flex()
                    .flex_col()
                    .gap(px(1.))
                    .children(child_els),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn group_by_parent_preserves_first_seen_order() {
        let mut tree = Tree::new();
        let top = tree.create_at(ROOT, 0, "top");
        let p1 = tree.create_at(ROOT, 1, "p1");
        let a1 = tree.create_at(p1, 0, "a1");
        let a2 = tree.create_at(p1, 1, "a2");
        let p2 = tree.create_at(ROOT, 2, "p2");
        let b1 = tree.create_at(p2, 0, "b1");

        let groups = group_by_parent(&tree, &[a1, b1, top, a2]);
        assert_eq!(groups.len(), 3);
        assert_eq!(groups[0], BacklinkGroup { parent: p1, items: vec![a1, a2] });
        assert_eq!(groups[1], BacklinkGroup { parent: p2, items: vec![b1] });
        assert_eq!(groups[2], BacklinkGroup { parent: ROOT, items: vec![top] });
    }

    #[test]
    fn extract_snippet_hides_notes_unless_link_only_in_note() {
        let target = NodeId(42);
        let text_with_link = format!("See [Target Page](flowie:{target}) here");
        let s = extract_snippet(&text_with_link, "Hidden note body", Some(target), 90);
        assert_eq!(s.text, "See Target Page here");
        let r = s.highlight.expect("target span highlighted");
        assert_eq!(&s.text[r], "Target Page");

        let note_with_link = format!("Mentioned inside note: [Target Page](flowie:{target}) ok");
        let s2 = extract_snippet("Bullet title without link", &note_with_link, Some(target), 90);
        assert_eq!(s2.text, "Mentioned inside note: Target Page ok");
        let r2 = s2.highlight.expect("note fallback span highlighted");
        assert_eq!(&s2.text[r2], "Target Page");
    }

    #[test]
    fn extract_snippet_centers_around_link_and_collapses_newlines_with_unicode() {
        let target = NodeId(99);
        let prefix = "前置说明文字内容非常长需要被截断".repeat(4);
        let suffix = "后续补充说明也很长需要截断处理".repeat(4);
        let raw = format!("{prefix}\n第二行 [核心节点](flowie:{target})\r\n{suffix}");
        let s = extract_snippet(&raw, "", Some(target), 30);
        assert!(!s.text.contains('\n') && !s.text.contains('\r'));
        assert!(s.text.starts_with('…'));
        assert!(s.text.ends_with('…'));
        let r = s.highlight.expect("link span preserved in sliced snippet");
        assert_eq!(&s.text[r], "核心节点");
    }
}
