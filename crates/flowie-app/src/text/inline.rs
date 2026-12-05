//! Inline popup at the caret: `/` commands, `#tag` / `@mention` completion
//! and `[[` links to other bullets. Also the shared command executor.

use std::collections::HashMap;

use flowie_core::{markup, search::today, BlockKind, NodeId};
use gpui::{div, point, prelude::*, px, AnyElement, Context, MouseButton, Window};

use crate::outline::{Edit, Outline, Target};
use crate::overlays::palette::{node_label, Action, Entry, Inline, InlineKind, Mode, RankedHits, RankedQuery};

pub(crate) struct Cmd {
    /// Label key: `slash.<id>` in the locale files.
    pub(crate) id: &'static str,
    aliases: &'static str,
    icon: &'static str,
    action: fn() -> Action,
}

impl Cmd {
    fn label(&self) -> &'static str {
        crate::app::i18n::text(&format!("slash.{}", self.id))
    }
}

/// Block types, in `/` menu order: (kind, icon, label). The bullet menu's
/// type row shows the same list.
pub(crate) fn kinds() -> impl Iterator<Item = (BlockKind, &'static str, &'static str)> {
    SLASH.iter().filter_map(|c| match (c.action)() {
        Action::Kind(k) => Some((k, c.icon, c.label())),
        _ => None,
    })
}

pub(crate) const SLASH: &[Cmd] = &[
    Cmd { id: "bullet", aliases: "list item normal", icon: "list", action: || Action::Kind(BlockKind::Bullet) },
    Cmd { id: "text", aliases: "paragraph plain", icon: "pilcrow", action: || Action::Kind(BlockKind::Paragraph) },
    Cmd { id: "h1", aliases: "h1 title", icon: "heading-1", action: || Action::Kind(BlockKind::H1) },
    Cmd { id: "h2", aliases: "h2", icon: "heading-2", action: || Action::Kind(BlockKind::H2) },
    Cmd { id: "h3", aliases: "h3", icon: "heading-3", action: || Action::Kind(BlockKind::H3) },
    Cmd { id: "todo", aliases: "todo checkbox task", icon: "square-check", action: || Action::Kind(BlockKind::Todo) },
    Cmd { id: "numbered", aliases: "ordered list number", icon: "list-ordered", action: || Action::Kind(BlockKind::Numbered) },
    Cmd { id: "quote", aliases: "blockquote", icon: "quote", action: || Action::Kind(BlockKind::Quote) },
    Cmd { id: "code_block", aliases: "pre monospace", icon: "square-code", action: || Action::Kind(BlockKind::Code) },
    Cmd { id: "highlight", aliases: "mark", icon: "highlighter", action: || Action::Wrap("==", "==") },
    Cmd { id: "bold", aliases: "strong", icon: "bold", action: || Action::Wrap("**", "**") },
    Cmd { id: "italic", aliases: "emphasis", icon: "italic", action: || Action::Wrap("*", "*") },
    Cmd { id: "strikethrough", aliases: "strike", icon: "strikethrough", action: || Action::Wrap("~~", "~~") },
    Cmd { id: "inline_code", aliases: "code", icon: "code", action: || Action::Wrap("`", "`") },
    Cmd { id: "math", aliases: "latex formula equation katex", icon: "sigma", action: || Action::Wrap("$", "$") },
    Cmd { id: "display_math", aliases: "latex block equation", icon: "square-sigma", action: || Action::Wrap("$$", "$$") },
    Cmd { id: "red", aliases: "color", icon: "circle", action: || Action::Color("red") },
    Cmd { id: "orange", aliases: "color", icon: "circle", action: || Action::Color("orange") },
    Cmd { id: "yellow", aliases: "color", icon: "circle", action: || Action::Color("yellow") },
    Cmd { id: "green", aliases: "color", icon: "circle", action: || Action::Color("green") },
    Cmd { id: "blue", aliases: "color", icon: "circle", action: || Action::Color("blue") },
    Cmd { id: "purple", aliases: "color", icon: "circle", action: || Action::Color("purple") },
    Cmd { id: "gray", aliases: "color grey", icon: "circle", action: || Action::Color("gray") },
    Cmd { id: "today", aliases: "date now", icon: "calendar-days", action: || Action::Today },
    Cmd { id: "link", aliases: "internal reference", icon: "link", action: || Action::OpenLink },
    Cmd { id: "mirror", aliases: "clone live copy", icon: "copy", action: || Action::OpenMirror },
    Cmd { id: "move", aliases: "relocate", icon: "corner-down-right", action: || Action::OpenMove },
    Cmd { id: "whats_new", aliases: "changelog release notes update version", icon: "info", action: || Action::WhatsNew },
    Cmd { id: "image", aliases: "picture photo insert", icon: "image", action: || Action::InsertImage },
    Cmd { id: "export_package", aliases: "share send file", icon: "package", action: || Action::ExportPackage },
    Cmd { id: "complete", aliases: "done check", icon: "check", action: || Action::Complete },
    Cmd { id: "note", aliases: "description", icon: "notebook-pen", action: || Action::Note },
];

