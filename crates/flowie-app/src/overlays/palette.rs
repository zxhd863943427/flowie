//! Standalone modal palette for quick jump, move-to, mirror-to, link-to, and import destination.

use crate::search_work;
use flowie_core::{markup, NodeId, ROOT};
use flowie_doc::find::QuickFind;
use gpui::{div, prelude::*, px, App, Context, Entity, EventEmitter, FocusHandle, Render, ScrollHandle, Window};

use crate::command_schema::BindingTarget;
use crate::commands::catalog::{filter_command_items, CommandPaletteItem};
use crate::commands::icons;
use crate::components::list::{detail_color, icon_color};
use crate::components::{
    Icon, ListRow, Overline, Scrim, ScrollArea, Sheet, ShortcutCaps, TextField, TextFieldEvent, VisualIcon, VisualIconSlot,
};
use crate::i18n::t;
use crate::services::session::{DocumentSession, SessionEvent};
use crate::ui::icons::{MD, SM};
use crate::ui::styled::{h_flex, StyledExt};
use crate::ui::theme::ActiveTheme;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaletteMode {
    Jump,
    Commands,
    MoveTo(Vec<NodeId>),
    MirrorTo(Vec<NodeId>),
    LinkTo { node: NodeId, at: usize },
    Mirror { after: NodeId },
    ImportTo,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaletteChoice {
    Node(NodeId),
    NewPage(String),
    Search(String),
    Command(BindingTarget),
}

#[derive(Debug, Clone)]
pub struct PaletteEntry {
    pub label: String,
    pub detail: String,
    pub icon: VisualIcon,
    pub choice: PaletteChoice,
    pub shortcut: Option<String>,
    pub checked: bool,
    pub disabled: bool,
}

impl PaletteEntry {
    fn item(label: impl Into<String>, detail: impl Into<String>, icon: impl Into<VisualIcon>, choice: PaletteChoice) -> Self {
        Self { label: label.into(), detail: detail.into(), icon: icon.into(), choice, shortcut: None, checked: false, disabled: false }
    }
}

#[derive(Clone, Debug)]
pub enum PaletteEvent {
    Selected { mode: PaletteMode, choice: PaletteChoice },
    Closed,
}

const ROW_HEIGHT: f32 = 34.;

pub struct PaletteModal {
    session: Entity<DocumentSession>,
    pub mode: PaletteMode,
    pub commands: Vec<CommandPaletteItem>,
    pub query_field: Entity<TextField>,
    pub selected: usize,
    pub entries: Vec<PaletteEntry>,
    pub scroll: ScrollHandle,
    search_task: Option<gpui::Task<()>>,
    confirm_when_ready: bool,
    focus: FocusHandle,
    _subscriptions: Vec<gpui::Subscription>,
}

impl EventEmitter<PaletteEvent> for PaletteModal {}

fn path_label(session: &DocumentSession, id: NodeId) -> String {
    let parts: Vec<String> = session
        .ws
        .tree
        .ancestors(id)
        .into_iter()
        .map(|a| markup::plain_text(&session.ws.tree.node(session.ws.tree.source(a)).text).chars().take(24).collect::<String>())
        .collect();
    if parts.is_empty() {
        t!("common.home").into()
    } else {
        parts.join(" › ")
    }
}

impl PaletteModal {
    pub fn new(mode: PaletteMode, session: Entity<DocumentSession>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus = cx.focus_handle();
        let entity = cx.weak_entity();
        let commands_only = matches!(mode, PaletteMode::Commands);
        let query_field = cx.new(|cx| {
            let entity_for_key = entity.clone();
            TextField::new(cx)
                .with_placeholder_fn(move || {
                    if commands_only {
                        t!("palette.placeholder_commands").into()
                    } else {
                        t!("palette.placeholder").into()
                    }
                })
                .with_embedded(true)
                .on_key_intercept(move |ev, _window, cx| {
                    let ks = &ev.keystroke;
                    if !ks.modifiers.platform && !ks.modifiers.control && !ks.modifiers.alt {
                        match ks.key.as_str() {
                            "up" => {
                                let _ = entity_for_key.update(cx, |this, cx| this.move_selection(-1, cx));
                                return true;
                            }
                            "down" => {
                                let _ = entity_for_key.update(cx, |this, cx| this.move_selection(1, cx));
                                return true;
                            }
                            "pageup" => {
                                let _ = entity_for_key.update(cx, |this, cx| this.page_selection(-1, cx));
                                return true;
                            }
                            "pagedown" => {
                                let _ = entity_for_key.update(cx, |this, cx| this.page_selection(1, cx));
                                return true;
                            }
                            _ => {}
                        }
                    }
                    false
                })
        });

        let sub = cx.subscribe(&query_field, |this, _, event: &TextFieldEvent, cx| match event {
            TextFieldEvent::Changed(_) => {
                this.selected = 0;
                this.refresh(cx);
                cx.notify();
            }
            TextFieldEvent::Submitted(_) => {
                this.confirm(cx);
            }
            TextFieldEvent::Escape => {
                cx.emit(PaletteEvent::Closed);
            }
            TextFieldEvent::Blurred => {}
        });

        // A replacement workspace can start at the same revision as the discarded tree.
        let reset_sub = cx.subscribe(&session, |this, _, event: &SessionEvent, cx| {
            if matches!(event, SessionEvent::WorkspaceReset) {
                this.search_task = None;
                cx.emit(PaletteEvent::Closed);
            }
        });
        let bounds_sub = cx.observe_window_bounds(window, |this, _, cx| {
            this.scroll.scroll_to_item(this.selected);
            cx.notify();
        });
        query_field.update(cx, |f, cx| f.focus(window, cx));

        let mut modal = Self {
            session,
            mode,
            commands: Vec::new(),
            query_field,
            selected: 0,
            entries: Vec::new(),
            scroll: ScrollHandle::new(),
            search_task: None,
            confirm_when_ready: false,
            focus,
            _subscriptions: vec![sub, reset_sub, bounds_sub],
        };
        modal.refresh(cx);
        modal
    }

    /// Attach a snapshotted command catalog for `PaletteMode::Commands` and `>`-prefixed `Jump`.
    pub fn with_commands(mut self, commands: Vec<CommandPaletteItem>, cx: &mut Context<Self>) -> Self {
        self.commands = commands;
        self.refresh(cx);
        self
    }

    fn command_query<'a>(&self, q: &'a str) -> Option<&'a str> {
        match self.mode {
            PaletteMode::Commands => Some(q),
            PaletteMode::Jump => q.trim_start().strip_prefix('>'),
            _ => None,
        }
    }

    pub fn query(&self, cx: &App) -> String {
        self.query_field.read(cx).text().to_string()
    }

    pub fn set_query(&mut self, query: String, cx: &mut Context<Self>) {
        self.query_field.update(cx, |f, cx| f.set_text(query, false, cx));
        self.selected = 0;
        self.refresh(cx);
        cx.notify();
    }

    pub fn focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.query_field.update(cx, |f, cx| f.focus(window, cx));
    }

    pub fn move_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        if self.search_task.is_some() {
            self.selected = self.selected.saturating_add_signed(delta);
        } else if !self.entries.is_empty() {
            let last = self.entries.len() - 1;
            self.selected = self.selected.saturating_add_signed(delta).min(last);
            self.scroll.scroll_to_item(self.selected);
        }
        cx.notify();
    }

    pub fn page_selection(&mut self, dir: isize, cx: &mut Context<Self>) {
        const PAGE: isize = 8;
        self.move_selection(dir * PAGE, cx);
    }

    pub fn confirm(&mut self, cx: &mut Context<Self>) {
        if self.search_task.is_some() {
            self.confirm_when_ready = true;
            return;
        }
        let Some(entry) = self.entries.get(self.selected).cloned() else {
            cx.emit(PaletteEvent::Closed);
            return;
        };
        if entry.disabled {
            return;
        }
        cx.emit(PaletteEvent::Selected { mode: self.mode.clone(), choice: entry.choice });
    }

    fn new_page_entry(&self, q: &str, exists: bool) -> Option<PaletteEntry> {
        let name = q.trim();
        if name.is_empty() {
            return None;
        }
        (!exists).then(|| {
            PaletteEntry::item(
                t!("palette.new_page", name = name),
                t!("palette.on_home"),
                icons::NEW_PAGE,
                PaletteChoice::NewPage(name.to_string()),
            )
        })
    }

    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.search_task = None;
        self.confirm_when_ready = false;
        let q = self.query(cx);
        if let Some(cmd_q) = self.command_query(&q) {
            let indices = filter_command_items(&self.commands, cmd_q);
            self.entries = indices
                .into_iter()
                .map(|ix| {
                    let item = &self.commands[ix];
                    PaletteEntry {
                        label: item.label.clone(),
                        detail: item.group_label.clone(),
                        icon: item.icon,
                        choice: PaletteChoice::Command(item.target.clone()),
                        shortcut: item.shortcut_keys.clone(),
                        checked: item.checked,
                        disabled: !item.enabled,
                    }
                })
                .collect();
            self.selected = self.selected.min(self.entries.len().saturating_sub(1));
            self.scroll.scroll_to_item(self.selected);
            return;
        }
        let tree = &self.session.read(cx).ws.tree;
        let exclude: &[NodeId] = match &self.mode {
            PaletteMode::MoveTo(ids) | PaletteMode::MirrorTo(ids) => ids,
            _ if q.trim().is_empty() => {
                self.build_entries(&q, tree.starred().collect(), false, cx);
                return;
            }
            _ => &[],
        };
        let check_label = !matches!(self.mode, PaletteMode::Mirror { .. } | PaletteMode::ImportTo);
        let mut scan = QuickFind::new(tree, &q, 40, exclude, check_label);
        if tree.len() < search_work::LARGE_OUTLINE {
            scan.advance(tree, usize::MAX);
            let (hits, exists) = scan.finish();
            self.build_entries(&q, hits, exists, cx);
            return;
        }
        self.entries.clear();
        let revision = tree.revision();
        scan.prepare(tree);
        if scan.is_detached() {
            // The prepared corpus is all it reads, so scan it off the main thread.
            let found = cx.background_executor().spawn(async move {
                scan.advance_detached(usize::MAX);
                scan.finish()
            });
            self.search_task = Some(cx.spawn(async move |this, cx| {
                let (hits, exists) = found.await;
                this.update(cx, |this, cx| this.land_search(revision, &q, hits, exists, cx)).ok();
            }));
            return;
        }
        let mut pending = Some(scan);
        self.search_task = Some(search_work::schedule(cx, move |this, cx| {
            let tree = &this.session.read(cx).ws.tree;
            if tree.revision() != revision {
                let confirm = this.confirm_when_ready;
                this.refresh(cx);
                if confirm {
                    this.confirm(cx);
                }
                return true;
            }
            let scan = pending.as_mut().unwrap();
            if !search_work::run_slice(|n| scan.advance(tree, n)) {
                return false;
            }
            let (hits, exists) = pending.take().unwrap().finish();
            this.land_search(revision, &q, hits, exists, cx);
            true
        }));
    }

    /// Show a finished search's results, or search again if the outline changed meanwhile.
    fn land_search(&mut self, revision: u64, q: &str, hits: Vec<NodeId>, exists: bool, cx: &mut Context<Self>) {
        self.search_task = None;
        if self.session.read(cx).ws.tree.revision() != revision {
            let confirm = self.confirm_when_ready;
            self.refresh(cx);
            if confirm {
                self.confirm(cx);
            }
            return;
        }
        self.build_entries(q, hits, exists, cx);
        if std::mem::take(&mut self.confirm_when_ready) {
            self.confirm(cx);
        }
        cx.notify();
    }

    fn build_entries(&mut self, q: &str, hits: Vec<NodeId>, label_exists: bool, cx: &App) {
        let session = self.session.read(cx);
        let mut entries = Vec::new();
        match &self.mode {
            PaletteMode::Commands => {}
            PaletteMode::Jump => {
                if q.trim().is_empty() {
                    entries.push(PaletteEntry::item(t!("common.home"), "", icons::HOME, PaletteChoice::Node(ROOT)));
                    for id in hits {
                        entries.push(PaletteEntry::item(
                            session.node_label(id),
                            path_label(session, id),
                            icons::STAR,
                            PaletteChoice::Node(id),
                        ));
                    }
                    for s in &session.saved_searches {
                        entries.push(PaletteEntry::item(
                            s.clone(),
                            t!("palette.saved_search"),
                            icons::SAVED_SEARCH,
                            PaletteChoice::Search(s.clone()),
                        ));
                    }
                } else {
                    let lower = q.to_lowercase();
                    for s in session.saved_searches.iter().filter(|s| s.to_lowercase().contains(&lower)) {
                        entries.push(PaletteEntry::item(
                            s.clone(),
                            t!("palette.saved_search"),
                            icons::SAVED_SEARCH,
                            PaletteChoice::Search(s.clone()),
                        ));
                    }
                    for id in hits {
                        entries.push(PaletteEntry::item(
                            session.node_label(id),
                            path_label(session, id),
                            if session.ws.tree.is_starred(id) { icons::STAR } else { icons::BULLET_PAGE },
                            PaletteChoice::Node(id),
                        ));
                    }
                    let query = q.trim().to_string();
                    entries.push(PaletteEntry::item(
                        t!("palette.search_for", query = query),
                        t!("palette.filter_outline"),
                        icons::SEARCH_FILTER,
                        PaletteChoice::Search(query),
                    ));
                    entries.extend(self.new_page_entry(q, label_exists));
                }
            }
            PaletteMode::MoveTo(_) => {
                if q.trim().is_empty() {
                    entries.push(PaletteEntry::item(t!("common.home"), t!("palette.top_level"), icons::HOME, PaletteChoice::Node(ROOT)));
                }
                for id in hits {
                    entries.push(PaletteEntry::item(
                        session.node_label(id),
                        path_label(session, id),
                        icons::MOVE_TO,
                        PaletteChoice::Node(id),
                    ));
                }
                entries.extend(self.new_page_entry(q, label_exists));
            }
            PaletteMode::MirrorTo(_) => {
                if q.trim().is_empty() {
                    entries.push(PaletteEntry::item(t!("common.home"), t!("palette.top_level"), icons::HOME, PaletteChoice::Node(ROOT)));
                }
                for id in hits {
                    entries.push(PaletteEntry::item(
                        session.node_label(id),
                        path_label(session, id),
                        icons::MIRROR,
                        PaletteChoice::Node(id),
                    ));
                }
                entries.extend(self.new_page_entry(q, label_exists));
            }
            PaletteMode::LinkTo { node, .. } => {
                for id in hits.into_iter().filter(|id| id != node) {
                    entries.push(PaletteEntry::item(
                        session.node_label(id),
                        path_label(session, id),
                        icons::INTERNAL_LINK,
                        PaletteChoice::Node(id),
                    ));
                }
                entries.extend(self.new_page_entry(q, label_exists));
            }
            PaletteMode::Mirror { after } => {
                for id in hits.into_iter().filter(|id| id != after) {
                    entries.push(PaletteEntry::item(
                        session.node_label(id),
                        path_label(session, id),
                        icons::MIRROR,
                        PaletteChoice::Node(id),
                    ));
                }
            }
            PaletteMode::ImportTo => {
                if q.trim().is_empty() {
                    entries.push(PaletteEntry::item(t!("common.home"), t!("palette.top_level"), icons::HOME, PaletteChoice::Node(ROOT)));
                }
                for id in hits {
                    entries.push(PaletteEntry::item(
                        session.node_label(id),
                        path_label(session, id),
                        icons::IMPORT_TO,
                        PaletteChoice::Node(id),
                    ));
                }
            }
        }
        self.selected = self.selected.min(entries.len().saturating_sub(1));
        self.entries = entries;
        self.scroll.scroll_to_item(self.selected);
    }
}

