//! Pickers: a modal palette (jump to a bullet, move to, link to, mirror)
//! and an inline popup at the caret (slash commands, tag/link completion).

use std::collections::BinaryHeap;

use flowie_core::{markup, BlockKind, Node, NodeId, Tree, ROOT};
use gpui::{div, prelude::*, px, AnyElement, Context, MouseButton, Window};

use crate::app::i18n::t;
use crate::outline::{Edit, LinkToBullet, Outline, Target};

#[derive(Debug, Clone, PartialEq)]
pub enum Mode {
    /// ⌘P: go to a bullet (starred first) or run a saved search.
    Jump,
    /// ⌘⇧M: move these bullets under the chosen one.
    MoveTo(Vec<NodeId>),
    /// Mirror these bullets under the chosen one.
    MirrorTo(Vec<NodeId>),
    /// Insert a link to the chosen bullet into `node` at `at`.
    LinkTo { node: NodeId, at: usize },
    /// Create a mirror of the chosen bullet after `after`.
    Mirror { after: NodeId },
    /// Where the import dialog puts the package.
    ImportTo,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InlineKind {
    /// The slash menu, opened by `/` or by `、` (what Chinese input methods
    /// type for the / key).
    Slash(char),
    /// `#` or `@` completion.
    Tag(char),
    /// `[[` link completion.
    Link,
}

/// An inline popup tied to text typed in a bullet: the trigger starts at `start`.
#[derive(Debug, Clone, PartialEq)]
pub struct Inline {
    pub kind: InlineKind,
    pub node: NodeId,
    pub start: usize,
    pub selected: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    Node(NodeId),
    /// A new top-level bullet (page) with this text, then the mode's action on it.
    NewPage(String),
    Search(String),
    Kind(BlockKind),
    Wrap(&'static str, &'static str),
    Color(&'static str),
    InsertText(String),
    Complete,
    Note,
    OpenLink,
    OpenMirror,
    OpenMove,
    ExportPackage,
    InsertImage,
    WhatsNew,
    Today,
}

#[derive(Debug, Clone)]
pub struct Entry {
    pub label: String,
    pub detail: String,
    pub icon: &'static str,
    pub action: Action,
}

pub struct Palette {
    pub mode: Mode,
    pub query: String,
    pub selected: usize,
    pub entries: Vec<Entry>,
    searching: bool,
    /// Where the caret was before opening, restored on close.
    pub return_to: Option<(Target, usize)>,
}

fn path_label(o: &Outline, id: NodeId) -> String {
    let parts: Vec<String> =
        o.ws.tree
            .ancestors(id)
            .into_iter()
            .map(|a| markup::plain_text(&o.ws.tree.node(o.ws.tree.source(a)).text).chars().take(24).collect::<String>())
            .collect();
    if parts.is_empty() {
        t!("common.home").into()
    } else {
        parts.join(" › ")
    }
}

pub fn node_label(o: &Outline, id: NodeId) -> String {
    if id == ROOT {
        return t!("common.home").into();
    }
    let t = markup::plain_text(&o.ws.tree.node(o.ws.tree.source(id)).text);
    if t.trim().is_empty() {
        t!("common.untitled").into()
    } else {
        t
    }
}

pub(crate) struct RankedQuery {
    words: Vec<String>,
    exact_name: Option<String>,
    limit: usize,
    exclude: Vec<NodeId>,
    forbidden: Vec<NodeId>,
}

#[derive(Default)]
pub(crate) struct RankedHits {
    best: BinaryHeap<(i64, NodeId)>,
    pub exact: bool,
}

impl RankedHits {
    pub fn ids(self) -> Vec<NodeId> {
        self.best.into_sorted_vec().into_iter().map(|(_, id)| id).collect()
    }
}

impl RankedQuery {
    pub fn new(q: &str, limit: usize, exclude: Vec<NodeId>, forbidden: Vec<NodeId>, create: bool) -> Self {
        Self {
            words: q.split_whitespace().map(str::to_lowercase).collect(),
            exact_name: create.then(|| q.trim().to_lowercase()),
            limit,
            exclude,
            forbidden,
        }
    }

