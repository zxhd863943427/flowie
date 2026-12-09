//! Shared Quick Capture editor panel (`Entity<QuickCapturePanel>`): used both as the root view
//! of the desktop frameless floating window (`standalone_window = true`) and inside
//! `OverlayStack` on Web or in-window command invocations (`standalone_window = false`).

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use flowie_core::{BlockKind, NodeId, Tree, ROOT};
use flowie_doc::capture::{CaptureOutcome, CaptureTarget};
use flowie_doc::Workspace;
use flowie_editor::Target;
use gpui::{
    deferred, div, point, prelude::*, px, AnyElement, App, BoxShadow, Context, Decorations, Entity, EventEmitter, FocusHandle, Focusable,
    FontWeight, KeyContext, KeyDownEvent, MouseButton, Render, ScrollHandle, Subscription, Window,
};

use crate::command_schema::{BindingTarget, CommandArgs, CommandId, DispatchTarget, MacroErrorPolicy, UndoGroupPolicy};
use crate::components::{Banner, Button, HoverRow, Icon, IconButton, Scrim, ScrollArea, Sheet};
use crate::config::{AppConfig, ConfigEvent, ConfigStore};
use crate::i18n::t;
use crate::pages::node_page::NodePage;
use crate::pages::{Page as _, PageEvent};
use crate::platform::{self, Os};
use crate::services::session::{DocumentSession, SessionEvent};
use crate::ui::icons::{MD, SM};
use crate::ui::styled::{h_flex, v_flex, StyledExt, Surface};
use crate::ui::theme::{set_active_theme, ActiveTheme, ControlSize, ThemeRegistry};

pub const PANEL_W: f32 = 540.;
pub const PANEL_H: f32 = 320.;
const PICKER_ROW_H: f32 = 30.;

/// In-memory draft shared across Quick Capture open/dismiss cycles so pressing `Esc` or
/// clicking another app preserves unsubmitted thoughts until saved or explicitly cleared.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct QuickCaptureDraft {
    scratch_session: Option<Entity<DocumentSession>>,
    pub target: CaptureTarget,
}

impl QuickCaptureDraft {
    pub fn reset_all(&mut self) {
        self.scratch_session = None;
        self.target = CaptureTarget::TodayJournal;
    }

    pub fn ensure_session(&mut self, main_session: &Entity<DocumentSession>, cx: &mut App) -> Entity<DocumentSession> {
        let image_dir = main_session.read(cx).ws.image_dir.clone();
        if let Some(existing) = &self.scratch_session {
            existing.update(cx, |sc, _| {
                sc.ws.image_dir = image_dir;
            });
            return existing.clone();
        }
        let mut tree = Tree::new();
        tree.create_at(ROOT, 0, "");
        tree.take_journal();
        let mut ws = Workspace::new(tree);
        ws.image_dir = image_dir;
        let session = cx.new(|_| DocumentSession::new(ws, None, &[], None));
        self.scratch_session = Some(session.clone());
        session
    }

    pub fn reset_scratch_tree(scratch: &Entity<DocumentSession>, main_session: &Entity<DocumentSession>, cx: &mut App) -> NodeId {
        let image_dir = main_session.read(cx).ws.image_dir.clone();
        let mut tree = Tree::new();
        let first = tree.create_at(ROOT, 0, "");
        tree.take_journal();
        let mut ws = Workspace::new(tree);
        ws.image_dir = image_dir;
        scratch.update(cx, |s, cx| s.replace_workspace(ws, cx));
        first
    }

    pub fn has_draft_content(scratch: &Entity<DocumentSession>, cx: &App) -> bool {
        let tree = &scratch.read(cx).ws.tree;
        let roots = tree.children(ROOT);
        roots.len() > 1
            || roots.iter().any(|&id| {
                let n = tree.node(tree.source(id));
                !n.text.is_empty() || !n.note.is_empty() || tree.has_children(id) || n.kind != BlockKind::Bullet || !n.image.is_empty()
            })
    }

    pub fn has_submittable_items(scratch: &Entity<DocumentSession>, cx: &App) -> bool {
        let tree = &scratch.read(cx).ws.tree;
        tree.children(ROOT).iter().any(|&id| {
            let n = tree.node(tree.source(id));
            !n.text.trim().is_empty()
                || !n.note.trim().is_empty()
                || tree.has_children(id)
                || n.kind == BlockKind::Image
                || !n.image.is_empty()
        })
    }
}

