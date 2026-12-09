//! Window lifecycle, close/quit, deferred window operations, and menu/mouse dispatch for `AppShell`.

use gpui::{prelude::*, App, Context, MouseButton, NavigationDirection, Window};

use super::{AppShell, PendingWindowOp};
use crate::command_schema::DispatchTarget;
use crate::commands::dispatcher::CommandDispatcher;
use crate::commands::keymap::{self, KeymapEngine};
use crate::commands::{commands, CommandHost, ShellRoute};
use crate::config::{decide_close, CloseDecision};
use crate::i18n::t;
use crate::overlays::close_dialog::CloseDialog;
use crate::overlays::context_menu::BulletContextMenu;
use crate::overlays::format_menu::FormatMenu;
use crate::overlays::image_preview::ImagePreviewModal;
#[cfg(feature = "debug-api")]
use crate::overlays::palette::PaletteModal;
use crate::overlays::update_dialog::UpdateDialog;
use crate::platform;
use crate::share::export::PackageExportModal;
use crate::share::import::PackageImportModal;
use crate::shell::menu_bar::MenuBarAction;

impl AppShell {
    pub fn attach_window(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.window_handle = Some(window.window_handle());
        self.menu_bar.close();
        self.overlays.update(cx, |ov, cx| {
            ov.clear(Some(window), cx);
        });
        self.page_host.update(cx, |ph, cx| {
            ph.focus_active(window, cx);
        });
        self.sync_cached_page_state(cx);

        let subs = vec![
            cx.observe_window_bounds(window, |this, window, cx| {
                this.window_state.bounds_changed(window, cx);
            }),
            cx.observe_window_activation(window, |this, window, cx| {
                if window.is_window_active() {
                    this.record_whats_new_if_pending(cx);
                    this.session.update(cx, |s, cx| s.pump_sync(cx));
                } else {
                    cx.stop_active_drag(window);
                }
            }),
            cx.observe_window_appearance(window, |_this, _window, cx| {
                cx.notify();
            }),
        ];
        self.window_state.attach(window, cx, subs);
        self.sync_window_title_and_menus(window, cx);
        cx.notify();
    }

    pub fn handle_window_close(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let plat = platform::host(cx);
        let action = self.config.read(cx).config().close_action;
        match decide_close(plat.capabilities().os, action, self.window_state.tray_available()) {
            CloseDecision::HideToTray => {
                if let Err(err) = self.flush(cx) {
                    self.save_error = Some(err);
                    cx.notify();
                    return false;
                }
                self.window_handle = None;
                true
            }
            CloseDecision::Quit => {
                if self.flush(cx).is_ok() {
                    self.window_handle = None;
                    if !self.keep_alive_on_close {
                        cx.quit();
                    }
                    true
                } else {
                    cx.notify();
                    false
                }
            }
            CloseDecision::Ask => {
                let dlg = cx.new(|cx| CloseDialog::new(window, cx));
                self.overlays.update(cx, |ov, cx| ov.push_close_dialog(dlg, cx));
                cx.notify();
                false
            }
        }
    }

    pub fn request_quit(&mut self, window: &mut Window, cx: &mut App) -> bool {
        match self.flush(cx) {
            Ok(()) => true,
            Err(err) => {
                self.save_error = Some(err.clone());
                let detail = t!("outline.quit_unsaved_detail", error = err);
                let answer = window.prompt(
                    gpui::PromptLevel::Critical,
                    t!("outline.quit_unsaved"),
                    Some(&detail),
                    &[gpui::PromptButton::cancel(t!("outline.keep_open")), gpui::PromptButton::new(t!("outline.quit_without_saving"))],
                    cx,
                );
                cx.spawn(async move |cx| {
                    if matches!(answer.await, Ok(1)) {
                        cx.update(|cx| cx.quit());
                    }
                })
                .detach();
                false
            }
        }
    }

    pub(super) fn sync_native_menus_if_needed(&mut self, cx: &mut App) {
        let plat = platform::host(cx);
        let reg = commands(cx);
        let (menus, sig) = KeymapEngine::build_native_menus(plat.as_ref(), &reg, Some(self), cx);
        match &self.last_menu_signature {
            Some(last) if *last == sig => return,
            // Only checkmarks changed: flip them in place so the menu bar doesn't flash.
            Some(last) if last.same_layout(&sig) && plat.update_native_menu_checks(&menus, cx) => {}
            _ => plat.sync_native_menus(menus, cx),
        }
        self.last_menu_signature = Some(sig);
    }

    pub(super) fn sync_window_title_and_menus(&mut self, window: &mut Window, cx: &mut App) {
        self.sync_cached_page_state(cx);
        let title = self.page_host.read(cx).title(cx);
        if title != self.last_title {
            self.last_title = title.clone();
            window.set_window_title(&title);
        }
        self.sync_native_menus_if_needed(cx);
    }

