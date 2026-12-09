//! Desktop platform implementation (macOS, Windows, Linux).

pub mod folder_access;
pub mod hotkey;
pub mod tray;
pub mod window_frame;
pub mod window_place;

use std::path::{Path, PathBuf};
use std::rc::Rc;

use gpui::{AnyElement, App, ClipboardItem, Div, Menu, PathPromptOptions, Stateful, Task, Window};

use crate::i18n::t;
use crate::platform::{
    OpenSpec, Os, PickedFile, PlatformCapabilities, PlatformError, PlatformHost, SaveSpec, SaveTarget, UpdateKind, WindowFrameStyle,
    MONO_FONT, OS,
};

pub struct DesktopPlatform {
    caps: PlatformCapabilities,
}

impl Default for DesktopPlatform {
    fn default() -> Self {
        Self::new()
    }
}

impl DesktopPlatform {
    pub fn new() -> Self {
        let is_mas = (OS == Os::Mac && sandbox_container().is_some())
            || std::env::var_os("FLOWIE_MAS_PREVIEW").is_some_and(|v| v != "0" && !v.is_empty());
        let caps = PlatformCapabilities {
            os: OS,
            shortcut_os: OS,
            menu_bar_in_window: OS != Os::Mac,
            supports_icloud: OS == Os::Mac,
            supports_local_mcp: true,
            supports_reveal_in_file_manager: true,
            supports_system_tray: matches!(OS, Os::Windows | Os::Linux),
            supports_global_hotkey: true,
            supports_close_action_setting: matches!(OS, Os::Windows | Os::Linux),
            supports_window_frame: OS == Os::Linux,
            update_kind: if is_mas { UpdateKind::AppStore } else { UpdateKind::Desktop },
            mono_font: MONO_FONT,
            os_display_name: match OS {
                Os::Mac => "macOS",
                Os::Windows => "Windows",
                Os::Linux | Os::Web => "Linux",
            },
            file_manager_name: match OS {
                Os::Mac => t!("settings.about.file_manager_macos"),
                Os::Windows => t!("settings.about.file_manager_windows"),
                Os::Linux | Os::Web => t!("settings.about.file_manager_other"),
            },
            show_web_header_links: false,
        };
        Self { caps }
    }
}

pub fn create_host() -> Rc<dyn PlatformHost> {
    Rc::new(DesktopPlatform::new())
}

pub fn is_mac_like() -> bool {
    OS == Os::Mac
}

pub fn key_os() -> Os {
    OS
}

impl PlatformHost for DesktopPlatform {
    fn capabilities(&self) -> &PlatformCapabilities {
        &self.caps
    }

    fn os_version(&self) -> String {
        os_version()
    }

    fn full_user_name(&self) -> String {
        full_user_name()
    }