pub type SharedCaptureDraft = Rc<RefCell<QuickCaptureDraft>>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QuickCaptureEvent {
    Saved { outcome: CaptureOutcome, toast: Option<String> },
    SaveAndOpen { outcome: CaptureOutcome, toast: Option<String> },
    OpenMainWindow,
    Dismiss,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DestinationChoice {
    pub target: CaptureTarget,
    pub icon: &'static str,
    pub label: String,
    pub is_starred: bool,
}

fn is_allowed_capture_command(id: &str) -> bool {
    id.starts_with("edit.")
        || matches!(
            id,
            "format.wrap"
                | "format.color_cycle"
                | "format.color"
                | "format.block_kind"
                | "outline.complete"
                | "outline.collapse"
                | "outline.expand"
                | "outline.expand_all"
                | "outline.expand_level"
                | "outline.move_up"
                | "outline.move_down"
                | "outline.delete"
                | "outline.duplicate"
                | "nav.page_up"
                | "nav.page_down"
                | "nav.scroll_top"
                | "nav.scroll_bottom"
        )
}

fn ensure_root_bullet(scratch: &Entity<DocumentSession>, cx: &mut App) -> NodeId {
    if let Some(&first) = scratch.read(cx).ws.tree.children(ROOT).first() {
        return first;
    }
    scratch.update(cx, |s, _| {
        let id = s.ws.tree.create_at(ROOT, 0, "");
        s.ws.tree.take_journal();
        id
    })
}

pub struct QuickCapturePanel {
    session: Entity<DocumentSession>,
    scratch_session: Entity<DocumentSession>,
    config: Option<Entity<ConfigStore>>,
    draft: SharedCaptureDraft,
    load_error: Option<String>,
    submit_error: Option<String>,
    standalone_window: bool,
    pub capture_page: Entity<NodePage>,
    pub target: CaptureTarget,
    pub picker_open: bool,
    pub picker_index: usize,
    pub destinations: Vec<DestinationChoice>,
    picker_scroll: ScrollHandle,
    focus: FocusHandle,
    picker_focus: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<QuickCaptureEvent> for QuickCapturePanel {}

impl Focusable for QuickCapturePanel {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.active_focus_handle(cx)
    }
}

impl QuickCapturePanel {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        session: Entity<DocumentSession>,
        config: Option<Entity<ConfigStore>>,
        draft: SharedCaptureDraft,
        load_error: Option<String>,
        standalone_window: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus = cx.focus_handle();
        let picker_focus = cx.focus_handle();
        let (scratch_session, initial_target) = {
            let mut d = draft.borrow_mut();
            let sc = d.ensure_session(&session, cx);
            (sc, d.target)
        };
        let first_id = ensure_root_bullet(&scratch_session, cx);
        let effective_cfg = config.clone().unwrap_or_else(|| cx.new(|_| ConfigStore::new(AppConfig::default())));

        let capture_page = cx.new(|cx| {
            NodePage::new(scratch_session.clone(), effective_cfg, ROOT, HashMap::new(), cx).with_compact_capture(session.clone())
        });

        if load_error.is_none() {
            let target_id = {
                let s = scratch_session.read(cx);
                s.editing_node().filter(|&id| id != ROOT && s.ws.tree.contains(id)).unwrap_or(first_id)
            };
            capture_page.update(cx, |p, cx| {
                let edit_id = if p.rows.iter().any(|r| r.id == target_id) { Some(target_id) } else { p.rows.first().map(|r| r.id) };
                if let Some(id) = edit_id {
                    let len = scratch_session.read(cx).ws.tree.content(id).text.len();
                    p.begin_edit(Target::Text(id), len, false, cx);
                }
            });
        }

        let mut subs = Vec::new();
        subs.push(cx.subscribe_in(&capture_page, window, |this, _, ev: &PageEvent, window, cx| match ev {
            PageEvent::Dispatch(bt) => {
                this.dispatch_binding_target(bt, window, cx);
            }
            PageEvent::StateInvalidated => {
                cx.notify();
            }
            PageEvent::Toast(_) => {}
            _ => {}
        }));
        subs.push(cx.subscribe(&scratch_session, |this, _, ev: &SessionEvent, cx| match ev {
            SessionEvent::TreeChanged { .. } | SessionEvent::HistoryApplied { .. } => {
                this.submit_error = None;
                if this.scratch_session.read(cx).ws.tree.children(ROOT).is_empty() {
                    let id = ensure_root_bullet(&this.scratch_session, cx);
                    this.capture_page.update(cx, |p, cx| {
                        p.refresh_reset(cx);
                        if this.load_error.is_none() {
                            p.begin_edit(Target::Text(id), 0, false, cx);
                        }
                    });
                }
                cx.notify();
            }
            SessionEvent::WorkspaceReset => {
                this.submit_error = None;
                if this.load_error.is_none() {
                    this.ensure_capture_edit(cx);
                }
                cx.notify();
            }
            _ => {}
        }));
        subs.push(cx.subscribe_in(&session, window, |this, _, ev: &SessionEvent, window, cx| match ev {
            SessionEvent::WorkspaceReset => {
                let first = QuickCaptureDraft::reset_scratch_tree(&this.scratch_session, &this.session, cx);
                this.target = CaptureTarget::TodayJournal;
                this.draft.borrow_mut().target = CaptureTarget::TodayJournal;
                this.picker_open = false;
                this.submit_error = None;
                this.refresh_destinations(cx);
                if this.load_error.is_none() {
                    this.capture_page.update(cx, |p, cx| {
                        p.refresh_reset(cx);
                        p.begin_edit(Target::Text(first), 0, false, cx);
                    });
                    this.focus_capture_page(window, cx);
                }
                cx.notify();
            }
            SessionEvent::TreeChanged { .. } | SessionEvent::HistoryApplied { .. } | SessionEvent::DisplayPrefChanged => {
                this.refresh_destinations(cx);
                cx.notify();
            }
            _ => {}
        }));
        if let Some(cfg_entity) = &config {
            subs.push(cx.subscribe(cfg_entity, |this, _, _: &ConfigEvent, cx| {
                this.refresh_destinations(cx);
                cx.notify();
            }));
        }
        subs.push(cx.observe_window_appearance(window, |_, _, cx| {
            cx.notify();
        }));

        let mut panel = Self {
            session,
            scratch_session,
            config,
            draft,
            load_error,
            submit_error: None,
            standalone_window,
            capture_page,
            target: initial_target,
            picker_open: false,
            picker_index: 0,
            destinations: Vec::new(),
            picker_scroll: ScrollHandle::new(),
            focus,
            picker_focus,
            _subscriptions: subs,
        };
        panel.refresh_destinations(cx);
        panel.focus_initial(window, cx);
        panel
    }

    pub fn active_focus_handle(&self, cx: &App) -> FocusHandle {
        if self.load_error.is_some() {
            self.focus.clone()
        } else if self.picker_open {
            self.picker_focus.clone()
        } else {
            self.capture_page.read(cx).focus.clone()
        }
    }

    pub fn focus_initial(&self, window: &mut Window, cx: &mut App) {
        let handle = self.active_focus_handle(cx);
        window.focus(&handle, cx);
    }

    fn focus_capture_page(&self, window: &mut Window, cx: &mut App) {
        let handle = self.capture_page.read(cx).focus.clone();
        window.focus(&handle, cx);
    }

    fn ensure_capture_edit(&mut self, cx: &mut Context<Self>) {
        if self.capture_page.read(cx).edit.is_some() {
            return;
        }
        let first = ensure_root_bullet(&self.scratch_session, cx);
        self.capture_page.update(cx, |p, cx| {
            if p.rows.is_empty() {
                p.refresh_reset(cx);
            }
            let target_id = p.rows.first().map_or(first, |r| r.id);
            let len = self.scratch_session.read(cx).ws.tree.content(target_id).text.len();
            p.begin_edit(Target::Text(target_id), len, false, cx);
        });
    }

    pub fn refresh_destinations(&mut self, cx: &App) {
        let sess = self.session.read(cx);
        let mut list = vec![
            DestinationChoice {
                target: CaptureTarget::TodayJournal,
                icon: "calendar",
                label: t!("quick_capture.today").to_string(),
                is_starred: false,
            },
            DestinationChoice {
                target: CaptureTarget::Parent(ROOT),
                icon: "house",
                label: t!("quick_capture.home").to_string(),
                is_starred: false,
            },
        ];
        let mut seen: HashSet<NodeId> = HashSet::from([ROOT]);
        for raw_id in sess.ws.tree.starred() {
            let src = sess.ws.tree.source(raw_id);
            if sess.ws.tree.contains(src) && seen.insert(src) {
                list.push(DestinationChoice {
                    target: CaptureTarget::Parent(src),
                    icon: "star",
                    label: sess.node_label(src),
                    is_starred: true,
                });
            }
        }
        if let CaptureTarget::Parent(id) = self.target {
            if id != ROOT && !sess.ws.tree.contains(sess.ws.tree.source(id)) {
                self.target = CaptureTarget::TodayJournal;
                self.draft.borrow_mut().target = CaptureTarget::TodayJournal;
            }
        }
        self.destinations = list;
        if let Some(pos) = self.destinations.iter().position(|d| d.target == self.target) {
            self.picker_index = pos;
        } else {
            self.picker_index = 0;
        }
    }

    pub fn current_destination_display(&self, cx: &App) -> (&'static str, String) {
        if let Some(found) = self.destinations.iter().find(|d| d.target == self.target) {
            return (found.icon, found.label.clone());
        }
        match self.target {
            CaptureTarget::TodayJournal => ("calendar", t!("quick_capture.today").to_string()),
            CaptureTarget::Parent(ROOT) => ("house", t!("quick_capture.home").to_string()),
            CaptureTarget::Parent(id) => {
                let s = self.session.read(cx);
                let src = s.ws.tree.source(id);
                if s.ws.tree.contains(src) {
                    ("file-text", s.node_label(src))
                } else {
                    ("calendar", t!("quick_capture.today").to_string())
                }
            }
        }
    }

    pub fn set_target(&mut self, target: CaptureTarget, cx: &mut Context<Self>) {
        self.target = target;
        self.draft.borrow_mut().target = target;
        self.picker_open = false;
        if let Some(pos) = self.destinations.iter().position(|d| d.target == target) {
            self.picker_index = pos;
        }
        cx.notify();
    }

    pub fn toggle_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.load_error.is_some() {
            return;
        }
        self.refresh_destinations(cx);
        self.picker_open = !self.picker_open;
        if self.picker_open {
            if let Some(pos) = self.destinations.iter().position(|d| d.target == self.target) {
                self.picker_index = pos;
            }
            window.focus(&self.picker_focus, cx);
        } else {
            self.focus_capture_page(window, cx);
        }
        cx.notify();
    }

    pub fn clear_draft(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.load_error.is_some() {
            return;
        }
        let first = QuickCaptureDraft::reset_scratch_tree(&self.scratch_session, &self.session, cx);
        self.picker_open = false;
        self.submit_error = None;
        self.capture_page.update(cx, |p, cx| {
            p.refresh_reset(cx);
            p.begin_edit(Target::Text(first), 0, false, cx);
        });
        self.focus_capture_page(window, cx);
        cx.notify();
    }

    pub fn dismiss(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.picker_open {
            self.picker_open = false;
            self.focus_capture_page(window, cx);
            cx.notify();
            return;
        }
        self.capture_page.update(cx, |p, cx| p.on_deactivate(window, cx));
        cx.emit(QuickCaptureEvent::Dismiss);
    }

    pub fn handle_escape(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.picker_open {
            self.picker_open = false;
            self.focus_capture_page(window, cx);
            cx.notify();
            return;
        }
        if self.load_error.is_none() {
            let page = self.capture_page.read(cx);
            if page.is_transient_popup_open() || page.is_editing_note() {
                self.capture_page.update(cx, |p, cx| p.escape(window, cx));
                cx.notify();
                return;
            }
            if page.block.is_some() {
                self.capture_page.update(cx, |p, cx| {
                    p.clear_block_to_edit(cx);
                    p.focus_in(window, cx);
                });
                cx.notify();
                return;
            }
        }
        self.capture_page.update(cx, |p, cx| p.on_deactivate(window, cx));
        cx.emit(QuickCaptureEvent::Dismiss);
    }

    pub fn can_save(&self, cx: &App) -> bool {
        self.load_error.is_none() && QuickCaptureDraft::has_submittable_items(&self.scratch_session, cx)
    }

    pub fn submit(&mut self, open_after: bool, cx: &mut Context<Self>) -> bool {
        if self.load_error.is_some() {
            return false;
        }
        if self.capture_page.read(cx).edit.as_ref().and_then(|e| e.marked.as_ref()).is_some() {
            return false;
        }
        if !QuickCaptureDraft::has_submittable_items(&self.scratch_session, cx) {
            return false;
        }
        self.scratch_session.update(cx, |s, _| {
            if !s.ws.in_transaction() {
                s.ws.history.seal();
            }
        });
        let (items, blobs) = {
            let s = self.scratch_session.read(cx);
            let roots = s.ws.tree.children(ROOT).to_vec();
            let items = s.ws.tree.to_items(&roots);
            let blobs: Vec<_> = s.ws.blobs.values().cloned().collect();
            (items, blobs)
        };

        let mut target = self.target;
        let mut fallback_toast = None;
        if let CaptureTarget::Parent(id) = target {
            let exists = {
                let s = self.session.read(cx);
                id == ROOT || s.ws.tree.contains(s.ws.tree.source(id))
            };
            if !exists {
                target = CaptureTarget::TodayJournal;
                self.target = CaptureTarget::TodayJournal;
                self.draft.borrow_mut().target = CaptureTarget::TodayJournal;
                fallback_toast = Some(t!("quick_capture.target_missing").to_string());
            }
        }

        let res = self.session.update(cx, |s, cx| {
            for blob in blobs {
                s.record_image(blob);
            }
            s.capture_items_into(target, items, cx)
        });
        match res {
            Ok(Some(outcome)) => {
                let first = QuickCaptureDraft::reset_scratch_tree(&self.scratch_session, &self.session, cx);
                self.capture_page.update(cx, |p, cx| {
                    p.refresh_reset(cx);
                    p.begin_edit(Target::Text(first), 0, false, cx);
                });
                self.submit_error = None;
                self.picker_open = false;
                self.draft.borrow_mut().target = self.target;
                if open_after {
                    cx.emit(QuickCaptureEvent::SaveAndOpen { outcome, toast: fallback_toast });
                } else {
                    cx.emit(QuickCaptureEvent::Saved { outcome, toast: fallback_toast });
                }
                cx.notify();
                true
            }
            Ok(None) => false,
            Err(err) => {
                self.submit_error = Some(err);
                cx.notify();
                false
            }
        }
    }

    fn dispatch_command(
        &mut self,
        id: &CommandId,
        args: &CommandArgs,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<bool, String> {
        if self.load_error.is_some() || !is_allowed_capture_command(id.as_str()) {
            return Ok(false);
        }
        let res = self.capture_page.update(cx, |p, cx| p.handle_command(id, args, window, cx));
        cx.notify();
        res
    }

    fn dispatch_binding_target(&mut self, target: &BindingTarget, window: &mut Window, cx: &mut Context<Self>) {
        match target {
            BindingTarget::Command { id, args } => {
                if let Err(err) = self.dispatch_command(id, args, window, cx) {
                    self.submit_error = Some(err);
                    cx.notify();
                }
            }
            BindingTarget::Macro(spec) => {
                if self.load_error.is_some() || spec.steps.is_empty() {
                    return;
                }
                let single_step = spec.undo_group == UndoGroupPolicy::SingleStep && spec.steps.len() > 1;
                let before = self.capture_page.read(cx).caret();
                let tx = single_step.then(|| self.scratch_session.update(cx, |s, _| s.begin_transaction()));
                let mut failed = None;
                for step in &spec.steps {
                    if let Err(err) = self.dispatch_command(&step.id, &step.args, window, cx) {
                        failed = Some(err);
                        if spec.on_error != MacroErrorPolicy::Continue {
                            break;
                        }
                    }
                }
                if let Some(tx) = tx {
                    let rollback = failed.is_some() && spec.on_error == MacroErrorPolicy::RollbackAll;
                    let after = self.capture_page.read(cx).caret();
                    let _ = self.scratch_session.update(cx, |s, cx| s.finish_transaction(tx, rollback, before, after, false, false, cx));
                }
                if let Some(err) = failed {
                    self.submit_error = Some(err);
                }
                cx.notify();
            }
            BindingTarget::Script(_) => {}
        }
    }

    fn on_dispatch_action(&mut self, action: &DispatchTarget, window: &mut Window, cx: &mut Context<Self>) {
        match action.target.simple_command_id() {
            Some("quick_capture.save") => {
                self.submit(false, cx);
                return;
            }
            Some("quick_capture.save_and_open") => {
                self.submit(true, cx);
                return;
            }
            Some("quick_capture.destination") => {
                self.toggle_picker(window, cx);
                return;
            }
            Some("quick_capture.clear") => {
                self.clear_draft(window, cx);
                return;
            }
            _ => {}
        }
        if self.picker_open {
            if action.target.simple_command_id() == Some("search.escape") {
                self.picker_open = false;
                self.focus_capture_page(window, cx);
                cx.notify();
            }
            return;
        }
        match action.target.simple_command_id() {
            Some("outline.complete") => {
                self.submit(false, cx);
            }
            Some("search.escape") => {
                self.handle_escape(window, cx);
            }
            Some("app.quick_capture") => {
                self.dismiss(window, cx);
            }
            _ => {
                self.dispatch_binding_target(&action.target, window, cx);
            }
        }
    }

    fn on_capture_key_down(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let ks = &ev.keystroke;
        let primary = if platform::is_mac_like() {
            ks.modifiers.platform && !ks.modifiers.control
        } else {
            ks.modifiers.control && !ks.modifiers.platform
        };
        let weak = cx.weak_entity();
        if primary && !ks.modifiers.alt {
            match ks.key.as_str() {
                "enter" => {
                    let open_after = ks.modifiers.shift;
                    window.prevent_default();
                    cx.stop_propagation();
                    window.defer(cx, move |_, cx| {
                        let _ = weak.update(cx, |this, cx| {
                            this.submit(open_after, cx);
                        });
                    });
                    return;
                }
                "l" if !ks.modifiers.shift => {
                    window.prevent_default();
                    cx.stop_propagation();
                    window.defer(cx, move |window, cx| {
                        let _ = weak.update(cx, |this, cx| this.toggle_picker(window, cx));
                    });
                    return;
                }
                "backspace" if !ks.modifiers.shift => {
                    window.prevent_default();
                    cx.stop_propagation();
                    window.defer(cx, move |window, cx| {
                        let _ = weak.update(cx, |this, cx| this.clear_draft(window, cx));
                    });
                    return;
                }
                _ => {}
            }
        }
        if !ks.modifiers.modified() && ks.key == "escape" {
            window.prevent_default();
            cx.stop_propagation();
            window.defer(cx, move |window, cx| {
                let _ = weak.update(cx, |this, cx| this.handle_escape(window, cx));
            });
        }
    }

    fn handle_picker_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let ks = &ev.keystroke;
        if ks.modifiers.platform || ks.modifiers.control || ks.modifiers.alt {
            return false;
        }
        let len = self.destinations.len();
        match ks.key.as_str() {
            "escape" => {
                self.picker_open = false;
                self.focus_capture_page(window, cx);
                cx.notify();
                true
            }
            "up" => {
                if len > 0 {
                    self.picker_index = if self.picker_index == 0 { len - 1 } else { self.picker_index - 1 };
                    self.picker_scroll.scroll_to_item(self.picker_index);
                    cx.notify();
                }
                true
            }
            "down" => {
                if len > 0 {
                    self.picker_index = (self.picker_index + 1) % len;
                    self.picker_scroll.scroll_to_item(self.picker_index);
                    cx.notify();
                }
                true
            }
            "tab" => {
                if len > 0 {
                    self.picker_index = if ks.modifiers.shift {
                        if self.picker_index == 0 {
                            len - 1
                        } else {
                            self.picker_index - 1
                        }
                    } else {
                        (self.picker_index + 1) % len
                    };
                    self.picker_scroll.scroll_to_item(self.picker_index);
                    cx.notify();
                }
                true
            }
            "enter" => {
                if let Some(choice) = self.destinations.get(self.picker_index).cloned() {
                    self.set_target(choice.target, cx);
                    self.focus_capture_page(window, cx);
                }
                true
            }
            _ => false,
        }
    }

    fn render_destination_picker(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let k = theme.ui_scale;
        let has_starred = self.destinations.iter().any(|d| d.is_starred);
        let mut saw_starred_header = false;
        let mut rows: Vec<AnyElement> = Vec::with_capacity(self.destinations.len() + usize::from(has_starred));

        for (idx, choice) in self.destinations.iter().enumerate() {
            if choice.is_starred && !saw_starred_header {
                saw_starred_header = true;
                rows.push(
                    div()
                        .px(px(10. * k))
                        .pt(px(6. * k))
                        .pb(px(2. * k))
                        .text_size(theme.font_size.xs)
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.colors.faint)
                        .child(t!("quick_capture.starred_section"))
                        .into_any_element(),
                );
            }
            let selected = idx == self.picker_index;
            let active = choice.target == self.target;
            let target = choice.target;
            rows.push(
                HoverRow::new(("qc-dest-row", idx))
                    .h_flex()
                    .h(px((PICKER_ROW_H * k).round()))
                    .px(px(10. * k))
                    .mx(px(4. * k))
                    .gap_2()
                    .rounded(theme.radius.sm)
                    .when(selected, |d| d.bg(theme.colors.row_selected))
                    .child(Icon::new(choice.icon).size(SM).color(if active { theme.colors.accent } else { theme.colors.muted }))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate_line()
                            .text_size(theme.font_size.sub)
                            .text_color(theme.colors.text)
                            .when(active, |d| d.font_weight(FontWeight::MEDIUM))
                            .child(choice.label.clone()),
                    )
                    .when(active, |d| d.child(Icon::new("check").size(SM).color(theme.colors.accent)))
                    .on_left_mouse_down(|_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        this.set_target(target, cx);
                        this.focus_capture_page(window, cx);
                    }))
                    .into_any_element(),
            );
        }

        let list = v_flex()
            .id("qc-picker-scroll")
            .max_h(px((150. * k).round()))
            .py(px(4. * k))
            .overflow_y_scroll()
            .track_scroll(&self.picker_scroll)
            .children(rows);

        deferred(
            div()
                .id("qc-destination-picker")
                .occlude()
                .absolute()
                .top(px(4. * k))
                .right(px(14. * k))
                .w(px((240. * k).round()))
                .track_focus(&self.picker_focus)
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                    if this.handle_picker_key(ev, window, cx) {
                        cx.stop_propagation();
                    }
                }))
                .rounded(theme.radius.md)
                .surface(&theme, Surface::Overlay)
                .child(ScrollArea::new("qc-picker-bar", &self.picker_scroll, list)),
        )
        .with_priority(3)
        .into_any_element()
    }

    fn render_card(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let k = theme.ui_scale;
        let (dest_icon, dest_label) = self.current_destination_display(cx);
        let has_draft = QuickCaptureDraft::has_draft_content(&self.scratch_session, cx);
        let can_save = self.can_save(cx);
        let picker_open = self.picker_open;
        let standalone = self.standalone_window;

        let header = h_flex()
            .id("qc-header")
            .flex_none()
            .justify_between()
            .px(px(14. * k))
            .py(px(10. * k))
            .gap_2()
            .divider_b(&theme)
            .when(standalone, |d| {
                d.on_mouse_down(MouseButton::Left, |_, window, _| {
                    window.start_window_move();
                })
            })
            .child(
                h_flex().gap_2().min_w_0().child(Icon::new("notebook-pen").size(MD).color(theme.colors.accent)).child(
                    div()
                        .text_size(theme.font_size.sub)
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.colors.text)
                        .child(t!("quick_capture.title")),
                ),
            )
            .child(
                h_flex()
                    .gap(px(6. * k))
                    .when(self.load_error.is_none(), |d| {
                        d.child(
                            h_flex()
                                .id("qc-target-pill")
                                .h(px((24. * k).round()))
                                .px(px(8. * k))
                                .gap(px(5. * k))
                                .max_w(px(210. * k))
                                .rounded(theme.radius.sm)
                                .cursor_pointer()
                                .border_1()
                                .border_color(if picker_open { theme.colors.accent } else { theme.colors.border })
                                .bg(if picker_open { theme.colors.accent.opacity(0.12) } else { theme.colors.elevated })
                                .hover(|s| s.bg(theme.colors.hover))
                                .child(Icon::new(dest_icon).size(SM).color(theme.colors.accent))
                                .child(
                                    div()
                                        .min_w_0()
                                        .truncate_line()
                                        .text_size(theme.font_size.xs)
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(theme.colors.text)
                                        .child(dest_label),
                                )
                                .child(Icon::new("chevron-down").size(SM).color(theme.colors.muted))
                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                .on_click(cx.listener(|this, _, window, cx| {
                                    cx.stop_propagation();
                                    this.toggle_picker(window, cx);
                                })),
                        )
                        .when(has_draft, |d| {
                            d.child(
                                IconButton::new("qc-clear-draft", "circle-x")
                                    .color(theme.colors.muted)
                                    .control_size(ControlSize::Small)
                                    .on_left_mouse_down(|_, _, cx| cx.stop_propagation())
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        cx.stop_propagation();
                                        this.clear_draft(window, cx);
                                    })),
                            )
                        })
                    })
                    .when(!standalone, |d| {
                        d.child(
                            IconButton::new("qc-close", "x")
                                .color(theme.colors.muted)
                                .control_size(ControlSize::Small)
                                .on_click(cx.listener(|this, _, window, cx| this.dismiss(window, cx))),
                        )
                    }),
            );

        let _ = window;
        let base_sheet = |sheet: Sheet| {
            let sheet = sheet.v_flex().track_focus(&self.focus);
            if standalone {
                sheet.size_full().shadow(Vec::new())
            } else {
                sheet.w(px((PANEL_W * k).round())).h(px((PANEL_H * k).round())).max_h(gpui::relative(0.85))
            }
        };

        if let Some(err) = self.load_error.clone() {
            return base_sheet(Sheet::new("quick-capture-sheet"))
                .child(header)
                .child(div().relative().flex_1().min_h_0().w_full().overflow_hidden().child(Banner::danger(err)))
                .child(h_flex().flex_none().justify_end().items_end().px(px(14. * k)).py(px(12. * k)).child(
                    Button::primary("qc-open-flowie", t!("quick_capture.open_flowie")).on_click(cx.listener(|_, _, _, cx| {
                        cx.emit(QuickCaptureEvent::OpenMainWindow);
                    })),
                ))
                .into_any_element();
        }

        let mut body = div()
            .id("qc-editor-body")
            .relative()
            .flex_1()
            .min_h_0()
            .w_full()
            .overflow_hidden()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    if this.picker_open {
                        this.picker_open = false;
                        this.focus_capture_page(window, cx);
                        cx.notify();
                    }
                }),
            )
            .child(div().size_full().child(self.capture_page.clone()));
        if picker_open {
            body = body.child(self.render_destination_picker(cx));
        }

        let error_banner = self.submit_error.as_ref().map(|err| div().flex_none().child(Banner::danger(err.clone())));

        let save_stroke = if platform::is_mac_like() { "cmd-enter" } else { "ctrl-enter" };
        let open_stroke = if platform::is_mac_like() { "cmd-shift-enter" } else { "ctrl-shift-enter" };
        let clear_stroke = if platform::is_mac_like() { "cmd-backspace" } else { "ctrl-backspace" };
        let hint_text = if has_draft {
            t!(
                "quick_capture.hint_draft",
                save = platform::key_text(save_stroke),
                open = platform::key_text(open_stroke),
                clear = platform::key_text(clear_stroke)
            )
        } else {
            t!("quick_capture.hint", save = platform::key_text(save_stroke), open = platform::key_text(open_stroke))
        };

        let footer = h_flex()
            .flex_none()
            .justify_between()
            .px(px(14. * k))
            .py(px(9. * k))
            .gap_2()
            .divider_t(&theme)
            .bg(theme.colors.elevated.opacity(0.55))
            .child(div().flex_1().min_w_0().truncate_line().text_size(theme.font_size.xs).text_color(theme.colors.faint).child(hint_text))
            .child(
                h_flex()
                    .flex_none()
                    .gap(px(6. * k))
                    .child(
                        Button::secondary("qc-save-open", t!("quick_capture.save_and_open"))
                            .control_size(ControlSize::Small)
                            .disabled(!can_save)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.submit(true, cx);
                            })),
                    )
                    .child(
                        Button::primary("qc-save", t!("quick_capture.save")).control_size(ControlSize::Small).disabled(!can_save).on_click(
                            cx.listener(|this, _, _, cx| {
                                this.submit(false, cx);
                            }),
                        ),
                    ),
            );

        base_sheet(Sheet::new("quick-capture-sheet")).child(header).child(body).children(error_banner).child(footer).into_any_element()
    }
}