    pub fn visit(&self, hits: &mut RankedHits, tree: &Tree, n: &Node, depth: usize) {
        if n.mirror != ROOT || n.text.is_empty() {
            return;
        }
        let prefix = if let Some(first) = self.words.first() {
            if !self.words.iter().all(|word| flowie_core::search::contains_ignore_case(&n.text, word)) {
                return;
            }
            if !hits.exact {
                if let Some(name) = self.exact_name.as_ref() {
                    hits.exact = if n.text.contains(['\\', '`', '[', '=', '{', '*', '~', '_']) {
                        markup::plain_text_cow(&n.text).trim().to_lowercase() == *name
                    } else if n.text.is_ascii() && name.is_ascii() {
                        n.text.trim().eq_ignore_ascii_case(name)
                    } else {
                        n.text.trim().to_lowercase() == *name
                    };
                }
            }
            if n.text.is_ascii() && first.is_ascii() {
                n.text.len() >= first.len() && n.text.as_bytes()[..first.len()].eq_ignore_ascii_case(first.as_bytes())
            } else {
                n.text.to_lowercase().starts_with(first.as_str())
            }
        } else {
            false
        };
        if self.forbidden.contains(&n.id) || self.exclude.iter().any(|id| *id == n.id || tree.is_ancestor(*id, n.id)) {
            return;
        }
        let mut score = n.text.len() as i64 + depth as i64 * 8 - (n.modified / 3_600_000) % 1000;
        if !n.star.is_empty() {
            score -= 1_000_000;
        }
        if prefix {
            score -= 10_000;
        }
        let item = (score, n.id);
        if hits.best.len() < self.limit {
            hits.best.push(item);
        } else if hits.best.peek().is_some_and(|worst| item < *worst) {
            *hits.best.peek_mut().unwrap() = item;
        }
    }
}

impl Outline {
    /// "New page “q”" when `q` is not empty.
    pub(crate) fn new_page_entry(&self, q: &str) -> Option<Entry> {
        let name = q.trim();
        (!name.is_empty()).then(|| Entry {
            label: t!("palette.new_page", name = name),
            detail: t!("palette.on_home").into(),
            icon: "plus",
            action: Action::NewPage(name.to_string()),
        })
    }

    /// Append a bullet named `name` to Home (not committed).
    pub fn create_page(&mut self, name: &str) -> NodeId {
        let n = self.ws.tree.children(ROOT).len();
        self.ws.tree.create_at(ROOT, n, name)
    }

    /// Link to a new page: one commit for the page, then the link text.
    pub fn link_to_new_page(&mut self, node: NodeId, at: usize, name: &str, cx: &mut Context<Self>) {
        let page = self.create_page(name);
        self.commit_structure(None, cx);
        self.insert_link_to(node, at, page, cx);
        self.toast(t!("toast.page_created", name = node_label(self, page)));
    }

