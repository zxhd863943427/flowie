//! Platform abstraction boundary isolating desktop (macOS, Windows, Linux) and
//! browser (`gpui_web`) differences from UI components, pages, and services.

#[cfg(not(target_family = "wasm"))]
pub mod desktop;
#[cfg(target_family = "wasm")]
pub mod web;

#[cfg(not(target_family = "wasm"))]
use desktop as imp;
#[cfg(target_family = "wasm")]
use web as imp;

use std::path::{Path, PathBuf};
use std::rc::Rc;

use gpui::{AnyElement, App, ClipboardItem, Div, Global, Hsla, Menu, Stateful, Task, Window};

#[cfg(not(target_family = "wasm"))]
pub use std::time::Instant;
#[cfg(target_family = "wasm")]
pub use web_time::Instant;

use crate::i18n::t;

/// Build-time target OS family (used internally by `platform/` implementations).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Os {
    Mac,
    Windows,
    Linux,
    Web,
}

pub const OS: Os = if cfg!(target_family = "wasm") {
    Os::Web
} else if cfg!(target_os = "macos") {
    Os::Mac
} else if cfg!(target_os = "windows") {
    Os::Windows
} else {
    Os::Linux
};

/// How application updates are checked and applied on the current host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpdateKind {
    None,
    Desktop,
    AppStore,
    Web,
}

/// Declarative platform capabilities exposed to UI and services without `cfg!(target_os = ...)`.
#[derive(Clone, Debug)]
pub struct PlatformCapabilities {
    pub os: Os,
    pub shortcut_os: Os,
    pub menu_bar_in_window: bool,
    pub supports_icloud: bool,
    pub supports_local_mcp: bool,
    pub supports_reveal_in_file_manager: bool,
    pub supports_system_tray: bool,
    pub supports_global_hotkey: bool,
    pub supports_close_action_setting: bool,
    pub supports_window_frame: bool,
    pub update_kind: UpdateKind,
    pub mono_font: &'static str,
    pub os_display_name: &'static str,
    pub file_manager_name: &'static str,
    pub show_web_header_links: bool,
}

impl PlatformCapabilities {
    pub fn supports_updates(&self) -> bool {
        self.update_kind != UpdateKind::None
    }

    pub fn supports_prereleases(&self) -> bool {
        matches!(self.update_kind, UpdateKind::Desktop | UpdateKind::Web)
    }
}

/// Minimal visual tokens passed across the platform window-frame boundary so `platform`
/// stays independent of `ui::theme`.
#[derive(Clone, Copy, Debug)]
pub struct WindowFrameStyle {
    pub dark: bool,
    pub bg: Hsla,
    pub border: Hsla,
    pub divider: Hsla,
    pub text: Hsla,
}

/// A file chosen by the user through [`PlatformHost::pick_files`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PickedFile {
    #[cfg_attr(target_family = "wasm", allow(dead_code))]
    Path(PathBuf),
    #[cfg_attr(not(target_family = "wasm"), allow(dead_code))]
    Bytes { name: String, bytes: Vec<u8> },
}

impl PickedFile {
    pub fn name_path(&self) -> PathBuf {
        match self {
            PickedFile::Path(p) => p.clone(),
            PickedFile::Bytes { name, .. } => PathBuf::from(name),
        }
    }
}

/// Destination chosen by [`PlatformHost::pick_save_target`].
#[derive(Clone, Debug)]
pub enum SaveTarget {
    #[cfg_attr(target_family = "wasm", allow(dead_code))]
    Path(PathBuf),
    #[cfg_attr(not(target_family = "wasm"), allow(dead_code))]
    Download { file_name: String, mime: &'static str },
}

/// Options for opening one or more user-selected files.
#[derive(Clone, Debug)]
pub struct OpenSpec {
    #[cfg_attr(not(target_family = "wasm"), allow(dead_code))]
    pub accept: &'static str,
    #[cfg_attr(target_family = "wasm", allow(dead_code))]
    pub prompt: &'static str,
    pub multiple: bool,
}

/// Options for saving/downloading a file.
#[derive(Clone, Debug)]
pub struct SaveSpec {
    pub file_name: String,
    #[cfg_attr(not(target_family = "wasm"), allow(dead_code))]
    pub mime: &'static str,
}

#[derive(Clone, Debug)]
pub struct PlatformError {
    pub message: String,
    pub is_linux_portal_missing: bool,
}

impl PlatformError {
    pub fn display_message(&self) -> String {
        if self.is_linux_portal_missing {
            t!("toast.file_dialog_failed_linux").to_string()
        } else {
            t!("toast.file_dialog_failed", error = self.message)
        }
    }
}

/// Host abstraction encapsulating OS/Browser dialogs, window frames, native menus,
/// clipboard, external URLs, and platform metadata. Zero dependency on `Page` or `Outline`.
/// Flowie's source repository (Help menu, Settings → About).
pub const REPOSITORY_URL: &str = "https://github.com/wesleyel/flowie";
/// App Store Universal Purchase listing for Mac, iPhone, and iPad.
pub const APP_STORE_URL: &str = "https://apps.apple.com/app/id6835913837";

pub trait PlatformHost: 'static {
    fn capabilities(&self) -> &PlatformCapabilities;
    fn os_version(&self) -> String;
    fn full_user_name(&self) -> String;
    fn binding_context(&self, id: &str, default_ctx: Option<&str>) -> Option<std::borrow::Cow<'static, str>>;