impl Render for PaletteModal {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let viewport = window.viewport_size();
        let top = (viewport.height * 0.12).min(px(90.));
        let max_height = (viewport.height - top - px(8.)).clamp(px(0.), px(470.));
        let q = self.query(cx);
        let in_commands = self.command_query(&q).is_some();
        let title = if in_commands {
            t!("palette.title.commands")
        } else {
            match self.mode {
                PaletteMode::Jump => t!("palette.title.jump"),
                PaletteMode::Commands => t!("palette.title.commands"),
                PaletteMode::MoveTo(_) => t!("palette.title.move"),
                PaletteMode::MirrorTo(_) => t!("palette.title.mirror_to"),
                PaletteMode::LinkTo { .. } => t!("palette.title.link"),
                PaletteMode::Mirror { .. } => t!("palette.title.mirror"),
                PaletteMode::ImportTo => t!("palette.title.import_to"),
            }
        };
        let selected = self.selected;
        let mut rows: Vec<gpui::AnyElement> = self
            .entries
            .iter()
            .enumerate()
            .map(|(i, e)| {
                let on = i == selected;
                if e.disabled {
                    let fg = theme.colors.faint;
                    return h_flex()
                        .id(("palette", i))
                        .flex_none()
                        .gap_2()
                        .px_2()
                        .h(px(ROW_HEIGHT))
                        .rounded(theme.radius.md)
                        .cursor_default()
                        .text_color(fg)
                        .when(on, |d| d.bg(theme.colors.hover))
                        .child(VisualIconSlot::new(e.icon).size(MD).dimmed(true))
                        .child(
                            h_flex()
                                .flex_1()
                                .min_w_0()
                                .gap_2()
                                .child(div().min_w_0().overflow_hidden().whitespace_nowrap().text_ellipsis().child(e.label.clone()))
                                .when(in_commands && !e.detail.is_empty(), |d| {
                                    d.child(div().flex_none().text_size(theme.font_size.xs).text_color(fg).child(e.detail.clone()))
                                })
                                .when(e.checked, |d| d.child(Icon::new("check").size(SM).color(fg))),
                        )
                        .when(!in_commands && !e.detail.is_empty(), |d| {
                            d.child(
                                div()
                                    .max_w(px(220.))
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_ellipsis()
                                    .text_size(theme.font_size.caption)
                                    .text_color(fg)
                                    .child(e.detail.clone()),
                            )
                        })
                        .when_some(e.shortcut.clone(), |d, keys| d.child(ShortcutCaps::new(keys, false).dimmed(true)))
                        .into_any_element();
                }
                let star_tint = (e.icon == icons::STAR && !on && !in_commands).then_some(theme.colors.star);
                let detail_fg = detail_color(theme, on);
                let group_fg = if on { theme.colors.on_accent.opacity(0.72) } else { theme.colors.faint };
                ListRow::new(("palette", i), on)
                    .h(px(ROW_HEIGHT))
                    .child(VisualIconSlot::new(e.icon).size(MD).selected(on).when_some(star_tint, |s, c| s.color(c)))
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_2()
                            .child(div().min_w_0().overflow_hidden().whitespace_nowrap().text_ellipsis().child(e.label.clone()))
                            .when(in_commands && !e.detail.is_empty(), |d| {
                                d.child(div().flex_none().text_size(theme.font_size.xs).text_color(group_fg).child(e.detail.clone()))
                            })
                            .when(e.checked, |d| d.child(Icon::new("check").size(SM).color(icon_color(theme, on)))),
                    )
                    .when(!in_commands && !e.detail.is_empty(), |d| {
                        d.child(
                            div()
                                .max_w(px(220.))
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .text_size(theme.font_size.caption)
                                .text_color(detail_fg)
                                .child(e.detail.clone()),
                        )
                    })
                    .when_some(e.shortcut.clone(), |d, keys| d.child(ShortcutCaps::new(keys, on)))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.selected = i;
                        this.confirm(cx);
                    }))
                    .into_any_element()
            })
            .collect();

        let row_count = if rows.is_empty() && in_commands {
            rows.push(
                h_flex()
                    .h(px(ROW_HEIGHT))
                    .px_3()
                    .text_size(theme.font_size.caption)
                    .text_color(theme.colors.muted)
                    .child(t!("palette.no_commands"))
                    .into_any_element(),
            );
            1
        } else {
            rows.len()
        };

        Scrim::new()
            .track_focus(&self.focus)
            .items_start()
            .on_left_mouse_down(cx.listener(|_, _, _, cx| cx.emit(PaletteEvent::Closed)))
            .child(
                Sheet::new("palette-card")
                    .mt(top)
                    .w(px(if in_commands { 430. } else { 540. }))
                    .max_w(gpui::relative(0.95))
                    .max_h(max_height)
                    .v_flex()
                    .child(
                        div().px(px(6.)).pt(px(6.)).v_flex().child(Overline::new(title).px_2().pt_1()).child(
                            h_flex()
                                .px_2()
                                .py_2()
                                .gap_2()
                                .child(VisualIconSlot::new(VisualIcon::Svg("search")).size(MD))
                                .child(div().flex_1().min_w_0().child(self.query_field.clone())),
                        ),
                    )
                    .child(div().w_full().h(px(1.)).bg(theme.colors.divider))
                    .child(
                        div().v_flex().min_h_0().px(px(6.)).pt(px(4.)).pb(px(6.)).child(
                            ScrollArea::new(
                                "palette-bar",
                                &self.scroll,
                                div().id("palette-list").absolute().inset_0().overflow_y_scroll().track_scroll(&self.scroll).children(rows),
                            )
                            // Short lists fit their rows. Longer lists shrink to the space below the query field.
                            .h(px(ROW_HEIGHT * row_count as f32))
                            .min_h_0(),
                        ),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use flowie_core::{Tree, ROOT};
    use flowie_doc::Workspace;
    use gpui::{px, size, TestAppContext};

    use super::*;

    fn open_palette_with_starred(count: usize, cx: &mut TestAppContext) -> (Entity<PaletteModal>, &mut gpui::VisualTestContext) {
        let mut tree = Tree::new();
        for i in 0..count {
            let n = tree.create_at(ROOT, i, &format!("item {i}"));
            tree.set_star(n, format!("item {i}"));
        }
        let session = cx.new(|_| DocumentSession::new(Workspace::new(tree), None, &[], None));
        let (modal, vcx) = cx.add_window_view(|window, cx| PaletteModal::new(PaletteMode::Jump, session, window, cx));
        vcx.simulate_resize(size(px(900.), px(800.)));
        vcx.run_until_parked();
        (modal, vcx)
    }

    fn assert_selection_visible(modal: &Entity<PaletteModal>, cx: &gpui::VisualTestContext, expected: usize) {
        modal.read_with(cx, |m, _| {
            assert_eq!(m.selected, expected);
            let view = m.scroll.bounds();
            let row = m.scroll.bounds_for_item(expected).expect("selected row laid out");
            let offset = m.scroll.offset().y;
            assert!(
                row.top() + offset >= view.top() && row.bottom() + offset <= view.bottom(),
                "row {expected}: {row:?}, viewport {view:?}, offset {offset:?}"
            );
        });
    }

    #[gpui::test]
    fn palette_arrow_keys_clamp_at_edges(cx: &mut TestAppContext) {
        let (modal, cx) = open_palette_with_starred(25, cx);
        for (key, expected) in [("up", 0), ("pagedown", 8), ("pagedown", 16), ("pagedown", 24), ("down", 25), ("down", 25), ("pageup", 17)]
        {
            cx.simulate_keystrokes(key);
            cx.run_until_parked();
            assert_selection_visible(&modal, cx, expected);
        }
    }

    #[gpui::test]
    fn palette_overflow_list_fits_small_window_and_scrolls_to_selection(cx: &mut TestAppContext) {
        let (modal, cx) = open_palette_with_starred(25, cx);
        cx.simulate_keystrokes("pagedown");
        cx.run_until_parked();
        assert_selection_visible(&modal, cx, 8);
        let window_size = size(px(400.), px(320.));
        cx.simulate_resize(window_size);
        cx.run_until_parked();
        assert_selection_visible(&modal, cx, 8);
        modal.read_with(cx, |m, _| {
            let bounds = m.scroll.bounds();
            assert!(bounds.top() > px(0.) && bounds.bottom() <= window_size.height);
            assert!(bounds.left() >= px(0.) && bounds.right() <= window_size.width);
            assert!(m.scroll.max_offset().y > px(0.));
        });
        for i in 9..=25 {
            cx.simulate_keystrokes("down");
            cx.run_until_parked();
            assert_selection_visible(&modal, cx, i);
        }
        for expected in [17, 9, 1, 0] {
            cx.simulate_keystrokes("pageup");
            cx.run_until_parked();
            assert_selection_visible(&modal, cx, expected);
        }
    }

    #[gpui::test]
    fn palette_search_confirms_latest_committed_ime_text(cx: &mut TestAppContext) {
        use gpui::EntityInputHandler;
        let mut tree = crate::search_work::large_test_tree();
        tree.set_text(NodeId(3), "**另外**");
        let session = cx.new(|_| DocumentSession::new(Workspace::new(tree), None, &[], None));
        let (modal, cx) = cx.add_window_view(|window, cx| PaletteModal::new(PaletteMode::Jump, session, window, cx));
        let field = modal.read_with(cx, |m, _| m.query_field.clone());
        let events = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let observed = events.clone();
        let _sub = cx.update(|_, cx| cx.subscribe(&modal, move |_, event: &PaletteEvent, _| observed.borrow_mut().push(event.clone())));
        modal.update(cx, |m, cx| {
            m.set_query("item".into(), cx);
            m.confirm(cx);
        });
        cx.update(|window, cx| field.update(cx, |f, cx| f.replace_and_mark_text_in_range(Some(0..4), "另外", None, window, cx)));
        assert!(modal.read_with(cx, |m, _| m.confirm_when_ready), "composing should not submit a new query");
        cx.update(|window, cx| {
            field.update(cx, |f, cx| {
                f.replace_text_in_range(None, "另外", window, cx);
                f.unmark_text(window, cx);
            })
        });
        // Committing the same marked text once supersedes the old query and submission.
        modal.update(cx, |m, cx| {
            assert!(m.search_task.is_some());
            assert!(!m.confirm_when_ready);
            m.confirm(cx);
        });
        cx.run_until_parked();
        assert!(matches!(events.borrow().as_slice(), [PaletteEvent::Selected { choice: PaletteChoice::Node(NodeId(3)), .. }]));
        modal.read_with(cx, |m, _| assert!(!m.entries.iter().any(|e| matches!(e.choice, PaletteChoice::NewPage(_)))));
    }

    #[gpui::test]
    fn short_palette_fits_its_rows(cx: &mut TestAppContext) {
        let (modal, cx) = open_palette_with_starred(1, cx);
        modal.read_with(cx, |m, _| {
            assert_eq!(m.scroll.bounds().size.height, px(2. * ROW_HEIGHT));
            assert_eq!(m.scroll.max_offset().y, px(0.));
        });
    }

    #[gpui::test]
    fn command_palette_filters_localized_english_and_ignores_disabled_confirm(cx: &mut TestAppContext) {
        let session = cx.new(|_| DocumentSession::new(Workspace::new(Tree::new()), None, &[], None));
        let catalog = vec![
            CommandPaletteItem {
                target: BindingTarget::simple("nav.toggle_sidebar"),
                label: "显示 / 隐藏侧栏".into(),
                english_label: "Toggle sidebar".into(),
                group_label: "导航".into(),
                english_group_label: "Navigation".into(),
                aliases: String::new(),
                icon: VisualIcon::Svg("panel-left"),
                shortcut_keys: Some("cmd-\\".into()),
                shortcut_text: "⌘\\".into(),
                enabled: true,
                checked: true,
            },
            CommandPaletteItem {
                target: BindingTarget::simple("nav.star"),
                label: "收藏页面".into(),
                english_label: "Star page".into(),
                group_label: "导航".into(),
                english_group_label: "Navigation".into(),
                aliases: String::new(),
                icon: VisualIcon::Svg("star"),
                shortcut_keys: Some("cmd-shift-s".into()),
                shortcut_text: "⌘⇧S".into(),
                enabled: false,
                checked: false,
            },
        ];

        let (modal, cx) =
            cx.add_window_view(|window, cx| PaletteModal::new(PaletteMode::Commands, session, window, cx).with_commands(catalog, cx));
        let events = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let observed = events.clone();
        let _sub = cx.update(|_, cx| cx.subscribe(&modal, move |_, event: &PaletteEvent, _| observed.borrow_mut().push(event.clone())));
        cx.run_until_parked();

        // Filter to the disabled command by English label; confirm must do nothing.
        modal.update(cx, |m, cx| {
            m.set_query("star".into(), cx);
            assert_eq!(m.entries.len(), 1);
            assert!(m.entries[0].disabled);
            m.confirm(cx);
        });
        assert!(events.borrow().is_empty(), "confirming a disabled command must not emit Selected");

        // Filter to the enabled command by localized Chinese label and confirm.
        modal.update(cx, |m, cx| {
            m.set_query("侧栏".into(), cx);
            assert_eq!(m.entries.len(), 1);
            assert!(m.entries[0].checked);
            assert!(!m.entries[0].disabled);
            m.confirm(cx);
        });
        assert!(matches!(
            events.borrow().as_slice(),
            [PaletteEvent::Selected { mode: PaletteMode::Commands, choice: PaletteChoice::Command(t) }]
                if *t == BindingTarget::simple("nav.toggle_sidebar")
        ));
    }

    #[gpui::test]
    fn jump_palette_switches_to_command_search_on_gt_prefix(cx: &mut TestAppContext) {
        let mut tree = Tree::new();
        let page = tree.create_at(ROOT, 0, "Project notes");
        tree.set_star(page, "Project notes".into());
        let session = cx.new(|_| DocumentSession::new(Workspace::new(tree), None, &[], None));
        let catalog = vec![CommandPaletteItem {
            target: BindingTarget::simple("nav.toggle_sidebar"),
            label: "Toggle sidebar".into(),
            english_label: "Toggle sidebar".into(),
            group_label: "Navigation".into(),
            english_group_label: "Navigation".into(),
            aliases: String::new(),
            icon: VisualIcon::Svg("panel-left"),
            shortcut_keys: Some("cmd-\\".into()),
            shortcut_text: "⌘\\".into(),
            enabled: true,
            checked: false,
        }];

        let (modal, cx) =
            cx.add_window_view(|window, cx| PaletteModal::new(PaletteMode::Jump, session, window, cx).with_commands(catalog, cx));
        let events = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let observed = events.clone();
        let _sub = cx.update(|_, cx| cx.subscribe(&modal, move |_, event: &PaletteEvent, _| observed.borrow_mut().push(event.clone())));
        cx.run_until_parked();

        // Initially shows Home + starred page, not commands.
        modal.read_with(cx, |m, _| {
            assert!(m.entries.iter().any(|e| matches!(e.choice, PaletteChoice::Node(ROOT))));
            assert!(!m.entries.iter().any(|e| matches!(e.choice, PaletteChoice::Command(_))));
        });

        // Typing `>sidebar` dynamically switches into command search.
        modal.update(cx, |m, cx| {
            m.set_query(">sidebar".into(), cx);
            assert_eq!(m.entries.len(), 1);
            assert_eq!(m.entries[0].choice, PaletteChoice::Command(BindingTarget::simple("nav.toggle_sidebar")));
            m.confirm(cx);
        });
        assert!(matches!(
            events.borrow().as_slice(),
            [PaletteEvent::Selected { mode: PaletteMode::Jump, choice: PaletteChoice::Command(t) }]
                if *t == BindingTarget::simple("nav.toggle_sidebar")
        ));

        // Removing `>` returns to page search.
        modal.update(cx, |m, cx| {
            m.set_query("".into(), cx);
            assert!(m.entries.iter().any(|e| matches!(e.choice, PaletteChoice::Node(ROOT))));
        });
    }
}
