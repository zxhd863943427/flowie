//! Shared reactive outline session (`Entity<DocumentSession>`): owns `flowie_doc::Workspace`,
//! reentrant editing transactions, undo/redo, sync driver lifecycle, and image storage.

use std::cell::RefCell;
use std::collections::HashSet;
use std::path::PathBuf;

use flowie_core::images::{self, BlobInfo};
use flowie_core::store::{ImportRecord, ImportState};
use flowie_core::{journal, markup, template, Caret, NodeId, Query, ShortIds, TemplateEntry, ViewOptions, ROOT};
use flowie_doc::capture::{self, CaptureOutcome, CaptureTarget};
use flowie_doc::{ManualTx, Outcome, Workspace};
use futures::channel::mpsc::UnboundedSender;
use gpui::{Context, EntityId, EventEmitter, ImageSource};

use crate::file_service::FileService;
use crate::sync::{imp as sync_imp, DriverStatus, SyncRuntime, SyncSession, SyncStatus, IDLE_PUMP, ZONE};
use flowie_ui::config::SyncConfig;
use flowie_ui::i18n::t;

#[cfg(not(target_family = "wasm"))]
#[path = "session_images/native.rs"]
mod host_images;
#[cfg(target_family = "wasm")]
#[path = "session_images/web.rs"]
mod host_images;

const MISMATCHED_TX: &str = "transaction finished on a different document than it began on";

#[derive(Clone, Debug)]
pub enum SessionEvent {
    TreeChanged {
        /// The page that has already applied this edit locally, if any.
        origin: Option<EntityId>,
        outcome: Outcome,
        animate: bool,
        follow: bool,
    },
    /// An undo or redo step was applied. `seq` counts applied steps (`DocumentSession::history_seq`),
    /// so a page that already applied this one itself can skip the event.
    HistoryApplied {
        caret: Option<Caret>,
        outcome: Outcome,
        seq: u64,
    },
    DisplayPrefChanged,
    SavedSearchesChanged,
    TemplatesChanged,
    SyncStatusChanged,
    WorkspaceReset,
    Toast(String),
}

pub struct DocumentSession {
    pub ws: Workspace,
    pub db_path: Option<PathBuf>,
    pub device_id: String,
    pub saved_searches: Vec<String>,
    pub templates: Vec<TemplateEntry>,
    pub hide_completed: bool,
    pub short_ids: RefCell<ShortIds>,
    pub sync: SyncRuntime,
    editing_node: Option<NodeId>,
    sync_snapshot_pending: bool,
    history_seq: u64,
}

impl EventEmitter<SessionEvent> for DocumentSession {}

impl DocumentSession {
    pub fn new(
        ws: Workspace,
        db_path: Option<PathBuf>,
        meta: &[(String, String)],
        save_status: Option<UnboundedSender<Option<String>>>,
    ) -> Self {
        let mut hide_completed = false;
        let mut device_id = String::new();
        let mut tutorial = None;
        for (k, v) in meta {
            match k.as_str() {
                "hide_completed" => hide_completed = v == "1",
                "device" => device_id = v.clone(),
                k if k == flowie_doc::tutorial::TUTORIAL_META => tutorial = v.parse().ok(),
                _ => {}
            }
        }
        if device_id.is_empty() {
            device_id = flowie_ui::config::Author::new_id();
            ws.set_meta("device", &device_id);
        }
        let saved_searches = Self::saved_searches_in(&ws);
        let templates = Self::templates_in(&ws);
        Self {
            ws,
            db_path,
            device_id,
            saved_searches,
            templates,
            hide_completed,
            short_ids: RefCell::new(ShortIds::default()),
            sync: SyncRuntime::new(tutorial, save_status),
            editing_node: None,
            sync_snapshot_pending: false,
            history_seq: 0,
        }
    }

    pub fn saved_searches_in(ws: &Workspace) -> Vec<String> {
        ws.pref("saved_searches").unwrap_or_default().split('\n').filter(|x| !x.is_empty()).map(String::from).collect()
    }

    pub fn save_searches_raw(&mut self) {
        let value = self.saved_searches.join("\n");
        self.ws.set_pref("saved_searches", &value);
    }

    pub fn save_searches(&mut self, cx: &mut Context<Self>) {
        self.save_searches_raw();
        cx.emit(SessionEvent::SavedSearchesChanged);
    }