    /// Run an outline scan in short UI turns. The cursor stores only the current path.
    pub(crate) fn scan_nodes<S: Default + 'static>(
        &self,
        delay_ms: u64,
        valid: impl Fn(&Self) -> bool + 'static,
        visit: impl Fn(&mut S, &Tree, &Node, usize) + 'static,
        finish: impl FnOnce(&mut Self, S, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) -> gpui::Task<()> {
        cx.spawn(async move |this, cx| {
            use std::time::{Duration, Instant};
            cx.background_executor().timer(Duration::from_millis(delay_ms)).await;
            let mut revision = None;
            let mut stack = Vec::new();
            let mut state = S::default();
            loop {
                let done = this.update(cx, |outline, _| {
                    if !valid(outline) {
                        return true;
                    }
                    let tree = &outline.ws.tree;
                    if revision != Some(tree.revision()) {
                        revision = Some(tree.revision());
                        stack.clear();
                        stack.push((ROOT, 0usize));
                        state = S::default();
                    }
                    let deadline = Instant::now() + Duration::from_millis(4);
                    while let Some((parent, next)) = stack.last_mut() {
                        if let Some(&id) = tree.children(*parent).get(*next) {
                            *next += 1;
                            visit(&mut state, tree, tree.node(id), stack.len() - 1);
                            stack.push((id, 0));
                        } else {
                            stack.pop();
                        }
                        if Instant::now() >= deadline {
                            return false;
                        }
                    }
                    true
                });
                if done.unwrap_or(true) {
                    break;
                }
                crate::ui::yield_to_ui().await;
            }
            this.update(cx, |outline, cx| {
                if valid(outline) {
                    finish(outline, state, cx);
                }
            })
            .ok();
        })
    }

    pub fn open_palette(&mut self, mode: Mode, cx: &mut Context<Self>) {
        let return_to = self.edit.as_ref().map(|e| (e.target, e.caret()));
        self.palette = Some(Palette { mode, query: String::new(), selected: 0, entries: Vec::new(), searching: false, return_to });
        self.inline = None;
        self.inline_search_task = None;
        self.inline_search_entries.clear();
        self.inline_search_query = None;
        self.block_saved = self.block.take();
        self.edit = Some(Edit::new(Target::Palette, 0));
        self.refresh_palette(cx);
        cx.notify();
    }

    pub fn refresh_palette(&mut self, cx: &mut Context<Self>) {
        self.palette_search_task = None;
        let Some(p) = self.palette.as_ref() else { return };
        let q = p.query.clone();
        let mode = p.mode.clone();
        let empty = q.trim().is_empty();
        if empty && !matches!(mode, Mode::ImportTo | Mode::MoveTo(_) | Mode::MirrorTo(_)) {
            self.palette.as_mut().unwrap().searching = false;
            self.install_palette_entries(Vec::new(), false);
            return;
        }
        self.palette.as_mut().unwrap().searching = true;
        self.install_palette_entries(Vec::new(), false);

        let exclude = match &mode {
            Mode::MoveTo(ids) | Mode::MirrorTo(ids) => ids.clone(),
            _ => Vec::new(),
        };
        let forbidden = match &mode {
            Mode::Mirror { after } => self.ws.tree.ancestors(*after),
            _ => Vec::new(),
        };
        let create = !empty && matches!(mode, Mode::Jump | Mode::MoveTo(_) | Mode::MirrorTo(_) | Mode::LinkTo { .. });
        let rank = RankedQuery::new(&q, 40, exclude, forbidden, create);
        self.palette_search_task = Some(self.scan_nodes(
            60,
            move |outline| outline.palette.as_ref().is_some_and(|p| p.mode == mode && p.query == q && p.searching),
            move |state, tree, node, depth| rank.visit(state, tree, node, depth),
            move |outline, state: RankedHits, cx| {
                let exists = state.exact;
                outline.palette.as_mut().unwrap().searching = false;
                outline.install_palette_entries(state.ids(), create && !exists);
                outline.palette_search_task = None;
                cx.notify();
            },
            cx,
        ));
    }

