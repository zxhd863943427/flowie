//! Browser (`gpui_web`) platform implementation.

pub mod images;
pub mod opfs;

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use gpui::{AnyElement, App, ClipboardItem, Div, Menu, Stateful, Task, Window};
use http_client::http::Request;
use http_client::{AsyncBody, HttpClient};
use wasm_bindgen::prelude::*;
use wasm_bindgen::JsCast;

use crate::i18n::t;
use crate::platform::{
    web_os_from_ua, OpenSpec, Os, PickedFile, PlatformCapabilities, PlatformError, PlatformHost, SaveSpec, SaveTarget, UpdateKind,
    WindowFrameStyle, MONO_FONT,
};

thread_local! {
    static COPIED_ITEMS: RefCell<Option<(String, Vec<flowie_core::Item>)>> = const { RefCell::new(None) };
    static GITHUB_STARS: Cell<Option<u64>> = const { Cell::new(None) };
}

const GITHUB_API_URL: &str = "https://api.github.com/repos/wesleyel/flowie";
const STARS_STORAGE_KEY: &str = "flowie.stars";
const STARS_FRESH_MS: f64 = 6.0 * 60.0 * 60.0 * 1000.0;

#[derive(serde::Serialize, serde::Deserialize)]
struct KeptStars {
    stars: u64,
    at: f64,
}

fn read_kept_stars() -> Option<KeptStars> {
    let storage = web_sys::window()?.local_storage().ok().flatten()?;
    let raw = storage.get_item(STARS_STORAGE_KEY).ok().flatten()?;
    serde_json::from_str::<KeptStars>(&raw).ok()
}

pub fn web_os() -> Os {
    static WEB_OS: std::sync::OnceLock<Os> = std::sync::OnceLock::new();
    *WEB_OS.get_or_init(|| {
        let Some(win) = web_sys::window() else { return Os::Linux };
        let nav = win.navigator();
        let ua = nav.user_agent().unwrap_or_default();
        let uad_platform = js_sys::Reflect::get(nav.as_ref(), &"userAgentData".into())
            .ok()
            .and_then(|uad| js_sys::Reflect::get(&uad, &"platform".into()).ok())
            .and_then(|v| v.as_string())
            .unwrap_or_default();
        let nav_platform = nav.platform().unwrap_or_default();
        web_os_from_ua(&ua, &uad_platform, &nav_platform)
    })
}

pub fn is_official_host() -> bool {
    let Some(host) = web_sys::window().and_then(|w| w.location().hostname().ok()) else {
        return false;
    };
    let host = host.to_ascii_lowercase();
    host == "flowie.org" || host.ends_with(".flowie.org")
}

pub fn is_mac_like() -> bool {
    web_os() == Os::Mac
}

pub fn key_os() -> Os {
    web_os()
}

pub struct WebPlatformHost {
    caps: PlatformCapabilities,
}

impl Default for WebPlatformHost {
    fn default() -> Self {
        Self::new()
    }
}

impl WebPlatformHost {
    pub fn new() -> Self {
        let caps = PlatformCapabilities {
            os: Os::Web,
            shortcut_os: web_os(),
            menu_bar_in_window: true,
            supports_icloud: false,
            supports_local_mcp: false,
            supports_reveal_in_file_manager: false,
            supports_system_tray: false,
            supports_global_hotkey: false,
            supports_close_action_setting: false,
            supports_window_frame: false,
            update_kind: if is_official_host() { UpdateKind::Web } else { UpdateKind::None },
            mono_font: MONO_FONT,
            os_display_name: "Browser",
            file_manager_name: t!("settings.about.file_manager_other"),
            show_web_header_links: true,
        };
        Self { caps }
    }
}

pub fn create_host() -> Rc<dyn PlatformHost> {
    Rc::new(WebPlatformHost::new())
}

impl PlatformHost for WebPlatformHost {
    fn capabilities(&self) -> &PlatformCapabilities {
        &self.caps
    }

    fn os_version(&self) -> String {
        format!(
            "Web ({})",
            match web_os() {
                Os::Mac => "macOS",
                Os::Windows => "Windows",
                _ => "Linux",
            }
        )
    }

    fn full_user_name(&self) -> String {
        String::new()
    }