    pub(super) fn flush_pending_window_ops(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        while !self.pending_ops.is_empty() {
            let ops = std::mem::take(&mut self.pending_ops);
            for op in ops {
                self.exec_window_op(op, window, cx);
            }
        }
        self.sync_cached_page_state(cx);
    }

    pub(super) fn exec_window_op(&mut self, op: PendingWindowOp, window: &mut Window, cx: &mut Context<Self>) {
        match op {
            PendingWindowOp::Navigate(route) => {
                self.navigate(route, window, cx);
            }
            PendingWindowOp::OpenPalette(req) => {
                self.open_palette(req, window, cx);
            }
            #[cfg(feature = "debug-api")]
            PendingWindowOp::OpenPaletteWithQuery { mode, query } => {
                let modal = cx.new(|cx| PaletteModal::new(mode, self.session.clone(), window, cx));
                if !query.is_empty() {
                    modal.update(cx, |m, cx| {
                        m.query_field.update(cx, |f, cx| f.set_text(query, false, cx));
                        m.refresh(cx);
                    });
                }
                self.overlays.update(cx, |ov, cx| ov.push_palette(modal, true, cx));
            }
            #[cfg(feature = "debug-api")]
            PendingWindowOp::InlineConfirm => {
                self.page_host.update(cx, |ph, cx| {
                    ph.node_page.update(cx, |np, cx| {
                        np.inline_confirm(None, window, cx);
                    });
                });
            }
            PendingWindowOp::OpenOverlay(req) => {
                self.open_overlay(req, window, cx);
            }
            PendingWindowOp::OpenContextMenu { anchor, root, ids } => {
                let sess = self.page_host.read(cx).active_session(cx);
                let menu = cx.new(|cx| BulletContextMenu::new(sess, self.config.clone(), anchor, root, ids, window, cx));
                self.overlays.update(cx, |ov, cx| ov.push_context_menu(menu, cx));
            }
            PendingWindowOp::OpenFormatMenu { anchor, sel } => {
                let has_sel = sel.start != sel.end;
                let menu = cx.new(|cx| FormatMenu::new(self.config.clone(), anchor, has_sel, window, cx));
                self.overlays.update(cx, |ov, cx| ov.push_format_menu(menu, cx));
            }
            PendingWindowOp::ShowImagePreview { key, node } => {
                let sess = self.page_host.read(cx).active_session(cx);
                let modal = cx.new(|cx| {
                    let mut m = ImagePreviewModal::new(sess, key, window, cx);
                    m.node = node;
                    m
                });
                self.overlays.update(cx, |ov, cx| ov.push_image_preview(modal, cx));
            }
            PendingWindowOp::OpenPackageImport(prepared) => {
                let modal = cx.new(|cx| PackageImportModal::new(prepared, self.session.clone(), window, cx));
                self.overlays.update(cx, |ov, cx| ov.push_import_package(modal, cx));
            }
            PendingWindowOp::Dispatch(target) => {
                if let Err(err) = CommandDispatcher::dispatch(&target, self, window, cx) {
                    self.show_toast(err, cx);
                }
            }
            PendingWindowOp::ApplyPaletteChoice { mode, choice } => {
                self.apply_palette_choice(mode, choice, window, cx);
            }
            PendingWindowOp::CalendarOpenDay(date) => {
                let id = self.session.update(cx, |s, cx| s.open_day(&date, cx));
                self.navigate(ShellRoute::Node(id), window, cx);
            }
            PendingWindowOp::CalendarSearchDate(date) => {
                let zoom = self.page_host.read(cx).current_zoom(cx);
                self.navigate(ShellRoute::Node(zoom), window, cx);
                self.page_host.update(cx, |ph, cx| {
                    ph.node_page.update(cx, |np, cx| np.search_for(&format!("date:{date}"), window, cx));
                });
            }
            PendingWindowOp::JumpToTemplate(id) => {
                let target = {
                    let s = self.session.read(cx);
                    let src = s.ws.tree.source(id);
                    s.ws.tree.contains(src).then(|| (src, s.ws.tree.has_children(src), s.ws.tree.parent(src)))
                };
                if let Some((src, has_kids, parent)) = target {
                    if has_kids {
                        self.navigate(ShellRoute::Node(src), window, cx);
                    } else {
                        self.page_host.update(cx, |ph, cx| {
                            ph.focus_restore_and_open(parent, src, Some(window), cx);
                        });
                        self.sync_cached_page_state(cx);
                    }
                }
            }
            PendingWindowOp::ContextMenu(ev) => {
                self.apply_context_menu_event(ev, window, cx);
            }
            PendingWindowOp::OpenExportPackage(roots) => {
                let sess = self.page_host.read(cx).active_session(cx);
                let zoom = self.page_host.read(cx).active_zoom(cx);
                if let Some(entity) = PackageExportModal::open(roots, zoom, sess, self.config.clone(), window, cx) {
                    self.overlays.update(cx, |ov, cx| ov.push_export_package(entity, cx));
                } else {
                    self.show_toast(t!("toast.nothing_to_export").to_string(), cx);
                }
            }
            #[cfg(feature = "debug-api")]
            PendingWindowOp::OpenExportPackageConfigured { roots, description, include_completed } => {
                let zoom = self.page_host.read(cx).current_zoom(cx);
                if let Some(entity) = PackageExportModal::open(roots, zoom, self.session.clone(), self.config.clone(), window, cx) {
                    entity.update(cx, |m, cx| {
                        if let Some(desc) = description {
                            m.desc_field.update(cx, |f, cx| f.set_text(desc, false, cx));
                            m.recompute(cx);
                        }
                        if let Some(inc) = include_completed {
                            m.set_include_completed(inc, cx);
                        }
                    });
                    self.overlays.update(cx, |ov, cx| ov.push_export_package(entity, cx));
                } else {
                    self.show_toast(t!("toast.nothing_to_export").to_string(), cx);
                }
            }
            PendingWindowOp::PromptSaveExport { file_name, mime, bytes, extra_images } => {
                self.spawn_save_export(file_name, mime, bytes, extra_images, cx);
            }
            PendingWindowOp::OpenUpdateDialog(release) => {
                if !self.overlays.read(cx).is_update_dialog_open() {
                    let modal = cx.new(|cx| {
                        UpdateDialog::new(
                            self.updater.clone(),
                            release,
                            crate::pages::whats_new::running_version(),
                            self.config.clone(),
                            window,
                            cx,
                        )
                    });
                    self.overlays.update(cx, |ov, cx| ov.push_update_dialog(modal, cx));
                }
            }
            PendingWindowOp::RestorePageFocus => {
                self.page_host.update(cx, |ph, cx| ph.focus_active(window, cx));
            }
        }
    }

