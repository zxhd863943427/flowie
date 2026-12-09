//! Isomorphic `SettingsPage` hosted inside `PageHost`, using real `Entity<TextField>`
//! inputs, `ConfigStore`, `PlatformCapabilities`, and `DocumentSession`.

mod about;
mod agent;
mod appearance;
mod editor;
mod general;
mod shortcuts;
mod sync;

use std::collections::HashMap;

use gpui::{
    div, prelude::*, px, AnyElement, App, Context, Entity, EventEmitter, FocusHandle, KeyDownEvent, Render, ScrollHandle, SharedString,
    Window,
};

use crate::command_schema::{CommandArgs, CommandId};
use crate::commands::{icons, keymap, CommandState, SettingsTabId};
use crate::components::{Badge, Choice, EscapePolicy, NavItem, NavSection, ScrollArea, Select, TextField, TextFieldEvent};
use crate::config::{ConfigEvent, ConfigStore};
use crate::i18n::{self, t};
use crate::pages::{
    header_side_pad, render_auxiliary_header, scroll_handle_edge, scroll_handle_page, Page, PageEvent, PageKeyContext, PageRoute,
    PageViewState,
};
use crate::platform;
use crate::services::file_service::FileService;
use crate::services::session::{DocumentSession, SessionEvent};
use crate::services::updater::{UpdateEvent, UpdateService};
use crate::text::selectable::SelectableText;
use crate::ui::styled::v_flex;
use crate::ui::theme::ActiveTheme;

use shortcuts::RecordTarget;

pub struct SettingsPage {
    session: Entity<DocumentSession>,
    config: Entity<ConfigStore>,
    file_service: Entity<FileService>,
    pub tab: SettingsTabId,
    scroll: ScrollHandle,
    focus: FocusHandle,
    tray_available: bool,
    recording: Option<RecordTarget>,
    global_hotkey_reject: bool,
    author_name_field: Entity<TextField>,
    sync_server_field: Entity<TextField>,
    sync_token_field: Entity<TextField>,
    shortcut_search_field: Entity<TextField>,
    /// Filters the sidebar to the tabs whose text matches.
    search_field: Entity<TextField>,
    /// The dropdown (`Select`) that is open, by id.
    pub(crate) open_select: Option<&'static str>,
    font_search_field: Entity<TextField>,
    /// Installed font families, read when a picker first opens.
    font_names: Option<std::rc::Rc<Vec<gpui::SharedString>>>,
    labels: HashMap<&'static str, Entity<SelectableText>>,
    updater: Option<Entity<UpdateService>>,
    updater_sub: Option<gpui::Subscription>,
    _subscriptions: Vec<gpui::Subscription>,
}