    fn install_palette_entries(&mut self, hits: Vec<NodeId>, offer_create: bool) {
        let Some(p) = self.palette.as_ref() else { return };
        let q = p.query.clone();
        let mode = p.mode.clone();
        let mut entries = Vec::new();
        match &mode {
            Mode::Jump => {
                if q.trim().is_empty() {
                    entries.push(Entry {
                        label: t!("common.home").into(),
                        detail: String::new(),
                        icon: "house",
                        action: Action::Node(ROOT),
                    });
                    for id in self.ws.tree.starred() {
                        entries.push(Entry {
                            label: node_label(self, id),
                            detail: path_label(self, id),
                            icon: "star",
                            action: Action::Node(id),
                        });
                    }
                    for s in &self.saved_searches {
                        entries.push(Entry {
                            label: s.clone(),
                            detail: t!("palette.saved_search").into(),
                            icon: "search",
                            action: Action::Search(s.clone()),
                        });
                    }
                } else {
                    for s in self.saved_searches.iter().filter(|s| s.to_lowercase().contains(&q.to_lowercase())) {
                        entries.push(Entry {
                            label: s.clone(),
                            detail: t!("palette.saved_search").into(),
                            icon: "search",
                            action: Action::Search(s.clone()),
                        });
                    }
                    for id in hits {
                        let icon = if self.ws.tree.is_starred(id) { "star" } else { "dot" };
                        entries.push(Entry { label: node_label(self, id), detail: path_label(self, id), icon, action: Action::Node(id) });
                    }
                    if offer_create {
                        entries.extend(self.new_page_entry(&q));
                    }
                    entries.push(Entry {
                        label: t!("palette.search_for", query = q),
                        detail: t!("palette.filter_outline").into(),
                        icon: "search",
                        action: Action::Search(q.clone()),
                    });
                }
            }
            Mode::ImportTo => {
                if q.trim().is_empty() || ("home".contains(&q.to_lowercase()) || t!("common.home").contains(q.trim())) {
                    entries.push(Entry {
                        label: t!("common.home").into(),
                        detail: t!("palette.top_level").into(),
                        icon: "house",
                        action: Action::Node(ROOT),
                    });
                }
                for id in hits {
                    entries.push(Entry {
                        label: node_label(self, id),
                        detail: path_label(self, id),
                        icon: "corner-down-right",
                        action: Action::Node(id),
                    });
                }
            }
            Mode::MoveTo(ids) | Mode::MirrorTo(ids) => {
                if q.trim().is_empty() || ("home".contains(&q.to_lowercase()) || t!("common.home").contains(q.trim())) {
                    entries.push(Entry {
                        label: t!("common.home").into(),
                        detail: t!("palette.top_level").into(),
                        icon: "house",
                        action: Action::Node(ROOT),
                    });
                }
                let _ = ids;
                for id in hits {
                    entries.push(Entry {
                        label: node_label(self, id),
                        detail: path_label(self, id),
                        icon: "corner-down-right",
                        action: Action::Node(id),
                    });
                }
                if offer_create {
                    entries.extend(self.new_page_entry(&q));
                }
            }
            Mode::LinkTo { .. } | Mode::Mirror { .. } => {
                let exclude: Vec<NodeId> = match &mode {
                    Mode::Mirror { after } => self.ws.tree.ancestors(*after),
                    _ => Vec::new(),
                };
                let ids: Vec<NodeId> = if q.trim().is_empty() { self.ws.tree.starred().collect() } else { hits };
                for id in ids.into_iter().filter(|id| !exclude.contains(id)) {
                    entries.push(Entry {
                        label: node_label(self, id),
                        detail: path_label(self, id),
                        icon: "link",
                        action: Action::Node(id),
                    });
                }
                if matches!(mode, Mode::LinkTo { .. }) && offer_create {
                    entries.extend(self.new_page_entry(&q));
                }
            }
        }
        let p = self.palette.as_mut().unwrap();
        p.selected = p.selected.min(entries.len().saturating_sub(1));
        p.entries = entries;
        self.popup_scroll.scroll_to_item(p.selected);
    }

    pub fn close_palette(&mut self, cx: &mut Context<Self>) {
        self.palette_search_task = None;
        if let Some(p) = self.palette.take() {
            self.edit = p
                .return_to
                .filter(|(t, _)| match t {
                    Target::Text(id) | Target::Note(id) => self.ws.tree.contains(*id),
                    _ => true,
                })
                .map(|(t, off)| Edit::new(t, off));
            if self.edit.is_none() {
                self.block = self.block_saved.take();
            }
        }
        cx.notify();
    }