    fn binding_context(&self, id: &str, default_ctx: Option<&str>) -> Option<std::borrow::Cow<'static, str>> {
        if id == "paste" && default_ctx == Some("Outline") {
            Some(std::borrow::Cow::Borrowed("Outline && !editing"))
        } else {
            default_ctx.map(|s| std::borrow::Cow::Owned(s.to_string()))
        }
    }

    fn menu_bar_height(&self) -> f32 {
        28.0
    }

    fn content_top(&self, _window: &Window) -> f32 {
        0.0
    }

    fn wrap_window_frame(&self, content: AnyElement, _style: WindowFrameStyle, _window: &mut Window) -> AnyElement {
        content
    }

    fn title_bar_handlers(&self, bar: Stateful<Div>, _window: &Window) -> Stateful<Div> {
        bar
    }

    fn window_buttons(&self, _left: bool, _style: WindowFrameStyle, _window: &Window, _cx: &App) -> Option<AnyElement> {
        None
    }

    fn sync_native_menus(&self, menus: Vec<Menu>, cx: &mut App) {
        cx.set_menus(menus);
    }

    fn github_stars_text(&self) -> Option<String> {
        let count = GITHUB_STARS.with(|cell| {
            if cell.get().is_none() {
                if let Some(kept) = read_kept_stars() {
                    cell.set(Some(kept.stars));
                }
            }
            cell.get()
        })?;
        if count >= 10_000 {
            Some(format!("{}k", (count as f64 / 1000.0).round() as u64))
        } else if count >= 1000 {
            let s = format!("{:.1}", count as f64 / 1000.0);
            Some(format!("{}k", s.strip_suffix(".0").unwrap_or(&s)))
        } else {
            Some(count.to_string())
        }
    }

    fn pick_files(&self, spec: OpenSpec, cx: &mut App) -> Task<Result<Option<Vec<PickedFile>>, PlatformError>> {
        let Some(doc) = web_sys::window().and_then(|w| w.document()) else {
            return Task::ready(Ok(None));
        };
        let Ok(el) = doc.create_element("input") else {
            return Task::ready(Ok(None));
        };
        let Ok(input) = el.dyn_into::<web_sys::HtmlInputElement>() else {
            return Task::ready(Ok(None));
        };
        input.set_type("file");
        input.set_accept(spec.accept);
        input.set_multiple(spec.multiple);

        let (tx, rx) = futures::channel::oneshot::channel::<Vec<(String, Vec<u8>)>>();
        let tx = Rc::new(RefCell::new(Some(tx)));

        let input_for_change = input.clone();
        let tx_change = Rc::clone(&tx);
        let on_change = Closure::<dyn FnMut(web_sys::Event)>::new(move |_: web_sys::Event| {
            let Some(files) = input_for_change.files() else {
                if let Some(tx) = tx_change.borrow_mut().take() {
                    let _ = tx.send(Vec::new());
                }
                return;
            };
            let mut selected = Vec::new();
            for i in 0..files.length() {
                if let Some(f) = files.item(i) {
                    selected.push(f);
                }
            }
            let tx_inner = Rc::clone(&tx_change);
            wasm_bindgen_futures::spawn_local(async move {
                let mut out = Vec::with_capacity(selected.len());
                for file in selected {
                    if let Ok(buf) = wasm_bindgen_futures::JsFuture::from(file.array_buffer()).await {
                        out.push((file.name(), js_sys::Uint8Array::new(&buf).to_vec()));
                    }
                }
                if let Some(tx) = tx_inner.borrow_mut().take() {
                    let _ = tx.send(out);
                }
            });
        });

        let tx_cancel = Rc::clone(&tx);
        let on_cancel = Closure::<dyn FnMut(web_sys::Event)>::new(move |_: web_sys::Event| {
            if let Some(tx) = tx_cancel.borrow_mut().take() {
                let _ = tx.send(Vec::new());
            }
        });

        let _ = input.add_event_listener_with_callback("change", on_change.as_ref().unchecked_ref());
        let _ = input.add_event_listener_with_callback("cancel", on_cancel.as_ref().unchecked_ref());
        input.click();

        cx.spawn(async move |_| {
            let _keep = (on_change, on_cancel, input);
            match rx.await {
                Ok(files) if !files.is_empty() => {
                    Ok(Some(files.into_iter().map(|(name, bytes)| PickedFile::Bytes { name, bytes }).collect()))
                }
                _ => Ok(None),
            }
        })
    }

    fn pick_save_target(&self, spec: SaveSpec, _cx: &mut App) -> Task<Result<Option<SaveTarget>, PlatformError>> {
        Task::ready(Ok(Some(SaveTarget::Download { file_name: spec.file_name, mime: spec.mime })))
    }

    fn read_clipboard(&self, cx: &mut App) -> Task<Option<ClipboardItem>> {
        let task = cx.read_from_clipboard_async();
        cx.spawn(async move |_| task.await.ok().flatten())
    }

    fn write_clipboard(&self, item: ClipboardItem, cx: &mut App) {
        cx.write_to_clipboard(item);
    }

    fn remember_copied_items(&self, text: String, items: Vec<flowie_core::Item>) {
        COPIED_ITEMS.with(|cell| {
            *cell.borrow_mut() = Some((text, items));
        });
    }

    fn cached_copied_items(&self, text: &str) -> Option<Vec<flowie_core::Item>> {
        COPIED_ITEMS.with(|cell| cell.borrow().as_ref().filter(|(saved, _)| saved == text).map(|(_, items)| items.clone()))
    }

    fn config_path(&self, _db: Option<&Path>) -> PathBuf {
        PathBuf::from("localStorage")
    }

    fn db_label(&self, db: Option<&Path>, fallback_in_memory: &str) -> String {
        match db {
            Some(_) => "OPFS (flowie.sqlite)".to_string(),
            None => fallback_in_memory.to_string(),
        }
    }

    fn settings_label(&self, _path: &Path) -> String {
        "localStorage".to_string()
    }

    fn open_url(&self, url: &str, cx: &mut App) {
        cx.open_url(url);
    }

    fn reveal_in_file_manager(&self, _path: &Path, _cx: &mut App) {}
}