    pub fn templates_in(ws: &Workspace) -> Vec<TemplateEntry> {
        template::parse_templates(ws.pref("templates").unwrap_or_default())
    }

    pub fn save_templates_raw(&mut self) {
        let value = template::format_templates(&self.templates);
        self.ws.set_pref("templates", &value);
    }

    pub fn active_templates(&self) -> Vec<NodeId> {
        self.templates.iter().map(|e| e.id).filter(|&id| id != ROOT && self.ws.tree.contains(id)).collect()
    }

    pub fn active_template_entries(&self) -> Vec<TemplateEntry> {
        self.templates.iter().filter(|e| e.id != ROOT && self.ws.tree.contains(e.id)).cloned().collect()
    }

    pub fn template_entry(&self, id: NodeId) -> Option<&TemplateEntry> {
        let src = self.ws.tree.source(id);
        (src != ROOT && self.ws.tree.contains(src)).then(|| self.templates.iter().find(|e| e.id == src)).flatten()
    }

    pub fn template_display_name(&self, id: NodeId) -> String {
        let src = self.ws.tree.source(id);
        if let Some(entry) = self.template_entry(src) {
            if !entry.name.is_empty() {
                return entry.name.clone();
            }
        }
        self.node_label(src)
    }

    pub fn is_template(&self, id: NodeId) -> bool {
        self.template_entry(id).is_some()
    }

    pub fn toggle_template(&mut self, id: NodeId, cx: &mut Context<Self>) -> bool {
        let src = self.ws.tree.source(id);
        if src == ROOT || !self.ws.tree.contains(src) {
            return false;
        }
        let name = self.template_display_name(src);
        let added = if let Some(pos) = self.templates.iter().position(|t| t.id == src) {
            self.templates.remove(pos);
            cx.emit(SessionEvent::Toast(t!("toast.template_removed", name = name)));
            false
        } else {
            self.templates.push(TemplateEntry::new(src));
            cx.emit(SessionEvent::Toast(t!("toast.template_saved", name = name)));
            true
        };
        self.save_templates_raw();
        cx.emit(SessionEvent::TemplatesChanged);
        self.pump_sync(cx);
        cx.notify();
        added
    }

    pub fn set_template_meta(&mut self, id: NodeId, name: &str, abbr: &str, cx: &mut Context<Self>) -> bool {
        let src = self.ws.tree.source(id);
        if src == ROOT || !self.ws.tree.contains(src) {
            return false;
        }
        let next = TemplateEntry::with_meta(src, name, abbr);
        if let Some(existing) = self.templates.iter_mut().find(|e| e.id == src) {
            if *existing == next {
                return false;
            }
            *existing = next;
        } else {
            self.templates.push(next);
        }
        self.save_templates_raw();
        cx.emit(SessionEvent::TemplatesChanged);
        self.pump_sync(cx);
        cx.notify();
        true
    }

    pub fn compare_package(&self, package: &flowie_core::package::Package) -> Result<flowie_core::package::ImportComparison, String> {
        flowie_core::package::compare_package(package, &self.ws.tree, &self.ws.imports, self.db_path.as_deref()).map_err(|e| e.to_string())
    }

    pub fn set_meta(&self, key: &str, value: &str) {
        self.ws.set_meta(key, value);
    }

    pub fn set_editing_node(&mut self, node: Option<NodeId>) {
        self.editing_node = node;
    }

    pub fn editing_node(&self) -> Option<NodeId> {
        self.editing_node
    }

    pub fn flush(&mut self) -> Result<(), String> {
        self.ws.flush()
    }

    /// Run `edit` inside a reentrant workspace transaction. When the outermost transaction
    /// completes with changes, commits once to history, emits `SessionEvent::TreeChanged`,
    /// and wakes sync. On `Err`, rolls back all uncommitted mutations cleanly.
    pub fn transact<R>(
        &mut self,
        before: Option<Caret>,
        after: impl FnOnce(&Workspace) -> Option<Caret>,
        animate: bool,
        follow: bool,
        cx: &mut Context<Self>,
        edit: impl FnOnce(&mut Workspace) -> Result<R, String>,
    ) -> Result<R, String> {
        let nested = self.ws.in_transaction();
        let (res, outcome) = if nested {
            let r = self.ws.try_transaction(before, after, edit)?;
            return Ok(r);
        } else {
            let mut err_out = None;
            let (res_opt, outcome) = self.ws.tracked(|ws| match ws.try_transaction(before, after, edit) {
                Ok(v) => Some(v),
                Err(e) => {
                    err_out = Some(e);
                    None
                }
            });
            if let Some(err) = err_out {
                return Err(err);
            }
            (res_opt.expect("transaction Ok result"), outcome)
        };
        if !outcome.is_empty() {
            cx.emit(SessionEvent::TreeChanged { origin: None, outcome, animate, follow });
            self.pump_sync(cx);
            cx.notify();
        }
        Ok(res)
    }