/// What opens the slash menu at the start of a word: `/`, and `、`, which
/// Chinese input methods type for the / key.
const SLASH_TRIGGERS: [char; 2] = ['/', '、'];

/// The slash trigger typed just before `caret`, if it starts a word: the
/// character and where it starts.
fn slash_trigger(text: &str, caret: usize) -> Option<(char, usize)> {
    let before = text.get(..caret)?;
    let c = before.chars().next_back().filter(|c| SLASH_TRIGGERS.contains(c))?;
    let start = caret - c.len_utf8();
    (start == 0 || before[..start].ends_with(char::is_whitespace)).then_some((c, start))
}

fn trigger_len(kind: InlineKind) -> usize {
    match kind {
        InlineKind::Slash(c) | InlineKind::Tag(c) => c.len_utf8(),
        InlineKind::Link => 2,
    }
}

impl Outline {
    fn inline_query(&self) -> Option<String> {
        let i = self.inline.as_ref()?;
        let e = self.edit.as_ref()?;
        let text = self.ws.tree.get(i.node)?.text.as_str();
        let from = i.start + trigger_len(i.kind);
        let caret = e.caret();
        (caret >= from && caret <= text.len()).then(|| text[from..caret].to_string())
    }

    pub fn inline_entries(&self) -> Vec<Entry> {
        let Some(i) = self.inline.as_ref() else { return Vec::new() };
        match i.kind {
            InlineKind::Slash(_) => {
                let q = self.inline_query().unwrap_or_default().to_lowercase();
                SLASH
                    .iter()
                    .filter(|c| q.is_empty() || c.label().to_lowercase().contains(&q) || c.id.contains(&q) || c.aliases.contains(&q))
                    .map(|c| Entry { label: c.label().into(), detail: String::new(), icon: c.icon, action: (c.action)() })
                    .collect()
            }
            InlineKind::Tag(_) | InlineKind::Link => {
                if self.inline_search_query == self.inline_query() {
                    self.inline_search_entries.clone()
                } else {
                    Vec::new()
                }
            }
        }
    }

    fn install_inline_entries(&mut self, entries: Vec<Entry>, cx: &mut Context<Self>) {
        self.inline_entries_len = entries.len();
        self.inline_search_entries = entries;
        self.inline_search_task = None;
        if let Some(i) = self.inline.as_mut() {
            i.selected = 0;
        }
        self.popup_scroll.scroll_to_item(0);
        if self.inline_entries_len == 0 && !matches!(self.inline.as_ref().map(|i| i.kind), Some(InlineKind::Link)) {
            self.inline = None;
        }
        cx.notify();
    }