    pub fn palette_move(&mut self, delta: isize, cx: &mut Context<Self>) -> bool {
        if let Some(p) = self.palette.as_mut() {
            let n = p.entries.len() as isize;
            if n > 0 {
                p.selected = ((p.selected as isize + delta).rem_euclid(n)) as usize;
            }
            self.popup_scroll.scroll_to_item(p.selected);
            cx.notify();
            return true;
        }
        if let Some(i) = self.inline.as_mut() {
            let n = self.inline_entries_len as isize;
            if n > 0 {
                i.selected = ((i.selected as isize + delta).rem_euclid(n)) as usize;
            }
            self.popup_scroll.scroll_to_item(i.selected);
            cx.notify();
            return true;
        }
        false
    }

    pub fn palette_confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if let Some(p) = self.palette.as_ref() {
            if p.searching {
                return true;
            }
            let Some(entry) = p.entries.get(p.selected).cloned() else {
                self.close_palette(cx);
                return true;
            };
            if matches!(entry.action, Action::Node(id) if !self.ws.tree.contains(id)) {
                self.refresh_palette(cx);
                cx.notify();
                return true;
            }
            let mode = p.mode.clone();
            self.close_palette(cx);
            self.run_palette(mode, entry.action, window, cx);
            return true;
        }
        if self.inline.is_some() {
            return self.inline_confirm(None, window, cx);
        }
        false
    }

    pub fn palette_click(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(p) = self.palette.as_mut() {
            p.selected = ix;
            self.palette_confirm(window, cx);
        }
    }

    fn run_palette(&mut self, mode: Mode, action: Action, window: &mut Window, cx: &mut Context<Self>) {
        match (mode, action) {
            (Mode::Jump, Action::Node(id)) => {
                if id == ROOT || self.ws.tree.has_children(self.ws.tree.source(id)) || self.ws.tree.is_starred(id) {
                    self.zoom_to(id, cx);
                } else {
                    // Leaf: show it in its parent with the caret on it.
                    let parent = self.ws.tree.parent(id);
                    self.zoom_to(parent, cx);
                    let len = self.ws.tree.node(id).text.len();
                    self.start_edit(Target::Text(id), len, cx);
                }
            }
            (Mode::Jump, Action::NewPage(name)) => {
                let page = self.create_page(&name);
                let blank = self.ws.tree.create_at(page, 0, "");
                self.commit_structure(None, cx);
                self.zoom_to(page, cx);
                self.start_edit(Target::Text(blank), 0, cx);
            }
            (Mode::MoveTo(ids), Action::NewPage(name)) => {
                let page = self.create_page(&name);
                self.move_nodes_to(&ids, page, cx);
            }
            (Mode::MirrorTo(ids), Action::NewPage(name)) => {
                let page = self.create_page(&name);
                self.mirror_nodes_to(&ids, page, cx);
            }
            (Mode::MirrorTo(ids), Action::Node(target)) => self.mirror_nodes_to(&ids, target, cx),
            (Mode::LinkTo { node, at }, Action::NewPage(name)) => self.link_to_new_page(node, at, &name, cx),
            (Mode::ImportTo, Action::Node(target)) => self.import_put_in(target, cx),
            (Mode::ImportTo, _) => {}
            (_, Action::Search(q)) => self.search_for(&q, cx),
            (Mode::MoveTo(ids), Action::Node(target)) => self.move_nodes_to(&ids, target, cx),
            (Mode::LinkTo { node, at }, Action::Node(target)) => self.insert_link_to(node, at, target, cx),
            (Mode::Mirror { after }, Action::Node(source)) => self.insert_mirror(after, source, cx),
            (_, other) => self.run_action(other, window, cx),
        }
    }

