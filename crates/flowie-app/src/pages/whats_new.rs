//! What's New: an ephemeral `NodePage` backed by an in-memory `DocumentSession`
//! built from the release notes bundled into `CHANGELOG.md` and `CHANGELOG.zh-CN.md`.

use std::cmp::Ordering;
use std::collections::HashMap;

use flowie_core::{Item, Tree, ROOT};
use flowie_doc::Workspace;
use gpui::{div, prelude::*, AnyElement, App, Context, Entity, EventEmitter, Render, Window};

use crate::command_schema::{CommandArgs, CommandId};
use crate::commands::CommandState;
use crate::config::{ConfigEvent, ConfigStore};
use crate::i18n::{self, t};
use crate::pages::node_page::NodePage;
use crate::pages::{header_side_pad, render_auxiliary_header, Page, PageEvent, PageKeyContext, PageRoute, PageViewState};
use crate::services::session::{DocumentSession, SessionEvent};

const CHANGELOG: &str = include_str!("../../../../CHANGELOG.md");
const CHANGELOG_ZH: &str = include_str!("../../../../CHANGELOG.zh-CN.md");

#[derive(Debug, Clone, PartialEq)]
pub struct Release {
    pub version: String,
    pub date: String,
    pub body: String,
}

fn sections(md: &str) -> Vec<Release> {
    let mut out: Vec<Release> = Vec::new();
    for line in md.lines() {
        if let Some(rest) = line.strip_prefix("## [") {
            if let Some((version, after)) = rest.split_once(']') {
                let date = after.trim().trim_start_matches('-').trim().to_string();
                out.push(Release { version: version.to_string(), date, body: String::new() });
                continue;
            }
        }
        let Some(r) = out.last_mut() else { continue };
        if line.starts_with('[') && line.contains("]: ") {
            continue;
        }
        r.body.push_str(line);
        r.body.push('\n');
    }
    for r in &mut out {
        r.body = r.body.trim().to_string();
    }
    out
}

pub fn compare(a: &str, b: &str) -> Option<Ordering> {
    crate::services::updater::compare_semver(a, b)
}

fn translation(code: &str) -> Option<&'static str> {
    (code == "zh-CN").then_some(CHANGELOG_ZH)
}

pub fn releases(code: &str) -> Vec<Release> {
    let local = translation(code).map(sections).unwrap_or_default();
    sections(CHANGELOG)
        .into_iter()
        .filter(|r| (cfg!(debug_assertions) && !r.body.is_empty()) || compare(&r.version, "0.0.0").is_some())
        .map(|r| {
            local
                .iter()
                .find(|l| l.version == r.version && !l.body.is_empty())
                .cloned()
                .map_or(r.clone(), |l| Release { date: r.date.clone(), ..l })
        })
        .collect()
}

#[derive(Debug, PartialEq, Eq)]
pub enum OnLaunch {
    Show,
    Record,
}

pub fn on_launch(seen: Option<&str>, running: &str) -> OnLaunch {
    let Some(seen) = seen else { return OnLaunch::Record };
    if compare(running, seen) != Some(Ordering::Greater) {
        return OnLaunch::Record;
    }
    let notes = sections(CHANGELOG).into_iter().any(|r| {
        compare(&r.version, seen) == Some(Ordering::Greater)
            && compare(&r.version, running) != Some(Ordering::Greater)
            && !r.body.is_empty()
    });
    if notes {
        OnLaunch::Show
    } else {
        OnLaunch::Record
    }
}

pub fn running_version() -> &'static str {
    static VERSION: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    VERSION.get_or_init(|| release_for(env!("CARGO_PKG_VERSION"), CHANGELOG))
}

fn release_for(cargo: &str, changelog: &str) -> String {
    let core = |v: &str| v.split('-').next().unwrap_or(v).to_string();
    sections(changelog)
        .into_iter()
        .map(|r| r.version)
        .filter(|v| compare(v, "0.0.0").is_some() && core(v) == core(cargo))
        .max_by(|a, b| compare(a, b).unwrap_or(Ordering::Equal))
        .unwrap_or_else(|| cargo.to_string())
}