impl SettingsPage {
    pub fn new(
        tab: SettingsTabId,
        session: Entity<DocumentSession>,
        config: Entity<ConfigStore>,
        file_service: Entity<FileService>,
        tray_available: bool,
        cx: &mut Context<Self>,
    ) -> Self {
        let initial = config.read(cx).config().clone();
        let os_user_name = platform::host(cx).full_user_name();

        let focus = cx.focus_handle();

        let author_name_field = {
            let page_focus = focus.clone();
            cx.new(move |cx| {
                TextField::new(cx)
                    .with_text(initial.author.name.clone())
                    .with_placeholder_fn(move || {
                        if os_user_name.is_empty() {
                            t!("settings.general.author_name.label").into()
                        } else {
                            os_user_name.clone().into()
                        }
                    })
                    .on_escape(move |w, cx| w.focus(&page_focus, cx))
            })
        };
        let sync_server_field = {
            let page_focus = focus.clone();
            cx.new(move |cx| {
                TextField::new(cx)
                    .with_text(initial.sync.server.clone())
                    .with_placeholder("https://sync.example.com")
                    .on_escape(move |w, cx| w.focus(&page_focus, cx))
            })
        };
        let sync_token_field = {
            let page_focus = focus.clone();
            cx.new(move |cx| {
                TextField::new(cx)
                    .with_text(initial.sync.token.clone())
                    .with_placeholder_fn(|| t!("settings.sync.token.placeholder").into())
                    .with_secret(true)
                    .with_wrap(true)
                    .on_escape(move |w, cx| w.focus(&page_focus, cx))
            })
        };
        let shortcut_search_field = cx.new(|cx| {
            TextField::new(cx)
                .with_placeholder_fn(|| t!("settings.shortcuts.search").into())
                .with_leading_icon("search")
                .with_clear_button(true)
                .with_width(210.0)
                .with_escape_policy(EscapePolicy::ClearThenPropagate)
        });

        let search_field = cx.new(|cx| {
            TextField::new(cx)
                .with_placeholder_fn(|| t!("settings.search.placeholder").into())
                .with_leading_icon("search")
                .with_clear_button(true)
                .with_escape_policy(EscapePolicy::ClearThenPropagate)
        });
        let sub_settings_search = cx.subscribe(&search_field, |this, _, event: &TextFieldEvent, cx| match event {
            TextFieldEvent::Changed(_) | TextFieldEvent::Submitted(_) => {
                // Keep the open tab among the matches, so typing shows a matching page.
                let caps = platform::host(cx).capabilities().clone();
                let query = this.search_field.read(cx).text().to_string();
                let matches: Vec<SettingsTabId> = nav_sections(&caps)
                    .into_iter()
                    .flat_map(|(_, tabs)| tabs)
                    .filter(|t| t.matches(&query, this, cx))
                    .map(|t| t.id)
                    .collect();
                if !matches.contains(&this.tab) {
                    if let Some(first) = matches.first() {
                        this.set_tab(*first, cx);
                    }
                }
                cx.notify();
            }
            TextFieldEvent::Escape | TextFieldEvent::Blurred => {}
        });

        let font_search_field = {
            let page_focus = focus.clone();
            cx.new(move |cx| {
                TextField::new(cx)
                    .with_placeholder_fn(|| t!("settings.appearance.font.search").into())
                    .with_leading_icon("search")
                    .with_clear_button(true)
                    .on_escape(move |w, cx| w.focus(&page_focus, cx))
            })
        };
        let sub_font_search = cx.subscribe(&font_search_field, |this, _, event: &TextFieldEvent, cx| match event {
            TextFieldEvent::Changed(_) => cx.notify(),
            TextFieldEvent::Escape => {
                this.open_select = None;
                this.font_search_field.update(cx, |f, cx| f.set_text("", false, cx));
                cx.notify();
            }
            TextFieldEvent::Submitted(_) | TextFieldEvent::Blurred => {}
        });

        let sub_author = cx.subscribe(&author_name_field, |this, _, event: &TextFieldEvent, cx| {
            if let TextFieldEvent::Changed(next) = event {
                this.config.update(cx, |store, cx| {
                    store.update_mut(cx, |cfg| cfg.author.name = next.clone());
                });
            }
        });
        let sub_server = cx.subscribe(&sync_server_field, |this, _, event: &TextFieldEvent, cx| match event {
            TextFieldEvent::Changed(next) => {
                this.config.update(cx, |store, cx| {
                    store.update_mut(cx, |cfg| cfg.sync.server = next.clone());
                });
            }
            TextFieldEvent::Blurred | TextFieldEvent::Submitted(_) => {
                this.apply_sync_config(cx);
            }
            TextFieldEvent::Escape => {}
        });
        let sub_token = cx.subscribe(&sync_token_field, |this, _, event: &TextFieldEvent, cx| match event {
            TextFieldEvent::Changed(next) => {
                this.config.update(cx, |store, cx| {
                    store.update_mut(cx, |cfg| cfg.sync.token = next.clone());
                });
            }
            TextFieldEvent::Blurred | TextFieldEvent::Submitted(_) => {
                this.apply_sync_config(cx);
            }
            TextFieldEvent::Escape => {}
        });
        let sub_search = cx.subscribe(&shortcut_search_field, |_, _, event: &TextFieldEvent, cx| {
            if matches!(event, TextFieldEvent::Changed(_)) {
                cx.notify();
            }
        });
        let sub_config = cx.subscribe(&config, |this, _, event: &ConfigEvent, cx| match event {
            ConfigEvent::ReloadedFromDisk => {
                let cfg = this.config.read(cx).config().clone();
                this.sync_fields_from_config(&cfg, cx);
                cx.notify();
            }
            ConfigEvent::Changed { .. } => {
                cx.notify();
            }
        });
        let sub_session = cx.subscribe(&session, |_, _, event: &SessionEvent, cx| match event {
            SessionEvent::SyncStatusChanged
            | SessionEvent::TreeChanged { .. }
            | SessionEvent::HistoryApplied { .. }
            | SessionEvent::WorkspaceReset => cx.notify(),
            _ => {}
        });

        tab.remember();
        Self {
            session,
            config,
            file_service,
            tab,
            scroll: ScrollHandle::new(),
            focus,
            tray_available,
            recording: None,
            global_hotkey_reject: false,
            author_name_field,
            sync_server_field,
            sync_token_field,
            shortcut_search_field,
            search_field,
            open_select: None,
            font_search_field,
            font_names: None,
            labels: HashMap::new(),
            updater: None,
            updater_sub: None,
            _subscriptions: vec![
                sub_author,
                sub_server,
                sub_token,
                sub_search,
                sub_settings_search,
                sub_font_search,
                sub_config,
                sub_session,
            ],
        }
    }