    /// Parse and append Quick Capture items into `target` in one atomic undoable transaction
    /// without disturbing `self.editing_node` or stealing focus in open outline pages.
    pub fn capture_into(
        &mut self,
        target: CaptureTarget,
        body: &str,
        note: Option<&str>,
        force_todo: bool,
        cx: &mut Context<Self>,
    ) -> Result<Option<CaptureOutcome>, String> {
        let vars = local_template_vars();
        let items = capture::parse_capture_items(body, note, force_todo, Some(&vars));
        if items.is_empty() {
            return Ok(None);
        }
        if !self.ws.in_transaction() {
            self.ws.history.seal();
        }
        let keep = self.editing_node.map(|id| self.ws.tree.resolve(id));
        let outcome =
            self.transact(None, |_| None, true, false, cx, |ws| capture::append_items_into(&mut ws.tree, target, &items, keep))?;
        Ok(outcome)
    }

    /// Append pre-built outline [`flowie_core::io::Item`] subtrees (e.g. from Quick Capture's
    /// scratch outline) into `target` in one atomic undoable transaction, detaching scratch IDs
    /// and expanding local template variables without stealing focus in open outline pages.
    pub fn capture_items_into(
        &mut self,
        target: CaptureTarget,
        mut items: Vec<flowie_core::io::Item>,
        cx: &mut Context<Self>,
    ) -> Result<Option<CaptureOutcome>, String> {
        items.retain(|it| {
            !it.text.trim().is_empty()
                || !it.note.trim().is_empty()
                || !it.children.is_empty()
                || it.kind == flowie_core::BlockKind::Image
                || !it.image.is_empty()
        });
        if items.is_empty() {
            return Ok(None);
        }
        let vars = local_template_vars();
        for item in &mut items {
            template::detach_item(item);
            template::apply_vars(item, &vars);
        }
        if !self.ws.in_transaction() {
            self.ws.history.seal();
        }
        let keep = self.editing_node.map(|id| self.ws.tree.resolve(id));
        self.transact(None, |_| None, true, false, cx, |ws| capture::append_items_into(&mut ws.tree, target, &items, keep))
    }

    pub fn begin_transaction(&mut self) -> ManualTx {
        self.ws.begin_manual_transaction()
    }

    /// Finish a transaction from [`Self::begin_transaction`] on this same session. `Err` when
    /// `tx` is not this session's innermost open transaction; nothing changes then.
    pub fn finish_transaction(
        &mut self,
        tx: ManualTx,
        rollback: bool,
        before: Option<Caret>,
        after: Option<Caret>,
        animate: bool,
        follow: bool,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        if rollback {
            let changed = self.ws.tree.journal_mark() != tx.mark();
            if !self.ws.finish_manual_transaction(tx, true, before, after) {
                return Err(MISMATCHED_TX.into());
            }
            // Pages refreshed their rows during the steps; tell them the nodes are gone again.
            if changed && !self.ws.in_transaction() {
                cx.emit(SessionEvent::TreeChanged {
                    origin: None,
                    outcome: Outcome { structure_changed: true, ..Default::default() },
                    animate: false,
                    follow: false,
                });
            }
            cx.notify();
            return Ok(());
        }
        let mut finished = false;
        let (_, outcome) = self.ws.tracked(|ws| {
            finished = ws.finish_manual_transaction(tx, false, before, after);
        });
        if !finished {
            return Err(MISMATCHED_TX.into());
        }
        if !self.ws.in_transaction() && !outcome.is_empty() {
            cx.emit(SessionEvent::TreeChanged { origin: None, outcome, animate, follow });
            self.pump_sync(cx);
            cx.notify();
        }
        Ok(())
    }