    // Window & menu integration
    fn menu_bar_height(&self) -> f32;
    fn content_top(&self, window: &Window) -> f32;
    fn wrap_window_frame(&self, content: AnyElement, style: WindowFrameStyle, window: &mut Window) -> AnyElement;
    fn title_bar_handlers(&self, bar: Stateful<Div>, window: &Window) -> Stateful<Div>;
    fn window_buttons(&self, left: bool, style: WindowFrameStyle, window: &Window, cx: &App) -> Option<AnyElement>;
    fn sync_native_menus(&self, menus: Vec<Menu>, cx: &mut App);
    /// Updates the checkmarks of the installed native menus in place, without rebuilding
    /// the menu bar (which makes it flash). Returns `false` when that isn't possible and
    /// the caller should fall back to [`Self::sync_native_menus`].
    fn update_native_menu_checks(&self, _menus: &[Menu], _cx: &mut App) -> bool {
        false
    }
    fn github_stars_text(&self) -> Option<String>;

    // Native file pickers & clipboard
    fn pick_files(&self, spec: OpenSpec, cx: &mut App) -> Task<Result<Option<Vec<PickedFile>>, PlatformError>>;
    fn pick_save_target(&self, spec: SaveSpec, cx: &mut App) -> Task<Result<Option<SaveTarget>, PlatformError>>;
    fn read_clipboard(&self, cx: &mut App) -> Task<Option<ClipboardItem>>;
    fn write_clipboard(&self, item: ClipboardItem, cx: &mut App);
    fn remember_copied_items(&self, text: String, items: Vec<flowie_core::Item>);
    fn cached_copied_items(&self, text: &str) -> Option<Vec<flowie_core::Item>>;

    // Storage labels & paths
    fn config_path(&self, db: Option<&Path>) -> PathBuf;
    fn db_label(&self, db: Option<&Path>, fallback_in_memory: &str) -> String;
    fn settings_label(&self, path: &Path) -> String;

    // External actions
    fn open_url(&self, url: &str, cx: &mut App);
    fn reveal_in_file_manager(&self, path: &Path, cx: &mut App);
    /// Open a file in the app the system picks for it (no-op where there are no files).
    fn open_file(&self, _path: &Path, _cx: &mut App) {}
}

struct GlobalPlatform(Rc<dyn PlatformHost>);

impl Global for GlobalPlatform {}

pub fn install_platform(host: Rc<dyn PlatformHost>, cx: &mut App) {
    cx.set_global(GlobalPlatform(host));
}

pub fn host(cx: &App) -> Rc<dyn PlatformHost> {
    cx.global::<GlobalPlatform>().0.clone()
}

pub fn create_host() -> Rc<dyn PlatformHost> {
    imp::create_host()
}

/// Failure reason reported by the OS global hotkey driver, exposed via [`global_hotkey_error`]
/// so `Settings → Shortcuts` can surface conflicts or Wayland hints without importing `shell`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HotkeyError {
    InvalidShortcut(String),
    AlreadyInUse,
    UnsupportedOnWayland,
    UnsupportedPlatform,
    Platform(String),
}

#[derive(Default)]
struct GlobalHotkeyDiagnostic(Option<HotkeyError>);

impl Global for GlobalHotkeyDiagnostic {}