    pub fn set_updater(&mut self, updater: Entity<UpdateService>, cx: &mut Context<Self>) {
        let sub = cx.subscribe(&updater, |_, _, ev: &UpdateEvent, cx| {
            if matches!(ev, UpdateEvent::StateChanged) {
                cx.notify();
            }
        });
        self.updater = Some(updater);
        self.updater_sub = Some(sub);
        cx.notify();
    }

    pub fn set_tab(&mut self, tab: SettingsTabId, cx: &mut Context<Self>) {
        if self.tab != tab {
            self.tab = tab;
            tab.remember();
            self.recording = None;
            self.open_select = None;
            self.scroll = ScrollHandle::new();
            cx.notify();
        }
    }

    pub fn set_tray_available(&mut self, available: bool, cx: &mut Context<Self>) {
        if self.tray_available != available {
            self.tray_available = available;
            cx.notify();
        }
    }

    fn sync_fields_from_config(&mut self, cfg: &crate::config::AppConfig, cx: &mut Context<Self>) {
        self.author_name_field.update(cx, |f, cx| {
            if f.text() != cfg.author.name {
                f.set_text(cfg.author.name.clone(), false, cx);
            }
        });
        self.sync_server_field.update(cx, |f, cx| {
            if f.text() != cfg.sync.server {
                f.set_text(cfg.sync.server.clone(), false, cx);
            }
        });
        self.sync_token_field.update(cx, |f, cx| {
            if f.text() != cfg.sync.token {
                f.set_text(cfg.sync.token.clone(), false, cx);
            }
        });
    }

    fn apply_sync_config(&mut self, cx: &mut Context<Self>) {
        let sync = self.config.read(cx).config().sync.clone();
        self.session.update(cx, |s, cx| s.apply_sync_config(&sync, false, cx));
    }

    fn rebind(&mut self, cx: &mut Context<Self>) {
        let cfg = self.config.read(cx).config().clone();
        let host_platform = platform::host(cx);
        keymap::KeymapEngine::install(&cfg, host_platform.as_ref(), cx);
    }

    fn label(&mut self, key: &'static str, text: String, cx: &mut Context<Self>) -> Entity<SelectableText> {
        let color = cx.theme().colors.selection;
        let e = self.labels.entry(key).or_insert_with(|| cx.new(|cx| SelectableText::new(text.clone(), cx))).clone();
        e.update(cx, |l, _| {
            l.set_text(text);
            l.selection_color = color;
        });
        e
    }

    fn handle_key_down(&mut self, ev: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        let Some(recording) = self.recording else {
            return;
        };
        let ks = &ev.keystroke;
        let m = &ks.modifiers;
        let plain = !(m.platform || m.control || m.alt || m.shift);
        if plain && ks.key == "escape" {
            self.recording = None;
        } else if plain && ks.key == "backspace" {
            self.recording = None;
            self.finish_recording(recording, None, cx);
        } else if !["shift", "control", "alt", "platform", "function", "fn"].contains(&ks.key.as_str()) {
            self.recording = None;
            let mut stroke = String::new();
            if m.platform {
                stroke.push_str("cmd-");
            }
            if m.control {
                stroke.push_str("ctrl-");
            }
            if m.alt {
                stroke.push_str("alt-");
            }
            if m.shift {
                stroke.push_str("shift-");
            }
            if m.function {
                stroke.push_str("fn-");
            }
            stroke.push_str(&ks.key);
            self.finish_recording(recording, Some(stroke), cx);
        }
        cx.stop_propagation();
        cx.notify();
    }

