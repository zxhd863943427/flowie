//! Browser (`wasm32-unknown-unknown`) application host via `gpui_web` + OPFS SQLite `memvfs`.

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use flowie_core::{images::ImageDir, BlockKind, Caret, NodeId, Tree, ROOT};
use flowie_doc::Workspace;
use gpui::{App, AppContext, AsyncApp, WeakEntity, WindowOptions};
use gpui_web::{CanvasFontFallback, WebBackendPreference, WebPlatform};
use http_client::HttpClient;
use serde::Serialize;
use wasm_bindgen::prelude::*;
use wasm_bindgen::JsCast;

use crate::commands::keymap::KeymapEngine;
use crate::commands::{builtin::register_builtins, install_commands, CommandHost, CommandRegistry, ShellRoute};
use crate::i18n::{self, t};
use crate::image::is_image_path;
use crate::pages::node_page::Target;
use crate::platform::web::{self, images, opfs};
use crate::platform::{self};
use crate::services::file_service::FileService;
use crate::share;
use crate::shell::app_shell::AppShell;
use crate::{components, Assets};

fn extract_font_buffers(array: &js_sys::Array) -> Vec<Cow<'static, [u8]>> {
    let mut fonts = Vec::with_capacity(array.length() as usize);
    for i in 0..array.length() {
        let buf = js_sys::Uint8Array::new(&array.get(i));
        if buf.byte_length() > 0 {
            fonts.push(Cow::Owned(buf.to_vec()));
        }
    }
    fonts
}

fn add_web_fonts(cx: &App, fonts: Vec<Cow<'static, [u8]>>) {
    if fonts.is_empty() {
        return;
    }
    if let Err(err) = cx.text_system().add_fonts(fonts) {
        opfs::web_error(&format!("flowie: failed to load web fonts: {err}"));
    }
}

fn zoom_from_location_hash() -> Option<NodeId> {
    let hash = web_sys::window()?.location().hash().ok()?;
    let raw = hash.strip_prefix('#').unwrap_or(&hash).trim();
    if raw.is_empty() {
        return Some(ROOT);
    }
    raw.parse::<NodeId>().ok()
}