pub fn set_global_hotkey_error(error: Option<HotkeyError>, cx: &mut App) {
    cx.set_global(GlobalHotkeyDiagnostic(error));
}

pub fn global_hotkey_error(cx: &App) -> Option<HotkeyError> {
    cx.try_global::<GlobalHotkeyDiagnostic>().and_then(|g| g.0.clone())
}

// ------------------------------------------------------------------ shared helpers

/// Determine which desktop shortcut convention (`Os::Mac`, `Os::Windows`, or `Os::Linux`)
/// a browser User-Agent and platform string correspond to.
#[cfg_attr(not(target_family = "wasm"), allow(dead_code))]
pub fn web_os_from_ua(ua: &str, uad_platform: &str, nav_platform: &str) -> Os {
    let ua = ua.to_ascii_lowercase();
    if ua.contains("android") {
        return Os::Linux;
    }
    if ua.contains("iphone") || ua.contains("ipad") || ua.contains("ipod") || ua.contains("mac os") || ua.contains("macintosh") {
        return Os::Mac;
    }
    if ua.contains("windows") || ua.contains("win32") || ua.contains("win64") || ua.contains("wow64") {
        return Os::Windows;
    }
    if ua.contains("linux") || ua.contains("x11") || ua.contains("cros") || ua.contains("freebsd") {
        return Os::Linux;
    }
    for hint in [uad_platform, nav_platform] {
        let h = hint.to_ascii_lowercase();
        if h.contains("android") {
            return Os::Linux;
        }
        if h.contains("mac") || h.contains("ios") || h.contains("iphone") || h.contains("ipad") || h.contains("ipod") {
            return Os::Mac;
        }
        if h.contains("win") {
            return Os::Windows;
        }
    }
    Os::Linux
}

pub fn is_mac_like() -> bool {
    imp::is_mac_like()
}

pub fn key_os() -> Os {
    imp::key_os()
}

pub const MONO_FONT: &str = match OS {
    Os::Mac => "Menlo",
    Os::Windows => "Consolas",
    Os::Linux => "monospace",
    Os::Web => "Liberation Mono",
};

/// Monospace font with smaller optical x-height for inline `` `code` `` spans
/// inside prose lines, since GPUI's `TextRun` shares one `font_size` per `StyledText`.
pub const INLINE_CODE_FONT: &str = match OS {
    Os::Mac => "PT Mono",
    Os::Windows => "Consolas",
    Os::Linux => "monospace",
    Os::Web => "Liberation Mono",
};

/// `s` quoted as one argument for the shell a user pastes commands into.
#[cfg_attr(target_family = "wasm", allow(dead_code))]
pub fn shell_quote(s: &str) -> String {
    let plain = !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || "/\\:._-+=@%,".contains(c));
    if plain {
        return s.to_string();
    }
    match OS {
        Os::Windows => format!("\"{}\"", s.replace('"', "\"\"")),
        Os::Mac | Os::Linux | Os::Web => format!("'{}'", s.replace('\'', r"'\''")),
    }
}

const MODIFIERS: [&str; 5] = ["cmd", "ctrl", "alt", "shift", "fn"];

/// A keystroke such as "cmd-shift-up" or "ctrl--" split into its modifiers
/// (in display order, platform key as `cmd`) and its key.
pub fn split_stroke(stroke: &str) -> (Vec<&'static str>, &str) {
    let (mods, key) = match stroke.strip_suffix('-').filter(|m| m.is_empty() || m.ends_with('-')) {
        Some(mods) => (mods, "-"),
        None => stroke.rsplit_once('-').unwrap_or(("", stroke)),
    };
    let given: Vec<&str> = mods
        .split('-')
        .map(|m| match m {
            "super" | "win" | "platform" => "cmd",
            m => m,
        })
        .collect();
    (MODIFIERS.into_iter().filter(|m| given.contains(m)).collect(), key)
}

pub fn modifier_name(modifier: &str) -> &'static str {
    modifier_name_on(key_os(), modifier)
}

pub fn modifier_name_on(os: Os, modifier: &str) -> &'static str {
    match (os, modifier) {
        (Os::Mac, "ctrl") => "⌃",
        (Os::Mac, "alt") => "⌥",
        (Os::Mac, "shift") => "⇧",
        (Os::Mac, "cmd") => "⌘",
        (Os::Mac, _) => "fn",
        (_, "ctrl") => "Ctrl",
        (_, "alt") => "Alt",
        (_, "shift") => "Shift",
        (Os::Windows, "cmd") => "Win",
        (_, "cmd") => "Super",
        _ => "Fn",
    }
}