    pub fn try_capture_mouse(&mut self, direction: gpui::NavigationDirection, cx: &mut Context<Self>) -> bool {
        if self.recording == Some(RecordTarget::GlobalQuickCapture) {
            return false;
        }
        let Some(recording) = self.recording.take() else {
            return false;
        };
        let key = match direction {
            gpui::NavigationDirection::Back => "mouse-back",
            gpui::NavigationDirection::Forward => "mouse-forward",
        };
        self.finish_recording(recording, Some(key.into()), cx);
        cx.notify();
        true
    }
}

impl EventEmitter<PageEvent> for SettingsPage {}

impl Page for SettingsPage {
    fn route(&self) -> PageRoute {
        PageRoute::Settings(self.tab)
    }

    fn title(&self, _session: &DocumentSession) -> String {
        t!("settings.heading").to_string()
    }

    fn key_contexts(&self, _cx: &App) -> PageKeyContext {
        if self.recording.is_some() {
            PageKeyContext::new(["Settings", "ShortcutRecorder"])
        } else {
            PageKeyContext::new(["Settings"]).with_var("Page", "Settings")
        }
    }

    fn render_header(&mut self, _can_back: bool, _can_forward: bool, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let k = cx.theme().ui_scale;
        let max_width = Some((1040. * k).round());
        let side_pad = header_side_pad(max_width, window);
        render_auxiliary_header(t!("settings.heading"), side_pad, side_pad, max_width, cx)
    }

    fn capture_view_state(&self, _cx: &App) -> PageViewState {
        PageViewState { scroll_y: -f32::from(self.scroll.offset().y), settings_tab: Some(self.tab), ..Default::default() }
    }

    fn restore_view_state(&mut self, state: &PageViewState, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(tab) = state.settings_tab {
            self.tab = tab;
            tab.remember();
        }
        self.recording = None;
        self.scroll.set_offset(gpui::point(px(0.), px(-state.scroll_y)));
        self.focus_in(window, cx);
    }

    fn focus_in(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus, cx);
    }

    fn on_deactivate(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.recording = None;
        self.apply_sync_config(cx);
    }

    fn command_state(&self, id: &CommandId, _args: &CommandArgs, _cx: &App) -> CommandState {
        match id.as_str() {
            "search.find" | "search.escape" | "nav.page_up" | "nav.page_down" | "nav.scroll_top" | "nav.scroll_bottom" => {
                CommandState::default()
            }
            _ => CommandState { enabled: false, checked: false, label_override: None },
        }
    }

    fn handle_command(&mut self, id: &CommandId, _args: &CommandArgs, window: &mut Window, cx: &mut Context<Self>) -> Result<bool, String> {
        match id.as_str() {
            "search.find" => {
                let target = if self.tab == SettingsTabId::Shortcuts { &self.shortcut_search_field } else { &self.search_field };
                target.update(cx, |f, cx| {
                    f.focus(window, cx);
                    f.select_all_text(cx);
                });
                cx.notify();
                Ok(true)
            }
            "search.escape" => {
                if self.recording.take().is_some() {
                    cx.notify();
                    return Ok(true);
                }
                if self.open_select.take().is_some() {
                    self.font_search_field.update(cx, |f, cx| f.set_text("", false, cx));
                    window.focus(&self.focus, cx);
                    cx.notify();
                    return Ok(true);
                }
                let active_search = if self.tab == SettingsTabId::Shortcuts { &self.shortcut_search_field } else { &self.search_field };
                if !active_search.read(cx).text().is_empty() {
                    active_search.update(cx, |f, cx| f.set_text("", false, cx));
                    cx.notify();
                    return Ok(true);
                }
                if self.search_field.read(cx).is_focused(window) || self.shortcut_search_field.read(cx).is_focused(window) {
                    window.focus(&self.focus, cx);
                    cx.notify();
                    return Ok(true);
                }
                cx.emit(PageEvent::GoBack);
                Ok(true)
            }
            "nav.page_up" => {
                scroll_handle_page(&self.scroll, -1);
                Ok(true)
            }
            "nav.page_down" => {
                scroll_handle_page(&self.scroll, 1);
                Ok(true)
            }
            "nav.scroll_top" => {
                scroll_handle_edge(&self.scroll, false);
                Ok(true)
            }
            "nav.scroll_bottom" => {
                scroll_handle_edge(&self.scroll, true);
                Ok(true)
            }
            _ => Ok(false),
        }
    }
}

