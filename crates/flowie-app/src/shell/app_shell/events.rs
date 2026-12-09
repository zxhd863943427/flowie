//! Handlers for config, file, session, page, and overlay events for `AppShell`.

use flowie_core::{Caret, Item, ROOT};
use gpui::Context;

use super::command_host::to_shell_route;
use super::{AppShell, PendingWindowOp};
use crate::commands::keymap::KeymapEngine;
use crate::commands::{SettingsTabId, ShellRoute};
use crate::config::{CloseAction, ConfigEvent};
use crate::i18n::{self, t};
use crate::pages::{PageEvent, PageRoute};
use crate::platform;
use crate::services::file_service::{FileEvent, PreparedPackage, StorageHealth};
use crate::services::session::SessionEvent;
use crate::shell::overlay_stack::OverlayAction;
use crate::ui::theme::ThemeRegistry;

impl AppShell {
    pub(super) fn handle_config_event(&mut self, ev: &ConfigEvent, cx: &mut Context<Self>) {
        let cfg = self.config.read(cx).config().clone();
        let plat = platform::host(cx);
        let (language_changed, bindings_changed, layout_changed, sync_changed, theme_changed) = match ev {
            ConfigEvent::Changed { language, bindings, layout, sync, theme, .. } => (*language, *bindings, *layout, *sync, *theme),
            ConfigEvent::ReloadedFromDisk => (true, true, true, true, true),
        };
        if theme_changed {
            ThemeRegistry::with_custom(&cfg.themes).install(cx);
        }
        if language_changed {
            i18n::set(&cfg.language);
            self.window_state.refresh_tray_labels();
            self.last_menu_signature = None;
        }
        if bindings_changed {
            KeymapEngine::install(&cfg, plat.as_ref(), cx);
            self.last_menu_signature = None;
        }
        if language_changed || bindings_changed || layout_changed {
            self.sync_native_menus_if_needed(cx);
        }
        if sync_changed {
            let locked = self.is_sync_editing_locked(cx);
            self.session.update(cx, |s, cx| s.apply_sync_config(&cfg.sync, locked, cx));
            self.ensure_sync_pump(cx);
        }
        cx.notify();
    }

    pub(super) fn handle_file_event(&mut self, ev: &FileEvent, cx: &mut Context<Self>) {
        match ev {
            FileEvent::ConfigReloaded(_) => {}
            FileEvent::StorageHealthChanged(health) => {
                self.save_error = match health {
                    StorageHealth::Healthy => None,
                    StorageHealth::Error(msg) => Some(msg.clone()),
                };
                cx.notify();
            }
            FileEvent::ImageGcComplete { .. } => {}
            FileEvent::DocumentsImported(docs) => {
                let count: usize = docs.iter().map(|d| Item::count(d)).sum();
                if count == 0 {
                    self.show_toast(t!("toast.nothing_to_import").to_string(), cx);
                    return;
                }
                let mut first_inserted = None;
                self.page_host.update(cx, |ph, cx| {
                    ph.node_page.update(cx, |np, cx| {
                        let zoom = np.zoom;
                        let editing = np.editing_node().filter(|id| *id != zoom);
                        np.session.update(cx, |s, cx| {
                            let (parent, index) = match editing {
                                Some(id) => (s.ws.tree.parent(id), s.ws.tree.index_in_parent(id) + 1),
                                None => (zoom, s.ws.tree.children(zoom).len()),
                            };
                            let mut inserted = Vec::new();
                            for doc in docs {
                                inserted.extend(s.ws.tree.insert_items(parent, index + inserted.len(), doc));
                            }
                            first_inserted = inserted.first().copied();
                            s.commit_structure(None, first_inserted.map(|node| Caret::text(node, 0)), None, true, true, cx);
                        });
                    });
                });
                self.show_toast(t!("toast.imported", count = count), cx);
                if let Some(id) = first_inserted {
                    let zoom = self.page_host.read(cx).current_zoom(cx);
                    self.page_host.update(cx, |ph, cx| {
                        ph.focus_restore_and_open(zoom, id, None, cx);
                    });
                }
                self.sync_cached_page_state(cx);
            }
            FileEvent::PackageParsed { package, bytes } => {
                let comp = self.session.read(cx).compare_package(package);
                match comp {
                    Ok(comparison) => {
                        self.pending_ops.push(PendingWindowOp::OpenPackageImport(PreparedPackage {
                            package: (**package).clone(),
                            comparison,
                            bytes: *bytes,
                        }));
                        cx.notify();
                    }
                    Err(msg) => self.show_toast(msg, cx),
                }
            }
            FileEvent::ImagesLoaded(loaded) => {
                if loaded.is_empty() {
                    return;
                }
                let bytes: Vec<Vec<u8>> = loaded.iter().map(|(_, b)| b.clone()).collect();
                self.page_host.update(cx, |ph, cx| {
                    ph.node_page.update(cx, |np, cx| np.insert_images(bytes, None, None, cx));
                });
            }
            FileEvent::ExportFinished(res) => match res {
                Ok(msg) | Err(msg) => self.show_toast(msg.clone(), cx),
            },
            FileEvent::ErrorToast(msg) => self.show_toast(msg.clone(), cx),
        }
    }