    fn refresh_inline(&mut self, cx: &mut Context<Self>) {
        self.inline_search_task = None;
        self.inline_search_entries.clear();
        self.inline_search_query = None;
        self.inline_entries_len = 0;
        let Some(i) = self.inline.clone() else { return };
        if matches!(i.kind, InlineKind::Slash(_)) {
            self.inline_entries_len = self.inline_entries().len();
            if self.inline_entries_len == 0 {
                self.inline = None;
            }
            return;
        }
        let Some(query) = self.inline_query() else { return };
        self.inline_search_query = Some(query.clone());
        let wanted = query.clone();
        let valid = move |outline: &Self| {
            outline.editing_node() == Some(i.node)
                && outline.inline.as_ref().is_some_and(|live| live.node == i.node && live.kind == i.kind && live.start == i.start)
                && outline.inline_query().as_deref() == Some(wanted.as_str())
        };
        self.inline_search_task = Some(match i.kind {
            InlineKind::Link => {
                let rank = RankedQuery::new(&query, 8, Vec::new(), vec![i.node], !query.trim().is_empty());
                self.scan_nodes(
                    60,
                    valid,
                    move |state, tree, node, depth| rank.visit(state, tree, node, depth),
                    move |outline, state: RankedHits, cx| {
                        let exact = state.exact;
                        let mut entries: Vec<_> = state
                            .ids()
                            .into_iter()
                            .map(|id| Entry {
                                label: node_label(outline, id),
                                detail: String::new(),
                                icon: "link",
                                action: Action::Node(id),
                            })
                            .collect();
                        if !exact {
                            entries.extend(outline.new_page_entry(&query));
                        }
                        outline.install_inline_entries(entries, cx);
                    },
                    cx,
                )
            }
            InlineKind::Tag(sigil) => {
                let query = query.to_lowercase();
                self.scan_nodes(
                    60,
                    valid,
                    move |counts: &mut HashMap<String, usize>, _, node, _| {
                        if !node.text.contains(sigil) {
                            return;
                        }
                        for run in markup::parse(&node.text) {
                            let tag = &node.text[run.range];
                            if matches!(run.kind, markup::Kind::Tag | markup::Kind::Mention)
                                && tag.starts_with(sigil)
                                && tag.len() > query.len() + 1
                                && tag[1..].to_lowercase().starts_with(&query)
                            {
                                *counts.entry(tag.to_string()).or_default() += 1;
                            }
                        }
                    },
                    move |outline, counts, cx| {
                        let mut hits: Vec<_> = counts.into_iter().collect();
                        let order = |a: &(String, usize), b: &(String, usize)| b.1.cmp(&a.1).then(a.0.cmp(&b.0));
                        if hits.len() > 8 {
                            hits.select_nth_unstable_by(8, order);
                            hits.truncate(8);
                        }
                        hits.sort_unstable_by(order);
                        let entries = hits
                            .into_iter()
                            .map(|(tag, count)| Entry {
                                label: tag.clone(),
                                detail: count.to_string(),
                                icon: if sigil == '@' { "at-sign" } else { "hash" },
                                action: Action::InsertText(format!("{tag} ")),
                            })
                            .collect();
                        outline.install_inline_entries(entries, cx);
                    },
                    cx,
                )
            }
            InlineKind::Slash(_) => unreachable!(),
        });
    }

