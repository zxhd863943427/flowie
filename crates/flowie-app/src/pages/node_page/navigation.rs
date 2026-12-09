//! Zoom navigation, scroll restoration, live search bar, and smooth wheel scroll.

use flowie_core::{NodeId, Query, ViewOptions, ROOT};
use gpui::{div, prelude::*, px, AnyElement, App, Context, Pixels, Window};

use crate::components::IconButton;
use crate::i18n::t;
use crate::pages::PageEvent;
use crate::platform::Instant;
use crate::search_work;
use crate::ui::anim::{self, Tween};
use crate::ui::theme::ActiveTheme;

use super::{Edit, NodePage, Target, HEAD};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ScrollRow {
    Header,
    Bullet(NodeId),
    Footer,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PageScroll {
    pub row: ScrollRow,
    pub offset: Pixels,
    // Visible ancestors (nearest first), then the neighboring occurrences. The old index
    // also gives us a nearby row if an entire branch was removed.
    nearby: Vec<NodeId>,
    index: usize,
}

impl PageScroll {
    pub fn encode(&self, zoom: NodeId) -> String {
        let row = match self.row {
            ScrollRow::Header => zoom.to_string(),
            ScrollRow::Bullet(id) => id.to_string(),
            ScrollRow::Footer => "footer".to_owned(),
        };
        let mut s = format!("{zoom}:{row}:{}:{}", f32::from(self.offset), self.index);
        for id in &self.nearby {
            use std::fmt::Write as _;
            write!(s, ":{id}").unwrap();
        }
        s
    }

    pub fn decode(v: &str) -> Option<(NodeId, Self)> {
        let mut it = v.split(':');
        let zoom = it.next()?.parse().ok()?;
        let row = match it.next()? {
            "footer" => ScrollRow::Footer,
            id => match id.parse().ok()? {
                id if id == zoom => ScrollRow::Header,
                id => ScrollRow::Bullet(id),
            },
        };
        let offset: f32 = it.next()?.parse().ok()?;
        if !offset.is_finite() || offset < 0. {
            return None;
        }
        // Older workspaces store just zoom, row and offset.
        let index = it.next().map(str::parse).transpose().ok()?.unwrap_or(0);
        let nearby = it.map(str::parse).collect::<Result<_, _>>().ok()?;
        Some((zoom, Self { row, offset: px(offset), nearby, index }))
    }
}

/// The outline occurrence through which this visit was reached. Going up consumes one
/// level. Back and Forward restore the chain belonging to that particular visit.
#[derive(Clone, Debug)]
pub struct ZoomOrigin {
    parent: NodeId,
    entry: NodeId,
    up: NodeId,
    screen_y: Option<Pixels>,
    outer: Option<std::rc::Rc<ZoomOrigin>>,
}

pub(super) struct PreparedZoom {
    from: NodeId,
    id: NodeId,
    revision: u64,
    returning: bool,
    return_child: Option<NodeId>,
    child_y: Option<Pixels>,
}

#[derive(Clone, Copy)]
pub(super) struct ChildPlacement {
    child: NodeId,
    screen_y: Option<Pixels>,
    start: gpui::ListOffset,
    has_saved_scroll: bool,
}

fn find_origin(origin: &Option<std::rc::Rc<ZoomOrigin>>, target: NodeId) -> Option<std::rc::Rc<ZoomOrigin>> {
    let mut cur = origin.as_ref();
    while let Some(o) = cur {
        if o.parent == target {
            return Some(o.clone());
        }
        cur = o.outer.as_ref();
    }
    None
}

fn find_ancestor_origin(
    origin: &Option<std::rc::Rc<ZoomOrigin>>,
    target: NodeId,
    tree: &flowie_core::Tree,
) -> Option<std::rc::Rc<ZoomOrigin>> {
    if target == ROOT {
        return None;
    }
    let mut cur = origin.as_ref();
    while let Some(o) = cur {
        if o.parent != target && tree.is_ancestor(o.parent, target) {
            return Some(o.clone());
        }
        cur = o.outer.as_ref();
    }
    None
}

pub(super) const SEARCH_CLOSED_W: f32 = 28.;
pub(super) const SEARCH_OPEN_W: f32 = 240.;

#[derive(Default)]
pub struct WheelScroll {
    pending: Pixels,
    last_frame: Option<Instant>,
}

impl WheelScroll {
    const TAU: f32 = 0.06;

    pub fn stop(&mut self) {
        self.pending = Pixels::ZERO;
    }

    pub fn running(&self) -> bool {
        self.pending != Pixels::ZERO
    }

    pub fn push(&mut self, distance: Pixels) {
        if (distance > Pixels::ZERO) != (self.pending > Pixels::ZERO) {
            self.pending = Pixels::ZERO;
        }
        if !self.running() {
            self.last_frame = Some(Instant::now());
        }
        self.pending += distance;
    }

    pub fn set(&mut self, distance: Pixels) {
        if !self.running() {
            self.last_frame = Some(Instant::now());
        }
        self.pending = distance;
    }

    pub(super) fn step_with(&mut self, apply: impl FnMut(Pixels) -> bool) {
        if !self.running() {
            return;
        }
        let now = Instant::now();
        let dt = self.last_frame.map_or(1. / 60., |t| now.duration_since(t).as_secs_f32()).min(0.05);
        self.last_frame = Some(now);
        self.step_dt_with(dt, apply);
    }

    #[cfg(test)]
    pub(super) fn step_dt(&mut self, list: &gpui::ListState, map: &scrollmap::HeightMap, dt: f32) {
        self.step_dt_with(dt, |step| super::heights::scroll_by(map, list, step));
    }

    pub(super) fn step_dt_with(&mut self, dt: f32, mut apply: impl FnMut(Pixels) -> bool) {
        if !self.running() {
            return;
        }
        let mut step = self.pending * (1. - (-dt / Self::TAU).exp());
        if (self.pending - step).abs() < px(0.5) {
            step = self.pending;
        }
        if apply(step) {
            self.pending -= step;
        } else {
            self.stop();
        }
    }
}

/// Scroll delta needed to place `caret_center_y` at 45% of `view`'s height.
pub(super) fn typewriter_scroll_delta(caret_center_y: Pixels, view: gpui::Bounds<Pixels>) -> Option<Pixels> {
    if view.size.height <= px(0.) {
        return None;
    }
    let target_y = view.top() + view.size.height * 0.45;
    let delta = caret_center_y - target_y;
    (delta.abs() >= px(1.5)).then_some(delta)
}

/// Whether clicking an internal link `[label](flowie:id)` should zoom into `id`
/// rather than locating `id` inside its parent page.
pub(crate) fn should_zoom_internal_link(tree: &flowie_core::Tree, id: NodeId) -> bool {
    if id == ROOT || !tree.contains(id) {
        return true;
    }
    tree.has_children(tree.source(id)) || tree.parent(id) == ROOT
}

#[derive(Clone)]
pub(super) struct CompletedSearch {
    pub rows_gen: u64,
    pub zoom: NodeId,
    pub tree_id: u64,
    pub content_rev: u64,
    pub hide_completed: bool,
    pub keep_visible: Option<NodeId>,
    pub query: flowie_core::search::Query,
}

impl NodePage {
    pub fn zoom_to(&mut self, id: NodeId, window: &mut Window, cx: &mut Context<Self>) {
        if self.compact_capture {
            if self.popover.close() {
                cx.notify();
            }
            return;
        }
        let id = {
            let s = self.session.read(cx);
            if s.ws.tree.contains(id) {
                id
            } else {
                ROOT
            }
        };
        if id != self.zoom {
            if self.ephemeral {
                self.open_zoom(id, true, window, cx);
            } else {
                cx.emit(PageEvent::Navigate(crate::pages::PageRoute::Node(id)));
            }
        } else {
            self.open_zoom(id, true, window, cx);
        }
    }

    pub fn flash_nodes(&mut self, ids: impl IntoIterator<Item = NodeId>, cx: &mut Context<Self>) {
        let mut any = false;
        for id in ids {
            if self.session.read(cx).ws.tree.contains(id) {
                self.anims.start(id, anim::Channel::Flash, anim::FLASH);
                any = true;
            }
        }
        if any {
            cx.notify();
        }
    }

    /// Expand collapsed ancestors strictly between `parent` and `focus_node` so `focus_node`
    /// is visible when zoomed to `parent`. Does not add an undo step.
    pub(super) fn expand_ancestors_between(&mut self, parent: NodeId, focus_node: NodeId, cx: &mut Context<Self>) -> bool {
        self.session.update(cx, |s, _| {
            if !s.ws.tree.contains(focus_node) {
                return false;
            }
            let mut expanded = false;
            let mut cur = s.ws.tree.parent(focus_node);
            while cur != ROOT && cur != parent && s.ws.tree.contains(cur) {
                if s.ws.tree.node(cur).collapsed {
                    s.ws.tree.set_collapsed(cur, false);
                    expanded = true;
                }
                cur = s.ws.tree.parent(cur);
            }
            if expanded {
                s.ws.tree.take_journal();
                s.ws.persist();
            }
            expanded
        })
    }

    /// Open `parent` (if needed), expand any collapsed ancestors down to `focus_node`,
    /// position `focus_node` comfortably in the viewport, focus it, and flash it.
    pub fn open_and_locate(&mut self, parent: NodeId, focus_node: NodeId, window: &mut Window, cx: &mut Context<Self>) {
        self.popover.close();
        self.wheel.stop();
        let expanded = self.expand_ancestors_between(parent, focus_node, cx);
        let already_on_page = self.zoom == parent && self.prepared_zoom.is_none();
        if !already_on_page {
            self.open_zoom(parent, false, window, cx);
        } else if expanded {
            self.refresh(false, cx);
        }
        if !self.query.is_empty() && self.list_item(focus_node).is_none() {
            self.set_query(String::new(), cx);
        }
        let contains = self.session.read(cx).ws.tree.contains(focus_node);
        if contains {
            if !self.reading_mode {
                let len = {
                    let s = self.session.read(cx);
                    s.ws.tree.node(s.ws.tree.source(focus_node)).text.len()
                };
                self.begin_edit(Target::Text(focus_node), len, false, cx);
            } else {
                self.set_edit_only(None, cx);
            }
            window.focus(&self.focus, cx);
            self.child_placement = Some(ChildPlacement {
                child: focus_node,
                screen_y: None,
                start: self.list.logical_scroll_top(),
                has_saved_scroll: already_on_page,
            });
            self.flash_nodes([focus_node], cx);
        } else {
            self.set_edit_only(None, cx);
            window.focus(&self.focus, cx);
        }
        cx.notify();
    }

    /// Locate `id` inside its parent page (`tree.parent(id)`), revealing and pulsing it.
    pub fn locate_node(&mut self, id: NodeId, window: &mut Window, cx: &mut Context<Self>) {
        self.popover.close();
        let parent = {
            let s = self.session.read(cx);
            s.ws.tree.contains(id).then(|| s.ws.tree.parent(id))
        };
        let Some(parent) = parent else {
            cx.emit(PageEvent::Toast(t!("toast.bullet_deleted").to_string()));
            cx.notify();
            return;
        };
        if self.zoom == parent || self.ephemeral {
            self.open_and_locate(parent, id, window, cx);
        } else {
            cx.emit(PageEvent::FocusRestoreAndOpen { parent, focus_node: id });
        }
    }

    /// Open an internal `[label](flowie:id)` link: zoom when `id` has children or lives on
    /// Home (`parent == ROOT`); otherwise locate `id` inside its parent page.
    pub fn open_internal_link(&mut self, id: NodeId, window: &mut Window, cx: &mut Context<Self>) {
        if self.compact_capture {
            if self.popover.close() {
                cx.notify();
            }
            return;
        }
        let decision = {
            let s = self.session.read(cx);
            s.ws.tree.contains(id).then(|| should_zoom_internal_link(&s.ws.tree, id))
        };
        match decision {
            None => {
                cx.emit(PageEvent::Toast(t!("toast.bullet_deleted").to_string()));
                cx.notify();
            }
            Some(true) => self.zoom_to(id, window, cx),
            Some(false) => self.locate_node(id, window, cx),
        }
    }

    pub fn remember_scroll(&mut self) {
        if !self.query.is_empty() {
            return;
        }
        self.page_scrolls.insert(self.zoom, self.scroll_anchor());
    }

    /// Keep occurrence IDs, including virtual rows inside a mirror. Capture the old path
    /// while the outline is still here, since a removed row no longer has a tree parent.
    pub fn scroll_anchor(&self) -> PageScroll {
        let mut scroll = self.list.logical_scroll_top();
        // At an exact row boundary GPUI may report the end of the preceding row.
        while let Some(bounds) = self.list.bounds_for_item(scroll.item_ix) {
            if scroll.offset_in_item < bounds.size.height || scroll.item_ix >= self.display.len() + HEAD {
                break;
            }
            scroll.offset_in_item -= bounds.size.height;
            scroll.item_ix += 1;
        }
        let ix = scroll.item_ix.saturating_sub(HEAD);
        let mut nearby = Vec::new();
        let row = if scroll.item_ix < HEAD {
            ScrollRow::Header
        } else if let Some(d) = self.display.get(ix) {
            let mut depth = d.row.depth;
            for prev in self.display[..ix].iter().rev() {
                if depth == 0 {
                    break;
                }
                if !prev.leaving && prev.row.depth < depth {
                    nearby.push(prev.row.id);
                    depth = prev.row.depth;
                }
            }
            nearby.extend(self.display[ix + 1..].iter().find(|d| !d.leaving).map(|d| d.row.id));
            nearby.extend(self.display[..ix].iter().rev().find(|d| !d.leaving).map(|d| d.row.id));
            ScrollRow::Bullet(d.row.id)
        } else {
            ScrollRow::Footer
        };
        PageScroll { row, offset: scroll.offset_in_item, index: ix, nearby }
    }

    pub(super) fn resolve_anchor(&self, anchor: &PageScroll) -> gpui::ListOffset {
        let ix = match anchor.row {
            ScrollRow::Header => Some(0),
            ScrollRow::Footer => Some(self.display.len() + HEAD),
            ScrollRow::Bullet(id) => self.display_index(id).map(|ix| ix + HEAD),
        };
        if let Some(item_ix) = ix {
            return gpui::ListOffset { item_ix, offset_in_item: anchor.offset };
        }
        let row = anchor.nearby.iter().find_map(|&id| self.display_index(id)).or_else(|| {
            (!self.rows.is_empty()).then(|| {
                let ix = anchor.index.min(self.rows.len() - 1);
                self.row_to_display_index(ix)
            })
        });
        gpui::ListOffset { item_ix: row.map_or(0, |ix| ix + HEAD), offset_in_item: px(0.) }
    }

    pub(super) fn on_user_scroll(&mut self) {
        self.title_settle_suppressed.set(false);
        self.restored_top = None;
        self.reveal_input_caret = false;
        self.follow_row = None;
        self.heights.note_scroll();
    }

    /// Scroll the list so the caret's visual line sits at 45% of the viewport height.
    pub(super) fn align_caret_typewriter(&mut self, caret_center_y: Pixels, window: &mut Window, cx: &mut Context<Self>) {
        let view = self.list.viewport_bounds();
        let Some(delta) = typewriter_scroll_delta(caret_center_y, view) else {
            return;
        };
        if delta < px(0.) && self.scroll_px(cx) <= 0.5 {
            return;
        }
        if self.config.read(cx).config().smooth_scroll {
            self.wheel.set(delta);
            cx.notify();
        } else {
            let before = self.list.logical_scroll_top();
            self.scroll_by_pixels(delta, window, cx);
            if self.list.logical_scroll_top() != before {
                window.refresh();
                cx.notify();
            }
        }
    }

    pub(super) fn restore_top(&mut self, top: gpui::ListOffset) {
        self.wheel.stop();
        self.follow_edit = 0;
        self.follow_row = None;
        self.child_placement = None;
        self.title_settle = None;
        self.restored_top = Some(top);
        self.title_settle_suppressed.set(true);
        self.heights.note_layout_reset();
        self.list.scroll_to(top);
        self.sync_scroll_top_row();
        if top.offset_in_item > px(0.) {
            // Clamp a saved offset against this row's *actual* height on its next layout.
            self.list.remeasure_items(top.item_ix..top.item_ix + 1);
        }
    }

    pub fn restore_scroll(&mut self) -> Option<NodeId> {
        if !self.query.is_empty() {
            return None;
        }
        let anchor = self.page_scrolls.get(&self.zoom)?;
        let top = self.resolve_anchor(anchor);
        self.restore_top(top);
        top.item_ix.checked_sub(HEAD).and_then(|ix| self.display.get(ix)).map(|d| d.row.id)
    }

    fn visible_return_target(&self, candidate: NodeId, cx: &App) -> Option<NodeId> {
        let tree = &self.session.read(cx).ws.tree;
        if self.resolve_display_index_in(candidate, tree).is_some() {
            return Some(candidate);
        }
        let mut cur = tree.resolve(candidate);
        while cur != ROOT && cur != self.zoom && tree.contains(cur) {
            cur = tree.parent(cur);
            if cur == self.zoom {
                break;
            }
            if self.resolve_display_index_in(cur, tree).is_some() {
                return Some(cur);
            }
            if self.zoom.is_virtual() || tree.node(self.zoom).mirror != ROOT {
                if let Some(&v) = self.virtual_rows.iter().find(|&&v| tree.resolve(v) == cur && self.display_index(v).is_some()) {
                    return Some(v);
                }
            }
        }
        None
    }

    fn switch_zoom(&mut self, id: NodeId, cx: &mut Context<Self>) -> PreparedZoom {
        self.remember_scroll();
        let from = self.zoom;
        let origin = self.zoom_origin.clone();
        let mut returning = false;
        let mut return_child = None;
        let mut child_y = None;
        if id == from {
            self.zoom_origin = origin;
        } else if let Some(matched) = find_origin(&origin, id) {
            self.zoom_origin = matched.outer.clone();
            returning = true;
            return_child = Some(matched.entry);
            child_y = matched.screen_y;
        } else if self.session.read(cx).ws.tree.is_ancestor(id, from) {
            self.zoom_origin = find_ancestor_origin(&origin, id, &self.session.read(cx).ws.tree);
            returning = true;
        } else if let Some(ix) = self.display_index(id) {
            // Inside a mirror the stored tree parent belongs to the source. Keep the parent
            // occurrence from the displayed path so Up goes back through this same mirror.
            let depth = self.display[ix].row.depth;
            let up = if depth == 0 {
                from
            } else {
                self.display[..ix].iter().rev().find(|d| !d.leaving && d.row.depth < depth).map_or(from, |d| d.row.id)
            };
            let view = self.list.viewport_bounds();
            let screen_y = self
                .list
                .bounds_for_item(ix + HEAD)
                .filter(|b| b.top() < view.bottom() && b.bottom() > view.top())
                .map(|b| b.top() - view.top());
            self.zoom_origin = Some(std::rc::Rc::new(ZoomOrigin { parent: from, entry: id, up, screen_y, outer: origin }));
        } else {
            self.zoom_origin = None;
        }
        self.child_placement = None;
        self.restored_top = None;
        self.title_settle_suppressed.set(false);
        self.title_settle = None;
        self.follow_edit = 0;
        self.follow_row = None;
        self.wheel.stop();
        self.zoom = id;
        if id != from {
            self.expanded_backlinks.clear();
            self.footer_shown = super::footer::FOOTER_PAGE;
            self.expanded_backlink_texts.clear();
            self.query.clear();
            self.search_field.update(cx, |f, cx| {
                if !f.text().is_empty() {
                    f.set_text("", false, cx);
                }
            });
            self.search_open = false;
            self.search_tween = None;
            self.search_task = None;
            self.submit_search_when_ready = false;
            self.highlight_terms.clear();
            self.search_expanded.clear();
            self.search_sticky_nodes.clear();
        }
        self.set_edit_only(None, cx);
        self.block = None;
        self.close_inline();
        self.capsule_menu = None;
        self.alias_editor = None;
        self.anims.clear();
        self.session.update(cx, |s, _| {
            s.see_around(id);
            s.ws.history.seal();
            s.ws.set_meta("zoom", &id.to_string());
        });
        self.refresh_reset(cx);
        PreparedZoom { from, id, revision: self.session.read(cx).ws.tree.revision(), returning, return_child, child_y }
    }

    /// The host needs the new route and rows before it has a window. Finish the same switch
    /// in open_zoom once the window is available.
    pub fn prepare_zoom(&mut self, id: NodeId, cx: &mut Context<Self>) {
        if id != self.zoom {
            self.prepared_zoom = Some(self.switch_zoom(id, cx));
        }
    }

    pub fn open_zoom(&mut self, id: NodeId, pick_default_caret: bool, window: &mut Window, cx: &mut Context<Self>) {
        let id = if self.session.read(cx).ws.tree.contains(id) { id } else { ROOT };
        self.popover.close();
        let transition = match self.prepared_zoom.take().filter(|p| p.id == id && self.zoom == id) {
            Some(p) => {
                if p.revision != self.session.read(cx).ws.tree.revision() {
                    self.refresh_reset(cx);
                }
                p
            }
            None => self.switch_zoom(id, cx),
        };
        self.zoom_tween = Some(Tween::new(anim::ZOOM));
        let has_saved_scroll = self.query.is_empty() && self.page_scrolls.contains_key(&self.zoom);
        let top = self.restore_scroll();
        if pick_default_caret {
            let candidate = transition.return_child.unwrap_or(transition.from);
            let returned = if transition.returning && candidate != id { self.visible_return_target(candidate, cx) } else { None };
            let target = if let Some(child) = returned {
                self.child_placement =
                    Some(ChildPlacement { child, screen_y: transition.child_y, start: self.list.logical_scroll_top(), has_saved_scroll });
                Some(child)
            } else {
                top.or_else(|| self.rows.first().map(|r| r.id)).or_else(|| (id != ROOT).then_some(id))
            };
            let edit = target.map(|node| {
                let tree = &self.session.read(cx).ws.tree;
                Edit::new(Target::Text(node), tree.node(tree.source(node)).text.len())
            });
            self.set_edit_only(edit, cx);
            window.focus(&self.focus, cx);
        }
        cx.notify();
    }

    /// GPUI's list anchors its *top* item. Convert a child's screen position into one such
    /// anchor using real layout for just the rows between the child and the viewport top.
    /// The regular list pass that follows can then replace every height hint without drift.
    pub(super) fn place_returned_child(&mut self, viewport: gpui::Size<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(place) = self.child_placement.take() else { return };
        let Some(child) = ({
            let tree = &self.session.read(cx).ws.tree;
            self.list_item_in(place.child, tree)
        }) else {
            return;
        };
        let start = self.list.logical_scroll_top();
        if start != place.start || viewport.height <= px(0.) {
            return;
        }
        let width = f32::from(viewport.width);
        let child_height = px(self.measure_item_layout(child, Some(width), window, cx) as f32);
        let y = match place.screen_y {
            Some(y) => y.clamp(-(child_height - px(1.)).max(px(0.)), (viewport.height - px(1.)).max(px(0.))),
            None => {
                if place.has_saved_scroll && child >= start.item_ix {
                    let mut vis_y = -start.offset_in_item;
                    for ix in start.item_ix..child {
                        vis_y += px(self.measure_item_layout(ix, Some(width), window, cx) as f32);
                        if vis_y >= viewport.height {
                            break;
                        }
                    }
                    if vis_y >= px(0.) && vis_y + child_height <= viewport.height {
                        return;
                    }
                }
                (viewport.height / 3.).min((viewport.height - child_height).max(px(0.)))
            }
        };
        let mut top = gpui::ListOffset { item_ix: child, offset_in_item: -y };
        while top.offset_in_item < px(0.) && top.item_ix > 0 {
            top.item_ix -= 1;
            top.offset_in_item += px(self.measure_item_layout(top.item_ix, Some(width), window, cx) as f32);
        }
        top.offset_in_item = top.offset_in_item.max(px(0.));
        self.restore_top(top);
        self.title_scroll = self.scroll_px(cx);
        self.refine_around_anchor(top, window, cx);
    }

    pub fn zoom_in(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.compact_capture {
            if self.popover.close() {
                cx.notify();
            }
            return;
        }
        let id = self.block.map(|b| b.head).or_else(|| self.editing_node());
        if let Some(id) = id {
            if id != self.zoom {
                self.zoom_to(id, window, cx);
            }
        }
    }

    pub fn zoom_out(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.compact_capture {
            if self.popover.close() {
                cx.notify();
            }
            return;
        }
        if self.zoom != ROOT {
            let tree = &self.session.read(cx).ws.tree;
            let parent = self
                .zoom_origin
                .as_ref()
                .filter(|o| o.entry == self.zoom)
                .map(|o| o.up)
                .filter(|&p| self.zoom.is_virtual() && tree.contains(p))
                .unwrap_or_else(|| tree.parent(self.zoom));
            self.zoom_to(parent, window, cx);
        }
    }

    pub fn parse_query(&self, text: &str, cx: &App) -> Query {
        self.session.read(cx).parse_query(text)
    }

    pub fn view_options(&self, cx: &App) -> ViewOptions {
        let q = self.parse_query(&self.query, cx);
        let hide_completed = self.session.read(cx).hide_completed;
        let has_query = !q.is_empty();
        ViewOptions {
            hide_completed,
            query: has_query.then_some(q),
            search_expanded: if has_query && !self.search_expanded.is_empty() {
                std::sync::Arc::new(self.search_expanded.clone())
            } else {
                std::sync::Arc::default()
            },
            keep_visible: if has_query { self.editing_node().filter(|&id| self.search_keep == Some(id)) } else { None },
        }
    }

    pub fn find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.compact_capture {
            return;
        }
        self.search_field.update(cx, |f, cx| {
            f.focus(window, cx);
            f.select_all_text(cx);
        });
        cx.notify();
    }

    pub fn set_query(&mut self, q: String, cx: &mut Context<Self>) {
        if q == self.query {
            return;
        }
        if self.query.is_empty() {
            self.remember_scroll();
        }
        self.set_block_only(None, cx);
        self.query = q.clone();
        self.search_sticky_nodes.clear();
        // A new query shows what matches it. The bullet being edited stays only if it matches:
        // an edit can't go on in a bullet the results leave out.
        self.search_keep = None;
        if let Some(id) = self.editing_node().filter(|_| !q.is_empty()) {
            let query = self.parse_query(&q, cx);
            let s = self.session.read(cx);
            if s.ws.tree.contains(id) && query.matches(s.ws.tree.node(id)) {
                self.search_keep = Some(id);
            } else {
                self.set_edit_only(None, cx);
            }
        }
        if self.query.is_empty() {
            self.search_expanded.clear();
        }
        self.search_field.update(cx, |f, cx| {
            if f.text() != q {
                f.set_text(q, false, cx);
            }
        });
        self.submit_search_when_ready = false;
        self.filter_rows(cx);
        cx.notify();
    }

    pub(super) fn filter_rows(&mut self, cx: &mut Context<Self>) {
        self.filter_rows_keeping(true, cx);
    }

    /// Read search results again across idle slices on large outlines. `reset_list` starts the
    /// list (and its heights) over, for a new query; a change under the same query keeps them
    /// and splices the rows that differ.
    pub(super) fn filter_rows_keeping(&mut self, reset_list: bool, cx: &mut Context<Self>) {
        self.search_task = None;
        let opts = self.view_options(cx);
        let tree = &self.session.read(cx).ws.tree;
        if let Some(query) = opts.query.filter(|_| tree.len() >= search_work::LARGE_OUTLINE && tree.contains(self.zoom)) {
            let revision = tree.revision();
            let tree_id = tree.instance_id();
            let content_rev = tree.content_rev();
            let zoom = self.zoom;
            let hide_completed = opts.hide_completed;
            let keep_visible = opts.keep_visible;
            let clean_search = opts.search_expanded.is_empty() && self.search_sticky_nodes.is_empty();
            let highlights = query.highlight_terms();

            if clean_search {
                if let Some(prev) = self.last_completed_search.as_ref().filter(|prev| {
                    prev.rows_gen == self.rows_gen
                        && prev.zoom == zoom
                        && prev.tree_id == tree_id
                        && prev.content_rev == content_rev
                        && prev.hide_completed == hide_completed
                        && (keep_visible.is_none() || keep_visible == prev.keep_visible)
                        && query.is_refinement_of(&prev.query, hide_completed)
                }) {
                    let prev_query = prev.query.clone();
                    let base_rows_gen = self.rows_gen;
                    let completed_query = query.clone();
                    self.search_task = Some(search_work::schedule(cx, move |this, cx| {
                        let tree = &this.session.read(cx).ws.tree;
                        if tree.revision() != revision || this.rows_gen != base_rows_gen {
                            this.filter_rows_keeping(reset_list, cx);
                            return true;
                        }
                        let rows = flowie_core::flatten::refine_filtered_rows(tree, &this.rows, &query, &prev_query, keep_visible);
                        this.highlight_terms = highlights.clone();
                        this.apply_rows(rows, false, reset_list, cx);
                        this.last_completed_search = Some(CompletedSearch {
                            rows_gen: this.rows_gen,
                            zoom,
                            tree_id,
                            content_rev,
                            hide_completed,
                            keep_visible,
                            query: completed_query.clone(),
                        });
                        this.search_task = None;
                        if std::mem::take(&mut this.submit_search_when_ready) {
                            this.submit_search(cx);
                        }
                        cx.notify();
                        true
                    }));
                    return;
                }
            }

            let sticky: std::sync::Arc<std::collections::HashSet<NodeId>> = if !self.search_sticky_nodes.is_empty() {
                std::sync::Arc::new(self.search_sticky_nodes.iter().copied().collect())
            } else {
                std::sync::Arc::default()
            };
            let completed_query = query.clone();
            let mut scan = Some(
                flowie_core::flatten::FilterRows::new(tree, self.zoom, query, opts.hide_completed)
                    .with_expansion(opts.search_expanded.clone(), opts.keep_visible)
                    .with_sticky(sticky),
            );
            self.search_task = Some(search_work::schedule(cx, move |this, cx| {
                let tree = &this.session.read(cx).ws.tree;
                if tree.revision() != revision {
                    this.filter_rows_keeping(reset_list, cx);
                    return true;
                }
                if !search_work::run_slice(|n| scan.as_mut().unwrap().advance(tree, n)) {
                    return false;
                }
                let (rows, virtuals) = scan.take().unwrap().finish();
                this.session.update(cx, |s, _| s.ws.tree.add_virtuals(virtuals));
                this.highlight_terms = highlights.clone();
                this.apply_rows(rows, false, reset_list, cx);
                this.last_completed_search = clean_search.then(|| CompletedSearch {
                    rows_gen: this.rows_gen,
                    zoom,
                    tree_id,
                    content_rev,
                    hide_completed,
                    keep_visible,
                    query: completed_query.clone(),
                });
                this.search_task = None;
                if std::mem::take(&mut this.submit_search_when_ready) {
                    this.submit_search(cx);
                }
                cx.notify();
                true
            }));
        } else {
            self.last_completed_search = None;
            self.refresh_reset(cx);
            self.restore_scroll();
        }
    }

    pub(super) fn submit_search(&mut self, cx: &mut Context<Self>) {
        if self.search_task.is_some() {
            self.submit_search_when_ready = true;
        } else if let Some(first) = self.rows.first().map(|r| r.id) {
            if self.reading_mode {
                self.reveal(first);
                self.flash_nodes([first], cx);
            } else {
                let len = self.session.read(cx).ws.tree.content(first).text.len();
                self.begin_edit(Target::Text(first), len, true, cx);
            }
            cx.notify();
        }
    }

    pub fn clear_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.set_query(String::new(), cx);
        self.search_field.update(cx, |f, cx| f.focus(window, cx));
    }

    pub fn search_for(&mut self, q: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.compact_capture {
            return;
        }
        self.set_query(q.to_string(), cx);
        self.search_field.update(cx, |f, cx| f.focus(window, cx));
    }

    pub fn save_search(&mut self, cx: &mut Context<Self>) {
        let q = self.query.trim().to_string();
        if q.is_empty() {
            return;
        }
        let shortcut = crate::commands::keymap::keys_for("jump", self.config.read(cx).config())
            .into_iter()
            .next()
            .map(|k| crate::platform::key_text(&k))
            .unwrap_or_default();
        self.session.update(cx, |s, cx| s.toggle_saved_search(&q, &shortcut, cx));
        cx.notify();
    }

    pub fn jump_match(&mut self, dir: isize, window: &mut Window, cx: &mut Context<Self>) {
        let q = self.parse_query(&self.query, cx);
        if q.is_empty() {
            return;
        }
        // A deliberate Next/Previous must use the current results even when it races typing.
        if self.search_task.is_some() {
            self.refresh_reset(cx);
        }
        let hits: Vec<NodeId> = {
            let s = self.session.read(cx);
            self.rows.iter().map(|r| r.id).filter(|id| q.matches(s.ws.tree.node(s.ws.tree.source(*id)))).collect()
        };
        if hits.is_empty() {
            return;
        }
        let cur = self.editing_node().and_then(|id| hits.iter().position(|h| *h == id));
        let next = match cur {
            Some(i) => (i as isize + dir).rem_euclid(hits.len() as isize) as usize,
            None if dir > 0 => 0,
            None => hits.len() - 1,
        };
        let id = hits[next];
        if self.reading_mode {
            self.reveal(id);
            self.flash_nodes([id], cx);
            window.focus(&self.focus, cx);
        } else {
            let len = {
                let s = self.session.read(cx);
                s.ws.tree.node(s.ws.tree.source(id)).text.len()
            };
            self.start_edit(Target::Text(id), len, window, cx);
        }
        cx.emit(PageEvent::Toast(t!("toast.match", index = next + 1, total = hits.len())));
    }

    pub(super) fn search_openness(&mut self, window: &Window, cx: &App) -> f32 {
        let open = !self.query.is_empty() || self.search_field.read(cx).is_focused(window);
        if open != self.search_open {
            let from = self.current_search_openness();
            self.search_open = open;
            self.search_tween = Some((Tween::new(anim::SEARCH), from));
        }
        self.current_search_openness()
    }

    fn current_search_openness(&self) -> f32 {
        let to = if self.search_open { 1. } else { 0. };
        match self.search_tween {
            Some((t, from)) => from + (to - from) * crate::ui::anim::ease_in_out(t.t()),
            None => to,
        }
    }

    pub(super) fn render_search(&mut self, openness: f32, _window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        if openness <= 0. {
            return IconButton::tool("search-icon", "search")
                .color(theme.colors.muted)
                .on_click(cx.listener(|this, _, window, cx| this.find(window, cx)))
                .into_any_element();
        }
        let w = SEARCH_CLOSED_W + (SEARCH_OPEN_W - SEARCH_CLOSED_W) * openness;
        self.search_field.update(cx, |f, _| {
            f.width_px = Some(w);
        });
        div().w(px(w)).overflow_hidden().opacity(openness).child(self.search_field.clone()).into_any_element()
    }

    pub fn scroll_to_top(&mut self, cx: &mut Context<Self>) {
        self.wheel.stop();
        self.follow_edit = 0;
        self.on_user_scroll();
        self.list.scroll_to(gpui::ListOffset { item_ix: 0, offset_in_item: px(0.) });
        self.sync_scroll_top_row();
        cx.notify();
    }

    pub fn scroll_to_bottom(&mut self, cx: &mut Context<Self>) {
        self.wheel.stop();
        self.follow_edit = 0;
        self.on_user_scroll();
        self.list.scroll_to_end();
        self.sync_scroll_top_row();
        cx.notify();
    }

    #[cfg(feature = "debug-api")]
    pub fn shot_scroll_ratio(&mut self, ratio: f32, drag: Option<bool>, cx: &mut Context<Self>) {
        self.wheel.stop();
        self.follow_edit = 0;
        self.on_user_scroll();
        let model = self.heights.scroll_model(&self.list, self.title_settle_suppressed.clone());
        if let Some(d) = drag {
            model.drag(d);
        }
        let frac = f64::from(ratio.clamp(0.0, 1.0));
        model.set_top(model.max() * frac);
        self.sync_scroll_top_row();
        cx.notify();
    }

    #[cfg(feature = "debug-api")]
    pub fn shot_scroll_px(&mut self, top_px: f64, drag: Option<bool>, cx: &mut Context<Self>) {
        self.wheel.stop();
        self.follow_edit = 0;
        self.on_user_scroll();
        let model = self.heights.scroll_model(&self.list, self.title_settle_suppressed.clone());
        if let Some(d) = drag {
            model.drag(d);
        }
        model.set_top(top_px.clamp(0.0, model.max()));
        self.sync_scroll_top_row();
        cx.notify();
    }

    pub(super) fn outline_page_step(&self) -> f32 {
        super::heights::Heights::page_step(&self.list, 40.)
    }

    pub(super) fn scroll_outline_page(&mut self, dir: isize) {
        self.wheel.stop();
        self.on_user_scroll();
        let step = self.outline_page_step();
        if step <= 0. {
            return;
        }
        if let Some(top) = self.heights.scroll_top(&self.list, self.zoom) {
            if self.heights.scroll_to_px(&self.list, (top + dir as f32 * step).max(0.)) {
                return;
            }
        }
        let top = -self.list.scroll_px_offset_for_scrollbar().y;
        self.list.set_offset_from_scrollbar(gpui::point(Pixels::ZERO, -(top + px(dir as f32 * step))));
    }

    pub(super) fn page_target_row(&self, from: NodeId, dir: isize) -> Option<NodeId> {
        if self.rows.is_empty() {
            return None;
        }
        let step = self.outline_page_step();
        if step > 0. {
            if let Some(target) = self.page_row_by_height(from, dir, step) {
                return Some(target);
            }
        }
        let cur = self.row_index(from)?;
        let count = (f32::from(self.list.viewport_bounds().size.height) / 30.).floor().max(1.) as isize;
        let ix = (cur as isize + dir * count).clamp(0, self.rows.len().saturating_sub(1) as isize) as usize;
        Some(self.rows[ix].id)
    }

    fn page_row_by_height(&self, from: NodeId, dir: isize, step: f32) -> Option<NodeId> {
        let from_ix = self.list_item(from)?;
        let (top, h) = self.heights.item_span(from_ix)?;
        let edge = (top + h * 0.5 + dir as f32 * step).max(0.);
        let mut target_ix = self.heights.item_at_px(edge)?;
        let first_row = HEAD;
        let last_row = self.display.len().checked_sub(1)? + HEAD;
        target_ix = target_ix.clamp(first_row, last_row);
        if dir > 0 {
            while target_ix < last_row && self.display.get(target_ix - HEAD).is_some_and(|d| d.leaving) {
                target_ix += 1;
            }
        } else {
            while target_ix > first_row && self.display.get(target_ix - HEAD).is_some_and(|d| d.leaving) {
                target_ix -= 1;
            }
        }
        let d = self.display.get(target_ix - HEAD)?;
        (!d.leaving).then_some(d.row.id)
    }

    pub(super) fn scroll_page_to_row(&mut self, dir: isize, target: NodeId) {
        self.wheel.stop();
        self.on_user_scroll();
        let Some(ix) = self.list_item(target) else { return };
        let view = super::heights::Heights::viewport_height(&self.list);
        if let Some((row_top, row_h)) = self.heights.item_span(ix) {
            if view > 0. {
                let top_px = if dir < 0 { row_top } else { (row_top + row_h - view).max(0.) };
                if self.heights.scroll_to_px(&self.list, top_px) {
                    return;
                }
            }
        }
        self.reveal(target);
    }

    pub(super) fn top_visible_row(&self) -> Option<NodeId> {
        let ix = self.list.logical_scroll_top().item_ix.saturating_sub(HEAD);
        (ix..self.display.len()).find(|&i| !self.display[i].leaving).map(|i| self.display[i].row.id)
    }

    pub(super) fn pane_width(&self, window: &Window, cx: &App) -> f32 {
        let win = f32::from(window.viewport_size().width);
        if self.ephemeral {
            return win;
        }
        let sidebar = if let Some(w) = self.sidebar_inset_override {
            w
        } else {
            let cfg = self.config.read(cx).config();
            if cfg.sidebar_open {
                cfg.effective_sidebar_width(cx.theme().ui_scale, win)
            } else {
                0.0
            }
        };
        (win - sidebar).max(160.)
    }

    pub(super) fn content_width(&self, window: &Window, cx: &App) -> f32 {
        let pane = self.pane_width(window, cx);
        self.config.read(cx).config().content_width.max_px().map_or(pane, |max| pane.min(max))
    }

    pub fn push_wheel(&mut self, distance: Pixels) {
        self.wheel.push(distance);
    }

    pub fn step_wheel_headless(&mut self, dt: f32, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if !self.wheel.running() {
            return false;
        }
        let mut wheel = std::mem::take(&mut self.wheel);
        let mut moved = false;
        wheel.step_dt_with(dt, |step| {
            moved = true;
            self.scroll_by_pixels(step, window, cx)
        });
        self.wheel = wheel;
        if moved {
            self.on_user_scroll();
        }
        self.wheel.running()
    }
}