impl Render for QuickCapturePanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.standalone_window {
            if let Some(cfg_entity) = &self.config {
                let cfg = cfg_entity.read(cx).config();
                let resolved = ThemeRegistry::global(cx).resolve(&cfg.theme_options(window.appearance()));
                set_active_theme(resolved, cx);
            }
        }
        let theme = cx.theme();
        let k = theme.ui_scale;
        let card = self.render_card(window, cx);

        let mut key_ctx = KeyContext::default();
        key_ctx.add("Modal");
        key_ctx.add("QuickCapture");
        if self.load_error.is_none() && !self.picker_open {
            key_ctx.add("Page");
            self.capture_page.read(cx).key_contexts(cx).apply_to(&mut key_ctx);
        }

        if self.standalone_window {
            if platform::OS == Os::Linux && matches!(window.window_decorations(), Decorations::Client { .. }) {
                const INSET: f32 = 10.;
                window.set_client_inset(px(INSET));
                let shadow = BoxShadow {
                    color: gpui::black().opacity(0.28),
                    offset: point(px(0.), px(3.)),
                    blur_radius: px(INSET - 2.),
                    spread_radius: px(0.),
                    inset: false,
                };
                return div()
                    .key_context(key_ctx)
                    .capture_key_down(cx.listener(Self::on_capture_key_down))
                    .on_action(cx.listener(Self::on_dispatch_action))
                    .size_full()
                    .p(px(INSET))
                    .child(div().size_full().rounded(theme.radius.lg).shadow(vec![shadow]).overflow_hidden().child(card))
                    .into_any_element();
            }
            // Windows draws no edge around the window (see `hide_popup_border`), and macOS
            // draws its shadow and edge itself.
            return div()
                .key_context(key_ctx)
                .capture_key_down(cx.listener(Self::on_capture_key_down))
                .on_action(cx.listener(Self::on_dispatch_action))
                .size_full()
                .rounded(theme.radius.lg)
                .when(platform::OS == Os::Windows, |d| d.border_1().border_color(theme.colors.border))
                .overflow_hidden()
                .child(card)
                .into_any_element();
        }

        Scrim::new()
            .items_start()
            .pt(px((72. * k).round()))
            .on_left_mouse_down(cx.listener(|this, _, window, cx| this.dismiss(window, cx)))
            .child(
                div()
                    .key_context(key_ctx)
                    .capture_key_down(cx.listener(Self::on_capture_key_down))
                    .on_action(cx.listener(Self::on_dispatch_action))
                    .child(card),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use flowie_core::{BlockKind, Tree, ROOT};
    use flowie_doc::capture::CaptureTarget;
    use flowie_doc::Workspace;
    use gpui::TestAppContext;

    use super::*;
    use crate::commands::keymap::KeymapEngine;
    use crate::services::session::DocumentSession;

    fn install_test_keymap(cx: &mut TestAppContext) {
        let cfg = AppConfig::default();
        let host_plat = crate::platform::create_host();
        cx.update(|cx| {
            crate::platform::install_platform(host_plat.clone(), cx);
            KeymapEngine::install(&cfg, host_plat.as_ref(), cx);
        });
    }

    #[gpui::test]
    fn quick_capture_supports_multiline_multi_bullet_nested_capture_and_atomic_undo(cx: &mut TestAppContext) {
        install_test_keymap(cx);
        let session = cx.new(|_| DocumentSession::new(Workspace::new(Tree::new()), None, &[], None));
        let draft: SharedCaptureDraft = Rc::new(RefCell::new(QuickCaptureDraft::default()));
        let events = Rc::new(RefCell::new(Vec::new()));

        let sess1 = session.clone();
        let draft1 = draft.clone();
        let (panel, vcx) = cx.add_window_view(move |window, cx| QuickCapturePanel::new(sess1, None, draft1, None, false, window, cx));
        let ev_sub = events.clone();
        let _sub = vcx.update(|_, cx| cx.subscribe(&panel, move |_, e: &QuickCaptureEvent, _| ev_sub.borrow_mut().push(e.clone())));
        vcx.run_until_parked();

        // Multi-line first bullet via Shift+Enter.
        vcx.simulate_input("First line");
        vcx.simulate_keystrokes("shift-enter");
        vcx.simulate_input("Second line");
        // Second bullet indented as a child via Enter + Tab.
        vcx.simulate_keystrokes("enter");
        vcx.simulate_input("Nested child");
        vcx.simulate_keystrokes("tab");
        // Third sibling child that we undo locally without touching main_session's undo stack.
        vcx.simulate_keystrokes("enter");
        vcx.simulate_input("Discard me");
        vcx.run_until_parked();

        let undo_key = if platform::is_mac_like() { "cmd-z" } else { "ctrl-z" };
        vcx.simulate_keystrokes(undo_key);
        vcx.simulate_keystrokes(undo_key);
        vcx.run_until_parked();

        session.read_with(vcx, |s, _| {
            assert!(!s.ws.history.can_undo(), "scratch edits and undo must not touch main session history");
            assert!(s.ws.tree.children(ROOT).is_empty());
        });

        let submit_key = if platform::is_mac_like() { "cmd-enter" } else { "ctrl-enter" };
        vcx.simulate_keystrokes(submit_key);
        vcx.run_until_parked();

        let outcome = match events.borrow().as_slice() {
            [QuickCaptureEvent::Saved { outcome, toast: None }] => *outcome,
            other => panic!("expected Saved event without toast, got {other:?}"),
        };

        session.read_with(vcx, |s, _| {
            let captured = s.ws.tree.node(outcome.first);
            assert_eq!(captured.text, "First line\nSecond line");
            let kids = s.ws.tree.children(outcome.first);
            assert_eq!(kids.len(), 1);
            assert_eq!(s.ws.tree.node(kids[0]).text, "Nested child");
            assert!(s.ws.history.can_undo());
        });

        // Scratch outline is reset to a single empty bullet with clean undo history and active edit.
        panel.read_with(vcx, |p, cx| {
            let sc = p.scratch_session.read(cx);
            assert_eq!(sc.ws.tree.children(ROOT).len(), 1);
            assert_eq!(sc.ws.tree.node(sc.ws.tree.children(ROOT)[0]).text, "");
            assert!(!sc.ws.history.can_undo());
            assert!(p.capture_page.read(cx).edit.is_some());
        });

        // One undo in main_session atomically reverts the entire multi-bullet capture.
        session.update(vcx, |s, cx| {
            assert!(s.undo(cx).is_some());
        });
        session.read_with(vcx, |s, _| {
            assert!(!s.ws.tree.contains(outcome.first));
            assert!(s.ws.tree.children(ROOT).is_empty());
        });
    }

    #[gpui::test]
    fn quick_capture_preserves_scratch_outline_on_escape_and_clears_on_save(cx: &mut TestAppContext) {
        install_test_keymap(cx);
        let mut tree = Tree::new();
        let project = tree.create_at(ROOT, 0, "Project Alpha");
        tree.set_star(project, "a".into());
        tree.take_journal();
        let session = cx.new(|_| DocumentSession::new(Workspace::new(tree), None, &[], None));
        let draft: SharedCaptureDraft = Rc::new(RefCell::new(QuickCaptureDraft::default()));

        let events = Rc::new(RefCell::new(Vec::new()));
        let draft_open1 = draft.clone();
        let sess1 = session.clone();
        let (panel, vcx) = cx.add_window_view(move |window, cx| QuickCapturePanel::new(sess1, None, draft_open1, None, false, window, cx));
        let ev1 = events.clone();
        let _sub = vcx.update(|_, cx| cx.subscribe(&panel, move |_, e: &QuickCaptureEvent, _| ev1.borrow_mut().push(e.clone())));
        vcx.run_until_parked();

        // Type bullet + note, convert to todo, pick starred Project Alpha, then dismiss with Esc.
        vcx.simulate_input("Ship global hotkey #launch");
        vcx.simulate_keystrokes("alt-enter");
        vcx.simulate_input("Verify macOS and Windows");
        vcx.run_until_parked();

        // First Escape leaves note back to bullet text; second Escape dismisses Quick Capture.
        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        assert!(events.borrow().is_empty(), "first Escape in note returns to bullet text");
        assert!(panel.read_with(vcx, |p, cx| !p.capture_page.read(cx).is_editing_note()));

        panel.update(vcx, |p, cx| {
            let id = p.scratch_session.read(cx).ws.tree.children(ROOT)[0];
            p.scratch_session.update(cx, |s, _| s.ws.tree.set_kind(id, BlockKind::Todo));
            p.set_target(CaptureTarget::Parent(project), cx);
        });
        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        assert_eq!(events.borrow().as_slice(), &[QuickCaptureEvent::Dismiss]);
        assert_eq!(draft.borrow().target, CaptureTarget::Parent(project));

        // Re-open with the shared draft: scratch outline restores, and Save commits & clears it.
        let draft_open2 = draft.clone();
        let sess2 = session.clone();
        let panel2 = vcx.update(|window, cx| cx.new(|cx| QuickCapturePanel::new(sess2, None, draft_open2, None, true, window, cx)));
        let events2 = Rc::new(RefCell::new(Vec::new()));
        let ev2 = events2.clone();
        let _sub2 = vcx.update(|_, cx| cx.subscribe(&panel2, move |_, e: &QuickCaptureEvent, _| ev2.borrow_mut().push(e.clone())));

        panel2.update(vcx, |p, cx| {
            let sc = p.scratch_session.read(cx);
            let id = sc.ws.tree.children(ROOT)[0];
            assert_eq!(sc.ws.tree.node(id).text, "Ship global hotkey #launch");
            assert_eq!(sc.ws.tree.node(id).note, "Verify macOS and Windows");
            assert_eq!(sc.ws.tree.node(id).kind, BlockKind::Todo);
            assert!(p.submit(false, cx));
        });
        vcx.run_until_parked();

        panel2.read_with(vcx, |p, cx| {
            assert!(!QuickCaptureDraft::has_draft_content(&p.scratch_session, cx));
            assert!(!p.scratch_session.read(cx).ws.history.can_undo());
        });
        assert_eq!(draft.borrow().target, CaptureTarget::Parent(project), "destination sticks across captures");

        session.read_with(vcx, |s, _| {
            let kids = s.ws.tree.children(project);
            assert_eq!(kids.len(), 1);
            let node = s.ws.tree.node(kids[0]);
            assert_eq!(node.text, "Ship global hotkey #launch");
            assert_eq!(node.note, "Verify macOS and Windows");
            assert_eq!(node.kind, BlockKind::Todo);
        });
        assert!(matches!(events2.borrow().as_slice(), [QuickCaptureEvent::Saved { toast: None, .. }]));
    }

    #[gpui::test]
    fn quick_capture_falls_back_when_selected_bullet_is_deleted(cx: &mut TestAppContext) {
        let mut tree = Tree::new();
        let temp_page = tree.create_at(ROOT, 0, "Ephemeral");
        tree.set_star(temp_page, "a".into());
        tree.take_journal();
        let session = cx.new(|_| DocumentSession::new(Workspace::new(tree), None, &[], None));
        let draft: SharedCaptureDraft =
            Rc::new(RefCell::new(QuickCaptureDraft { scratch_session: None, target: CaptureTarget::Parent(temp_page) }));

        let draft1 = draft.clone();
        let sess1 = session.clone();
        let (panel, vcx) = cx.add_window_view(move |window, cx| QuickCapturePanel::new(sess1, None, draft1, None, false, window, cx));
        let events = Rc::new(RefCell::new(Vec::new()));
        let ev_sub = events.clone();
        let _sub = vcx.update(|_, cx| cx.subscribe(&panel, move |_, e: &QuickCaptureEvent, _| ev_sub.borrow_mut().push(e.clone())));

        panel.update(vcx, |p, cx| {
            let id = p.scratch_session.read(cx).ws.tree.children(ROOT)[0];
            p.scratch_session.update(cx, |s, _| s.ws.tree.set_text(id, "Fallback test"));
        });

        // Delete `temp_page` behind the panel's back before submitting.
        session.update(vcx, |s, cx| {
            let _ = s.transact(
                None,
                |_| None,
                false,
                false,
                cx,
                |ws| {
                    ws.tree.trash(temp_page);
                    Ok(())
                },
            );
        });
        // Even if target was set right before deletion, submitting safely falls back to Today's Journal.
        panel.update(vcx, |p, cx| {
            p.target = CaptureTarget::Parent(temp_page);
            assert!(p.submit(true, cx));
        });
        assert!(matches!(events.borrow().as_slice(), [QuickCaptureEvent::SaveAndOpen { toast: Some(_), .. }]));
    }

    #[gpui::test]
    fn quick_capture_blocks_submission_when_session_has_load_error(cx: &mut TestAppContext) {
        let session = cx.new(|_| DocumentSession::new(Workspace::new(Tree::new()), None, &[], None));
        let draft: SharedCaptureDraft = Rc::new(RefCell::new(QuickCaptureDraft::default()));
        let scratch = cx.update(|cx| draft.borrow_mut().ensure_session(&session, cx));
        scratch.update(cx, |s, _| {
            let id = s.ws.tree.children(ROOT)[0];
            s.ws.tree.set_text(id, "Must not write");
        });

        let sess1 = session.clone();
        let draft1 = draft.clone();
        let (panel, vcx) =
            cx.add_window_view(move |window, cx| QuickCapturePanel::new(sess1, None, draft1, Some("DB locked".into()), true, window, cx));
        let events = Rc::new(RefCell::new(Vec::new()));
        let ev_sub = events.clone();
        let _sub = vcx.update(|_, cx| cx.subscribe(&panel, move |_, e: &QuickCaptureEvent, _| ev_sub.borrow_mut().push(e.clone())));

        panel.update(vcx, |p, cx| {
            assert!(!p.can_save(cx));
            assert!(!p.submit(false, cx));
        });

        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        assert_eq!(events.borrow().as_slice(), &[QuickCaptureEvent::Dismiss]);
    }

    #[gpui::test]
    fn quick_capture_field_keystrokes_never_panic_on_reentrancy(cx: &mut TestAppContext) {
        install_test_keymap(cx);
        let session = cx.new(|_| DocumentSession::new(Workspace::new(Tree::new()), None, &[], None));
        let draft: SharedCaptureDraft = Rc::new(RefCell::new(QuickCaptureDraft::default()));
        let events = Rc::new(RefCell::new(Vec::new()));
        let sess1 = session.clone();
        let draft1 = draft.clone();
        let (panel, vcx) = cx.add_window_view(move |window, cx| QuickCapturePanel::new(sess1, None, draft1, None, false, window, cx));
        let ev_sub = events.clone();
        let _sub = vcx.update(|_, cx| cx.subscribe(&panel, move |_, e: &QuickCaptureEvent, _| ev_sub.borrow_mut().push(e.clone())));
        vcx.run_until_parked();

        // Typing, entering note via Alt+Enter, and returning to text via Escape.
        vcx.simulate_input("First thought");
        vcx.run_until_parked();
        vcx.simulate_keystrokes("alt-enter");
        vcx.run_until_parked();
        assert!(panel.read_with(vcx, |p, cx| p.capture_page.read(cx).is_editing_note()));
        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        assert!(panel.read_with(vcx, |p, cx| !p.capture_page.read(cx).is_editing_note()));

        // Primary+L opens picker, Down navigates, Escape returns focus to capture_page.
        let toggle_picker = if platform::is_mac_like() { "cmd-l" } else { "ctrl-l" };
        vcx.simulate_keystrokes(toggle_picker);
        vcx.run_until_parked();
        assert!(panel.read_with(vcx, |p, _| p.picker_open));
        vcx.simulate_keystrokes("down");
        vcx.run_until_parked();
        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        assert!(!panel.read_with(vcx, |p, _| p.picker_open));
        assert!(vcx.update(|window, cx| panel.read(cx).capture_page.read(cx).focus.is_focused(window)));

        // Primary+Backspace clears draft while capture_page is focused.
        let clear_draft = if platform::is_mac_like() { "cmd-backspace" } else { "ctrl-backspace" };
        vcx.simulate_keystrokes(clear_draft);
        vcx.run_until_parked();
        assert!(panel.read_with(vcx, |p, cx| !QuickCaptureDraft::has_draft_content(&p.scratch_session, cx)));

        // Type again and submit via Primary+Enter while capture_page is focused.
        vcx.simulate_input("Captured cleanly");
        vcx.run_until_parked();
        let submit_key = if platform::is_mac_like() { "cmd-enter" } else { "ctrl-enter" };
        vcx.simulate_keystrokes(submit_key);
        vcx.run_until_parked();
        assert!(matches!(events.borrow().as_slice(), [QuickCaptureEvent::Saved { .. }]));
        assert!(panel.read_with(vcx, |p, cx| !QuickCaptureDraft::has_draft_content(&p.scratch_session, cx)));
    }

    #[gpui::test]
    fn quick_capture_windows_keymap_overrides_delete_word_and_complete(cx: &mut TestAppContext) {
        let cfg = AppConfig::default();
        let host_plat = crate::platform::create_host();
        cx.update(|cx| {
            crate::platform::install_platform(host_plat.clone(), cx);
            KeymapEngine::install_for_os(&cfg, platform::Os::Windows, host_plat.as_ref(), cx);
        });

        let session = cx.new(|_| DocumentSession::new(Workspace::new(Tree::new()), None, &[], None));
        let draft: SharedCaptureDraft = Rc::new(RefCell::new(QuickCaptureDraft::default()));
        let events = Rc::new(RefCell::new(Vec::new()));
        let sess1 = session.clone();
        let draft1 = draft.clone();
        let (panel, vcx) = cx.add_window_view(move |window, cx| QuickCapturePanel::new(sess1, None, draft1, None, false, window, cx));
        let ev_sub = events.clone();
        let _sub = vcx.update(|_, cx| cx.subscribe(&panel, move |_, e: &QuickCaptureEvent, _| ev_sub.borrow_mut().push(e.clone())));
        vcx.run_until_parked();

        vcx.simulate_input("Two words");
        vcx.run_until_parked();
        vcx.simulate_keystrokes("ctrl-backspace");
        vcx.run_until_parked();
        assert!(panel.read_with(vcx, |p, cx| !QuickCaptureDraft::has_draft_content(&p.scratch_session, cx)));

        vcx.simulate_input("Windows submit");
        vcx.run_until_parked();
        vcx.simulate_keystrokes("ctrl-enter");
        vcx.run_until_parked();
        assert!(matches!(events.borrow().as_slice(), [QuickCaptureEvent::Saved { .. }]));
        assert!(panel.read_with(vcx, |p, cx| !QuickCaptureDraft::has_draft_content(&p.scratch_session, cx)));
    }
}
