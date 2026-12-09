//! Toggleable Outline sidebar ordered from Home (`ROOT`).
//!
//! Lists only qualifying pages — items with children (`tree.has_children(tree.source(id))`)
//! and starred pages (`tree.is_starred(tree.source(id))`) — plus an optional top Starred
//! section when non-empty. Expansion state is purely local (`HashSet<NodeId>`) and never
//! mutates `node.collapsed`, undo history, or sync state.

use std::collections::HashSet;
use std::rc::Rc;

use flowie_core::{NodeId, NodeIdSet, Tree, ROOT};
use gpui::{
    div, prelude::*, px, uniform_list, AnyElement, Context, FontWeight, MouseButton, MouseDownEvent, SharedString, UniformListScrollHandle,
    Window,
};

use crate::components::ScrollArea;
use crate::config::{clamp_sidebar_width, AppConfig, MAX_SIDEBAR_WIDTH, MIN_SIDEBAR_WIDTH};
use crate::i18n::t;
use crate::pages::PageRoute;
use crate::services::session::DocumentSession;
use crate::shell::page_host::PageHost;
use crate::ui::icons::icon;
use crate::ui::styled::h_flex;
use crate::ui::theme::{ActiveTheme, Theme};

const MAX_VISUAL_DEPTH: usize = 10;