    pub fn commit_structure(
        &mut self,
        before: Option<Caret>,
        after: Option<Caret>,
        imports: Option<(ImportState, ImportState)>,
        animate: bool,
        follow: bool,
        cx: &mut Context<Self>,
    ) {
        self.commit_edit(None, animate, follow, cx, |ws| ws.commit_with_imports(before, after, imports));
    }

    pub fn commit_typing(&mut self, origin: EntityId, id: NodeId, before: Option<Caret>, after: Option<Caret>, cx: &mut Context<Self>) {
        if !self.ws.in_transaction() {
            self.see_around(id);
        }
        self.commit_edit(Some(origin), false, false, cx, |ws| ws.commit_typing(id, before, after));
    }

    pub fn commit_edit(
        &mut self,
        origin: Option<EntityId>,
        animate: bool,
        follow: bool,
        cx: &mut Context<Self>,
        commit: impl FnOnce(&mut Workspace),
    ) {
        if self.ws.in_transaction() {
            commit(&mut self.ws);
            return;
        }
        let (_, outcome) = self.ws.tracked(commit);
        cx.emit(SessionEvent::TreeChanged { origin, outcome, animate, follow });
        self.pump_sync(cx);
        cx.notify();
    }

    /// How many undo/redo steps this session has applied (the `seq` of the latest `HistoryApplied`).
    pub fn history_seq(&self) -> u64 {
        self.history_seq
    }

    pub fn undo(&mut self, cx: &mut Context<Self>) -> Option<(Option<Caret>, Outcome)> {
        let mut out = None;
        let (_, outcome) = self.ws.tracked(|ws| {
            out = ws.undo();
        });
        let caret = out?;
        self.history_seq += 1;
        cx.emit(SessionEvent::HistoryApplied { caret, outcome: outcome.clone(), seq: self.history_seq });
        self.pump_sync(cx);
        cx.notify();
        Some((caret, outcome))
    }

    pub fn redo(&mut self, cx: &mut Context<Self>) -> Option<(Option<Caret>, Outcome)> {
        let mut out = None;
        let (_, outcome) = self.ws.tracked(|ws| {
            out = ws.redo();
        });
        let caret = out?;
        self.history_seq += 1;
        cx.emit(SessionEvent::HistoryApplied { caret, outcome: outcome.clone(), seq: self.history_seq });
        self.pump_sync(cx);
        cx.notify();
        Some((caret, outcome))
    }

    pub fn set_starred(&mut self, id: NodeId, starred: bool, jump_shortcut: &str, cx: &mut Context<Self>) {
        self.ws.set_starred(id, starred);
        let name = self.node_label(id);
        let msg = if starred {
            if jump_shortcut.trim().is_empty() {
                t!("toast.starred_plain", name = name)
            } else {
                t!("toast.starred", name = name, shortcut = jump_shortcut)
            }
        } else {
            t!("toast.unstarred", name = name)
        };
        cx.emit(SessionEvent::Toast(msg));
        self.pump_sync(cx);
        cx.notify();
    }

    pub fn toggle_hide_completed(&mut self, cx: &mut Context<Self>) -> bool {
        self.hide_completed = !self.hide_completed;
        self.set_meta("hide_completed", if self.hide_completed { "1" } else { "0" });
        cx.emit(SessionEvent::DisplayPrefChanged);
        cx.notify();
        self.hide_completed
    }

    pub fn toggle_saved_search(&mut self, raw_query: &str, jump_shortcut: &str, cx: &mut Context<Self>) {
        let q = raw_query.trim().to_string();
        if q.is_empty() {
            return;
        }
        if let Some(pos) = self.saved_searches.iter().position(|s| *s == q) {
            self.saved_searches.remove(pos);
            cx.emit(SessionEvent::Toast(t!("toast.search_removed", query = q)));
        } else {
            self.saved_searches.push(q.clone());
            let msg = if jump_shortcut.trim().is_empty() {
                t!("toast.search_saved_plain", query = q)
            } else {
                t!("toast.search_saved", query = q, shortcut = jump_shortcut)
            };
            cx.emit(SessionEvent::Toast(msg));
        }
        self.save_searches(cx);
        cx.notify();
    }

    pub fn parse_query(&self, text: &str) -> Query {
        let mut q = Query::parse(text);
        if q.needs_new() {
            q.set_new(self.unread_roots());
        }
        if q.needs_templates() {
            q.set_templates(self.active_templates());
        }
        q
    }

