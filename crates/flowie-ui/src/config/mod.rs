//! Typed, reactive application configuration (`AppConfig` + `ConfigStore`), decoupled
//! from UI widgets and direct filesystem IO.

use std::collections::{HashMap, HashSet};

pub use flowie_doc::keys::ParagraphEnter;
use gpui::{App, Context, Entity, EventEmitter, Global};
use serde::{Deserialize, Serialize};

use crate::command_schema::{BindingTarget, KeybindingRule, TriggerChord};
use crate::i18n::{self, t};
use crate::platform::{Os, PlatformHost};
use crate::ui::theme::ThemeOptions;

/// Base line height for normal outline rows (reused by `LineSpacing`).
pub const BASE_LINE_H: f32 = 24.0;
/// Default outline sidebar width in logical pixels (at 1.0 UI scale).
pub const DEFAULT_SIDEBAR_WIDTH: u16 = 240;
/// Minimum outline sidebar width in logical pixels (at 1.0 UI scale).
pub const MIN_SIDEBAR_WIDTH: f32 = 180.0;
/// Maximum outline sidebar width in logical pixels (at 1.0 UI scale).
pub const MAX_SIDEBAR_WIDTH: f32 = 380.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThemeMode {
    #[default]
    System,
    Light,
    Dark,
}

impl ThemeMode {
    /// `Some(dark)` when the setting overrides the window's appearance, `None` to follow it.
    pub fn forced_dark(self) -> Option<bool> {
        match self {
            Self::System => None,
            Self::Light => Some(false),
            Self::Dark => Some(true),
        }
    }
}

/// Font families (empty = the theme's or the platform's) and base sizes (0 = default).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FontConfig {
    pub ui: String,
    pub content: String,
    pub mono: String,
    pub ui_size: u8,
    pub content_size: u8,
}

/// Which of the three font slots a setting refers to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FontRole {
    /// Menus, sidebars, settings and other chrome.
    Ui,
    /// Outline text and notes.
    Content,
    /// Code blocks and inline code.
    Mono,
}

impl FontRole {
    pub const ALL: [FontRole; 3] = [FontRole::Ui, FontRole::Content, FontRole::Mono];

    pub fn key(self) -> &'static str {
        match self {
            FontRole::Ui => "ui",
            FontRole::Content => "content",
            FontRole::Mono => "mono",
        }
    }
}

impl FontConfig {
    pub fn family(&self, role: FontRole) -> &str {
        match role {
            FontRole::Ui => &self.ui,
            FontRole::Content => &self.content,
            FontRole::Mono => &self.mono,
        }
    }

    pub fn set_family(&mut self, role: FontRole, family: String) {
        match role {
            FontRole::Ui => self.ui = family,
            FontRole::Content => self.content = family,
            FontRole::Mono => self.mono = family,
        }
    }
}

/// How much of the outline the local agent socket (MCP) may touch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AgentMode {
    Off,
    #[default]
    ReadOnly,
    ReadWrite,
}

/// The folder agents may attach images from (Settings → Agent): `attach_image` reads
/// files inside it and nowhere else.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentFolder {
    pub path: String,
    /// The App Store build's security-scoped bookmark for the folder, in hex; empty elsewhere.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub bookmark: String,
}

impl AgentFolder {
    pub fn new(path: String, bookmark: &[u8]) -> Self {
        Self { path, bookmark: bookmark.iter().map(|b| format!("{b:02x}")).collect() }
    }