fn attach_browser_listeners(shell: WeakEntity<AppShell>, cx: AsyncApp) {
    let Some(window) = web_sys::window() else { return };
    let Some(doc) = window.document() else { return };

    let dragover = Closure::<dyn FnMut(web_sys::DragEvent)>::new(|ev: web_sys::DragEvent| {
        if ev.data_transfer().is_some_and(|dt| dt.types().includes(&"Files".into(), 0)) {
            ev.prevent_default();
        }
    });
    let shell_drop = shell.clone();
    let cx_drop = cx.clone();
    let drop = Closure::<dyn FnMut(web_sys::DragEvent)>::new(move |ev: web_sys::DragEvent| {
        let Some(files) = ev.data_transfer().and_then(|dt| dt.files()) else { return };
        if files.length() == 0 {
            return;
        }
        ev.prevent_default();
        let mut list = Vec::with_capacity(files.length() as usize);
        for i in 0..files.length() {
            if let Some(f) = files.item(i) {
                list.push(f);
            }
        }
        let shell_inner = shell_drop.clone();
        let mut cx_inner = cx_drop.clone();
        wasm_bindgen_futures::spawn_local(async move {
            let mut items = Vec::with_capacity(list.len());
            for f in list {
                if let Ok(buf) = wasm_bindgen_futures::JsFuture::from(f.array_buffer()).await {
                    items.push((f.name(), js_sys::Uint8Array::new(&buf).to_vec()));
                }
            }
            if items.is_empty() {
                return;
            }
            let _ = shell_inner.update(&mut cx_inner, |s, cx| {
                if items.iter().all(|(n, _)| is_image_path(Path::new(n))) {
                    let bytes: Vec<Vec<u8>> = items.into_iter().map(|(_, b)| b).collect();
                    s.page_host.update(cx, |ph, cx| {
                        ph.node_page.update(cx, |np, cx| np.insert_images(bytes, None, None, cx));
                    });
                } else if items.len() == 1 && share::is_package(Path::new(&items[0].0)) {
                    let (name, bytes) = items.into_iter().next().unwrap();
                    s.open_package_bytes(name, bytes, cx);
                } else {
                    let docs: Vec<Vec<flowie_core::Item>> = items
                        .into_iter()
                        .filter_map(|(_, b)| String::from_utf8(b).ok())
                        .map(|text| flowie_core::io::parse_any(&text))
                        .collect();
                    let count: usize = docs.iter().map(|d| flowie_core::Item::count(d)).sum();
                    if count > 0 {
                        s.page_host.update(cx, |ph, cx| {
                            ph.node_page.update(cx, |np, cx| {
                                let zoom = np.zoom;
                                let editing = np.editing_node().filter(|id| *id != zoom);
                                np.session.update(cx, |sess, cx| {
                                    let (parent, index) = match editing {
                                        Some(id) => (sess.ws.tree.parent(id), sess.ws.tree.index_in_parent(id) + 1),
                                        None => (zoom, sess.ws.tree.children(zoom).len()),
                                    };
                                    let mut top = Vec::new();
                                    for d in docs {
                                        top.extend(sess.ws.tree.insert_items(parent, index + top.len(), &d));
                                    }
                                    sess.commit_structure(
                                        None,
                                        top.first().copied().map(|node| Caret::text(node, 0)),
                                        None,
                                        true,
                                        true,
                                        cx,
                                    );
                                });
                            });
                        });
                    }
                }
            });
        });
    });

    let shell_hash = shell.clone();
    let mut cx_hash = cx.clone();
    let hashchange = Closure::<dyn FnMut(web_sys::Event)>::new(move |_: web_sys::Event| {
        if let Some(id) = zoom_from_location_hash() {
            let _ = shell_hash.update(&mut cx_hash, |s, cx| {
                s.overlays.update(cx, |ov, cx| ov.clear(None, cx));
                s.page_host.update(cx, |ph, cx| {
                    ph.navigate(crate::pages::PageRoute::Node(id), None, cx);
                });
                s.sync_cached_page_state(cx);
                cx.notify();
            });
        }
    });

    let shell_hide = shell.clone();
    let mut cx_hide = cx.clone();
    let pagehide = Closure::<dyn FnMut(web_sys::Event)>::new(move |_: web_sys::Event| {
        let _ = shell_hide.update(&mut cx_hide, |s, cx| {
            let _ = s.flush(cx);
        });
        opfs::flush_db_to_opfs();
    });

    let shell_vis = shell.clone();
    let mut cx_vis = cx.clone();
    let doc_vis = doc.clone();
    let vischange = Closure::<dyn FnMut(web_sys::Event)>::new(move |_: web_sys::Event| {
        if doc_vis.hidden() {
            let _ = shell_vis.update(&mut cx_vis, |s, cx| {
                let _ = s.flush(cx);
            });
            opfs::flush_db_to_opfs();
        }
    });

    let _ = doc.add_event_listener_with_callback("dragover", dragover.as_ref().unchecked_ref());
    let _ = doc.add_event_listener_with_callback("drop", drop.as_ref().unchecked_ref());
    let _ = window.add_event_listener_with_callback("hashchange", hashchange.as_ref().unchecked_ref());
    let _ = window.add_event_listener_with_callback("pagehide", pagehide.as_ref().unchecked_ref());
    let _ = doc.add_event_listener_with_callback("visibilitychange", vischange.as_ref().unchecked_ref());

    dragover.forget();
    drop.forget();
    hashchange.forget();
    pagehide.forget();
    vischange.forget();

    let inspect = Closure::<dyn Fn() -> String>::new(move || {
        #[derive(Serialize)]
        struct InspectRow {
            id: String,
            text: String,
            depth: usize,
            completed: bool,
            kind: &'static str,
        }
        #[derive(Serialize)]
        struct InspectState {
            #[serde(rename = "hasOpfs")]
            has_opfs: bool,
            #[serde(rename = "macLike")]
            mac_like: bool,
            #[serde(rename = "nodeCount")]
            node_count: usize,
            #[serde(rename = "zoomId")]
            zoom_id: String,
            #[serde(rename = "syncTitle")]
            sync_title: String,
            #[serde(rename = "tutorialCount")]
            tutorial_count: usize,
            #[serde(rename = "editTarget")]
            edit_target: Option<String>,
            #[serde(rename = "editText")]
            edit_text: Option<String>,
            rows: Vec<InspectRow>,
        }
        shell
            .read_with(&cx, |s, cx| {
                let sess = s.session.read(cx);
                let cfg = s.config.read(cx).config();
                let ph = s.page_host.read(cx);
                let np = ph.node_page.read(cx);
                let flat = flowie_core::flatten(&sess.ws.tree, np.zoom, &np.view_options(cx));
                let tutorial_count = sess
                    .ws
                    .tree
                    .children(ROOT)
                    .iter()
                    .filter(|&&id| {
                        let t = sess.ws.tree.get(id).map_or("", |n| n.text.as_str());
                        t.contains("Flowie tutorial") || t.contains("Flowie 教程")
                    })
                    .count();
                let edit_target = np.edit.as_ref().map(|e| match e.target {
                    Target::Text(id) => format!("text:{id}"),
                    Target::Note(id) => format!("note:{id}"),
                });
                let edit_text = np.edit.as_ref().map(|e| match e.target {
                    Target::Text(id) => sess.ws.tree.get(id).map(|n| n.text.clone()).unwrap_or_default(),
                    Target::Note(id) => sess.ws.tree.get(id).map(|n| n.note.clone()).unwrap_or_default(),
                });
                let rows = flat
                    .into_iter()
                    .filter_map(|r| {
                        let n = sess.ws.tree.get(sess.ws.tree.source(r.id))?;
                        let kind = match n.kind {
                            BlockKind::Bullet => "bullet",
                            BlockKind::H1 => "h1",
                            BlockKind::H2 => "h2",
                            BlockKind::H3 => "h3",
                            BlockKind::Paragraph => "paragraph",
                            BlockKind::Todo => "todo",
                            BlockKind::Numbered => "numbered",
                            BlockKind::Quote => "quote",
                            BlockKind::Code => "code",
                            BlockKind::Image => "image",
                        };
                        Some(InspectRow {
                            id: r.id.to_string(),
                            text: n.text.clone(),
                            depth: r.depth as usize,
                            completed: n.completed,
                            kind,
                        })
                    })
                    .collect();
                let state = InspectState {
                    has_opfs: opfs::js_has_opfs(),
                    mac_like: platform::create_host().capabilities().shortcut_os == platform::Os::Mac,
                    node_count: sess.ws.tree.len(),
                    zoom_id: np.zoom.to_string(),
                    sync_title: sess.sync_status(&cfg.sync).title,
                    tutorial_count,
                    edit_target,
                    edit_text,
                    rows,
                };
                serde_json::to_string(&state).unwrap_or_default()
            })
            .unwrap_or_default()
    });
    let _ = js_sys::Reflect::set(&window, &"__flowieInspect".into(), inspect.as_ref().unchecked_ref());
    inspect.forget();
}