    pub fn view_options(&self, query_text: &str) -> ViewOptions {
        let q = self.parse_query(query_text);
        ViewOptions { hide_completed: self.hide_completed, query: (!q.is_empty()).then_some(q), ..Default::default() }
    }

    // ------------------------------------------------------------------ unread imports

    pub fn unread(&self, id: NodeId) -> Option<&ImportRecord> {
        self.ws.imports.get(&id).filter(|r| r.seen_at.is_none() && self.ws.tree.contains(id))
    }

    pub fn unread_roots(&self) -> HashSet<NodeId> {
        self.ws.imports.values().filter(|r| r.seen_at.is_none()).map(|r| r.root).collect()
    }

    pub fn mark_seen(&mut self, id: NodeId) {
        let Some(r) = self.ws.imports.get_mut(&id).filter(|r| r.seen_at.is_none()) else { return };
        let now = flowie_core::tree::now_millis();
        r.seen_at = Some(now);
        if let Some(w) = &self.ws.writer {
            w.seen(id, now);
        }
    }

    pub fn see_around(&mut self, id: NodeId) {
        if !self.ws.imports.values().any(|r| r.seen_at.is_none()) {
            return;
        }
        let id = self.ws.tree.resolve(id);
        let mut path = self.ws.tree.ancestors(id);
        path.push(id);
        for n in path {
            self.mark_seen(n);
        }
    }

    pub fn unread_label(&self, id: NodeId) -> Option<String> {
        let r = self.ws.imports.get(&id)?;
        let name = if r.author_name.is_empty() { "?" } else { r.author_name.as_str() };
        Some(t!("package.unread", name = name, date = date_time(r.imported_at)))
    }

    // ------------------------------------------------------------------ trash & journal

    pub fn purge_expired(&mut self) -> usize {
        self.ws.purge_expired()
    }

    pub fn restore_trash(&mut self, root: NodeId, cx: &mut Context<Self>) -> Option<NodeId> {
        if !self.ws.tree.untrash(root) {
            return None;
        }
        let parent = self.ws.tree.parent(root);
        self.commit_structure(None, None, None, true, true, cx);
        Some(parent)
    }

    pub fn purge_trash(&mut self, root: NodeId, cx: &mut Context<Self>) {
        self.ws.purge(root);
        cx.notify();
    }

    pub fn open_day(&mut self, date: &str, cx: &mut Context<Self>) -> NodeId {
        let day = journal::ensure_day(&mut self.ws.tree, date, true);
        self.commit_structure(None, None, None, false, false, cx);
        day
    }

    // ------------------------------------------------------------------ images

    pub fn store_image_bytes(&mut self, bytes: &[u8]) -> Result<String, String> {
        let info = self.store_image_raw(bytes)?;
        let name = info.name.clone();
        self.ws.record_blob(info);
        Ok(name)
    }

    pub fn store_image_raw(&self, bytes: &[u8]) -> Result<BlobInfo, String> {
        host_images::store(&self.ws, bytes)
    }

    pub fn has_image(&self, name: &str) -> bool {
        host_images::has(&self.ws, name)
    }

    pub fn read_image_bytes(&self, name: &str) -> Option<Vec<u8>> {
        host_images::read(&self.ws, name)
    }

    pub fn row_image_source(&self, id: NodeId) -> Option<(ImageSource, Option<&BlobInfo>)> {
        let n = self.ws.tree.node(self.ws.tree.source(id));
        if n.image.is_empty() || self.ws.tree.kind(id) != flowie_core::BlockKind::Image {
            return None;
        }
        let info = self.ws.blobs.get(&n.image);
        let src = self.image_source(&n.image)?;
        Some((src, info))
    }

    pub fn image_source(&self, name: &str) -> Option<ImageSource> {
        host_images::source(&self.ws, name)
    }

    pub fn record_image(&mut self, info: BlobInfo) {
        self.ws.record_blob(info);
    }

    // ------------------------------------------------------------------ sync

    pub fn sync_status(&self, config: &SyncConfig) -> SyncStatus {
        self.sync.status_for(config)
    }