/// One sidebar entry: its tab, icon, label and the message keys its search covers.
#[derive(Clone, Copy)]
struct NavTab {
    id: SettingsTabId,
    icon: &'static str,
    label: &'static str,
    /// Every message under this prefix (labels, hints, choices) is searchable.
    prefix: &'static str,
}

impl NavTab {
    const fn new(id: SettingsTabId, icon: &'static str, label: &'static str, prefix: &'static str) -> Self {
        Self { id, icon, label, prefix }
    }

    /// Whether every word of `query` appears in the tab's name or its text.
    fn matches(&self, query: &str, page: &SettingsPage, cx: &App) -> bool {
        let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
        if words.is_empty() {
            return true;
        }
        let mut haystack = self.label.to_string();
        for text in i18n::texts_with_prefix(self.prefix) {
            haystack.push(' ');
            haystack.push_str(text);
        }
        let haystack = haystack.to_lowercase();
        if words.iter().all(|w| haystack.contains(w.as_str())) {
            return true;
        }
        // The shortcut list is searched by command name and key, like its own filter.
        self.id == SettingsTabId::Shortcuts && {
            let cfg = page.config.read(cx).config();
            shortcuts::matches_global_query(query, cfg) || keymap::rows().iter().any(|row| shortcuts::matches_query(row, query, cfg))
        }
    }
}

/// The sidebar's categories, each with its tabs in order.
fn nav_sections(caps: &platform::PlatformCapabilities) -> Vec<(&'static str, Vec<NavTab>)> {
    let tab = |id: SettingsTabId, label: &'static str, prefix: &'static str| NavTab::new(id, icons::settings_tab_svg(id), label, prefix);
    let options = vec![
        // `SettingsTabId::FIRST` names this first entry.
        tab(SettingsTabId::About, t!("settings.tab.about"), "settings.about."),
        tab(SettingsTabId::General, t!("settings.tab.general"), "settings.general."),
        tab(SettingsTabId::Appearance, t!("settings.tab.appearance"), "settings.appearance."),
        tab(SettingsTabId::Editor, t!("settings.tab.editor"), "settings.editor."),
        tab(SettingsTabId::Shortcuts, t!("settings.tab.shortcuts"), "settings.shortcuts."),
    ];
    let mut integrations = Vec::new();
    if caps.supports_local_mcp {
        integrations.push(tab(SettingsTabId::Agent, t!("settings.tab.agent"), "settings.agent."));
    }
    integrations.push(tab(SettingsTabId::Sync, t!("settings.tab.sync"), "settings.sync."));
    vec![(t!("settings.nav.options"), options), (t!("settings.nav.integrations"), integrations)]
}

impl SettingsPage {
    /// A dropdown wired to this page: it opens and closes through `open_select`,
    /// and a pick runs `apply` and closes it.
    fn select(
        &self,
        id: &'static str,
        selected: impl Into<SharedString>,
        choices: impl IntoIterator<Item = Choice>,
        cx: &mut Context<Self>,
        apply: impl Fn(&mut Self, &str, &mut Context<Self>) + 'static,
    ) -> Select {
        let page = cx.entity().downgrade();
        let (toggle_page, dismiss_page) = (page.clone(), page.clone());
        Select::new(id, selected)
            .choices(choices)
            .open(self.open_select == Some(id))
            .on_toggle(move |window, cx| {
                toggle_page.update(cx, |this, cx| this.toggle_select(id, window, cx)).ok();
            })
            .on_dismiss(move |_, cx| {
                dismiss_page
                    .update(cx, |this, cx| {
                        this.open_select = None;
                        cx.notify();
                    })
                    .ok();
            })
            .on_select(move |value, _, cx| {
                page.update(cx, |this, cx| {
                    this.open_select = None;
                    apply(this, value, cx);
                    cx.notify();
                })
                .ok();
            })
    }