    fn binding_context(&self, _id: &str, default_ctx: Option<&str>) -> Option<std::borrow::Cow<'static, str>> {
        default_ctx.map(|s| std::borrow::Cow::Owned(s.to_string()))
    }

    fn menu_bar_height(&self) -> f32 {
        if self.caps.menu_bar_in_window {
            28.0
        } else {
            0.0
        }
    }

    fn content_top(&self, window: &Window) -> f32 {
        window_frame::content_top(window)
    }

    fn wrap_window_frame(&self, content: AnyElement, style: WindowFrameStyle, window: &mut Window) -> AnyElement {
        window_frame::frame(content, style, window)
    }

    fn title_bar_handlers(&self, bar: Stateful<Div>, window: &Window) -> Stateful<Div> {
        window_frame::title_bar_handlers(bar, window)
    }

    fn window_buttons(&self, left: bool, style: WindowFrameStyle, window: &Window, cx: &App) -> Option<AnyElement> {
        window_frame::window_buttons(left, style, window, cx)
    }

    fn sync_native_menus(&self, menus: Vec<Menu>, cx: &mut App) {
        cx.set_menus(menus);
        install_window_menu();
    }

    fn update_native_menu_checks(&self, menus: &[Menu], _cx: &mut App) -> bool {
        update_menu_checks(menus)
    }

    fn github_stars_text(&self) -> Option<String> {
        None
    }

    fn pick_files(&self, spec: OpenSpec, cx: &mut App) -> Task<Result<Option<Vec<PickedFile>>, PlatformError>> {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: spec.multiple,
            prompt: Some(spec.prompt.into()),
        });
        cx.spawn(async move |_| match rx.await {
            Ok(Ok(Some(paths))) => Ok(Some(paths.into_iter().map(PickedFile::Path).collect())),
            Ok(Ok(None)) => Ok(None),
            Ok(Err(error)) => Err(PlatformError { message: error.to_string(), is_linux_portal_missing: OS == Os::Linux }),
            Err(_) => Ok(None),
        })
    }

    fn pick_save_target(&self, spec: SaveSpec, cx: &mut App) -> Task<Result<Option<SaveTarget>, PlatformError>> {
        let dir = dirs::desktop_dir().unwrap_or_else(|| PathBuf::from("."));
        let rx = cx.prompt_for_new_path(&dir, Some(&spec.file_name));
        cx.spawn(async move |_| match rx.await {
            Ok(Ok(Some(path))) => Ok(Some(SaveTarget::Path(path))),
            Ok(Ok(None)) => Ok(None),
            Ok(Err(error)) => Err(PlatformError { message: error.to_string(), is_linux_portal_missing: OS == Os::Linux }),
            Err(_) => Ok(None),
        })
    }

    fn read_clipboard(&self, cx: &mut App) -> Task<Option<ClipboardItem>> {
        Task::ready(cx.read_from_clipboard())
    }

    fn write_clipboard(&self, item: ClipboardItem, cx: &mut App) {
        cx.write_to_clipboard(item);
    }

    fn remember_copied_items(&self, _text: String, _items: Vec<flowie_core::Item>) {}

    fn cached_copied_items(&self, _text: &str) -> Option<Vec<flowie_core::Item>> {
        None
    }

    fn config_path(&self, db: Option<&Path>) -> PathBuf {
        match db.and_then(|p| p.parent()) {
            Some(dir) => dir.join("settings.json"),
            None => data_path().with_file_name("settings.json"),
        }
    }

    fn db_label(&self, db: Option<&Path>, fallback_in_memory: &str) -> String {
        db.map_or_else(|| fallback_in_memory.to_string(), |p| p.display().to_string())
    }

    fn settings_label(&self, path: &Path) -> String {
        path.display().to_string()
    }

    fn open_url(&self, url: &str, cx: &mut App) {
        cx.open_url(url);
    }

    fn reveal_in_file_manager(&self, path: &Path, cx: &mut App) {
        cx.reveal_path(path);
    }

    fn open_file(&self, path: &Path, cx: &mut App) {
        cx.open_with_system(path);
    }
}

/// The outline database: `FLOWIE_DB`, or `flowie.sqlite` in the platform's data folder.
pub fn data_path() -> PathBuf {
    match std::env::var_os("FLOWIE_DB") {
        Some(p) => PathBuf::from(p),
        None => data_dir().join("flowie.sqlite"),
    }
}

#[cfg(target_os = "macos")]
pub fn sandbox_container() -> Option<PathBuf> {
    let id = std::env::var("APP_SANDBOX_CONTAINER_ID").ok().filter(|s| !s.is_empty())?;
    let real_home = unsafe {
        let pw = libc::getpwuid(libc::getuid());
        if pw.is_null() || (*pw).pw_dir.is_null() {
            return None;
        }
        std::ffi::CStr::from_ptr((*pw).pw_dir).to_string_lossy().into_owned()
    };
    Some(PathBuf::from(real_home).join("Library/Containers").join(id).join("Data"))
}

#[cfg(not(target_os = "macos"))]
pub fn sandbox_container() -> Option<PathBuf> {
    None
}

pub fn data_dir() -> PathBuf {
    if let Some(container) = sandbox_container() {
        return container.join("Library/Application Support/Flowie");
    }
    let dir = match OS {
        Os::Mac => dirs::data_dir().map(|d| d.join("Flowie")),
        Os::Windows => dirs::data_local_dir().map(|d| d.join("Flowie")),
        Os::Linux | Os::Web => dirs::data_dir().map(|d| d.join("flowie")),
    };
    dir.unwrap_or_else(|| PathBuf::from("."))
}

pub fn executable() -> std::io::Result<PathBuf> {
    let exe = std::env::current_exe()?;
    if OS == Os::Linux {
        if let (Some(image), Some(mount)) = (std::env::var_os("APPIMAGE"), std::env::var_os("APPDIR")) {
            let image = PathBuf::from(image);
            if image.is_absolute() && exe.starts_with(mount) {
                return Ok(image);
            }
        }
    }
    Ok(exe)
}

pub fn choose_display(app: gpui::Application) -> gpui::Application {
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    if std::env::var_os("FLOWIE_X11").is_some_and(|v| !v.is_empty() && v != "0") {
        let x11 = gpui::GraphicalEnvironment { wayland_display: None, ..gpui::GraphicalEnvironment::detect() };
        return app.with_windowing(gpui::WindowingRequest::Windowed(x11));
    }
    app
}

