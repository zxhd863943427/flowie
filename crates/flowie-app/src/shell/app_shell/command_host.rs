//! `CommandHost` implementation and route conversions for `AppShell`.

use flowie_core::{BlockKind, Caret, NodeId, ROOT};
use gpui::{prelude::*, App, Entity, Window};

use super::AppShell;
use crate::command_schema::{CommandArgs, CommandId, ContextSnapshot};
use crate::commands::builtin::parse_block_kind;
use crate::commands::keymap;
use crate::commands::{ActiveRouteKind, CommandHost, CommandState, ExportKind, OverlayRequest, PaletteRequest, ShellRoute};
use crate::config::ConfigStore;
use crate::i18n::t;
use crate::overlays::calendar::CalendarOverlay;
use crate::overlays::palette::{PaletteModal, PaletteMode};
use crate::overlays::quick_capture::QuickCapturePanel;
use crate::overlays::templates::TemplatesModal;
use crate::pages::PageRoute;
use crate::platform::{self, OpenSpec};
use crate::services::file_service::{FileEvent, FileService};
use crate::services::session::DocumentSession;
use crate::share::export::PackageExportModal;
use crate::tutorial::append_and_commit_tutorial;

pub(super) fn to_shell_route(route: PageRoute) -> ShellRoute {
    match route {
        PageRoute::Node(id) => ShellRoute::Node(id),
        PageRoute::Trash => ShellRoute::Trash,
        PageRoute::WhatsNew => ShellRoute::WhatsNew,
        PageRoute::Settings(tab) => ShellRoute::Settings(tab),
    }
}

pub(super) fn to_page_route(route: ShellRoute) -> PageRoute {
    match route {
        ShellRoute::Node(id) => PageRoute::Node(id),
        ShellRoute::Trash => PageRoute::Trash,
        ShellRoute::WhatsNew => PageRoute::WhatsNew,
        ShellRoute::Settings(tab) => PageRoute::Settings(tab),
    }
}

impl CommandHost for AppShell {
    fn route_kind(&self) -> ActiveRouteKind {
        match self.cached_route {
            PageRoute::Node(_) => ActiveRouteKind::Node,
            PageRoute::Trash => ActiveRouteKind::Trash,
            PageRoute::WhatsNew => ActiveRouteKind::WhatsNew,
            PageRoute::Settings(_) => ActiveRouteKind::Settings,
        }
    }

    fn current_zoom(&self) -> NodeId {
        self.cached_zoom
    }

    fn current_caret(&self, cx: &App) -> Option<Caret> {
        self.page_host.read(cx).active_node_page(cx).and_then(|np| np.read(cx).caret())
    }

    fn editing_node(&self, cx: &App) -> Option<NodeId> {
        self.page_host.read(cx).active_node_page(cx).and_then(|np| np.read(cx).editing_node())
    }

    fn context_snapshot(&self, _window: &Window, cx: &App) -> ContextSnapshot {
        let mut snap = ContextSnapshot::default();
        let overlay_open = if let Some(overlay_ctx) = self.overlays.read(cx).top_key_context() {
            snap.flags.push(overlay_ctx);
            if overlay_ctx != "Modal" {
                snap.flags.push("Modal");
            }
            true
        } else {
            false
        };
        let pk = self.page_host.read(cx).key_contexts(cx);
        if !overlay_open && !pk.names.contains(&"ShortcutRecorder") {
            snap.flags.push("Page");
        }
        for name in pk.names {
            if !snap.flags.contains(&name) {
                snap.flags.push(name);
            }
        }
        for (k, v) in pk.vars {
            snap.vars.insert(k, v);
        }
        snap
    }

    fn can_go_back(&self) -> bool {
        self.cached_can_back
    }

    fn can_go_forward(&self) -> bool {
        self.cached_can_forward
    }

    fn page_command_state(&self, id: &CommandId, args: &CommandArgs, cx: &App) -> CommandState {
        self.page_host.read(cx).command_state(id, args, cx)
    }

    fn run_page_command(&mut self, id: &CommandId, args: &CommandArgs, window: &mut Window, cx: &mut App) -> Result<bool, String> {
        if id.as_str() == "format.block_kind" {
            if let Some(kind_name) = args.get("kind").and_then(|v| v.as_str()) {
                if let Some(kind) = parse_block_kind(kind_name) {
                    let _ = BlockKind::Bullet;
                    let _ = kind;
                }
            }
        }
        self.page_host.update(cx, |ph, cx| ph.run_command(id, args, window, cx))
    }

    fn navigate(&mut self, route: ShellRoute, window: &mut Window, cx: &mut App) {
        self.overlays.update(cx, |ov, cx| {
            ov.clear(Some(window), cx);
        });
        let page_route = to_page_route(route);
        self.page_host.update(cx, |ph, cx| {
            ph.navigate(page_route, Some(window), cx);
        });
        self.sync_cached_page_state(cx);
    }

    fn go_back(&mut self, window: &mut Window, cx: &mut App) -> bool {
        let ok = self.page_host.update(cx, |ph, cx| ph.go_back(Some(window), cx));
        self.sync_cached_page_state(cx);
        ok
    }