    fn toggle_select(&mut self, id: &'static str, window: &mut Window, cx: &mut Context<Self>) {
        if self.open_select == Some(id) {
            self.open_select = None;
        } else {
            self.open_select = Some(id);
            if id.starts_with("font-") {
                // Font lists are long: start each one with an empty, focused search.
                self.font_search_field.update(cx, |f, cx| f.set_text("", false, cx));
                let handle = self.font_search_field.read(cx).focus_handle().clone();
                window.focus(&handle, cx);
            }
        }
        cx.notify();
    }

    /// A tab's scrolling body: the page's padding and width around a column of groups.
    fn tab_body(&self, id: &'static str, cx: &App, groups: impl IntoIterator<Item = AnyElement>) -> AnyElement {
        let theme = cx.theme();
        let k = theme.ui_scale;
        div()
            .id(id)
            .size_full()
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .px(px(32. * k))
            .pt(px(20. * k))
            .text_size(theme.font_size.body)
            .child(v_flex().w_full().max_w(px(760. * k)).pb(px(40. * k)).gap(px(28. * k)).children(groups))
            .into_any_element()
    }
}

impl Render for SettingsPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let k = theme.ui_scale;
        let caps = platform::host(cx).capabilities().clone();
        let tab = self.tab;
        let query = self.search_field.read(cx).text().to_string();

        let mut nav: Vec<AnyElement> = Vec::new();
        for (section, tabs) in nav_sections(&caps) {
            let tabs: Vec<NavTab> = tabs.into_iter().filter(|t| t.matches(&query, self, cx)).collect();
            if tabs.is_empty() {
                continue;
            }
            nav.push(NavSection::new(section).into_any_element());
            for t in tabs {
                let t_id = t.id;
                nav.push(
                    NavItem::new(SharedString::from(format!("settings-tab-{}", t.prefix)), t.icon, t.label)
                        .selected(t_id == tab)
                        .when(t_id == SettingsTabId::Sync, |d| d.trailing(Badge::new(t!("settings.sync.beta"))))
                        .on_click(cx.listener(move |this, _, _, cx| this.set_tab(t_id, cx)))
                        .into_any_element(),
                );
            }
        }
        if nav.is_empty() {
            nav.push(
                div()
                    .px(px(8. * k))
                    .py(px(12. * k))
                    .text_size(theme.font_size.caption)
                    .text_color(theme.colors.muted)
                    .child(t!("settings.search.no_match"))
                    .into_any_element(),
            );
        }

        let max_width = Some((1040. * k).round());
        let side_pad = header_side_pad(max_width, window);
        let sidebar = v_flex()
            .w(px(side_pad + 220. * k))
            .flex_none()
            .h_full()
            .pl(px(side_pad))
            .border_r_1()
            .border_color(theme.colors.divider)
            .child(div().pr(px(12. * k)).pt(px(16. * k)).pb(px(4. * k)).child(self.search_field.clone()))
            .child(
                div()
                    .id("settings-nav")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .pr(px(12. * k))
                    .pb(px(12. * k))
                    .child(v_flex().gap(px(2. * k)).children(nav)),
            );

        let scroll = self.scroll.clone();
        let content = match tab {
            SettingsTabId::General => self.render_general(window, cx),
            SettingsTabId::Editor => self.render_editor(cx),
            SettingsTabId::Shortcuts => self.render_shortcuts(window, cx),
            SettingsTabId::Appearance => self.render_appearance(window, cx),
            SettingsTabId::Agent => self.render_agent(cx),
            SettingsTabId::Sync => self.render_sync(window, cx),
            SettingsTabId::About => self.render_about(cx),
        };
        let content = if tab == SettingsTabId::Shortcuts {
            content
        } else {
            ScrollArea::new("settings-bar", &scroll, content).size_full().into_any_element()
        };

        div()
            .id("settings-page")
            .track_focus(&self.focus)
            .size_full()
            .flex()
            .justify_center()
            .bg(theme.colors.bg)
            .on_key_down(cx.listener(Self::handle_key_down))
            .child(
                div()
                    .w_full()
                    .when_some(max_width, |d, max| d.max_w(px(max)))
                    .h_full()
                    .flex()
                    .child(sidebar)
                    .child(v_flex().flex_1().min_w_0().h_full().child(content)),
            )
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use flowie_core::Tree;
    use flowie_doc::Workspace;
    use gpui::TestAppContext;

    use super::*;
    use crate::config::{AppConfig, ConfigStore};

    #[gpui::test]
    fn settings_escape_respects_priority_and_recording_excludes_page_context(cx: &mut TestAppContext) {
        cx.update(|cx| {
            platform::install_platform(platform::create_host(), cx);
        });
        let session = cx.new(|_| DocumentSession::new(Workspace::new(Tree::new()), None, &[], None));
        let config = cx.new(|_| ConfigStore::new(AppConfig::default()));
        let (_tx, rx) = futures::channel::mpsc::unbounded();
        let cfg_for_fs = config.clone();
        let file_service =
            cx.new(|cx| FileService::new(std::path::PathBuf::from("/tmp/flowie-test-settings-esc.json"), None, cfg_for_fs, rx, cx));
        let (page, vcx) = cx.add_window_view(|_, cx| SettingsPage::new(SettingsTabId::General, session, config, file_service, false, cx));

        let went_back = Rc::new(RefCell::new(0usize));
        let wb = went_back.clone();
        let _sub = vcx.update(|_, cx| {
            cx.subscribe(&page, move |_, ev: &PageEvent, _| {
                if matches!(ev, PageEvent::GoBack) {
                    *wb.borrow_mut() += 1;
                }
            })
        });

        let esc = CommandId::new("search.escape");
        let empty = CommandArgs::default();

        // 1. Recording excludes `Page` var and is cleared first on Escape.
        page.update_in(vcx, |p, window, cx| {
            p.recording = Some(RecordTarget::GlobalQuickCapture);
            p.open_select = Some("font-ui");
            p.font_search_field.update(cx, |f, cx| f.set_text("inter", false, cx));
            p.search_field.update(cx, |f, cx| f.set_text("sync", false, cx));
            let rec_ctx = p.key_contexts(cx);
            assert!(rec_ctx.names.contains(&"ShortcutRecorder"));
            assert!(!rec_ctx.vars.iter().any(|(k, _)| *k == "Page"));
            assert!(p.handle_command(&esc, &empty, window, cx).unwrap());
            assert!(p.recording.is_none());
            assert_eq!(p.open_select, Some("font-ui"));
        });
        assert_eq!(*went_back.borrow(), 0);

        // 2. Open select is dismissed next, resetting font search.
        page.update_in(vcx, |p, window, cx| {
            assert!(p.handle_command(&esc, &empty, window, cx).unwrap());
            assert!(p.open_select.is_none());
            assert_eq!(p.font_search_field.read(cx).text(), "");
            assert_eq!(p.search_field.read(cx).text(), "sync");
        });
        assert_eq!(*went_back.borrow(), 0);

        // 3. Non-empty active search is cleared next.
        page.update_in(vcx, |p, window, cx| {
            assert!(p.handle_command(&esc, &empty, window, cx).unwrap());
            assert_eq!(p.search_field.read(cx).text(), "");
        });
        assert_eq!(*went_back.borrow(), 0);

        // 4. Focused empty search blurs back to Settings without exiting.
        page.update_in(vcx, |p, window, cx| {
            p.search_field.update(cx, |f, cx| f.focus(window, cx));
            assert!(p.search_field.read(cx).is_focused(window));
            assert!(p.handle_command(&esc, &empty, window, cx).unwrap());
            assert!(!p.search_field.read(cx).is_focused(window));
        });
        assert_eq!(*went_back.borrow(), 0);

        // 5. Idle Escape emits GoBack.
        page.update_in(vcx, |p, window, cx| {
            assert!(p.handle_command(&esc, &empty, window, cx).unwrap());
        });
        assert_eq!(*went_back.borrow(), 1);
    }
}