    pub(super) fn handle_session_event(&mut self, ev: &SessionEvent, cx: &mut Context<Self>) {
        match ev {
            SessionEvent::SyncStatusChanged => {
                self.ensure_sync_pump(cx);
                cx.notify();
            }
            SessionEvent::WorkspaceReset => {
                self.quick_capture_draft.borrow_mut().reset_all();
                self.page_host.update(cx, |ph, cx| {
                    ph.clear_history();
                    ph.navigate(PageRoute::Node(ROOT), None, cx);
                });
                self.sync_cached_page_state(cx);
                cx.notify();
            }
            SessionEvent::Toast(msg) => self.show_toast(msg.clone(), cx),
            SessionEvent::TreeChanged { .. }
            | SessionEvent::HistoryApplied { .. }
            | SessionEvent::DisplayPrefChanged
            | SessionEvent::SavedSearchesChanged
            | SessionEvent::TemplatesChanged => {
                self.sync_cached_page_state(cx);
                cx.notify();
            }
        }
    }

    pub(super) fn handle_page_event(&mut self, ev: &PageEvent, cx: &mut Context<Self>) {
        self.sync_cached_page_state(cx);
        match ev {
            PageEvent::Navigate(route) => {
                self.pending_ops.push(PendingWindowOp::Navigate(to_shell_route(*route)));
                cx.notify();
            }
            PageEvent::GoBack | PageEvent::GoForward | PageEvent::FocusRestoreAndOpen { .. } => {
                cx.notify();
            }
            PageEvent::OpenPalette(req) => {
                self.pending_ops.push(PendingWindowOp::OpenPalette(*req));
                cx.notify();
            }
            PageEvent::OpenOverlay(req) => {
                self.pending_ops.push(PendingWindowOp::OpenOverlay(*req));
                cx.notify();
            }
            PageEvent::OpenContextMenu { anchor, root, ids } => {
                self.pending_ops.push(PendingWindowOp::OpenContextMenu { anchor: *anchor, root: *root, ids: ids.clone() });
                cx.notify();
            }
            PageEvent::OpenFormatMenu { anchor, node: _, sel } => {
                self.pending_ops.push(PendingWindowOp::OpenFormatMenu { anchor: *anchor, sel: sel.clone() });
                cx.notify();
            }
            PageEvent::ShowImagePreview { key } => {
                let explicit = cx.try_global::<crate::pages::node_page::images::PreviewTargetNode>().and_then(|g| g.0);
                cx.set_global(crate::pages::node_page::images::PreviewTargetNode(None));
                let sess = self.page_host.read(cx).active_session(cx);
                let np = self.page_host.read(cx).active_node_page(cx).unwrap_or_else(|| self.page_host.read(cx).node_page.clone());
                let node = {
                    let s = sess.read(cx);
                    let tree = &s.ws.tree;
                    let matches_key = |nid: flowie_core::NodeId| tree.contains(nid) && tree.node(tree.source(nid)).image == *key;
                    explicit
                        .filter(|&nid| matches_key(nid))
                        .or_else(|| np.read(cx).block.map(|b| b.head).filter(|&nid| matches_key(nid)))
                        .or_else(|| np.read(cx).edit.as_ref().map(|e| e.target.node()).filter(|&nid| matches_key(nid)))
                        .or_else(|| np.read(cx).rows.iter().map(|r| r.id).find(|&nid| matches_key(nid)))
                        .map(|nid| tree.source(nid))
                };
                self.pending_ops.push(PendingWindowOp::ShowImagePreview { key: key.clone(), node });
                cx.notify();
            }
            PageEvent::Dispatch(target) => {
                self.pending_ops.push(PendingWindowOp::Dispatch(target.clone()));
                cx.notify();
            }
            PageEvent::Toast(msg) => self.show_toast(msg.clone(), cx),
            PageEvent::ResetWorkspace => {
                if let Err(e) = self.reset_workspace_now(cx) {
                    self.show_toast(t!("settings.sync.start_over.failed", error = e), cx);
                }
            }
            PageEvent::StateInvalidated => {
                cx.notify();
            }
        }
    }