    pub fn apply_sync_config(&mut self, config: &SyncConfig, sync_editing_locked: bool, cx: &mut Context<Self>) {
        if sync_editing_locked {
            return;
        }
        let config = config.clone();
        if self.sync.session.as_ref().is_some_and(|s| s.config == config) || (self.sync.session.is_none() && !config.ready()) {
            return;
        }
        self.sync.session = None;
        self.sync.unavailable = None;
        cx.emit(SessionEvent::SyncStatusChanged);
        cx.notify();
        if !config.ready() || self.ws.writer.is_none() {
            return;
        }
        if let Err(status) = sync_imp::precheck(&config) {
            self.sync.unavailable = Some(status);
            cx.emit(SessionEvent::SyncStatusChanged);
            return;
        }
        let fresh = self.ws.use_remote(&config.remote());
        let first = self.ws.cursor().is_none();
        if first && !self.sync_snapshot_pending {
            self.sync_snapshot_pending = true;
            if let Err(error) = self.snapshot_before_sync_blocking() {
                self.sync_snapshot_pending = false;
                cx.emit(SessionEvent::Toast(t!("sync.snapshot_failed", error = error)));
                return;
            }
            self.sync_snapshot_pending = false;
        }
        let (wake, mut woken) = futures::channel::mpsc::unbounded::<()>();
        let tutorial = if first { self.untouched_tutorial() } else { None };
        let wake = move || {
            let _ = wake.unbounded_send(());
        };
        let driver = match sync_imp::start_driver(&config, &self.ws, self.db_path.as_deref(), ZONE, fresh, first, wake, cx) {
            Ok(Some(driver)) => driver,
            Ok(None) => return,
            Err(status) => {
                self.sync.unavailable = Some(status);
                cx.emit(SessionEvent::SyncStatusChanged);
                return;
            }
        };
        let pump = cx.spawn(async move |this, cx| {
            use futures::StreamExt;
            loop {
                let next = woken.next();
                let idle = cx.background_executor().timer(IDLE_PUMP);
                futures::pin_mut!(next);
                if let futures::future::Either::Left((None, _)) = futures::future::select(next, idle).await {
                    break;
                }
                if this.update(cx, |this, cx| this.pump_sync(cx)).is_err() {
                    break;
                }
            }
        });
        let session = SyncSession { config, driver, status: DriverStatus::default(), first, tutorial, last_synced: None, _pump: pump };
        self.sync.session = Some(session);
        self.pump_sync(cx);
    }

    pub fn pump_sync(&mut self, cx: &mut Context<Self>) {
        // Remote changes applied inside an open transaction would join its undo step, or be
        // dropped with it on rollback; the next pump after it finishes picks them up.
        if self.sync.session.is_none() || self.ws.in_transaction() {
            return;
        }
        let editing = self.editing_node.map(|id| self.ws.tree.source(id));
        let mut changed = match editing {
            Some(id) => !self.ws.begin_edit(id).is_empty(),
            None => !self.ws.end_edit().is_empty(),
        };
        let prefs = self.ws.sync.prefs_revision();
        let images = self.ws.blobs.len();
        let Some(session) = self.sync.session.as_mut() else { return };
        changed |= session.driver.pump(&mut self.ws);
        // Images arriving change rows no record change names.
        let mut reread = self.ws.blobs.len() != images;
        if session.first && session.driver.caught_up() {
            session.first = false;
            let joined = session.driver.received() > 0;
            let tutorial = session.tutorial.take().filter(|&root| joined && self.untouched(root));
            if let Some(tutorial) = tutorial {
                self.ws.discard_unsent(tutorial);
                changed = true;
                reread = true;
            }
            let Some(session) = self.sync.session.as_mut() else { return };
            session.driver.release_saves();
            session.driver.pump(&mut self.ws);
        }
        if self.ws.sync.prefs_revision() != prefs {
            self.saved_searches = Self::saved_searches_in(&self.ws);
            self.templates = Self::templates_in(&self.ws);
            cx.emit(SessionEvent::SavedSearchesChanged);
            cx.emit(SessionEvent::TemplatesChanged);
            changed = true;
            reread = true;
        }
        let Some(session) = self.sync.session.as_mut() else { return };
        let through = session.config.through();
        let status = session.driver.status(&self.ws, &through);
        let shown = session.status != status;
        if status.phase == flowie_doc::SyncPhase::Synced {
            session.last_synced = Some(chrono::Local::now());
        }
        session.status = status;
        // What came from other devices, row by row; anything else that changed (the
        // tutorial dropped, preferences, images arriving) reads the page again.
        let mut outcome = self.ws.take_remote_outcome();
        if changed && (outcome.is_empty() || reread) {
            outcome.structure_changed = true;
        }
        let changed = changed || !outcome.is_empty();
        if !outcome.is_empty() {
            cx.emit(SessionEvent::TreeChanged { origin: None, outcome, animate: false, follow: false });
        }
        if changed || shown {
            cx.emit(SessionEvent::SyncStatusChanged);
            cx.notify();
        }
    }