pub fn key_name(key: &str) -> String {
    key_name_on(key_os(), key)
}

pub fn key_name_on(os: Os, key: &str) -> String {
    match key {
        "up" => "↑",
        "down" => "↓",
        "left" => "←",
        "right" => "→",
        "enter" => "Enter",
        "backspace" => "Backspace",
        "delete" if os == Os::Mac => "⌦",
        "delete" => "Delete",
        "tab" => "Tab",
        "space" => "Space",
        "escape" => "Esc",
        "home" => "Home",
        "end" => "End",
        "pageup" => "PgUp",
        "pagedown" => "PgDn",
        "mouse-back" => t!("settings.shortcuts.mouse_back"),
        "mouse-forward" => t!("settings.shortcuts.mouse_forward"),
        k => return k.to_uppercase(),
    }
    .to_string()
}

pub fn key_text(keys: &str) -> String {
    key_text_on(key_os(), keys)
}

pub fn key_text_on(os: Os, keys: &str) -> String {
    let strokes = keys.split_whitespace().map(|stroke| {
        if stroke.starts_with("mouse-") {
            return key_name_on(os, stroke);
        }
        let (mods, key) = split_stroke(stroke);
        let mut parts: Vec<String> = mods.iter().map(|m| modifier_name_on(os, m).to_string()).collect();
        parts.push(key_name_on(os, key));
        parts.join(if os == Os::Mac { "" } else { "+" })
    });
    strokes.collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strokes_split_into_ordered_modifiers_and_key() {
        assert_eq!(split_stroke("shift-cmd-up"), (vec!["cmd", "shift"], "up"));
        assert_eq!(split_stroke("alt-cmd-shift-x"), (vec!["cmd", "alt", "shift"], "x"));
        assert_eq!(split_stroke("ctrl--"), (vec!["ctrl"], "-"));
        assert_eq!(split_stroke("-"), (vec![], "-"));
        assert_eq!(split_stroke("win-alt-x"), (vec!["cmd", "alt"], "x"));
        assert_eq!(split_stroke("f3"), (vec![], "f3"));
    }

    #[test]
    fn keys_read_as_each_platform_writes_them() {
        assert_eq!(key_text_on(Os::Mac, "cmd-shift-p"), "⌘⇧P");
        assert_eq!(key_text_on(Os::Mac, "shift-cmd-t"), "⌘⇧T");
        assert_eq!(key_text_on(Os::Mac, "alt-cmd-up"), "⌘⌥↑");
        assert_eq!(key_text_on(Os::Windows, "ctrl-shift-p"), "Ctrl+Shift+P");
        assert_eq!(key_text_on(Os::Linux, "super-enter"), "Super+Enter");
        assert_eq!(key_text_on(Os::Windows, "alt-left"), "Alt+←");
        assert_eq!(key_text_on(Os::Mac, "cmd-shift-delete"), "⌘⇧⌦");
        assert_eq!(key_text_on(Os::Windows, "ctrl-k ctrl-c"), "Ctrl+K Ctrl+C");
    }

    #[test]
    fn shell_quoting_keeps_plain_paths_and_quotes_the_rest() {
        assert_eq!(shell_quote("/usr/local/bin/flowie"), "/usr/local/bin/flowie");
        let spaced = shell_quote("/Users/a b/flowie");
        assert!(spaced.starts_with(['\'', '"']) && spaced.contains("a b"), "{spaced}");
    }

    #[test]
    fn web_os_follows_user_agent() {
        assert_eq!(web_os_from_ua("Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36", "", "Win32"), Os::Mac);
        assert_eq!(web_os_from_ua("Mozilla/5.0 (iPad; CPU OS 17_0 like Mac OS X)", "", ""), Os::Mac);
        assert_eq!(web_os_from_ua("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36", "", "MacIntel"), Os::Windows);
        assert_eq!(web_os_from_ua("Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36", "", "MacIntel"), Os::Linux);
        assert_eq!(web_os_from_ua("Mozilla/5.0 (Linux; Android 14) AppleWebKit/537.36", "", ""), Os::Linux);
        assert_eq!(web_os_from_ua("", "Windows", "MacIntel"), Os::Windows);
        assert_eq!(web_os_from_ua("", "macOS", ""), Os::Mac);
    }
}