    pub(super) fn handle_overlay_action(&mut self, ev: &OverlayAction, cx: &mut Context<Self>) {
        match ev {
            OverlayAction::PaletteSelected { mode, choice } => {
                self.pending_ops.push(PendingWindowOp::ApplyPaletteChoice { mode: mode.clone(), choice: choice.clone() });
                cx.notify();
            }
            OverlayAction::CalendarOpenDay(date) => {
                self.pending_ops.push(PendingWindowOp::CalendarOpenDay(date.clone()));
                cx.notify();
            }
            OverlayAction::CalendarSearchDate(date) => {
                self.pending_ops.push(PendingWindowOp::CalendarSearchDate(date.clone()));
                cx.notify();
            }
            OverlayAction::TemplateJump(id) => {
                self.pending_ops.push(PendingWindowOp::JumpToTemplate(*id));
                cx.notify();
            }
            OverlayAction::QuickCaptureOpenNode { parent, node } => {
                self.reveal_captured_node(*parent, *node, cx);
            }
            OverlayAction::ContextMenu(ev) => {
                self.pending_ops.push(PendingWindowOp::ContextMenu(ev.clone()));
                cx.notify();
            }
            OverlayAction::FormatRun(target) => {
                self.pending_ops.push(PendingWindowOp::Dispatch(target.clone()));
                cx.notify();
            }
            OverlayAction::ExportPackage { file_name, bytes } => {
                self.pending_ops.push(PendingWindowOp::PromptSaveExport {
                    file_name: file_name.clone(),
                    mime: "application/octet-stream",
                    bytes: bytes.clone(),
                    extra_images: Vec::new(),
                });
                cx.notify();
            }
            OverlayAction::OpenGeneralSettings => {
                self.pending_ops.push(PendingWindowOp::Navigate(ShellRoute::Settings(SettingsTabId::General)));
                cx.notify();
            }
            OverlayAction::ImportApplied { parent, highlight_nodes: _, reveal_node, toast } => {
                self.show_toast(toast.clone(), cx);
                let focus = reveal_node.unwrap_or(*parent);
                self.page_host.update(cx, |ph, cx| {
                    ph.focus_restore_and_open(*parent, focus, None, cx);
                });
                self.sync_cached_page_state(cx);
            }
            OverlayAction::CloseDialogHideToTray { remember } => {
                if *remember {
                    self.config.update(cx, |store, cx| {
                        store.update(cx, |c| c.close_action = CloseAction::Tray);
                    });
                }
                if self.flush(cx).is_ok() {
                    if let Some(handle) = self.window_handle.take() {
                        let _ = handle.update(cx, |_, window, _| window.remove_window());
                    }
                }
            }
            OverlayAction::CloseDialogQuit { remember } => {
                if *remember {
                    self.config.update(cx, |store, cx| {
                        store.update(cx, |c| c.close_action = CloseAction::Quit);
                    });
                }
                if self.flush(cx).is_ok() {
                    cx.quit();
                }
            }
            OverlayAction::UpdateInstall(release) => {
                self.updater.update(cx, |u, cx| u.start_install(release.clone(), cx));
            }
            OverlayAction::UpdateSkip(version) => {
                self.updater.update(cx, |u, cx| u.skip_version(version.clone(), cx));
            }
            OverlayAction::Toast(msg) => self.show_toast(msg.clone(), cx),
            OverlayAction::ClosedAll => {
                self.pending_ops.push(PendingWindowOp::RestorePageFocus);
                cx.notify();
            }
        }
    }
}