    fn untouched_tutorial(&self) -> Option<NodeId> {
        let root = self.sync.tutorial?;
        flowie_doc::tutorial::untouched_alone(&self.ws, root).then_some(root)
    }

    fn untouched(&self, root: NodeId) -> bool {
        flowie_doc::tutorial::untouched(&self.ws, root)
    }

    pub fn restore_lost(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(copy) = self.ws.sync.lost().get(index).cloned() else { return };
        let tree = &mut self.ws.tree;
        let (parent, at) = if tree.contains(copy.id) {
            (tree.parent(copy.id), tree.index_in_parent(copy.id) + 1)
        } else {
            (ROOT, tree.children(ROOT).len())
        };
        if copy.field == "note" {
            let id = tree.create_at(parent, at, "");
            tree.set_note(id, &copy.value);
        } else {
            tree.create_at(parent, at, &copy.value.replace('\n', " "));
        }
        self.ws.dismiss_lost(index);
        self.commit_structure(None, None, None, true, true, cx);
        cx.emit(SessionEvent::Toast(t!("settings.sync.lost.restored").to_string()));
    }

    pub fn dismiss_lost(&mut self, index: usize, cx: &mut Context<Self>) {
        self.ws.dismiss_lost(index);
        cx.notify();
    }

    fn snapshot_before_sync_blocking(&mut self) -> Result<(), String> {
        FileService::snapshot_before_sync(&mut self.ws, self.db_path.as_deref())
    }

    pub fn replace_workspace(&mut self, new_ws: Workspace, cx: &mut Context<Self>) {
        self.sync.session = None;
        self.sync.unavailable = None;
        self.sync.tutorial = None;
        self.ws = new_ws;
        self.set_meta("device", &self.device_id);
        self.saved_searches = Self::saved_searches_in(&self.ws);
        self.templates = Self::templates_in(&self.ws);
        self.hide_completed = false;
        self.editing_node = None;
        cx.emit(SessionEvent::WorkspaceReset);
        cx.emit(SessionEvent::SavedSearchesChanged);
        cx.emit(SessionEvent::TemplatesChanged);
        cx.emit(SessionEvent::SyncStatusChanged);
        cx.notify();
    }

    /// Plain text and note of a node ("Untitled" for an empty text).
    pub fn plain_text_and_note(&self, id: NodeId) -> (String, String) {
        let Some(src) = self.ws.tree.record(self.ws.tree.source(id)) else {
            return (t!("common.untitled").into(), String::new());
        };
        let text = markup::plain_text(&src.text);
        (if text.trim().is_empty() { t!("common.untitled").into() } else { text }, markup::plain_text(&src.note))
    }

    pub fn crumb_label(&self, id: NodeId) -> String {
        if id == ROOT {
            return t!("common.home").into();
        }
        let Some(src) = self.ws.tree.record(self.ws.tree.source(id)) else {
            return t!("common.untitled").into();
        };
        let text = first_line(&markup::plain_text(&src.text));
        if text.trim().is_empty() {
            t!("common.untitled").into()
        } else {
            text
        }
    }

    pub fn node_label(&self, id: NodeId) -> String {
        if id == ROOT {
            return t!("common.home").into();
        }
        let Some(src) = self.ws.tree.record(self.ws.tree.source(id)) else {
            return t!("common.untitled").into();
        };
        let txt = first_line(&markup::plain_text(&src.text));
        if txt.trim().is_empty() {
            t!("common.untitled").into()
        } else {
            txt
        }
    }
}

/// A bullet's name where one line is shown (the path, links, the palette, the window title):
/// its first line that isn't blank, since Shift-Enter lets a bullet's text run over several.
fn first_line(text: &str) -> String {
    text.lines().find(|l| !l.trim().is_empty()).unwrap_or("").to_string()
}

pub fn image_error(error: images::ImageError) -> String {
    match error {
        images::ImageError::Unsupported => t!("image.unsupported").to_string(),
        images::ImageError::TooLarge => t!("image.too_large").to_string(),
        images::ImageError::Io(message) => message,
    }
}