    pub fn bookmark_bytes(&self) -> Vec<u8> {
        (0..self.bookmark.len() / 2).filter_map(|i| u8::from_str_radix(self.bookmark.get(2 * i..2 * i + 2)?, 16).ok()).collect()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ContentWidth {
    Narrow,
    #[default]
    Medium,
    Full,
}

impl ContentWidth {
    pub const ALL: [ContentWidth; 3] = [ContentWidth::Narrow, ContentWidth::Medium, ContentWidth::Full];

    pub fn max_px(self) -> Option<f32> {
        match self {
            ContentWidth::Narrow => Some(680.),
            ContentWidth::Medium => Some(960.),
            ContentWidth::Full => None,
        }
    }

    pub fn next(self) -> ContentWidth {
        match self {
            ContentWidth::Narrow => ContentWidth::Medium,
            ContentWidth::Medium => ContentWidth::Full,
            ContentWidth::Full => ContentWidth::Narrow,
        }
    }

    pub fn id(self) -> &'static str {
        match self {
            ContentWidth::Narrow => "narrow",
            ContentWidth::Medium => "medium",
            ContentWidth::Full => "full",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            ContentWidth::Narrow => t!("settings.editor.width.narrow"),
            ContentWidth::Medium => t!("settings.editor.width.medium"),
            ContentWidth::Full => t!("settings.editor.width.full"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LineSpacing {
    #[default]
    Normal,
    Wide,
    Relaxed,
}

impl LineSpacing {
    pub const ALL: [LineSpacing; 3] = [LineSpacing::Normal, LineSpacing::Wide, LineSpacing::Relaxed];

    pub fn scale(self) -> f32 {
        match self {
            LineSpacing::Normal => 1.0,
            LineSpacing::Wide => 1.17,
            LineSpacing::Relaxed => 1.35,
        }
    }

    pub fn extra_row_pad(self) -> f32 {
        match self {
            LineSpacing::Normal => 0.0,
            LineSpacing::Wide => 1.0,
            LineSpacing::Relaxed => 2.0,
        }
    }

    pub fn line_h(self) -> f32 {
        self.scale_line_h(BASE_LINE_H)
    }

    pub fn scale_line_h(self, base: f32) -> f32 {
        (base * self.scale()).round()
    }

    pub fn id(self) -> &'static str {
        match self {
            LineSpacing::Normal => "normal",
            LineSpacing::Wide => "wide",
            LineSpacing::Relaxed => "relaxed",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            LineSpacing::Normal => t!("settings.editor.line_spacing.normal"),
            LineSpacing::Wide => t!("settings.editor.line_spacing.wide"),
            LineSpacing::Relaxed => t!("settings.editor.line_spacing.relaxed"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MathAlign {
    #[default]
    Center,
    Left,
}

impl MathAlign {
    pub const ALL: [MathAlign; 2] = [MathAlign::Center, MathAlign::Left];

    pub fn id(self) -> &'static str {
        match self {
            MathAlign::Center => "center",
            MathAlign::Left => "left",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            MathAlign::Center => t!("settings.editor.math_align.center"),
            MathAlign::Left => t!("settings.editor.math_align.left"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CloseAction {
    #[default]
    Ask,
    Tray,
    Quit,
}

impl CloseAction {
    pub const ALL: [CloseAction; 3] = [CloseAction::Ask, CloseAction::Tray, CloseAction::Quit];

    pub fn id(self) -> &'static str {
        match self {
            CloseAction::Ask => "ask",
            CloseAction::Tray => "tray",
            CloseAction::Quit => "quit",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            CloseAction::Ask => t!("settings.general.close_action.ask"),
            CloseAction::Tray => t!("settings.general.close_action.tray"),
            CloseAction::Quit => t!("settings.general.close_action.quit"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(target_family = "wasm", allow(dead_code))]
pub enum CloseDecision {
    Ask,
    HideToTray,
    Quit,
}

#[cfg_attr(target_family = "wasm", allow(dead_code))]
pub fn decide_close(os: Os, action: CloseAction, tray_available: bool) -> CloseDecision {
    if os == Os::Mac || !tray_available {
        return CloseDecision::Quit;
    }
    match action {
        CloseAction::Ask => CloseDecision::Ask,
        CloseAction::Tray => CloseDecision::HideToTray,
        CloseAction::Quit => CloseDecision::Quit,
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Author {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
}

impl Author {
    pub fn new_id() -> String {
        uuid::Uuid::new_v4().hyphenated().to_string()
    }

    pub fn parse_id(s: &str) -> Option<String> {
        uuid::Uuid::parse_str(s.trim()).ok().map(|u| u.hyphenated().to_string())
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub icloud: bool,
    #[serde(default)]
    pub server: String,
    #[serde(default)]
    pub token: String,
}

const ZONE: &str = "outline";

impl SyncConfig {
    pub fn ready(&self) -> bool {
        self.enabled && (self.icloud || !self.server.trim().is_empty() && !self.token.trim().is_empty())
    }

    pub fn remote(&self) -> String {
        if self.icloud {
            return "icloud".to_string();
        }
        format!("{}#{ZONE}", self.server.trim().trim_end_matches('/'))
    }

    pub fn through(&self) -> String {
        if self.enabled && self.icloud {
            t!("settings.sync.icloud.hint").to_string()
        } else {
            self.server.trim().to_string()
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub theme: ThemeMode,
    /// Theme ids used in light and dark appearance (empty = the built-in default).
    pub light_theme: String,
    pub dark_theme: String,
    /// Empty keeps the theme's own accent.
    pub accent: String,
    pub fonts: FontConfig,
    /// User theme files (see docs/dev/ui-framework.md); kept as JSON so an entry the
    /// registry rejects is still saved untouched.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub themes: Vec<serde_json::Value>,
    /// Unified rule list for keybindings, unbinds, macros, and script bindings.
    pub bindings: Vec<KeybindingRule>,
    /// Global OS shortcut to summon Quick Capture (`None` = platform default,
    /// `Some("")` = explicitly disabled, `Some(stroke)` = custom canonical stroke).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quick_capture_hotkey: Option<String>,
    /// Legacy `settings.json` shortcut dictionary, accepted on read and migrated into `bindings`.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    keys: HashMap<String, Vec<String>>,
    pub author: Author,
    pub agent: AgentMode,
    pub agent_follow_edits: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_image_folder: Option<AgentFolder>,
    pub content_width: ContentWidth,
    pub line_spacing: LineSpacing,
    #[serde(default)]
    pub math_align: MathAlign,
    #[serde(default)]
    pub sidebar_open: bool,
    /// Outline sidebar width in unscaled pixels (`0` = [`DEFAULT_SIDEBAR_WIDTH`]).
    #[serde(default)]
    pub sidebar_width: u16,
    pub language: String,
    pub smooth_scroll: bool,
    pub seen_version: Option<String>,
    pub whats_new_after_updates: bool,
    pub auto_check_updates: bool,
    pub update_prereleases: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub skipped_update_version: String,
    pub close_action: CloseAction,
    pub paragraph_enter: ParagraphEnter,
    #[serde(default)]
    pub typewriter_mode: bool,
    pub sync: SyncConfig,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            theme: ThemeMode::default(),
            light_theme: String::new(),
            dark_theme: String::new(),
            accent: String::new(),
            fonts: FontConfig::default(),
            themes: Vec::new(),
            bindings: Vec::new(),
            quick_capture_hotkey: None,
            keys: HashMap::new(),
            author: Author::default(),
            agent: AgentMode::default(),
            agent_follow_edits: true,
            agent_image_folder: None,
            content_width: ContentWidth::default(),
            line_spacing: LineSpacing::default(),
            math_align: MathAlign::default(),
            sidebar_open: false,
            sidebar_width: 0,
            language: String::new(),
            smooth_scroll: true,
            seen_version: None,
            whats_new_after_updates: true,
            auto_check_updates: true,
            update_prereleases: false,
            skipped_update_version: String::new(),
            close_action: CloseAction::default(),
            paragraph_enter: ParagraphEnter::default(),
            typewriter_mode: false,
            sync: SyncConfig::default(),
        }
    }
}

impl AppConfig {
    /// Parse JSON from disk/localStorage and migrate any legacy `"keys"` map into `bindings`.
    pub fn from_json_str(raw: &str) -> Result<Self, serde_json::Error> {
        let mut cfg: Self = serde_json::from_str(raw)?;
        cfg.migrate_legacy_keys();
        Ok(cfg)
    }

    /// Upgrade legacy `"keys": { "id": ["stroke", ...] }` entries into unified `KeybindingRule`s.
    pub fn migrate_legacy_keys(&mut self) {
        if self.keys.is_empty() {
            return;
        }
        let legacy = std::mem::take(&mut self.keys);
        let mut keys_sorted: Vec<(String, Vec<String>)> = legacy.into_iter().collect();
        keys_sorted.sort_by(|a, b| a.0.cmp(&b.0));
        for (id, strokes) in keys_sorted {
            if self.bindings.iter().any(|r| r.shortcut_id.as_deref() == Some(id.as_str())) {
                continue;
            }
            if strokes.is_empty() {
                self.bindings.push(KeybindingRule {
                    shortcut_id: Some(id),
                    chord: TriggerChord::Keys(String::new()),
                    when: None,
                    target: None,
                });
            } else {
                for raw in strokes {
                    if let Some(chord) = TriggerChord::parse_str(&raw) {
                        self.bindings.push(KeybindingRule {
                            shortcut_id: Some(id.clone()),
                            chord,
                            when: None,
                            target: Some(BindingTarget::simple(id.clone())),
                        });
                    }
                }
            }
        }
    }

    /// Effective custom key list for a built-in `shortcut_id`, if overridden in `bindings`.
    pub fn override_keys_for(&self, shortcut_id: &str) -> Option<Vec<String>> {
        let mut matched = false;
        let mut out = Vec::new();
        for rule in &self.bindings {
            if rule.shortcut_id.as_deref() == Some(shortcut_id) {
                matched = true;
                if rule.target.is_some() {
                    let s = rule.chord.as_str();
                    if !s.is_empty() {
                        out.push(s.to_string());
                    }
                }
            }
        }
        matched.then_some(out)
    }

    /// Replace all override rules for `shortcut_id` with `keys` (empty slice = explicitly unbound).
    pub fn set_shortcut_override(&mut self, shortcut_id: &str, keys: Vec<String>) {
        self.clear_shortcut_override(shortcut_id);
        if keys.is_empty() {
            self.bindings.push(KeybindingRule {
                shortcut_id: Some(shortcut_id.to_string()),
                chord: TriggerChord::Keys(String::new()),
                when: None,
                target: None,
            });
            return;
        }
        let mut seen = HashSet::new();
        for raw in keys {
            if let Some(chord) = TriggerChord::parse_str(&raw) {
                if seen.insert(chord.clone()) {
                    self.bindings.push(KeybindingRule {
                        shortcut_id: Some(shortcut_id.to_string()),
                        chord,
                        when: None,
                        target: Some(BindingTarget::simple(shortcut_id)),
                    });
                }
            }
        }
    }

    pub fn clear_shortcut_override(&mut self, shortcut_id: &str) {
        self.bindings.retain(|r| r.shortcut_id.as_deref() != Some(shortcut_id));
    }

    pub fn clear_all_shortcut_overrides(&mut self) {
        self.bindings.retain(|r| r.shortcut_id.is_none());
    }

    pub fn has_shortcut_overrides(&self) -> bool {
        self.bindings.iter().any(|r| r.shortcut_id.is_some())
    }

    /// Reconstruct a legacy-compatible map of overridden shortcut ids -> key strings.
    pub fn shortcut_overrides_map(&self) -> HashMap<String, Vec<String>> {
        let mut map: HashMap<String, Vec<String>> = HashMap::new();
        for rule in &self.bindings {
            let Some(id) = rule.shortcut_id.as_deref() else { continue };
            let entry = map.entry(id.to_string()).or_default();
            if rule.target.is_some() {
                let s = rule.chord.as_str();
                if !s.is_empty() && !entry.iter().any(|k| k == s) {
                    entry.push(s.to_string());
                }
            }
        }
        map
    }

    /// Whether the window should be dark, from the theme mode (`FLOWIE_THEME` overrides
    /// the system appearance, for screenshots).
    pub fn is_dark(&self, appearance: gpui::WindowAppearance) -> bool {
        self.theme.forced_dark().unwrap_or_else(|| match std::env::var("FLOWIE_THEME").as_deref() {
            Ok("dark") => true,
            Ok("light") => false,
            _ => matches!(appearance, gpui::WindowAppearance::Dark | gpui::WindowAppearance::VibrantDark),
        })
    }

    /// The theme choices as plain data for `ThemeRegistry::resolve`.
    pub fn theme_options(&self, appearance: gpui::WindowAppearance) -> ThemeOptions<'_> {
        let dark = self.is_dark(appearance);
        ThemeOptions {
            theme: if dark { &self.dark_theme } else { &self.light_theme },
            dark,
            accent: &self.accent,
            ui_font: &self.fonts.ui,
            content_font: &self.fonts.content,
            mono_font: &self.fonts.mono,
            ui_size: self.fonts.ui_size,
            content_size: self.fonts.content_size,
        }
    }

    pub fn author_name(&self, host: &dyn PlatformHost) -> String {
        let name = self.author.name.trim();
        if name.is_empty() {
            host.full_user_name()
        } else {
            name.to_string()
        }
    }

    /// Configured sidebar width clamped to `[180*k, 380*k]` and `<= 40%` of `window_width`.
    pub fn effective_sidebar_width(&self, ui_scale: f32, window_width: f32) -> f32 {
        let base = if self.sidebar_width == 0 { DEFAULT_SIDEBAR_WIDTH as f32 } else { self.sidebar_width as f32 };
        clamp_sidebar_width(base * ui_scale, ui_scale, window_width)
    }

    /// Effective global OS shortcut for Quick Capture on `os`, or `None` when disabled/unsupported.
    pub fn effective_quick_capture_hotkey(&self, os: Os) -> Option<String> {
        match self.quick_capture_hotkey.as_deref() {
            None => default_quick_capture_hotkey(os).map(str::to_string),
            Some(raw) if raw.trim().is_empty() => None,
            Some(raw) => match TriggerChord::parse_str(raw) {
                Some(TriggerChord::Keys(s)) if !s.is_empty() && !s.contains(' ') => Some(s),
                _ => None,
            },
        }
    }
}

/// Platform default global OS shortcut for Quick Capture.
pub const fn default_quick_capture_hotkey(os: Os) -> Option<&'static str> {
    match os {
        Os::Mac => Some("cmd-shift-space"),
        Os::Windows | Os::Linux => Some("ctrl-shift-space"),
        Os::Web => None,
    }
}

/// Clamp a scaled sidebar pixel width to `[180*k, 380*k]` and `<= 40%` of `window_width`.
pub fn clamp_sidebar_width(scaled_px: f32, ui_scale: f32, window_width: f32) -> f32 {
    let k = ui_scale.max(0.5);
    let clamped = scaled_px.clamp(MIN_SIDEBAR_WIDTH * k, MAX_SIDEBAR_WIDTH * k);
    if window_width > 0.0 {
        clamped.min((window_width * 0.4).floor())
    } else {
        clamped
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigEvent {
    Changed { theme: bool, language: bool, bindings: bool, global_hotkey: bool, layout: bool, sync: bool, agent: bool, persist: bool },
    ReloadedFromDisk,
}

/// Reactive configuration holder emitting typed change events.
pub struct ConfigStore {
    config: AppConfig,
}

impl EventEmitter<ConfigEvent> for ConfigStore {}

struct GlobalConfig(Entity<ConfigStore>);
impl Global for GlobalConfig {}

impl ConfigStore {
    pub fn new(mut config: AppConfig) -> Self {
        config.migrate_legacy_keys();
        Self { config }
    }

    pub fn install(store: Entity<Self>, cx: &mut App) {
        cx.set_global(GlobalConfig(store));
    }

    pub fn entity(cx: &App) -> Entity<Self> {
        cx.global::<GlobalConfig>().0.clone()
    }

    pub fn read(cx: &App) -> &AppConfig {
        &cx.global::<GlobalConfig>().0.read(cx).config
    }

    pub fn current(&self) -> &AppConfig {
        &self.config
    }

    pub fn config(&self) -> &AppConfig {
        &self.config
    }

    pub fn update_mut(&mut self, cx: &mut Context<Self>, mutate: impl FnOnce(&mut AppConfig)) {
        self.update(cx, mutate);
    }

    pub fn cycle_content_width(&mut self, cx: &mut Context<Self>) -> ContentWidth {
        let next = self.config.content_width.next();
        self.update(cx, |c| c.content_width = next);
        next
    }

    pub fn toggle_sidebar(&mut self, cx: &mut Context<Self>) -> bool {
        let next = !self.config.sidebar_open;
        self.update(cx, |c| c.sidebar_open = next);
        next
    }

    pub fn set_sidebar_width(&mut self, width: u16, cx: &mut Context<Self>) {
        self.update(cx, |c| c.sidebar_width = width);
    }

    pub fn ensure_author(&mut self, cx: &mut Context<Self>) {
        let changed = match Author::parse_id(&self.config.author.id) {
            Some(id) if id == self.config.author.id => false,
            Some(id) => {
                self.config.author.id = id;
                true
            }
            None => {
                self.config.author.id = Author::new_id();
                true
            }
        };
        if changed {
            self.emit_diff(&AppConfig { author: Author::default(), ..self.config.clone() }, true, cx);
        }
    }

    pub fn update(&mut self, cx: &mut Context<Self>, mutate: impl FnOnce(&mut AppConfig)) {
        let prev = self.config.clone();
        mutate(&mut self.config);
        self.config.migrate_legacy_keys();
        if self.config == prev {
            return;
        }
        self.emit_diff(&prev, true, cx);
    }

    /// Apply a freshly loaded configuration from an external edit on disk without re-triggering a save.
    pub fn apply_external_reload(&mut self, mut next: AppConfig, cx: &mut Context<Self>) {
        next.migrate_legacy_keys();
        if next == self.config {
            return;
        }
        let prev = std::mem::replace(&mut self.config, next);
        self.emit_diff(&prev, false, cx);
        cx.emit(ConfigEvent::ReloadedFromDisk);
    }

    fn emit_diff(&self, prev: &AppConfig, persist: bool, cx: &mut Context<Self>) {
        let fonts = prev.fonts != self.config.fonts;
        let theme = prev.theme != self.config.theme
            || prev.accent != self.config.accent
            || prev.light_theme != self.config.light_theme
            || prev.dark_theme != self.config.dark_theme
            || prev.themes != self.config.themes
            || fonts;
        let language = prev.language != self.config.language;
        let bindings = prev.bindings != self.config.bindings || language;
        let global_hotkey = prev.quick_capture_hotkey != self.config.quick_capture_hotkey;
        // Fonts, math alignment, typewriter mode, and sidebar width change row/footer heights, so they relayout the outline too.
        let layout = prev.content_width != self.config.content_width
            || prev.line_spacing != self.config.line_spacing
            || prev.math_align != self.config.math_align
            || prev.typewriter_mode != self.config.typewriter_mode
            || prev.sidebar_open != self.config.sidebar_open
            || prev.sidebar_width != self.config.sidebar_width
            || fonts;
        let sync = prev.sync != self.config.sync;
        let agent = prev.agent != self.config.agent || prev.agent_follow_edits != self.config.agent_follow_edits;
        if language {
            i18n::set(&self.config.language);
        }
        cx.emit(ConfigEvent::Changed { theme, language, bindings, global_hotkey, layout, sync, agent, persist });
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_agent_image_folder_keeps_its_bookmark() {
        let folder = AgentFolder::new("/Users/me/Pictures".into(), &[0, 0xab, 0x7f]);
        assert_eq!(folder.bookmark, "00ab7f");
        let cfg = AppConfig { agent_image_folder: Some(folder.clone()), ..AppConfig::default() };
        let reloaded = AppConfig::from_json_str(&serde_json::to_string(&cfg).unwrap()).unwrap();
        assert_eq!(reloaded.agent_image_folder.as_ref().map(AgentFolder::bookmark_bytes), Some(vec![0, 0xab, 0x7f]));
        assert!(!serde_json::to_string(&AppConfig::default()).unwrap().contains("agent_image_folder"));
    }

    #[test]
    fn legacy_keys_migrate_into_unified_rules() {
        let raw = r#"{"keys":{"bold":["cmd-b"],"italic":[],"page-back":["mouse-back","cmd-alt-left"]}}"#;
        let cfg = AppConfig::from_json_str(raw).unwrap();
        assert_eq!(cfg.override_keys_for("bold"), Some(vec!["cmd-b".to_string()]));
        assert_eq!(cfg.override_keys_for("italic"), Some(Vec::new()));
        assert_eq!(cfg.override_keys_for("page-back"), Some(vec!["mouse-back".to_string(), "cmd-alt-left".to_string()]));
        assert_eq!(cfg.override_keys_for("undo"), None);

        // Re-serializing stores unified `bindings` without legacy `keys`.
        let saved = serde_json::to_string(&cfg).unwrap();
        assert!(!saved.contains("\"keys\""), "{saved}");
        let reloaded = AppConfig::from_json_str(&saved).unwrap();
        assert_eq!(reloaded.bindings, cfg.bindings);
    }

    #[test]
    fn close_action_defaults_to_ask_and_round_trips() {
        let cfg = AppConfig::from_json_str("{}").unwrap();
        assert_eq!(cfg.close_action, CloseAction::Ask);
        for (raw, expected) in [("\"ask\"", CloseAction::Ask), ("\"tray\"", CloseAction::Tray), ("\"quit\"", CloseAction::Quit)] {
            let parsed: CloseAction = serde_json::from_str(raw).unwrap();
            assert_eq!(parsed, expected);
            assert_eq!(serde_json::to_string(&parsed).unwrap(), raw);
        }
    }

    #[test]
    fn decide_close_respects_platform_setting_and_tray_availability() {
        for action in CloseAction::ALL {
            assert_eq!(decide_close(Os::Mac, action, true), CloseDecision::Quit);
            assert_eq!(decide_close(Os::Mac, action, false), CloseDecision::Quit);
        }
        for os in [Os::Windows, Os::Linux] {
            assert_eq!(decide_close(os, CloseAction::Ask, true), CloseDecision::Ask);
            assert_eq!(decide_close(os, CloseAction::Tray, true), CloseDecision::HideToTray);
            assert_eq!(decide_close(os, CloseAction::Quit, true), CloseDecision::Quit);
            for action in CloseAction::ALL {
                assert_eq!(decide_close(os, action, false), CloseDecision::Quit);
            }
        }
    }

    #[test]
    fn appearance_settings_default_and_round_trip() {
        let cfg = AppConfig::from_json_str("{}").unwrap();
        assert_eq!(cfg.fonts, FontConfig::default());
        assert!(cfg.themes.is_empty());
        assert!(!serde_json::to_string(&cfg).unwrap().contains("\"themes\""));

        let raw = r#"{"theme":"dark","dark_theme":"midnight","fonts":{"content":"Georgia","content_size":18},"themes":[{"id":"x"}]}"#;
        let cfg = AppConfig::from_json_str(raw).unwrap();
        let opts = cfg.theme_options(gpui::WindowAppearance::Light);
        assert!(opts.dark);
        assert_eq!(opts.theme, "midnight");
        assert_eq!((opts.content_font, opts.content_size, opts.ui_size), ("Georgia", 18, 0));
        let again = AppConfig::from_json_str(&serde_json::to_string(&cfg).unwrap()).unwrap();
        assert_eq!(again, cfg);
    }

    #[test]
    fn editor_enums_default_and_round_trip() {
        let cfg = AppConfig::from_json_str("{}").unwrap();
        assert_eq!(cfg.paragraph_enter, ParagraphEnter::Newline);
        assert_eq!(cfg.content_width, ContentWidth::Medium);
        assert_eq!(cfg.line_spacing, LineSpacing::Normal);
        assert_eq!(cfg.math_align, MathAlign::Center);
        for (raw, expected) in [("\"center\"", MathAlign::Center), ("\"left\"", MathAlign::Left)] {
            let parsed: MathAlign = serde_json::from_str(raw).unwrap();
            assert_eq!(parsed, expected);
            assert_eq!(serde_json::to_string(&parsed).unwrap(), raw);
        }
        assert_eq!(LineSpacing::Normal.line_h(), BASE_LINE_H);
        assert!(LineSpacing::Wide.line_h() > LineSpacing::Normal.line_h());
        assert!(LineSpacing::Relaxed.line_h() > LineSpacing::Wide.line_h());
    }

    #[gpui::test]
    fn math_align_update_emits_layout_diff(cx: &mut gpui::TestAppContext) {
        use gpui::AppContext as _;
        let store = cx.new(|_| ConfigStore::new(AppConfig::default()));
        let seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let seen_sub = seen.clone();
        let _sub = cx.update(|cx| {
            cx.subscribe(&store, move |_, ev: &ConfigEvent, _| {
                seen_sub.borrow_mut().push(ev.clone());
            })
        });
        store.update(cx, |s, cx| s.update_mut(cx, |c| c.math_align = MathAlign::Left));
        cx.run_until_parked();
        assert_eq!(
            *seen.borrow(),
            vec![ConfigEvent::Changed {
                theme: false,
                language: false,
                bindings: false,
                global_hotkey: false,
                layout: true,
                sync: false,
                agent: false,
                persist: true,
            }]
        );
    }

    #[test]
    fn quick_capture_hotkey_defaults_disables_and_round_trips() {
        let mut cfg = AppConfig::from_json_str("{}").unwrap();
        assert_eq!(cfg.effective_quick_capture_hotkey(Os::Mac).as_deref(), Some("cmd-shift-space"));
        assert_eq!(cfg.effective_quick_capture_hotkey(Os::Windows).as_deref(), Some("ctrl-shift-space"));
        assert_eq!(cfg.effective_quick_capture_hotkey(Os::Linux).as_deref(), Some("ctrl-shift-space"));
        assert_eq!(cfg.effective_quick_capture_hotkey(Os::Web), None);
        assert!(!serde_json::to_string(&cfg).unwrap().contains("quick_capture_hotkey"));

        cfg.quick_capture_hotkey = Some(String::new());
        assert_eq!(cfg.effective_quick_capture_hotkey(Os::Mac), None);
        let disabled = AppConfig::from_json_str(&serde_json::to_string(&cfg).unwrap()).unwrap();
        assert_eq!(disabled.quick_capture_hotkey.as_deref(), Some(""));
        assert_eq!(disabled.effective_quick_capture_hotkey(Os::Mac), None);

        cfg.quick_capture_hotkey = Some("shift-alt-n".into());
        assert_eq!(cfg.effective_quick_capture_hotkey(Os::Mac).as_deref(), Some("alt-shift-n"));
    }

    #[test]
    fn sidebar_settings_default_round_trip_and_clamp() {
        let cfg = AppConfig::from_json_str("{}").unwrap();
        assert!(!cfg.sidebar_open);
        assert_eq!(cfg.sidebar_width, 0);
        assert_eq!(cfg.effective_sidebar_width(1.0, 1200.0), 240.0);
        assert_eq!(cfg.effective_sidebar_width(1.0, 500.0), 200.0);

        let custom = AppConfig { sidebar_open: true, sidebar_width: 500, ..AppConfig::default() };
        let reloaded = AppConfig::from_json_str(&serde_json::to_string(&custom).unwrap()).unwrap();
        assert!(reloaded.sidebar_open);
        assert_eq!(reloaded.sidebar_width, 500);
        assert_eq!(reloaded.effective_sidebar_width(1.0, 1200.0), 380.0);
        assert_eq!(reloaded.effective_sidebar_width(1.5, 2000.0), 570.0);
        assert_eq!(clamp_sidebar_width(100.0, 1.0, 1200.0), 180.0);
    }

    #[test]
    fn update_settings_default_and_round_trip() {
        let cfg = AppConfig::from_json_str("{}").unwrap();
        assert!(cfg.auto_check_updates);
        assert!(!cfg.update_prereleases);
        assert!(cfg.skipped_update_version.is_empty());
        assert!(!serde_json::to_string(&cfg).unwrap().contains("skipped_update_version"));

        let raw = r#"{"auto_check_updates":false,"update_prereleases":true,"skipped_update_version":"1.2.3"}"#;
        let parsed = AppConfig::from_json_str(raw).unwrap();
        assert!(!parsed.auto_check_updates);
        assert!(parsed.update_prereleases);
        assert_eq!(parsed.skipped_update_version, "1.2.3");
        assert_eq!(AppConfig::from_json_str(&serde_json::to_string(&parsed).unwrap()).unwrap(), parsed);
    }
}