/// Post the database to the OPFS worker now, rather than once commits pause.
#[wasm_bindgen]
pub fn flush_flowie_db() {
    opfs::flush_db_to_opfs();
}

#[wasm_bindgen]
pub fn start_flowie(boot_fonts: js_sys::Array, deferred_fonts: Option<js_sys::Promise>) {
    let initial_fonts = extract_font_buffers(&boot_fonts);
    drop(boot_fonts);
    gpui_platform::web_init();

    opfs::init_sqlite_and_import_db();
    images::preload();

    let (save_err_tx, save_err_rx) = futures::channel::mpsc::unbounded::<Option<String>>();
    let mut load_error = None;
    let err_tx = save_err_tx.clone();
    let (ws, db_path, meta) = match Workspace::open(Path::new(opfs::DB_NAME), ImageDir::new(PathBuf::from("images")), move |status| {
        let _ = err_tx.unbounded_send(status);
    }) {
        Ok((mut ws, meta)) => {
            ws.image_dir = None;
            opfs::install_commit_hook(ws.writer.as_ref());
            (ws, Some(PathBuf::from(opfs::DB_NAME)), meta)
        }
        Err(err) => {
            opfs::web_error(&format!("flowie: could not load web database: {err}"));
            load_error = Some(err);
            (Workspace::new(Tree::new()), None, Vec::new())
        }
    };

    let host_platform = platform::create_host();
    let config_path = host_platform.config_path(db_path.as_deref());
    let config = FileService::load_config_sync(&config_path);
    i18n::set(&config.language);

    let load_error =
        load_error.map(|e| if e.is_too_new() { t!("outline.db_too_new").to_string() } else { t!("outline.load_error", error = e) });

    let web_plat = WebPlatform::new_with_backend_and_font_fallback(false, WebBackendPreference::Auto, CanvasFontFallback::EmojiAndCjk);
    let http_client: Arc<dyn HttpClient> = Arc::new(web_plat.fetch_http_client());
    let app = gpui::Application::with_platform(Rc::new(web_plat)).with_http_client(http_client).with_assets(Assets);

    app.run(move |cx: &mut App| {
        add_web_fonts(cx, initial_fonts);
        components::prompt::install(cx);

        platform::install_platform(host_platform.clone(), cx);
        let mut reg = CommandRegistry::new();
        register_builtins(&mut reg);
        install_commands(reg, cx);
        mathglyph::load_fonts(cx);
        KeymapEngine::install(&config, host_platform.as_ref(), cx);

        let shell =
            cx.new(|cx| AppShell::new(ws, db_path, meta, config_path, config, load_error, Some(save_err_tx), save_err_rx, false, cx));
        opfs::flush_db_to_opfs();

        let shell_for_win = shell.clone();
        if let Ok(handle) = cx.open_window(WindowOptions::default(), move |_, _| shell_for_win) {
            let _ = handle.update(cx, |s, window, cx| {
                s.attach_window(window, cx);
                if let Some(id) = zoom_from_location_hash() {
                    if id != s.current_zoom() {
                        s.navigate(ShellRoute::Node(id), window, cx);
                    }
                }
            });
        }

        attach_browser_listeners(shell.downgrade(), cx.to_async());
        if let Some(promise) = deferred_fonts {
            let shell_fonts = shell.downgrade();
            let mut cx_fonts = cx.to_async();
            wasm_bindgen_futures::spawn_local(async move {
                match wasm_bindgen_futures::JsFuture::from(promise).await {
                    Ok(val) => {
                        let fonts = extract_font_buffers(&js_sys::Array::from(&val));
                        let _ = shell_fonts.update(&mut cx_fonts, |s, cx| {
                            add_web_fonts(cx, fonts);
                            s.page_host.update(cx, |ph, cx| {
                                ph.node_page.update(cx, |np, cx| {
                                    np.heights.invalidate_fonts();
                                    cx.notify();
                                });
                            });
                            cx.notify();
                        });
                    }
                    Err(err) => {
                        opfs::web_error(&format!("flowie: failed to fetch deferred web fonts: {err:?}"));
                    }
                }
            });
        }
        let shell_stars = shell.downgrade();
        let mut cx_stars = cx.to_async();
        web::start_stars_fetch(cx.http_client(), move || {
            let _ = shell_stars.update(&mut cx_stars, |_, cx| cx.notify());
        });
    });
}