    fn go_forward(&mut self, window: &mut Window, cx: &mut App) -> bool {
        let ok = self.page_host.update(cx, |ph, cx| ph.go_forward(Some(window), cx));
        self.sync_cached_page_state(cx);
        ok
    }

    fn open_overlay(&mut self, overlay: OverlayRequest, window: &mut Window, cx: &mut App) {
        match overlay {
            OverlayRequest::Calendar => {
                let menu_bar_h = platform::host(cx).menu_bar_height();
                let cal = cx.new(|cx| CalendarOverlay::new(self.session.clone(), menu_bar_h, window, cx));
                self.overlays.update(cx, |ov, cx| ov.push_calendar(cal, cx));
            }
            OverlayRequest::ExportPackage => {
                self.trigger_export_package(window, cx);
            }
            OverlayRequest::Templates(initial_edit) => {
                let sess = self.session.clone();
                let modal = cx.new(|cx| TemplatesModal::new(sess, initial_edit, window, cx));
                self.overlays.update(cx, |ov, cx| ov.push_templates(modal, cx));
            }
            OverlayRequest::QuickCapture => {
                if let Some(opener) = self.external_quick_capture.clone() {
                    opener(cx);
                    return;
                }
                let sess = self.session.clone();
                let cfg = Some(self.config.clone());
                let draft = self.quick_capture_draft.clone();
                let load_err = self.load_error.clone();
                let panel = cx.new(|cx| QuickCapturePanel::new(sess, cfg, draft, load_err, false, window, cx));
                self.overlays.update(cx, |ov, cx| ov.push_quick_capture(panel, cx));
            }
        }
    }

    fn open_palette(&mut self, request: PaletteRequest, window: &mut Window, cx: &mut App) {
        // Snapshot live command states before opening the palette steals focus from the active page.
        let commands_snapshot = if matches!(request, PaletteRequest::Jump | PaletteRequest::Commands) {
            let os = platform::host(cx).capabilities().shortcut_os;
            let cfg = self.config.read(cx).config().clone();
            let reg = crate::commands::commands(cx);
            Some(crate::commands::catalog::build_command_catalog(os, &cfg, |bt| reg.evaluate(bt, self, cx)))
        } else {
            None
        };
        let mut sess = self.page_host.read(cx).active_session(cx);
        let active_np = self.page_host.read(cx).active_node_page(cx);
        let mode = match request {
            PaletteRequest::Jump => {
                sess = self.session.clone();
                PaletteMode::Jump
            }
            PaletteRequest::Commands => {
                sess = self.session.clone();
                PaletteMode::Commands
            }
            PaletteRequest::Link { .. } => {
                if let Some(np) = active_np {
                    np.update(cx, |np, cx| np.link_or_edit_capsule(window, cx));
                }
                return;
            }
            PaletteRequest::LinkToBullet => {
                let Some(np) = active_np else { return };
                let np_ref = np.read(cx);
                let Some(edit) = np_ref.edit.as_ref() else { return };
                PaletteMode::LinkTo { node: edit.target.node(), at: edit.caret() }
            }
            PaletteRequest::Mirror => {
                let Some(edit_node) = self.editing_node(cx) else { return };
                let active_zoom = self.page_host.read(cx).active_zoom(cx);
                let after = if edit_node == active_zoom { ROOT } else { edit_node };
                PaletteMode::Mirror { after }
            }
            PaletteRequest::Move => {
                let Some(np) = active_np else { return };
                let ids = np.read(cx).targets(cx);
                if ids.is_empty() {
                    return;
                }
                PaletteMode::MoveTo(ids)
            }
        };
        let modal = cx.new(|cx| {
            let m = PaletteModal::new(mode, sess, window, cx);
            match commands_snapshot {
                Some(cmds) => m.with_commands(cmds, cx),
                None => m,
            }
        });
        self.overlays.update(cx, |ov, cx| ov.push_palette(modal, true, cx));
    }

    fn close_overlays_or_escape(&mut self, window: &mut Window, cx: &mut App) -> bool {
        if cx.stop_active_drag(window) {
            return true;
        }
        if self.menu_bar.close() {
            return true;
        }
        if self.overlays.update(cx, |ov, cx| ov.pop(Some(window), cx)) {
            return true;
        }
        false
    }

    fn trigger_import(&mut self, _window: &mut Window, cx: &mut App) {
        let task = platform::host(cx)
            .pick_files(OpenSpec { accept: ".md,.markdown,.txt,.opml,.flowie", prompt: t!("import.prompt"), multiple: true }, cx);
        let file_service = self.file_service.clone();
        cx.spawn(async move |cx| {
            let res = task.await;
            cx.update(|cx| match res {
                Ok(Some(files)) => {
                    file_service.update(cx, |fs, cx| fs.import_picked_files(files, cx));
                }
                Ok(None) => {}
                Err(err) => {
                    file_service.update(cx, |_, cx| cx.emit(FileEvent::ErrorToast(err.display_message())));
                }
            });
        })
        .detach();
    }