fn body_items(body: &str) -> Vec<Item> {
    let mut items: Vec<Item> = Vec::new();
    let mut group: Option<usize> = None;
    for block in blocks(body) {
        match block {
            Block::Heading(text) => {
                group = Some(items.len());
                items.push(Item::new(&text));
            }
            Block::Para(text) | Block::Item(text) => {
                let children = match group {
                    Some(idx) => &mut items[idx].children,
                    None => &mut items,
                };
                children.push(Item::new(&text));
            }
            Block::SubItem(text) => {
                let children = match group {
                    Some(idx) => &mut items[idx].children,
                    None => &mut items,
                };
                if let Some(parent) = children.last_mut() {
                    parent.children.push(Item::new(&text));
                } else {
                    children.push(Item::new(&text));
                }
            }
        }
    }
    items
}

pub fn release_body_tree(body: &str) -> Tree {
    let mut tree = Tree::new();
    let items = body_items(body);
    if !items.is_empty() {
        tree.insert_items(ROOT, 0, &items);
        tree.take_journal();
    }
    tree
}

pub fn release_versions_tree(versions: &[(&str, &str, &str)]) -> Tree {
    let mut tree = Tree::new();
    for (index, &(version, date, body)) in versions.iter().enumerate() {
        let label = if date.is_empty() { version.to_string() } else { format!("{version} · {date}") };
        let mut node = Item::new(&label);
        node.children = body_items(body);
        tree.insert_items(ROOT, index, &[node]);
    }
    if !versions.is_empty() {
        tree.take_journal();
    }
    tree
}

fn notes_tree(locale: &str, new_after: Option<&str>) -> Tree {
    let mut tree = Tree::new();
    for (index, release) in releases(locale).into_iter().enumerate() {
        let unreleased = release.version == "Unreleased";
        let is_new = unreleased || new_after.is_some_and(|seen| compare(&release.version, seen) == Some(Ordering::Greater));
        let mut title = if unreleased { t!("whats_new.unreleased").to_string() } else { release.version };
        if !release.date.is_empty() {
            title.push_str(&format!(" · {}", release.date));
        }
        if is_new {
            title.push_str(&format!(" · {}", t!("whats_new.new")));
        }
        let mut version = Item::new(&title);
        version.collapsed = index > 0 && !is_new;
        version.children = body_items(&release.body);
        tree.insert_items(ROOT, index, &[version]);
    }
    tree.take_journal();
    tree
}

pub struct WhatsNewPage {
    config: Entity<ConfigStore>,
    pub new_after: Option<String>,
    pub session: Entity<DocumentSession>,
    pub node_page: Entity<NodePage>,
    locale: &'static str,
    _subscriptions: Vec<gpui::Subscription>,
}

impl WhatsNewPage {
    pub fn new(config: Entity<ConfigStore>, new_after: Option<String>, cx: &mut Context<Self>) -> Self {
        let locale = i18n::active();
        let ws = Workspace::new(notes_tree(locale, new_after.as_deref()));
        let session = cx.new(|_| DocumentSession::new(ws, None, &[], None));
        let node_page = cx.new(|cx| {
            let mut np = NodePage::new(session.clone(), config.clone(), ROOT, HashMap::new(), cx);
            np.ephemeral = true;
            np.reading_mode = true;
            np
        });

        let sub_page = cx.subscribe(&node_page, |_, _, ev: &PageEvent, cx| {
            cx.emit(ev.clone());
        });
        let sub_session = cx.subscribe(&session, |_, _, ev: &SessionEvent, cx| {
            if matches!(ev, SessionEvent::TreeChanged { .. } | SessionEvent::HistoryApplied { .. } | SessionEvent::DisplayPrefChanged) {
                cx.emit(PageEvent::StateInvalidated);
            }
        });
        let sub_config = cx.subscribe(&config, |this, _, event: &ConfigEvent, cx| {
            if matches!(event, ConfigEvent::Changed { .. } | ConfigEvent::ReloadedFromDisk) {
                let active_loc = i18n::active();
                if this.locale != active_loc {
                    this.reset_notes(active_loc, cx);
                }
                cx.notify();
            }
        });
        Self { config, new_after, session, node_page, locale, _subscriptions: vec![sub_page, sub_session, sub_config] }
    }

    fn reset_notes(&mut self, locale: &'static str, cx: &mut Context<Self>) {
        self.locale = locale;
        let tree = notes_tree(locale, self.new_after.as_deref());
        self.node_page.update(cx, |np, _| {
            np.reading_mode = true;
        });
        self.session.update(cx, |s, cx| {
            s.ws = Workspace::new(tree);
            cx.emit(SessionEvent::WorkspaceReset);
        });
    }
}