    /// After each edit of a bullet's text: open, update or close the popup.
    pub fn check_inline(&mut self, inserted: &str, cx: &mut Context<Self>) {
        let Some(Edit { target: Target::Text(node), .. }) = self.edit.as_ref() else {
            self.inline = None;
            self.inline_search_task = None;
            self.inline_search_entries.clear();
            self.inline_search_query = None;
            return;
        };
        let node = *node;
        let caret = self.edit.as_ref().unwrap().caret();
        let text = self.ws.tree.node(node).text.clone();
        if let Some(i) = &self.inline {
            let from = i.start + trigger_len(i.kind);
            let valid = i.node == node
                && caret >= from
                && caret <= text.len()
                && text.get(i.start..from).is_some_and(|t| match i.kind {
                    InlineKind::Slash(c) => t.starts_with(c),
                    InlineKind::Tag(c) => t.starts_with(c),
                    InlineKind::Link => t == "[[",
                })
                && match i.kind {
                    InlineKind::Link => !text[from..caret].contains(']'),
                    _ => !text[from..caret].contains(char::is_whitespace),
                };
            if valid {
                if let Some(i) = self.inline.as_mut() {
                    i.selected = 0;
                }
                self.popup_scroll.scroll_to_item(0);
                self.refresh_inline(cx);
                return;
            }
            self.inline = None;
            self.inline_search_task = None;
            self.inline_search_entries.clear();
            self.inline_search_query = None;
        }
        if inserted.chars().count() != 1 || caret == 0 || caret > text.len() {
            return;
        }
        let before = &text[..caret];
        let at_word_start = |pos: usize| pos == 0 || text[..pos].ends_with(char::is_whitespace);
        let kind = if before.ends_with("[[") {
            Some((InlineKind::Link, caret - 2))
        } else if let Some((c, start)) = slash_trigger(&text, caret) {
            Some((InlineKind::Slash(c), start))
        } else if before.ends_with('#') && at_word_start(caret - 1) {
            Some((InlineKind::Tag('#'), caret - 1))
        } else if before.ends_with('@') && at_word_start(caret - 1) {
            Some((InlineKind::Tag('@'), caret - 1))
        } else {
            None
        };
        if let Some((kind, start)) = kind {
            self.inline = Some(Inline { kind, node, start, selected: 0 });
            self.popup_scroll.scroll_to_item(0);
            self.refresh_inline(cx);
        }
    }

    pub fn inline_confirm(&mut self, ix: Option<usize>, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(i) = self.inline.clone() else { return false };
        let entries = self.inline_entries();
        let Some(entry) = entries.get(ix.unwrap_or(i.selected)).cloned() else {
            self.inline = None;
            self.inline_search_task = None;
            self.inline_search_entries.clear();
            self.inline_search_query = None;
            cx.notify();
            return false;
        };
        let caret = self.edit.as_ref().map(|e| e.caret()).unwrap_or(i.start);
        self.inline = None;
        self.inline_search_task = None;
        self.inline_search_entries.clear();
        self.inline_search_query = None;
        // Remove the trigger and query text.
        self.replace_edit_text(i.start..caret, "", false, cx);
        match (i.kind, entry.action) {
            (InlineKind::Link, Action::Node(target)) => self.insert_link_to(i.node, i.start, target, cx),
            (InlineKind::Link, Action::NewPage(name)) => self.link_to_new_page(i.node, i.start, &name, cx),
            (_, action) => self.run_action(action, window, cx),
        }
        true
    }