    fn trigger_insert_image(&mut self, _window: &mut Window, cx: &mut App) {
        if let Some(np) = self.page_host.read(cx).active_node_page(cx) {
            np.update(cx, |np, cx| np.pick_and_insert_images(None, cx));
        }
    }

    fn trigger_export(&mut self, kind: ExportKind, _window: &mut Window, cx: &mut App) {
        let opml = matches!(kind, ExportKind::Opml);
        let Some(np) = self.page_host.read(cx).active_node_page(cx) else { return };
        let (title, items) = np.read(cx).export_items(opml, cx);
        self.export_document_items(title, items, kind, cx);
    }

    fn trigger_export_package(&mut self, window: &mut Window, cx: &mut App) {
        let sess = self.page_host.read(cx).active_session(cx);
        let Some(np_entity) = self.page_host.read(cx).active_node_page(cx) else { return };
        let np = np_entity.read(cx);
        let mut roots = np.targets(cx);
        if roots.is_empty() {
            let z = np.zoom;
            if z != ROOT {
                roots = vec![z];
            } else {
                roots = sess.read(cx).ws.tree.children(ROOT).to_vec();
            }
        }
        let zoom = np.zoom;
        let _ = np;
        if let Some(entity) = PackageExportModal::open(roots, zoom, sess, self.config.clone(), window, cx) {
            self.overlays.update(cx, |ov, cx| ov.push_export_package(entity, cx));
        } else {
            self.toast = Some(t!("toast.nothing_to_export").to_string());
        }
    }

    fn open_tutorial(&mut self, window: &mut Window, cx: &mut App) {
        let cfg = self.config.read(cx).config().clone();
        let id = self.session.update(cx, |s, cx| append_and_commit_tutorial(s, &cfg, cx));
        self.navigate(ShellRoute::Node(id), window, cx);
    }

    fn toggle_completed_visibility(&mut self, _window: &mut Window, cx: &mut App) {
        let sess = self.page_host.read(cx).active_session(cx);
        sess.update(cx, |s, cx| s.toggle_hide_completed(cx));
    }

    fn cycle_content_width(&mut self, _window: &mut Window, cx: &mut App) {
        let next = self.config.update(cx, |store, cx| store.cycle_content_width(cx));
        self.toast = Some(t!("toast.content_width", width = next.label()));
    }

    fn toggle_typewriter_mode(&mut self, _window: &mut Window, cx: &mut App) {
        let enabled = self.config.update(cx, |store, cx| {
            let next = !store.config().typewriter_mode;
            store.update(cx, |c| c.typewriter_mode = next);
            next
        });
        if enabled {
            if let Some(np) = self.page_host.read(cx).active_node_page(cx) {
                np.update(cx, |np, cx| {
                    np.request_caret_reveal();
                    cx.notify();
                });
            }
        }
    }

    fn save_current_search(&mut self, _window: &mut Window, cx: &mut App) {
        let Some(np) = self.page_host.read(cx).active_node_page(cx) else { return };
        if np.read(cx).ephemeral {
            return;
        }
        let query = np.read(cx).query.clone();
        if query.trim().is_empty() {
            return;
        }
        let cfg = self.config.read(cx).config().clone();
        let jump_shortcut = keymap::shortcut_text_on(platform::host(cx).capabilities().shortcut_os, "jump", &cfg).unwrap_or_default();
        self.session.update(cx, |s, cx| s.toggle_saved_search(&query, &jump_shortcut, cx));
    }

    fn open_today_journal(&mut self, window: &mut Window, cx: &mut App) {
        let today = flowie_core::search::today();
        let id = self.session.update(cx, |s, cx| s.open_day(&today, cx));
        self.navigate(ShellRoute::Node(id), window, cx);
    }

    fn toast(&mut self, msg: String, _cx: &mut App) {
        self.toast = Some(msg);
    }

    fn open_url(&self, url: &str, cx: &mut App) {
        platform::host(cx).open_url(url, cx);
    }

    fn check_for_updates(&mut self, _window: &mut Window, cx: &mut App) {
        if !platform::host(cx).capabilities().supports_updates() {
            return;
        }
        if let Some(release) = self.updater.read(cx).banner_release(cx).cloned() {
            self.pending_ops.push(super::PendingWindowOp::OpenUpdateDialog(release));
            return;
        }
        self.manual_update_check = true;
        self.updater.update(cx, |u, cx| u.check(true, crate::pages::whats_new::running_version(), cx));
    }

    fn quit(&mut self, window: &mut Window, cx: &mut App) {
        if self.request_quit(window, cx) {
            if platform::host(cx).capabilities().os == platform::Os::Mac {
                window.remove_window();
            } else {
                cx.quit();
            }
        }
    }

    fn session(&self) -> &Entity<DocumentSession> {
        &self.session
    }

    fn active_session(&self, cx: &App) -> Entity<DocumentSession> {
        self.page_host.read(cx).active_session(cx)
    }

    fn config(&self) -> &Entity<ConfigStore> {
        &self.config
    }

    fn file_service(&self) -> &Entity<FileService> {
        &self.file_service
    }
}