    pub fn render_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let p = self.palette.as_ref()?;
        let theme = self.theme;
        let title = match p.mode {
            Mode::Jump => t!("palette.title.jump"),
            Mode::MoveTo(_) => t!("palette.title.move"),
            Mode::MirrorTo(_) => t!("palette.title.mirror_to"),
            Mode::LinkTo { .. } => t!("palette.title.link"),
            Mode::Mirror { .. } => t!("palette.title.mirror"),
            Mode::ImportTo => t!("palette.title.import_to"),
        };
        let selected = p.selected;
        let searching = p.searching;
        let entries = p.entries.clone();
        let query = p.query.clone();
        let (font, _) = (window.text_style().font(), ());
        let run = gpui::TextRun { len: query.len(), font, color: theme.text, background_color: None, underline: None, strikethrough: None };
        let input = self.editor_element(query.clone(), vec![run], theme.caret, theme.selection, cx);
        let placeholder =
            query.is_empty().then(|| div().absolute().top_0().left_0().text_color(theme.faint).child(t!("palette.placeholder")));
        let rows = entries.into_iter().enumerate().map(|(i, e)| {
            let on = i == selected;
            let icon = if e.icon == "star" && !on { theme.star } else { crate::ui::list::icon_color(theme, on) };
            crate::ui::list::row(theme, ("palette", i), on)
                .h(px(32.))
                .child(crate::ui::icons::slot(e.icon, crate::ui::icons::MD, icon))
                .child(div().flex_1().min_w_0().overflow_hidden().whitespace_nowrap().child(e.label))
                .child(
                    div()
                        .max_w(px(220.))
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_size(px(12.))
                        .text_color(crate::ui::list::detail_color(theme, on))
                        .child(e.detail),
                )
                .on_click(cx.listener(move |this, _, window, cx| this.palette_click(i, window, cx)))
        });
        Some(
            crate::ui::surface::scrim(theme)
                .items_start()
                .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| this.close_palette(cx)))
                .child(
                    crate::ui::surface::sheet(theme, "palette-card")
                        .mt(px(90.))
                        .w(px(580.))
                        .max_h(px(470.))
                        .flex()
                        .flex_col()
                        .p(px(6.))
                        .child(crate::ui::text::overline(theme, title).px_3().pt_1())
                        .child(div().relative().mx_3().my_2().child(input).children(placeholder))
                        .child(div().h(px(1.)).bg(theme.divider).mb_1())
                        .when(searching, |d| {
                            d.child(div().px_3().py_1().text_size(px(12.)).text_color(theme.muted).child(t!("outline.searching")))
                        })
                        .child(
                            crate::ui::scrollbar::area(
                                "palette-bar",
                                &self.popup_scroll,
                                theme,
                                div().id("palette-list").size_full().overflow_y_scroll().track_scroll(&self.popup_scroll).children(rows),
                            )
                            .flex_1()
                            .min_h_0(),
                        ),
                )
                .into_any_element(),
        )
    }
}

impl Outline {
    pub fn link_to_bullet(&mut self, _: &LinkToBullet, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(e) = &self.edit {
            if let Target::Text(id) = e.target {
                let at = e.caret();
                self.open_palette(Mode::LinkTo { node: id, at }, cx);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranked_picker_limits_results_and_checks_exact_names_outside_destinations() {
        let mut tree = Tree::new();
        let branch = tree.create_at(ROOT, 0, "branch");
        let exact = tree.create_at(branch, 0, "**目标**");
        let first = tree.create_at(ROOT, 1, "目标 alpha");
        let starred = tree.create_at(ROOT, 2, "a much longer 目标");
        let mut node = tree.node(starred).clone();
        node.star = "a0".into();
        tree.put(node);

        let query = RankedQuery::new("目标", 1, vec![branch], vec![], true);
        let mut hits = RankedHits::default();
        for id in [exact, first, starred] {
            query.visit(&mut hits, &tree, tree.node(id), usize::from(id == exact));
        }
        assert!(hits.exact);
        assert_eq!(hits.ids(), [starred]);
    }
}