pub fn full_user_name() -> String {
    #[cfg(unix)]
    {
        let gecos = unsafe {
            let pw = libc::getpwuid(libc::getuid());
            if pw.is_null() || (*pw).pw_gecos.is_null() {
                String::new()
            } else {
                std::ffi::CStr::from_ptr((*pw).pw_gecos).to_string_lossy().into_owned()
            }
        };
        let name = gecos.split(',').next().unwrap_or("").trim().to_string();
        if !name.is_empty() {
            return name;
        }
    }
    std::env::var("USER").or_else(|_| std::env::var("USERNAME")).unwrap_or_default()
}

pub fn os_version() -> String {
    #[cfg(target_os = "macos")]
    let version = std::process::Command::new("sw_vers")
        .arg("-productVersion")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|v| format!("macOS {}", v.trim()));
    #[cfg(target_os = "windows")]
    let version = {
        let v = windows_version::OsVersion::current();
        let release = match (v.major, v.build) {
            (10, b) if b >= 22000 => "Windows 11",
            (10, _) => "Windows 10",
            _ => "Windows",
        };
        Some(format!("{release} ({}.{}.{})", v.major, v.minor, v.build))
    };
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let version = std::fs::read_to_string("/etc/os-release")
        .ok()
        .and_then(|s| s.lines().find_map(|l| l.strip_prefix("PRETTY_NAME=")).map(|v| format!("Linux ({})", v.trim_matches('"'))));
    version.unwrap_or_else(|| match OS {
        Os::Mac => "macOS".into(),
        Os::Windows => "Windows".into(),
        Os::Linux | Os::Web => "Linux".into(),
    })
}

#[cfg(target_os = "macos")]
pub fn install_window_menu() {
    use objc2::{sel, MainThreadMarker, MainThreadOnly};
    use objc2_app_kit::{NSApplication, NSMenu, NSMenuItem};
    use objc2_foundation::NSString;

    let Some(mtm) = MainThreadMarker::new() else { return };
    let app = NSApplication::sharedApplication(mtm);
    let Some(bar) = app.mainMenu() else { return };
    let title = NSString::from_str(t!("menu.window.title"));
    let menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), &title);
    let items = [
        Some((t!("menu.window.minimize"), sel!(performMiniaturize:), "m")),
        Some((t!("menu.window.zoom"), sel!(performZoom:), "")),
        None,
        Some((t!("menu.window.bring_all_to_front"), sel!(arrangeInFront:), "")),
    ];
    for item in items {
        let item = match item {
            // A key equivalent defaults to ⌘ plus the key: Minimize is ⌘M.
            Some((label, action, key)) => unsafe {
                NSMenuItem::initWithTitle_action_keyEquivalent(
                    NSMenuItem::alloc(mtm),
                    &NSString::from_str(label),
                    Some(action),
                    &NSString::from_str(key),
                )
            },
            None => NSMenuItem::separatorItem(mtm),
        };
        menu.addItem(&item);
    }
    let entry = NSMenuItem::new(mtm);
    entry.setTitle(&title);
    entry.setSubmenu(Some(&menu));
    bar.insertItem_atIndex(&entry, (bar.numberOfItems() - 1).max(0));
    app.setWindowsMenu(Some(&menu));
}

#[cfg(not(target_os = "macos"))]
pub fn install_window_menu() {}

/// Sets each action item's checkmark in the installed main menu to match `menus`.
/// Bails out (returning `false`) as soon as the installed items stop matching.
#[cfg(target_os = "macos")]
fn update_menu_checks(menus: &[Menu]) -> bool {
    use gpui::MenuItem;
    use objc2::MainThreadMarker;
    use objc2_app_kit::{NSApplication, NSControlStateValueOff, NSControlStateValueOn};

    let Some(mtm) = MainThreadMarker::new() else { return false };
    let Some(bar) = NSApplication::sharedApplication(mtm).mainMenu() else { return false };
    for menu in menus {
        let submenu = (0..bar.numberOfItems())
            .filter_map(|i| bar.itemAtIndex(i))
            .find(|item| item.title().to_string() == menu.name.as_ref())
            .and_then(|item| item.submenu());
        let Some(submenu) = submenu else { return false };
        for (ix, item) in menu.items.iter().enumerate() {
            let MenuItem::Action { name, checked, .. } = item else { continue };
            let Some(native) = submenu.itemAtIndex(ix as isize) else { return false };
            if native.title().to_string() != name.as_ref() {
                return false;
            }
            native.setState(if *checked { NSControlStateValueOn } else { NSControlStateValueOff });
        }
    }
    true
}

#[cfg(not(target_os = "macos"))]
fn update_menu_checks(_menus: &[Menu]) -> bool {
    false
}