impl EventEmitter<PageEvent> for WhatsNewPage {}

impl Page for WhatsNewPage {
    fn route(&self) -> PageRoute {
        PageRoute::WhatsNew
    }

    fn title(&self, _session: &DocumentSession) -> String {
        t!("whats_new.title").to_string()
    }

    fn key_contexts(&self, cx: &App) -> PageKeyContext {
        self.node_page.read(cx).key_contexts(cx)
    }

    fn render_header(&mut self, _can_back: bool, _can_forward: bool, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let np = self.node_page.read(cx);
        if np.zoom == ROOT && !np.search_open {
            let max_width = self.config.read(cx).config().content_width.max_px();
            let side_pad = header_side_pad(max_width, window);
            render_auxiliary_header(t!("whats_new.title"), side_pad, side_pad, max_width, cx)
        } else {
            self.node_page.update(cx, |np, cx| {
                // Keep What's New read-only without exposing the outline's toggleable reading-mode pill.
                np.reading_mode = false;
                np.root_title = Some(t!("whats_new.title").into());
                let bar = np.render_outline_top_bar(window, cx);
                np.root_title = None;
                np.reading_mode = true;
                bar
            })
        }
    }

    fn capture_view_state(&self, cx: &App) -> PageViewState {
        self.node_page.read(cx).capture_view_state(cx)
    }

    fn restore_view_state(&mut self, state: &PageViewState, window: &mut Window, cx: &mut Context<Self>) {
        self.node_page.update(cx, |np, cx| np.restore_view_state(state, window, cx));
    }

    fn focus_in(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.node_page.update(cx, |np, cx| np.focus_in(window, cx));
    }

    fn on_deactivate(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.node_page.update(cx, |np, cx| np.on_deactivate(window, cx));
    }

    fn command_state(&self, id: &CommandId, args: &CommandArgs, cx: &App) -> CommandState {
        if id.as_str() == "outline.reading_mode" {
            return CommandState { enabled: false, checked: false, label_override: None };
        }
        self.node_page.read(cx).command_state(id, args, cx)
    }

    fn handle_command(&mut self, id: &CommandId, args: &CommandArgs, window: &mut Window, cx: &mut Context<Self>) -> Result<bool, String> {
        if id.as_str() == "outline.reading_mode" {
            return Ok(false);
        }
        if id.as_str() == "search.escape" {
            let idle = {
                let np = self.node_page.read(cx);
                !np.popover.any_open()
                    && np.inline.is_none()
                    && !np.search_field.read(cx).is_focused(window)
                    && np.edit.is_none()
                    && np.block.is_none()
                    && np.query.is_empty()
            };
            if idle {
                cx.emit(PageEvent::GoBack);
                return Ok(true);
            }
        }
        self.node_page.update(cx, |np, cx| np.handle_command(id, args, window, cx))
    }
}

impl Render for WhatsNewPage {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div().size_full().pt_2().child(self.node_page.clone())
    }
}

#[derive(Debug, PartialEq)]
enum Block {
    Heading(String),
    Item(String),
    SubItem(String),
    Para(String),
}

fn join(s: &mut String, next: &str) {
    let wide = |c: char| c as u32 >= 0x2E80;
    if !(s.chars().next_back().is_some_and(wide) && next.chars().next().is_some_and(wide)) {
        s.push(' ');
    }
    s.push_str(next);
}