/// One flattened row in the sidebar's Outline tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SidebarRow {
    pub id: NodeId,
    pub depth: usize,
    pub has_qualifying_children: bool,
    pub expanded: bool,
    pub starred: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SidebarSection {
    Starred,
    Outline,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum SidebarItem {
    SectionHeader(SidebarSection),
    Starred(NodeId),
    Home,
    Outline(SidebarRow),
}

struct SidebarCache {
    tree_id: u64,
    structure_rev: u64,
    content_rev: u64,
    expanded_gen: u64,
    starred_set: NodeIdSet,
    items: Rc<Vec<SidebarItem>>,
}

/// Whether `id` qualifies to appear in the Outline sidebar:
/// only items with children or starred pages.
pub fn is_qualifying(tree: &Tree, id: NodeId) -> bool {
    let src = tree.source(id);
    tree.has_children(src) || tree.is_starred(src) || tree.is_starred(id)
}

/// Flatten the visible Outline tree rows in Home (`ROOT`) order using local `expanded` state.
/// Direct qualifying children of `ROOT` are always visible at depth 0 (default 1 level expanded).
pub fn visible_outline_rows(tree: &Tree, expanded: &HashSet<NodeId>) -> Vec<SidebarRow> {
    let mut out = Vec::new();
    let mut path_sources = HashSet::new();
    collect_children(tree, ROOT, 0, expanded, &mut path_sources, &mut out);
    out
}

fn collect_children(
    tree: &Tree,
    parent: NodeId,
    depth: usize,
    expanded: &HashSet<NodeId>,
    path_sources: &mut HashSet<NodeId>,
    out: &mut Vec<SidebarRow>,
) {
    let src_parent = if parent == ROOT { ROOT } else { tree.source(parent) };
    for &child in tree.children(src_parent) {
        let src = tree.source(child);
        let starred = tree.is_starred(src) || tree.is_starred(child);
        let has_kids = tree.has_children(src);
        if !has_kids && !starred {
            continue;
        }
        // Cycle guard for mirrors whose source is already on the current ancestor path.
        let can_descend = !path_sources.contains(&src);
        let has_qualifying_children = can_descend && tree.children(src).iter().any(|&gc| is_qualifying(tree, gc));
        let is_expanded = has_qualifying_children && expanded.contains(&child);
        out.push(SidebarRow { id: child, depth, has_qualifying_children, expanded: is_expanded, starred });
        if is_expanded {
            path_sources.insert(src);
            collect_children(tree, child, depth + 1, expanded, path_sources, out);
            path_sources.remove(&src);
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct ResizeDrag {
    start_x: f32,
    start_width_px: f32,
    live_width_px: f32,
}

/// Persistent UI state for the outline sidebar owned by `PageHost`.
pub struct OutlineSidebar {
    expanded: HashSet<NodeId>,
    expanded_gen: u64,
    scroll: UniformListScrollHandle,
    resize_drag: Option<ResizeDrag>,
    last_revealed_zoom: NodeId,
    cache: Option<SidebarCache>,
}

impl Default for OutlineSidebar {
    fn default() -> Self {
        Self::new()
    }
}

impl OutlineSidebar {
    pub fn new() -> Self {
        Self {
            expanded: HashSet::new(),
            expanded_gen: 0,
            scroll: UniformListScrollHandle::new(),
            resize_drag: None,
            last_revealed_zoom: ROOT,
            cache: None,
        }
    }

    pub fn is_expanded(&self, id: NodeId) -> bool {
        self.expanded.contains(&id)
    }

    pub fn toggle_expanded(&mut self, id: NodeId) {
        if !self.expanded.remove(&id) {
            self.expanded.insert(id);
        }
        self.expanded_gen = self.expanded_gen.wrapping_add(1);
    }

    /// Auto-expand ancestors of `zoom` in local state so navigating to a deep page reveals it.
    pub fn reveal_ancestors(&mut self, tree: &Tree, zoom: NodeId) {
        self.last_revealed_zoom = zoom;
        if zoom == ROOT || !tree.contains(zoom) {
            return;
        }
        let mut changed = false;
        for anc in tree.ancestors(zoom) {
            if self.expanded.insert(anc) {
                changed = true;
            }
        }
        if changed {
            self.expanded_gen = self.expanded_gen.wrapping_add(1);
        }
    }

    pub fn sync_revealed_zoom(&mut self, tree: &Tree, zoom: NodeId) {
        if zoom != self.last_revealed_zoom {
            self.reveal_ancestors(tree, zoom);
        }
    }

    pub fn clear_expanded(&mut self) {
        if !self.expanded.is_empty() {
            self.expanded.clear();
            self.expanded_gen = self.expanded_gen.wrapping_add(1);
        }
        self.last_revealed_zoom = ROOT;
        self.cache = None;
    }

    #[cfg(feature = "debug-api")]
    pub fn shot_scroll_ratio(&self, ratio: f32) {
        let handle = self.scroll.0.borrow().base_handle.clone();
        let max_y = f32::from(handle.max_offset().y).max(0.0);
        let y = -(max_y * ratio.clamp(0.0, 1.0));
        handle.set_offset(gpui::point(handle.offset().x, px(y)));
    }

    fn ensure_items(&mut self, tree: &Tree, zoom: NodeId) -> Rc<Vec<SidebarItem>> {
        self.sync_revealed_zoom(tree, zoom);
        let tree_id = tree.instance_id();
        let structure_rev = tree.structure_rev();
        let content_rev = tree.content_rev();
        let expanded_gen = self.expanded_gen;

        if let Some(cache) = &mut self.cache {
            if cache.tree_id == tree_id && cache.structure_rev == structure_rev && cache.expanded_gen == expanded_gen {
                if cache.content_rev == content_rev {
                    return Rc::clone(&cache.items);
                }
                if let Some(mut changed) = tree.recent_records_since(cache.content_rev) {
                    let stars_unchanged = changed.all(|id| {
                        let now_starred = tree.contains(id) && tree.is_starred(id);
                        now_starred == cache.starred_set.contains(&id)
                    });
                    if stars_unchanged {
                        cache.content_rev = content_rev;
                        return Rc::clone(&cache.items);
                    }
                }
            }
        }

        let starred: Vec<NodeId> = tree.starred().collect();
        let starred_set: NodeIdSet = starred.iter().copied().collect();
        let outline = visible_outline_rows(tree, &self.expanded);

        let mut items = Vec::with_capacity(starred.len() + outline.len() + 3);
        if !starred.is_empty() {
            items.push(SidebarItem::SectionHeader(SidebarSection::Starred));
            items.extend(starred.into_iter().map(SidebarItem::Starred));
        }
        items.push(SidebarItem::SectionHeader(SidebarSection::Outline));
        items.push(SidebarItem::Home);
        items.extend(outline.into_iter().map(SidebarItem::Outline));

        let rc = Rc::new(items);
        self.cache = Some(SidebarCache { tree_id, structure_rev, content_rev, expanded_gen, starred_set, items: Rc::clone(&rc) });
        rc
    }

    pub fn is_resizing(&self) -> bool {
        self.resize_drag.is_some()
    }

    pub fn begin_resize(&mut self, start_x: f32, start_width_px: f32) {
        self.resize_drag = Some(ResizeDrag { start_x, start_width_px, live_width_px: start_width_px });
    }

    pub fn update_resize(&mut self, cur_x: f32, ui_scale: f32, window_width: f32) -> Option<f32> {
        let drag = self.resize_drag.as_mut()?;
        let next = clamp_sidebar_width(drag.start_width_px + (cur_x - drag.start_x), ui_scale, window_width);
        drag.live_width_px = next;
        Some(next)
    }

    pub fn finish_resize(&mut self, ui_scale: f32) -> Option<u16> {
        let drag = self.resize_drag.take()?;
        let unscaled = (drag.live_width_px / ui_scale.max(0.5)).round().clamp(MIN_SIDEBAR_WIDTH, MAX_SIDEBAR_WIDTH);
        Some(unscaled as u16)
    }

    pub fn cancel_resize(&mut self) {
        self.resize_drag = None;
    }

    pub fn current_width(&self, cfg: &AppConfig, ui_scale: f32, window_width: f32) -> f32 {
        match self.resize_drag {
            Some(drag) => clamp_sidebar_width(drag.live_width_px, ui_scale, window_width),
            None => cfg.effective_sidebar_width(ui_scale, window_width),
        }
    }

    pub fn render(
        &mut self,
        session: &gpui::Entity<DocumentSession>,
        config: &gpui::Entity<crate::config::ConfigStore>,
        zoom: NodeId,
        window: &mut Window,
        cx: &mut Context<PageHost>,
    ) -> AnyElement {
        let theme = cx.theme();
        let k = theme.ui_scale;
        let win_w = f32::from(window.viewport_size().width);
        let width_px = self.current_width(config.read(cx).config(), k, win_w);
        let items = {
            let sess = session.read(cx);
            self.ensure_items(&sess.ws.tree, zoom)
        };

        let item_count = items.len();
        let session_handle = session.clone();
        let host_entity = cx.entity();
        let item_h = theme.control.large + px(2. * k);

        let scroll_list = uniform_list("outline-sidebar-list", item_count, move |range, _window, cx| {
            let labels: Vec<String> = {
                let sess = session_handle.read(cx);
                range
                    .clone()
                    .map(|ix| match &items[ix] {
                        SidebarItem::Starred(id) => sess.node_label(*id),
                        SidebarItem::Outline(row) => sess.node_label(row.id),
                        SidebarItem::SectionHeader(_) | SidebarItem::Home => String::new(),
                    })
                    .collect()
            };
            host_entity.update(cx, |_host, cx| {
                range
                    .zip(labels)
                    .map(|(ix, label)| {
                        let inner = match &items[ix] {
                            SidebarItem::SectionHeader(sec) => {
                                let title = match sec {
                                    SidebarSection::Starred => t!("sidebar.starred"),
                                    SidebarSection::Outline => t!("sidebar.outline"),
                                };
                                div()
                                    .h(theme.control.large)
                                    .px(px(8. * k))
                                    .pb(px(3. * k))
                                    .flex()
                                    .items_end()
                                    .text_size(theme.font_size.caption)
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme.colors.muted)
                                    .child(title)
                                    .into_any_element()
                            }
                            SidebarItem::Starred(id) => render_starred_row(ix, *id, label, zoom == *id, theme, cx),
                            SidebarItem::Home => render_home_row(zoom == ROOT, theme, cx),
                            SidebarItem::Outline(row) => render_outline_row(ix, row.clone(), label, zoom == row.id, theme, cx),
                        };
                        div().w_full().h(item_h).py(px(1. * k)).child(inner).into_any_element()
                    })
                    .collect::<Vec<AnyElement>>()
            })
        })
        .absolute()
        .inset_0()
        .px(px(8. * k))
        .py(px(8. * k))
        .track_scroll(&self.scroll);

        let base_scroll = self.scroll.0.borrow().base_handle.clone();

        div()
            .id("outline-sidebar")
            .relative()
            .flex_none()
            .w(px(width_px))
            .h_full()
            .flex()
            .flex_col()
            .bg(theme.colors.input_bg)
            .border_r_1()
            .border_color(theme.colors.divider)
            .font_family(theme.fonts.ui)
            .text_size(theme.font_size.body)
            .text_color(theme.colors.text)
            .child(ScrollArea::new("outline-sidebar-bar", &base_scroll, scroll_list).flex_1().min_h_0())
            .into_any_element()
    }

    pub fn render_resize_handle(
        &self,
        config: &gpui::Entity<crate::config::ConfigStore>,
        window: &Window,
        cx: &mut Context<PageHost>,
    ) -> AnyElement {
        let theme = cx.theme();
        let k = theme.ui_scale;
        let win_w = f32::from(window.viewport_size().width);
        let width_px = self.current_width(config.read(cx).config(), k, win_w);
        let resizing = self.is_resizing();
        div()
            .id("outline-sidebar-resize")
            .absolute()
            .top_0()
            .bottom_0()
            .left(px(width_px - 3.))
            .w(px(6.))
            .cursor_col_resize()
            .flex()
            .justify_center()
            .child(
                div()
                    .w(px(2.))
                    .h_full()
                    .when(resizing, |d| d.bg(theme.colors.accent.opacity(0.6)))
                    .when(!resizing, |d| d.hover(|s| s.bg(theme.colors.accent.opacity(0.45)))),
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |host, ev: &MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    if ev.click_count >= 2 {
                        host.reset_sidebar_width(cx);
                    } else {
                        host.start_sidebar_resize(f32::from(ev.position.x), width_px, cx);
                    }
                }),
            )
            .into_any_element()
    }
}

fn render_starred_row(ix: usize, id: NodeId, label: String, active: bool, theme: Theme, cx: &mut Context<PageHost>) -> AnyElement {
    let k = theme.ui_scale;
    let icon_sz = 14. * k;
    h_flex()
        .id(("sidebar-starred", ix))
        .flex_none()
        .h(theme.control.large)
        .px(px(8. * k))
        .gap(px(6. * k))
        .rounded(theme.radius.md)
        .cursor_pointer()
        .when(active, |d| d.bg(theme.colors.row_selected).font_weight(FontWeight::MEDIUM))
        .when(!active, |d| d.hover(|s| s.bg(theme.colors.hover)))
        .child(h_flex().flex_none().size(px(16. * k)).justify_center().child(icon("star", icon_sz, theme.colors.star)))
        .child(div().flex_1().min_w_0().truncate().child(label))
        .on_click(cx.listener(move |host, _, window, cx| {
            host.navigate(PageRoute::Node(id), Some(window), cx);
        }))
        .into_any_element()
}

fn render_home_row(active: bool, theme: Theme, cx: &mut Context<PageHost>) -> AnyElement {
    let k = theme.ui_scale;
    let icon_sz = 14. * k;
    let icon_color = if active { theme.colors.accent } else { theme.colors.muted };
    h_flex()
        .id("sidebar-home")
        .flex_none()
        .h(theme.control.large)
        .px(px(8. * k))
        .gap(px(6. * k))
        .rounded(theme.radius.md)
        .cursor_pointer()
        .when(active, |d| d.bg(theme.colors.row_selected).font_weight(FontWeight::MEDIUM))
        .when(!active, |d| d.hover(|s| s.bg(theme.colors.hover)))
        .child(h_flex().flex_none().size(px(16. * k)).justify_center().child(icon("house", icon_sz, icon_color)))
        .child(div().flex_1().min_w_0().truncate().child(t!("common.home")))
        .on_click(cx.listener(|host, _, window, cx| {
            host.navigate(PageRoute::Node(ROOT), Some(window), cx);
        }))
        .into_any_element()
}

fn render_outline_row(ix: usize, row: SidebarRow, label: String, active: bool, theme: Theme, cx: &mut Context<PageHost>) -> AnyElement {
    let k = theme.ui_scale;
    let id = row.id;
    let indent = px((8. + row.depth.min(MAX_VISUAL_DEPTH) as f32 * 16.) * k);
    let chevron_sz = f32::from(theme.control.icon_small);

    let leading: AnyElement = if row.has_qualifying_children {
        let chevron_name = if row.expanded { "chevron-down" } else { "chevron-right" };
        h_flex()
            .id(("sidebar-toggle", ix))
            .flex_none()
            .size(px(16. * k))
            .justify_center()
            .rounded(theme.radius.sm)
            .hover(|s| s.bg(theme.colors.hover))
            .child(icon(chevron_name, chevron_sz, theme.colors.muted))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |host, _, _, cx| {
                cx.stop_propagation();
                host.toggle_sidebar_node(id, cx);
            }))
            .into_any_element()
    } else if row.starred {
        h_flex().flex_none().size(px(16. * k)).justify_center().child(icon("star", 14. * k, theme.colors.star)).into_any_element()
    } else {
        let dot_color = if active { theme.colors.accent } else { theme.colors.bullet };
        h_flex()
            .flex_none()
            .size(px(16. * k))
            .justify_center()
            .child(div().size(px(5. * k)).rounded_full().bg(dot_color))
            .into_any_element()
    };

    h_flex()
        .id(SharedString::from(format!("sidebar-node-{ix}")))
        .flex_none()
        .h(theme.control.large)
        .pl(indent)
        .pr(px(8. * k))
        .gap(px(6. * k))
        .rounded(theme.radius.md)
        .cursor_pointer()
        .when(active, |d| d.bg(theme.colors.row_selected).font_weight(FontWeight::MEDIUM))
        .when(!active, |d| d.hover(|s| s.bg(theme.colors.hover)))
        .child(leading)
        .child(div().flex_1().min_w_0().truncate().child(label))
        .when(row.has_qualifying_children && row.starred, |d| {
            d.child(h_flex().flex_none().size(px(14. * k)).justify_center().child(icon("star", chevron_sz, theme.colors.star)))
        })
        .on_click(cx.listener(move |host, _, window, cx| {
            host.navigate(PageRoute::Node(id), Some(window), cx);
        }))
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_only_children_or_starred_in_home_order_with_one_level_expanded_by_default() {
        let mut tree = Tree::new();
        let project = tree.create_at(ROOT, 0, "Project");
        let tasks = tree.create_at(project, 0, "Tasks");
        let _task_leaf = tree.create_at(tasks, 0, "Leaf task");
        let _plain_child = tree.create_at(project, 1, "Plain child");
        let _plain_top = tree.create_at(ROOT, 1, "Plain top bullet");
        let starred_leaf = tree.create_at(ROOT, 2, "Starred leaf");
        tree.set_star(starred_leaf, "Starred leaf".into());

        // Collapse `project` in the outline itself to confirm sidebar ignores `node.collapsed`.
        tree.set_collapsed(project, true);

        // Default: expanded set is empty -> direct qualifying children of ROOT are visible.
        let mut expanded = HashSet::new();
        let rows = visible_outline_rows(&tree, &expanded);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0], SidebarRow { id: project, depth: 0, has_qualifying_children: true, expanded: false, starred: false });
        assert_eq!(rows[1], SidebarRow { id: starred_leaf, depth: 0, has_qualifying_children: false, expanded: false, starred: true });

        // Expanding `project` in local state reveals `tasks` (which has a child) and omits `plain_child`.
        expanded.insert(project);
        let rows = visible_outline_rows(&tree, &expanded);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].id, project);
        assert!(rows[0].expanded);
        assert_eq!(rows[1], SidebarRow { id: tasks, depth: 1, has_qualifying_children: false, expanded: false, starred: false });
        assert_eq!(rows[2].id, starred_leaf);

        // Outline's own `node.collapsed` stays completely untouched.
        assert!(tree.node(project).collapsed);
    }

    #[test]
    fn auto_expand_ancestors_reveals_deep_page_without_mutating_tree() {
        let mut tree = Tree::new();
        let a = tree.create_at(ROOT, 0, "A");
        let b = tree.create_at(a, 0, "B");
        let c = tree.create_at(b, 0, "C");
        let _leaf = tree.create_at(c, 0, "Leaf");
        tree.set_collapsed(a, true);
        tree.set_collapsed(b, true);
        let rev_before = tree.revision();

        let mut sidebar = OutlineSidebar::new();
        sidebar.reveal_ancestors(&tree, c);

        let rows = visible_outline_rows(&tree, &sidebar.expanded);
        let ids: Vec<NodeId> = rows.iter().map(|r| r.id).collect();
        assert_eq!(ids, vec![a, b, c]);
        assert_eq!(rows[0].depth, 0);
        assert_eq!(rows[1].depth, 1);
        assert_eq!(rows[2].depth, 2);
        assert_eq!(tree.revision(), rev_before);
        assert!(tree.node(a).collapsed);
        assert!(tree.node(b).collapsed);
    }

    #[test]
    fn mirror_qualifies_when_source_has_children_or_is_starred() {
        let mut tree = Tree::new();
        let src = tree.create_at(ROOT, 0, "Source");
        let sub = tree.create_at(src, 0, "Sub");
        let _sub_leaf = tree.create_at(sub, 0, "Sub leaf");
        let mirror = tree.create_mirror(src, ROOT, 1).expect("mirror created");

        let mut expanded = HashSet::new();
        let rows = visible_outline_rows(&tree, &expanded);
        assert_eq!(rows.iter().map(|r| r.id).collect::<Vec<_>>(), vec![src, mirror]);
        assert!(rows[1].has_qualifying_children);

        expanded.insert(mirror);
        let rows = visible_outline_rows(&tree, &expanded);
        assert_eq!(rows.iter().map(|r| r.id).collect::<Vec<_>>(), vec![src, mirror, sub]);
    }

    #[test]
    fn sidebar_cache_reuses_items_across_typing_and_invalidates_on_star_or_structure() {
        let mut tree = Tree::new();
        let a = tree.create_at(ROOT, 0, "Project A");
        let _child = tree.create_at(a, 0, "Task 1");
        let b = tree.create_at(ROOT, 1, "Leaf B");

        let mut sidebar = OutlineSidebar::new();
        let first = sidebar.ensure_items(&tree, ROOT);
        assert_eq!(first.len(), 3); // Outline header + Home + Project A

        // Typing into a node changes content_rev without changing star membership -> reuses Rc.
        tree.set_text(a, "Project A renamed");
        let second = sidebar.ensure_items(&tree, ROOT);
        assert!(Rc::ptr_eq(&first, &second));

        // Starring Leaf B changes star membership -> rebuilds cache with Starred section + Leaf B.
        tree.set_star(b, "Leaf B".into());
        let third = sidebar.ensure_items(&tree, ROOT);
        assert!(!Rc::ptr_eq(&second, &third));
        assert_eq!(third.len(), 6); // Starred header + Leaf B + Outline header + Home + Project A + Leaf B
    }
}