    /// Run a command on the bullet being edited (slash menu, palette).
    pub fn run_action(&mut self, action: Action, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Target::Text(id)) = self.edit.as_ref().map(|e| e.target) else { return };
        let caret = self.edit.as_ref().map(|e| e.caret()).unwrap_or(0);
        match action {
            Action::Kind(kind) => {
                let before = Some(flowie_core::Caret { node: id, offset: caret });
                let src = self.ws.tree.source(id);
                let _ = src;
                self.ws.tree.set_kind(id, kind);
                self.commit_structure(before, cx);
            }
            Action::Wrap(open, close) => {
                let sel = self.edit.as_ref().unwrap().sel.clone();
                let inner = self.edit_text()[sel.clone()].to_string();
                self.replace_edit_text(sel.clone(), &format!("{open}{inner}{close}"), false, cx);
                if let Some(e) = self.edit.as_mut() {
                    let s = sel.start + open.len();
                    e.sel = s..s + inner.len();
                }
            }
            Action::Color(name) => {
                let sel = self.edit.as_ref().unwrap().sel.clone();
                let inner = self.edit_text()[sel.clone()].to_string();
                let open = format!("{{{name}}}");
                self.replace_edit_text(sel.clone(), &format!("{open}{inner}{{/}}"), false, cx);
                if let Some(e) = self.edit.as_mut() {
                    let s = sel.start + open.len();
                    e.sel = s..s + inner.len();
                }
            }
            Action::InsertText(t) => {
                let sel = self.edit.as_ref().unwrap().sel.clone();
                self.replace_edit_text(sel, &t, false, cx);
            }
            Action::Today => {
                let sel = self.edit.as_ref().unwrap().sel.clone();
                self.replace_edit_text(sel, &format!("{} ", today()), false, cx);
            }
            Action::Complete => self.toggle_complete(&crate::outline::ToggleComplete, window, cx),
            Action::Note => self.toggle_note(&crate::outline::ToggleNote, window, cx),
            Action::OpenLink => self.open_palette(Mode::LinkTo { node: id, at: caret }, cx),
            Action::OpenMirror => self.open_palette(Mode::Mirror { after: id }, cx),
            Action::OpenMove => self.open_palette(Mode::MoveTo(vec![id]), cx),
            Action::ExportPackage => self.open_package_export(vec![id], cx),
            Action::InsertImage => self.pick_images(None, cx),
            Action::WhatsNew => self.open_whats_new(self.config.seen_version.clone(), cx),
            Action::Node(n) => self.zoom_to(n, cx),
            Action::Search(q) => self.search_for(&q, cx),
            Action::NewPage(_) => {}
        }
        cx.notify();
    }

    pub fn insert_link_to(&mut self, node: NodeId, at: usize, target: NodeId, cx: &mut Context<Self>) {
        if !self.ws.tree.contains(node) {
            return;
        }
        let label: String = node_label(self, target).replace(['[', ']'], "").chars().take(48).collect();
        let link = format!("[{label}](flowie:{target})");
        let len = self.ws.tree.node(node).text.len();
        let at = at.min(len);
        self.start_edit(Target::Text(node), at, cx);
        self.replace_edit_text(at..at, &link, false, cx);
    }

    pub fn render_inline(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let i = self.inline.clone()?;
        let e = self.edit.as_ref()?;
        let layout = e.layout.as_ref()?;
        let pos = layout.position_for_index(self.edit_map().to_display(i.start.min(self.edit_text().len())))?;
        let lh = layout.line_height();
        let entries = self.inline_entries();
        if entries.is_empty() {
            return None;
        }
        let theme = self.theme;
        // `place` adds 2px down and right.
        let at = point(pos.x - px(8.), pos.y + lh + px(2.));
        let items = entries.into_iter().enumerate().map(|(ix, en)| {
            let on = ix == i.selected;
            crate::ui::list::row(theme, ("inline", ix), on)
                .child(match &en.action {
                    // Color commands show a dot in that color, in the icon slot.
                    Action::Color(name) => {
                        let c = flowie_core::markup::COLORS.iter().position(|c| c == name).map(|i| theme.colors[i]).unwrap_or(theme.muted);
                        div()
                            .flex_none()
                            .size(px(crate::ui::icons::MD + 4.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(crate::ui::menu::dot(c).when(on, |d| d.border_1().border_color(theme.on_accent)))
                    }
                    _ => crate::ui::icons::slot(en.icon, crate::ui::icons::MD, crate::ui::list::icon_color(theme, on)),
                })
                .child(div().flex_1().whitespace_nowrap().overflow_hidden().child(en.label))
                .child(div().text_size(px(11.)).text_color(crate::ui::list::detail_color(theme, on)).child(en.detail))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        this.inline_confirm(Some(ix), window, cx);
                    }),
                )
        });
        Some(crate::ui::menu::place(
            at,
            crate::ui::surface::popover(theme, "inline-popup").w(px(250.)).p(px(6.)).child(crate::ui::scrollbar::area(
                "inline-bar",
                &self.popup_scroll,
                theme,
                div().id("inline-list").max_h(px(300.)).overflow_y_scroll().track_scroll(&self.popup_scroll).children(items),
            )),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::slash_trigger;

    #[test]
    fn slash_and_ideographic_comma_open_the_menu_at_a_word_start() {
        assert_eq!(slash_trigger("/", 1), Some(('/', 0)));
        assert_eq!(slash_trigger("、", 3), Some(('、', 0)));
        assert_eq!(slash_trigger("买 、", 7), Some(('、', 4)));
        // Inside a sentence, 、 is just punctuation.
        assert_eq!(slash_trigger("苹果、", 9), None);
        assert_eq!(slash_trigger("a/", 2), None);
        assert_eq!(slash_trigger("x", 1), None);
    }
}