fn blocks(body: &str) -> Vec<Block> {
    let mut out: Vec<Block> = Vec::new();
    for line in body.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(h) = trimmed.strip_prefix("### ").or_else(|| trimmed.strip_prefix("## ")) {
            out.push(Block::Heading(h.to_string()));
        } else if let Some(item) = line.strip_prefix("- ").or_else(|| line.strip_prefix("* ")).or_else(|| line.strip_prefix("• ")) {
            out.push(Block::Item(item.trim().to_string()));
        } else if line.starts_with(' ') {
            if let Some(sub) = trimmed.strip_prefix("- ").or_else(|| trimmed.strip_prefix("* ")) {
                out.push(Block::SubItem(sub.trim().to_string()));
            } else {
                match out.last_mut() {
                    Some(Block::Item(s) | Block::SubItem(s) | Block::Para(s)) => join(s, trimmed),
                    _ => out.push(Block::Para(trimmed.to_string())),
                }
            }
        } else {
            match out.last_mut() {
                Some(Block::Para(s)) => join(s, trimmed),
                _ => out.push(Block::Para(trimmed.to_string())),
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_order_like_semver() {
        assert_eq!(compare("1.0.0-rc.2", "1.0.0-rc.10"), Some(Ordering::Less));
        assert_eq!(compare("1.0.0-rc.4", "1.0.0"), Some(Ordering::Less));
        assert_eq!(compare("1.1.0", "1.0.9"), Some(Ordering::Greater));
        assert_eq!(compare("1.0.0", "1.0.0"), Some(Ordering::Equal));
        assert_eq!(compare("Unreleased", "1.0.0"), None);
    }

    #[test]
    fn the_changelog_parses() {
        let all = sections(CHANGELOG);
        assert!(all.iter().any(|r| r.version == "1.0.0-rc.1" && r.date == "2026-11-18" && r.body.contains("###")));
        assert!(all.iter().all(|r| !r.body.contains("]: https://github.com")));
        let released: Vec<&Release> = all.iter().filter(|r| compare(&r.version, "0.0.0").is_some()).collect();
        assert!(released.windows(2).all(|w| compare(&w[0].version, &w[1].version) == Some(Ordering::Greater)));
    }

    #[test]
    fn blocks_join_wrapped_items() {
        let b = blocks("### Added\n\n- One **thing**\n  that wraps.\n- Two\n\nA paragraph.");
        assert_eq!(
            b,
            [
                Block::Heading("Added".into()),
                Block::Item("One **thing** that wraps.".into()),
                Block::Item("Two".into()),
                Block::Para("A paragraph.".into())
            ]
        );
        assert_eq!(blocks("- 中文\n  换行"), [Block::Item("中文换行".into())]);
        assert_eq!(
            blocks("- Parent\n  - First child\n    wrapped\n  - Second child"),
            [Block::Item("Parent".into()), Block::SubItem("First child wrapped".into()), Block::SubItem("Second child".into()),]
        );
    }

    #[test]
    fn the_running_version_comes_from_the_changelog() {
        let md = "## [Unreleased]\n\n## [1.0.0-rc.3] - x\n- a\n## [1.0.0-rc.2] - x\n- b\n## [0.9.0] - x\n";
        assert_eq!(release_for("1.0.0", md), "1.0.0-rc.3");
        assert_eq!(release_for("1.1.0", md), "1.1.0");
        assert_eq!(release_for("1.0.0", &format!("## [1.0.0] - x\n{md}")), "1.0.0");
    }

    #[test]
    fn opens_only_after_a_real_update() {
        assert_eq!(on_launch(None, "1.0.0-rc.3"), OnLaunch::Record);
        assert_eq!(on_launch(Some("1.0.0-rc.3"), "1.0.0-rc.3"), OnLaunch::Record);
        assert_eq!(on_launch(Some("1.0.0-rc.3"), "1.0.0-rc.2"), OnLaunch::Record);
        assert_eq!(on_launch(Some("1.0.0-rc.1"), "1.0.0-rc.3"), OnLaunch::Show);
        assert_eq!(on_launch(Some("1.0.0-rc.3"), "1.0.0-rc.3.1"), OnLaunch::Record);
    }

    #[test]
    fn translations_fall_back_per_version() {
        assert_eq!(releases("zh-CN").len(), releases("en").len());
        assert_eq!(releases("xx").iter().map(|r| &r.body).collect::<Vec<_>>(), releases("en").iter().map(|r| &r.body).collect::<Vec<_>>());
        let headings = |md| sections(md).into_iter().map(|release| (release.version, release.date)).collect::<Vec<_>>();
        assert_eq!(headings(CHANGELOG), headings(CHANGELOG_ZH));
    }

    #[test]
    fn notes_tree_uses_regular_bullets_for_sections() {
        let tree = notes_tree("en", None);
        let first_release = tree.children(ROOT)[0];
        let sections = tree.children(first_release);
        assert!(!sections.is_empty());
        assert!(sections.iter().all(|&id| tree.node(id).kind == flowie_core::BlockKind::Bullet));
    }
}