    pub(super) fn on_dispatch_action(&mut self, action: &DispatchTarget, window: &mut Window, cx: &mut Context<Self>) {
        if action.target.simple_command_id() == Some("window.close") {
            if self.handle_window_close(window, cx) {
                window.remove_window();
            }
            return;
        }
        if let Err(err) = CommandDispatcher::dispatch(&action.target, self, window, cx) {
            self.show_toast(err, cx);
        }
        self.sync_window_title_and_menus(window, cx);
        cx.notify();
    }

    pub(super) fn handle_global_mouse_nav(&mut self, button: MouseButton, window: &mut Window, cx: &mut Context<Self>) {
        let dir = match button {
            MouseButton::Navigate(NavigationDirection::Back) => NavigationDirection::Back,
            MouseButton::Navigate(NavigationDirection::Forward) => NavigationDirection::Forward,
            _ => return,
        };
        if self.page_host.update(cx, |ph, cx| ph.try_capture_settings_mouse(dir, cx)) {
            cx.stop_propagation();
            return;
        }
        let mouse_btn = match dir {
            NavigationDirection::Back => crate::command_schema::MouseNavButton::MouseBack,
            NavigationDirection::Forward => crate::command_schema::MouseNavButton::MouseForward,
        };
        let snap = self.context_snapshot(window, cx);
        let cfg = self.config.read(cx).config().clone();
        if let Some(target) = keymap::resolve_mouse_target(mouse_btn, &cfg, &snap) {
            cx.stop_propagation();
            let _ = CommandDispatcher::dispatch(&target, self, window, cx);
            self.sync_window_title_and_menus(window, cx);
            cx.notify();
        }
    }

    pub(super) fn handle_menu_bar_action(&mut self, act: MenuBarAction, window: &mut Window, cx: &mut Context<Self>) {
        match act {
            MenuBarAction::ToggleMenu(ix) => {
                self.overlays.update(cx, |ov, cx| {
                    ov.clear(Some(window), cx);
                });
                self.menu_bar.open = if self.menu_bar.open == Some(ix) { None } else { Some(ix) };
                self.menu_bar.scroll = gpui::ScrollHandle::new();
                cx.notify();
            }
            MenuBarAction::HoverMenu(ix) => {
                if self.menu_bar.open.is_some() && self.menu_bar.open != Some(ix) {
                    self.menu_bar.open = Some(ix);
                    self.menu_bar.scroll = gpui::ScrollHandle::new();
                    cx.notify();
                }
            }
            MenuBarAction::CloseMenu => {
                if self.menu_bar.close() {
                    cx.notify();
                }
            }
            MenuBarAction::Dispatch(target) => {
                self.menu_bar.close();
                if let Err(err) = CommandDispatcher::dispatch(&target, self, window, cx) {
                    self.show_toast(err, cx);
                }
                self.sync_window_title_and_menus(window, cx);
                cx.notify();
            }
            MenuBarAction::OpenUrl(url) => {
                platform::host(cx).open_url(url, cx);
            }
        }
    }
}
