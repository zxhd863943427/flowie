//! Modal & popup overlay stack isolating focus and key contexts (`Modal`) above `PageHost`.

use flowie_core::{BlockKind, NodeId};
use gpui::{div, prelude::*, AnyElement, App, Context, Entity, EventEmitter, Pixels, Point, Subscription, Window};

use crate::command_schema::BindingTarget;
use crate::overlays::calendar::{CalendarEvent, CalendarOverlay};
use crate::overlays::close_dialog::{CloseDialog, CloseDialogEvent};
use crate::overlays::context_menu::{BulletContextMenu, ContextMenuEvent};
use crate::overlays::format_menu::{FormatMenu, FormatMenuEvent};
use crate::overlays::image_preview::{ImagePreviewEvent, ImagePreviewModal};
use crate::overlays::palette::{PaletteChoice, PaletteEvent, PaletteModal, PaletteMode};
use crate::overlays::quick_capture::{QuickCaptureEvent, QuickCapturePanel};
use crate::overlays::templates::{TemplatesEvent, TemplatesModal};
use crate::overlays::update_dialog::{UpdateDialog, UpdateDialogEvent};
use crate::services::updater::UpdateRelease;
use crate::share::export::{PackageExportEvent, PackageExportModal};
use crate::share::import::{PackageImportEvent, PackageImportModal};

#[derive(Clone, Debug)]
pub enum OverlayAction {
    PaletteSelected { mode: PaletteMode, choice: PaletteChoice },
    CalendarOpenDay(String),
    CalendarSearchDate(String),
    TemplateJump(NodeId),
    QuickCaptureOpenNode { parent: NodeId, node: NodeId },
    ContextMenu(ContextMenuEvent),
    FormatRun(BindingTarget),
    ExportPackage { file_name: String, bytes: Vec<u8> },
    OpenGeneralSettings,
    ImportApplied { parent: NodeId, highlight_nodes: Vec<NodeId>, reveal_node: Option<NodeId>, toast: String },
    CloseDialogHideToTray { remember: bool },
    CloseDialogQuit { remember: bool },
    UpdateInstall(UpdateRelease),
    UpdateSkip(String),
    Toast(String),
    ClosedAll,
}

enum OverlayEntry {
    Palette(Entity<PaletteModal>),
    Templates(Entity<TemplatesModal>),
    QuickCapture(Entity<QuickCapturePanel>),
    Calendar(Entity<CalendarOverlay>),
    ImagePreview(Entity<ImagePreviewModal>),
    ContextMenu(Entity<BulletContextMenu>),
    FormatMenu(Entity<FormatMenu>),
    ExportPackage(Entity<PackageExportModal>),
    ImportPackage(Entity<PackageImportModal>),
    CloseDialog(Entity<CloseDialog>),
    UpdateDialog(Entity<UpdateDialog>),
}

impl OverlayEntry {
    fn focus(&self, window: &mut Window, cx: &mut App) {
        let handle = match self {
            Self::Palette(e) => {
                let field = e.read(cx).query_field.clone();
                field.read(cx).focus_handle().clone()
            }
            Self::Templates(e) => e.read(cx).active_focus_handle(cx),
            Self::QuickCapture(e) => e.read(cx).active_focus_handle(cx),
            Self::Calendar(e) => e.read(cx).focus_handle(),
            Self::ImagePreview(e) => e.read(cx).focus_handle(),
            Self::ContextMenu(e) => e.read(cx).focus_handle(),
            Self::FormatMenu(e) => e.read(cx).focus_handle(),
            Self::ExportPackage(e) => {
                let field = e.read(cx).title_field.clone();
                field.read(cx).focus_handle().clone()
            }
            Self::ImportPackage(e) => e.read(cx).focus_handle(),
            Self::CloseDialog(e) => e.read(cx).focus_handle(),
            Self::UpdateDialog(e) => e.read(cx).focus_handle(),
        };
        window.focus(&handle, cx);
    }

    fn render(&self) -> AnyElement {
        match self {
            Self::Palette(e) => e.clone().into_any_element(),
            Self::Templates(e) => e.clone().into_any_element(),
            Self::QuickCapture(e) => e.clone().into_any_element(),
            Self::Calendar(e) => e.clone().into_any_element(),
            Self::ImagePreview(e) => e.clone().into_any_element(),
            Self::ContextMenu(e) => e.clone().into_any_element(),
            Self::FormatMenu(e) => e.clone().into_any_element(),
            Self::ExportPackage(e) => e.clone().into_any_element(),
            Self::ImportPackage(e) => e.clone().into_any_element(),
            Self::CloseDialog(e) => e.clone().into_any_element(),
            Self::UpdateDialog(e) => e.clone().into_any_element(),
        }
    }