pub fn date_time(ms: i64) -> String {
    use chrono::TimeZone;
    chrono::Local.timestamp_millis_opt(ms).single().map(|d| d.format("%Y-%m-%d %H:%M").to_string()).unwrap_or_default()
}

pub fn local_template_vars() -> template::TemplateVars {
    use chrono::Datelike as _;
    let now = chrono::Local::now();
    let weekday = match now.weekday() {
        chrono::Weekday::Mon => t!("template.weekday.mon"),
        chrono::Weekday::Tue => t!("template.weekday.tue"),
        chrono::Weekday::Wed => t!("template.weekday.wed"),
        chrono::Weekday::Thu => t!("template.weekday.thu"),
        chrono::Weekday::Fri => t!("template.weekday.fri"),
        chrono::Weekday::Sat => t!("template.weekday.sat"),
        chrono::Weekday::Sun => t!("template.weekday.sun"),
    };
    template::TemplateVars::from_local(now, Some(weekday.to_string()))
}

pub fn ago(ms: i64) -> String {
    let m = (flowie_core::tree::now_millis() - ms) / 60_000;
    if m < 1 {
        t!("time.just_now").to_string()
    } else if m < 60 {
        t!("time.minutes_ago", count = m)
    } else if m < 60 * 24 {
        t!("time.hours_ago", count = m / 60)
    } else {
        t!("time.days_ago", count = m / 60 / 24)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn missing_node_labels_fall_back_without_panicking() {
        let mut tree = flowie_core::Tree::new();
        let a = tree.create_at(flowie_core::ROOT, 0, "hello");
        tree.take_journal();
        let ws = flowie_doc::Workspace::new(tree);
        let session = super::DocumentSession::new(ws, None, &[], None);
        assert_eq!(session.node_label(a), "hello");

        let mut ws2 = flowie_doc::Workspace::new(flowie_core::Tree::new());
        let created = ws2.tree.create_at(flowie_core::ROOT, 0, "ephemeral");
        ws2.commit_with_imports(None, None, None);
        ws2.undo();
        let session2 = super::DocumentSession::new(ws2, None, &[], None);
        assert!(!session2.node_label(created).is_empty());
        assert!(!session2.crumb_label(created).is_empty());
        assert!(!session2.plain_text_and_note(created).0.is_empty());
    }

    #[test]
    fn a_bullet_of_several_lines_is_named_by_its_first() {
        let mut tree = flowie_core::Tree::new();
        let a = tree.create_at(flowie_core::ROOT, 0, "\n**Plan**\nsecond line");
        tree.take_journal();
        let session = super::DocumentSession::new(flowie_doc::Workspace::new(tree), None, &[], None);
        assert_eq!(session.node_label(a), "Plan");
        assert_eq!(session.crumb_label(a), "Plan");
    }

    #[gpui::test]
    fn capture_into_records_single_undo_step_and_preserves_active_editing_placeholder(cx: &mut gpui::TestAppContext) {
        use flowie_core::{BlockKind, Tree, ROOT};
        use flowie_doc::capture::CaptureTarget;
        use gpui::AppContext as _;

        let mut tree = Tree::new();
        let inbox = tree.create_at(ROOT, 0, "Inbox");
        let blank = tree.create_at(inbox, 0, "");
        tree.take_journal();
        let session = cx.new(|_| super::DocumentSession::new(flowie_doc::Workspace::new(tree), None, &[], None));

        // While `blank` is actively edited in NodePage, capturing into `inbox` must NOT delete `blank`.
        session.update(cx, |s, cx| {
            s.set_editing_node(Some(blank));
            let res = s.capture_into(CaptureTarget::Parent(inbox), "Buy milk #errand", Some("2% organic"), true, cx).unwrap().unwrap();
            assert_eq!(res.parent, inbox);
            assert!(s.ws.tree.contains(blank));
            assert_eq!(s.ws.tree.children(inbox), &[blank, res.first]);
            assert_eq!(s.ws.tree.node(res.first).kind, BlockKind::Todo);
            assert_eq!(s.ws.tree.node(res.first).note, "2% organic");
        });

        // A single undo reverts the capture cleanly.
        session.update(cx, |s, cx| {
            assert!(s.undo(cx).is_some());
            assert_eq!(s.ws.tree.children(inbox), &[blank]);
        });
    }
}