pub fn download_bytes(filename: &str, bytes: &[u8], mime: &str) -> Result<(), String> {
    let window = web_sys::window().ok_or("no window")?;
    let doc = window.document().ok_or("no document")?;
    let array = js_sys::Array::new();
    let uint8 = js_sys::Uint8Array::from(bytes);
    array.push(&uint8.buffer());
    let props = web_sys::BlobPropertyBag::new();
    props.set_type(mime);
    let blob = web_sys::Blob::new_with_buffer_source_sequence_and_options(&array, &props).map_err(|e| format!("{e:?}"))?;
    let url = web_sys::Url::create_object_url_with_blob(&blob).map_err(|e| format!("{e:?}"))?;
    let anchor: web_sys::HtmlAnchorElement =
        doc.create_element("a").map_err(|e| format!("{e:?}"))?.dyn_into().map_err(|e| format!("{e:?}"))?;
    anchor.set_href(&url);
    anchor.set_download(filename);
    anchor.click();
    let url_to_revoke = url.clone();
    let revoke = Closure::once(move || {
        let _ = web_sys::Url::revoke_object_url(&url_to_revoke);
    });
    let _ = window.set_timeout_with_callback_and_timeout_and_arguments_0(revoke.as_ref().unchecked_ref(), 1000);
    revoke.forget();
    Ok(())
}

pub fn start_stars_fetch(http: Arc<dyn HttpClient>, on_done: impl FnOnce() + 'static) {
    let now = js_sys::Date::now();
    if let Some(kept) = read_kept_stars() {
        GITHUB_STARS.with(|cell| cell.set(Some(kept.stars)));
        if kept.at > now - STARS_FRESH_MS {
            return;
        }
    }
    wasm_bindgen_futures::spawn_local(async move {
        use futures::AsyncReadExt as _;
        let Ok(req) = Request::get(GITHUB_API_URL).header("Accept", "application/vnd.github+json").body(AsyncBody::empty()) else {
            return;
        };
        let Ok(resp) = http.send(req).await else { return };
        if !(200..300).contains(&resp.status().as_u16()) {
            return;
        }
        let mut bytes = Vec::new();
        if resp.into_body().read_to_end(&mut bytes).await.is_err() {
            return;
        }
        #[derive(serde::Deserialize)]
        struct Repo {
            stargazers_count: Option<u64>,
        }
        let Ok(repo) = serde_json::from_slice::<Repo>(&bytes) else { return };
        let Some(stars) = repo.stargazers_count else { return };
        GITHUB_STARS.with(|cell| cell.set(Some(stars)));
        if let Some(storage) = web_sys::window().and_then(|w| w.local_storage().ok().flatten()) {
            if let Ok(json) = serde_json::to_string(&KeptStars { stars, at: js_sys::Date::now() }) {
                let _ = storage.set_item(STARS_STORAGE_KEY, &json);
            }
        }
        on_done();
    });
}