    fn key_context_name(&self) -> &'static str {
        match self {
            Self::Palette(_) => "Palette",
            Self::ContextMenu(_) | Self::FormatMenu(_) => "Menu",
            _ => "Modal",
        }
    }
}

struct StackFrame {
    entry: OverlayEntry,
    _sub: Subscription,
}

#[derive(Default)]
pub struct OverlayStack {
    frames: Vec<StackFrame>,
    pending_focus_top: bool,
}

impl EventEmitter<OverlayAction> for OverlayStack {}

impl OverlayStack {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }

    pub fn is_palette_open(&self) -> bool {
        matches!(self.frames.last().map(|f| &f.entry), Some(OverlayEntry::Palette(_)))
    }

    pub fn is_close_dialog_open(&self) -> bool {
        self.frames.iter().any(|f| matches!(f.entry, OverlayEntry::CloseDialog(_)))
    }

    pub fn is_update_dialog_open(&self) -> bool {
        self.frames.iter().any(|f| matches!(f.entry, OverlayEntry::UpdateDialog(_)))
    }

    pub fn top_key_context(&self) -> Option<&'static str> {
        self.frames.last().map(|f| f.entry.key_context_name())
    }

    pub fn active_palette(&self) -> Option<&Entity<PaletteModal>> {
        self.frames.iter().rev().find_map(|f| match &f.entry {
            OverlayEntry::Palette(e) => Some(e),
            _ => None,
        })
    }

    pub fn active_templates(&self) -> Option<&Entity<TemplatesModal>> {
        self.frames.iter().rev().find_map(|f| match &f.entry {
            OverlayEntry::Templates(e) => Some(e),
            _ => None,
        })
    }

    pub fn active_quick_capture(&self) -> Option<&Entity<QuickCapturePanel>> {
        self.frames.iter().rev().find_map(|f| match &f.entry {
            OverlayEntry::QuickCapture(e) => Some(e),
            _ => None,
        })
    }

    pub fn active_export(&self) -> Option<&Entity<PackageExportModal>> {
        self.frames.iter().rev().find_map(|f| match &f.entry {
            OverlayEntry::ExportPackage(e) => Some(e),
            _ => None,
        })
    }

    pub fn active_import(&self) -> Option<&Entity<PackageImportModal>> {
        self.frames.iter().rev().find_map(|f| match &f.entry {
            OverlayEntry::ImportPackage(e) => Some(e),
            _ => None,
        })
    }

    pub fn active_close_dialog(&self) -> Option<&Entity<CloseDialog>> {
        self.frames.iter().rev().find_map(|f| match &f.entry {
            OverlayEntry::CloseDialog(e) => Some(e),
            _ => None,
        })
    }

    pub fn clear(&mut self, window: Option<&mut Window>, cx: &mut Context<Self>) -> bool {
        if self.frames.is_empty() {
            return false;
        }
        self.frames.clear();
        self.pending_focus_top = false;
        let _ = window;
        cx.emit(OverlayAction::ClosedAll);
        cx.notify();
        true
    }

    pub fn pop(&mut self, window: Option<&mut Window>, cx: &mut Context<Self>) -> bool {
        if self.frames.pop().is_none() {
            return false;
        }
        if let Some(top) = self.frames.last() {
            if let Some(w) = window {
                top.entry.focus(w, cx);
            } else {
                self.pending_focus_top = true;
            }
        } else {
            cx.emit(OverlayAction::ClosedAll);
        }
        cx.notify();
        true
    }

    pub fn push_palette(&mut self, entity: Entity<PaletteModal>, clear_existing: bool, cx: &mut Context<Self>) {
        if clear_existing {
            self.frames.clear();
        }
        let sub = cx.subscribe(&entity, |this, _, ev: &PaletteEvent, cx| match ev {
            PaletteEvent::Selected { mode, choice } => {
                let mode = mode.clone();
                let choice = choice.clone();
                this.pop(None, cx);
                cx.emit(OverlayAction::PaletteSelected { mode, choice });
            }
            PaletteEvent::Closed => {
                this.pop(None, cx);
            }
        });
        self.frames.push(StackFrame { entry: OverlayEntry::Palette(entity), _sub: sub });
        cx.notify();
    }

    pub fn push_templates(&mut self, entity: Entity<TemplatesModal>, cx: &mut Context<Self>) {
        self.frames.clear();
        let sub = cx.subscribe(&entity, |this, _, ev: &TemplatesEvent, cx| match ev {
            TemplatesEvent::Jump(id) => {
                let id = *id;
                this.pop(None, cx);
                cx.emit(OverlayAction::TemplateJump(id));
            }
            TemplatesEvent::Closed => {
                this.pop(None, cx);
            }
        });
        self.frames.push(StackFrame { entry: OverlayEntry::Templates(entity), _sub: sub });
        cx.notify();
    }

    pub fn push_quick_capture(&mut self, entity: Entity<QuickCapturePanel>, cx: &mut Context<Self>) {
        self.frames.clear();
        let sub = cx.subscribe(&entity, |this, _, ev: &QuickCaptureEvent, cx| match ev {
            QuickCaptureEvent::Saved { toast, .. } => {
                let toast = toast.clone();
                this.pop(None, cx);
                if let Some(msg) = toast {
                    cx.emit(OverlayAction::Toast(msg));
                }
            }
            QuickCaptureEvent::SaveAndOpen { outcome, toast } => {
                let parent = outcome.parent;
                let node = outcome.first;
                let toast = toast.clone();
                this.pop(None, cx);
                if let Some(msg) = toast {
                    cx.emit(OverlayAction::Toast(msg));
                }
                cx.emit(OverlayAction::QuickCaptureOpenNode { parent, node });
            }
            QuickCaptureEvent::OpenMainWindow | QuickCaptureEvent::Dismiss => {
                this.pop(None, cx);
            }
        });
        self.frames.push(StackFrame { entry: OverlayEntry::QuickCapture(entity), _sub: sub });
        cx.notify();
    }

    pub fn push_calendar(&mut self, entity: Entity<CalendarOverlay>, cx: &mut Context<Self>) {
        self.frames.clear();
        let sub = cx.subscribe(&entity, |this, _, ev: &CalendarEvent, cx| match ev {
            CalendarEvent::OpenDay(date) => {
                let d = date.clone();
                this.clear(None, cx);
                cx.emit(OverlayAction::CalendarOpenDay(d));
            }
            CalendarEvent::SearchDate(date) => {
                let d = date.clone();
                this.clear(None, cx);
                cx.emit(OverlayAction::CalendarSearchDate(d));
            }
            CalendarEvent::Close => {
                this.pop(None, cx);
            }
        });
        self.frames.push(StackFrame { entry: OverlayEntry::Calendar(entity), _sub: sub });
        cx.notify();
    }

    pub fn push_image_preview(&mut self, entity: Entity<ImagePreviewModal>, cx: &mut Context<Self>) {
        self.frames.clear();
        let sub = cx.subscribe(&entity, |this, _, ev: &ImagePreviewEvent, cx| match ev {
            ImagePreviewEvent::Close => {
                this.pop(None, cx);
            }
        });
        self.frames.push(StackFrame { entry: OverlayEntry::ImagePreview(entity), _sub: sub });
        cx.notify();
    }

    pub fn push_context_menu(&mut self, entity: Entity<BulletContextMenu>, cx: &mut Context<Self>) {
        self.frames.clear();
        let sub = cx.subscribe(&entity, |this, _, ev: &ContextMenuEvent, cx| {
            let ev = ev.clone();
            this.pop(None, cx);
            if !matches!(ev, ContextMenuEvent::Close) {
                cx.emit(OverlayAction::ContextMenu(ev));
            }
        });
        self.frames.push(StackFrame { entry: OverlayEntry::ContextMenu(entity), _sub: sub });
        cx.notify();
    }

    pub fn push_format_menu(&mut self, entity: Entity<FormatMenu>, cx: &mut Context<Self>) {
        self.frames.clear();
        let sub = cx.subscribe(&entity, |this, _, ev: &FormatMenuEvent, cx| match ev {
            FormatMenuEvent::Run(target) => {
                let t = target.clone();
                this.pop(None, cx);
                cx.emit(OverlayAction::FormatRun(t));
            }
            FormatMenuEvent::Close => {
                this.pop(None, cx);
            }
        });
        self.frames.push(StackFrame { entry: OverlayEntry::FormatMenu(entity), _sub: sub });
        cx.notify();
    }

    pub fn push_export_package(&mut self, entity: Entity<PackageExportModal>, cx: &mut Context<Self>) {
        self.frames.clear();
        let sub = cx.subscribe(&entity, |this, _, ev: &PackageExportEvent, cx| match ev {
            PackageExportEvent::Export { file_name, bytes } => {
                let file_name = file_name.clone();
                let bytes = bytes.clone();
                this.pop(None, cx);
                cx.emit(OverlayAction::ExportPackage { file_name, bytes });
            }
            PackageExportEvent::OpenGeneralSettings => {
                this.pop(None, cx);
                cx.emit(OverlayAction::OpenGeneralSettings);
            }
            PackageExportEvent::Close => {
                this.pop(None, cx);
            }
        });
        self.frames.push(StackFrame { entry: OverlayEntry::ExportPackage(entity), _sub: sub });
        cx.notify();
    }

    pub fn push_import_package(&mut self, entity: Entity<PackageImportModal>, cx: &mut Context<Self>) {
        self.frames.clear();
        let sub = cx.subscribe(&entity, |this, _, ev: &PackageImportEvent, cx| match ev {
            PackageImportEvent::PickParent => {
                cx.emit(OverlayAction::ContextMenu(ContextMenuEvent::MoveTo(Vec::new())));
            }
            PackageImportEvent::Applied { parent, highlight_nodes, reveal_node, toast } => {
                let act = OverlayAction::ImportApplied {
                    parent: *parent,
                    highlight_nodes: highlight_nodes.clone(),
                    reveal_node: *reveal_node,
                    toast: toast.clone(),
                };
                this.pop(None, cx);
                cx.emit(act);
            }
            PackageImportEvent::Toast(msg) => {
                cx.emit(OverlayAction::Toast(msg.clone()));
            }
            PackageImportEvent::Close => {
                this.pop(None, cx);
            }
        });
        self.frames.push(StackFrame { entry: OverlayEntry::ImportPackage(entity), _sub: sub });
        cx.notify();
    }

    pub fn push_close_dialog(&mut self, entity: Entity<CloseDialog>, cx: &mut Context<Self>) {
        if self.is_close_dialog_open() {
            return;
        }
        let sub = cx.subscribe(&entity, |this, _, ev: &CloseDialogEvent, cx| match ev {
            CloseDialogEvent::HideToTray { remember } => {
                let remember = *remember;
                this.pop(None, cx);
                cx.emit(OverlayAction::CloseDialogHideToTray { remember });
            }
            CloseDialogEvent::Quit { remember } => {
                let remember = *remember;
                this.pop(None, cx);
                cx.emit(OverlayAction::CloseDialogQuit { remember });
            }
            CloseDialogEvent::Cancel => {
                this.pop(None, cx);
            }
        });
        self.frames.push(StackFrame { entry: OverlayEntry::CloseDialog(entity), _sub: sub });
        cx.notify();
    }

    pub fn push_update_dialog(&mut self, entity: Entity<UpdateDialog>, cx: &mut Context<Self>) {
        if self.is_update_dialog_open() {
            return;
        }
        let sub = cx.subscribe(&entity, |this, _, ev: &UpdateDialogEvent, cx| match ev {
            UpdateDialogEvent::Install(release) => {
                cx.emit(OverlayAction::UpdateInstall(release.clone()));
            }
            UpdateDialogEvent::Skip(version) => {
                let version = version.clone();
                this.pop(None, cx);
                cx.emit(OverlayAction::UpdateSkip(version));
            }
            UpdateDialogEvent::Close => {
                this.pop(None, cx);
            }
        });
        self.frames.push(StackFrame { entry: OverlayEntry::UpdateDialog(entity), _sub: sub });
        cx.notify();
    }

    pub fn set_import_parent(&mut self, parent: NodeId, cx: &mut Context<Self>) {
        if let Some(import) = self.frames.iter().rev().find_map(|f| match &f.entry {
            OverlayEntry::ImportPackage(e) => Some(e.clone()),
            _ => None,
        }) {
            import.update(cx, |m, cx| m.set_parent(parent, cx));
        }
    }

    pub fn render_top(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.pending_focus_top {
            self.pending_focus_top = false;
            if let Some(top) = self.frames.last() {
                top.entry.focus(window, cx);
            }
        }
        let top = self.frames.last()?;
        Some(div().key_context(top.entry.key_context_name()).absolute().inset_0().occlude().child(top.entry.render()).into_any_element())
    }
}

#[allow(dead_code)]
fn _unused_markers(_: Point<Pixels>, _: BlockKind) {}
