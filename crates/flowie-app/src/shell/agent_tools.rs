//! The outline operations exposed to agents, run on `AppShell`. The socket itself,
//! which sits below the shell, is `crate::agent`.

use flowie_core::short_id::Lookup;
use flowie_core::{io, journal, search::today, BlockKind, NodeId, ROOT};
use std::rc::Rc;

use gpui::{App, Context, Entity};
use serde_json::{json, Value};

use crate::agent::{self, Listener};
use crate::config::AgentMode;
use crate::pages::node_page::Target;
use crate::pages::PageRoute;
use crate::shell::app_shell::AppShell;
use crate::ui::anim::{self, Channel};

/// Answer agent requests on `listener` for `shell`; `show` opens or focuses the window,
/// and `toggle_capture` opens or dismisses Quick Capture (`flowie --capture`).
pub fn start_agent(
    listener: Listener,
    shell: Entity<AppShell>,
    show: Rc<dyn Fn(&mut App)>,
    toggle_capture: Rc<dyn Fn(&mut App)>,
    cx: &mut App,
) {
    let prepare = {
        let shell = shell.clone();
        Rc::new(move |req: &agent::Request, cx: &mut App| image_read(req, &shell, cx)) as agent::Prepare
    };
    agent::start(
        listener,
        Rc::new(move |req, cx| {
            if req.method == agent::APP_CAPTURE {
                toggle_capture(cx);
                Ok("ok".to_string())
            } else if req.method == agent::APP_ACTIVATE || req.method == agent::APP_OPEN {
                show(cx);
                // Only opens the import dialog: nothing changes until the user says so.
                if let Some(path) =
                    req.params.get("path").and_then(Value::as_str).map(std::path::Path::new).filter(|p| crate::share::is_package(p))
                {
                    shell.update(cx, |s, cx| s.open_package_file(path, cx));
                }
                Ok("ok".to_string())
            } else {
                #[cfg(feature = "debug-api")]
                if let Some(res) = crate::debug_api::handle_live_debug_rpc(&shell, &req.method, &req.params, cx) {
                    return res;
                }
                shell.update(cx, |s, cx| s.handle_agent(&req.method, &req.params, req.file.clone(), cx))
            }
        }),
        prepare,
        cx,
    );
}

/// `attach_image {path}` reads the file before the call runs, off the UI thread, and only
/// inside the folder the user chose for agents. Other modes leave the refusal to the handler.
pub(crate) fn image_read(req: &agent::Request, shell: &Entity<AppShell>, cx: &App) -> Option<agent::FileRead> {
    if req.method != "attach_image" {
        return None;
    }
    let path = s(&req.params, "path")?.to_string();
    let cfg = shell.read(cx).config.read(cx).config();
    if cfg.agent != AgentMode::ReadWrite {
        return None;
    }
    let folder = cfg.agent_image_folder.clone();
    Some(Box::new(move || {
        let folder = folder.ok_or(NO_IMAGE_FOLDER)?;
        let root = std::path::PathBuf::from(&folder.path);
        crate::platform::desktop::folder_access::read_file_in(&root, &folder.bookmark_bytes(), &path, flowie_core::images::MAX_BYTES)
    }))
}

const NO_IMAGE_FOLDER: &str =
    "No image folder is set. The user can choose one in Flowie → Settings → Agent → Image folder; attach_image reads files only from there.";

const WRITES: [&str; 8] = ["create", "update", "move", "delete", "journal", "complete", "attach_image", "batch"];

impl AppShell {
    /// `file` is what [`image_read`] read for the request, if anything.
    pub fn handle_agent(&mut self, method: &str, p: &Value, file: Option<Vec<u8>>, cx: &mut Context<Self>) -> Result<String, String> {
        #[cfg(feature = "debug-api")]
        {
            if method == "shot.idle" {
                return self.handle_shot("idle", p, cx);
            }
            crate::ui::probe::called();
            if let Some(m) = method.strip_prefix("shot.") {
                let result = self.handle_shot(m, p, cx);
                cx.notify();
                return result;
            }
        }
        match self.config.read(cx).config().agent {
            AgentMode::Off => return Err("Agent access is turned off in Flowie → Settings → Agent.".into()),
            AgentMode::ReadOnly if WRITES.contains(&method) => {
                return Err("Flowie is in read-only mode for agents. The user can allow edits in Flowie → Settings → Agent.".into())
            }
            _ => {}
        }
        let result = match method {
            "current" => Ok(self.agent_current(cx)),
            "search" => self.agent_search(p, cx),
            "read" => self.agent_read(p, cx),
            "starred" => Ok(self.agent_starred(cx)),
            "open" => self.agent_open(p, cx),
            "create" => self.agent_create(p, cx),
            "update" => self.agent_update(p, cx),
            "complete" => self.agent_complete(p, cx),
            "move" => self.agent_move(p, cx),
            "delete" => self.agent_delete(p, cx),
            "journal" => self.agent_journal(p, cx),
            "attach_image" => self.agent_attach_image(p, file, cx),
            "batch" => self.agent_batch(p, cx),
            _ => Err(format!("unknown method {method}")),
        };
        cx.notify();
        result
    }
}

fn s<'a>(p: &'a Value, k: &str) -> Option<&'a str> {
    p.get(k).and_then(Value::as_str)
}

fn n(p: &Value, k: &str) -> Option<u64> {
    p.get(k).and_then(|v| v.as_u64().or_else(|| v.as_str().and_then(|s| s.parse().ok())))
}

impl AppShell {
    /// Agents write links with the short ids they were shown:
    /// `[label](flowie:3f9a1c)` is stored with the full id.
    fn expand_links(&self, text: &str, cx: &App) -> Result<String, String> {
        const MARK: &str = "](flowie:";
        if !text.contains(MARK) {
            return Ok(text.to_string());
        }
        let sess = self.session.read(cx);
        let mut short = sess.short_ids.borrow_mut();
        short.update(&sess.ws.tree);
        let mut out = String::with_capacity(text.len());
        let mut rest = text;
        while let Some(i) = rest.find(MARK) {
            let start = i + MARK.len();
            out.push_str(&rest[..start]);
            rest = &rest[start..];
            let len = rest.find(|c: char| !(c.is_ascii_hexdigit() || c == '-')).unwrap_or(rest.len());
            let (target, after) = rest.split_at(len);
            if target.parse::<NodeId>().is_ok() {
                out.push_str(target);
            } else {
                let id = short.resolve(target).map_err(|e| match e {
                    Lookup::Ambiguous(_) => format!("link target flowie:{target} is ambiguous; use more digits"),
                    _ => format!("link target flowie:{target} is not a bullet id"),
                })?;
                out.push_str(&id.to_string());
            }
            rest = after;
        }
        out.push_str(rest);
        Ok(out)
    }

    fn shorten_links(&self, text: &str, cx: &App) -> String {
        const MARK: &str = "](flowie:";
        if !text.contains(MARK) {
            return text.to_string();
        }
        let mut out = String::with_capacity(text.len());
        let mut rest = text;
        while let Some(i) = rest.find(MARK) {
            let start = i + MARK.len();
            out.push_str(&rest[..start]);
            rest = &rest[start..];
            let len = rest.find(|c: char| !c.is_ascii_hexdigit()).unwrap_or(rest.len());
            let (target, after) = rest.split_at(len);
            match target.parse::<NodeId>() {
                Ok(id) => out.push_str(&self.sid(id, cx)),
                Err(()) => out.push_str(target),
            }
            rest = after;
        }
        out.push_str(rest);
        out
    }

    fn sid(&self, id: NodeId, cx: &App) -> String {
        let sess = self.session.read(cx);
        let mut short = sess.short_ids.borrow_mut();
        short.update(&sess.ws.tree);
        short.short(id)
    }

    pub(crate) fn agent_node(&mut self, p: &Value, key: &str, cx: &mut Context<Self>) -> Result<NodeId, String> {
        self.agent_node_with(p, key, true, cx)
    }

    fn agent_existing_node(&mut self, p: &Value, key: &str, cx: &mut Context<Self>) -> Result<NodeId, String> {
        self.agent_node_with(p, key, false, cx)
    }

    fn agent_node_with(&mut self, p: &Value, key: &str, create_day: bool, cx: &mut Context<Self>) -> Result<NodeId, String> {
        let v = p.get(key).ok_or_else(|| format!("missing `{key}`"))?;
        let bad = || format!("`{key}` must be a bullet id (from read/search), \"home\", \"current\", \"today\" or a YYYY-MM-DD day");
        let zoom = self.page_host.read(cx).current_zoom(cx);
        let raw_opt = v.as_str().map(|s| s.trim().trim_start_matches("id:").to_string());
        let resolved = self.session.update(cx, |sess, _| {
            let day = |sess: &mut crate::services::session::DocumentSession, date: &str| {
                if create_day {
                    Ok(journal::ensure_day(&mut sess.ws.tree, date, false))
                } else {
                    journal::find_day(&sess.ws.tree, date).ok_or_else(|| format!("there is no journal page for {date}"))
                }
            };
            let id = match raw_opt.as_deref() {
                Some("home") | Some("root") => ROOT,
                Some("current") => zoom,
                Some("today") => day(sess, &today())?,
                Some(s) if journal::is_date(s) => day(sess, s)?,
                Some(s) => match s.parse::<NodeId>() {
                    Ok(id) => id,
                    Err(()) => {
                        let mut short = sess.short_ids.borrow_mut();
                        short.update(&sess.ws.tree);
                        match short.resolve(s) {
                            Ok(id) => id,
                            Err(Lookup::Invalid) => return Err(bad()),
                            Err(Lookup::NotFound) => return Err(format!("no bullet with id {s}")),
                            Err(Lookup::Ambiguous(ids)) => {
                                let list: Vec<String> = ids.iter().map(|id| short.short(*id)).collect();
                                return Err(format!("id {s} is ambiguous; it could be {}", list.join(", ")));
                            }
                        }
                    }
                },
                None => return Err(bad()),
            };
            let id = sess.ws.tree.resolve(id);
            if id != ROOT && !sess.ws.tree.contains(id) {
                let mut short = sess.short_ids.borrow_mut();
                short.update(&sess.ws.tree);
                return Err(format!("no bullet with id {}", short.short(id)));
            }
            Ok(id)
        })?;
        Ok(resolved)
    }

    fn path_of(&self, id: NodeId, cx: &App) -> String {
        let sess = self.session.read(cx);
        let mut parts = vec!["Home".to_string()];
        for a in sess.ws.tree.ancestors(id) {
            parts.push(sess.node_label(a).chars().take(40).collect());
        }
        parts.join(" › ")
    }

    fn line_for(&self, id: NodeId, cx: &App) -> String {
        let sess = self.session.read(cx);
        let node = sess.ws.tree.node(id);
        let src = sess.ws.tree.node(sess.ws.tree.source(id));
        let kind = sess.ws.tree.kind(id);
        let text = self.shorten_links(&src.text, cx);
        let body = match kind {
            BlockKind::H1 => format!("# {text}"),
            BlockKind::H2 => format!("## {text}"),
            BlockKind::H3 => format!("### {text}"),
            BlockKind::Todo => format!("[{}] {text}", if src.completed { "x" } else { " " }),
            BlockKind::Quote => format!("> {text}"),
            BlockKind::Code => format!("`{text}`"),
            _ if src.completed => format!("~~{text}~~"),
            _ => text,
        };
        let mut tags = vec![format!("id:{}", self.sid(id, cx))];
        if node.mirror != ROOT {
            tags.push(format!("mirror of id:{}", self.sid(node.mirror, cx)));
        }
        if !matches!(
            kind,
            BlockKind::Bullet | BlockKind::H1 | BlockKind::H2 | BlockKind::H3 | BlockKind::Todo | BlockKind::Quote | BlockKind::Code
        ) {
            tags.push(kind.name().to_string());
        }
        format!("{body}  [{}]", tags.join(", "))
    }

    fn write_tree(&self, id: NodeId, depth: usize, max: usize, out: &mut String, cx: &App) {
        let sess = self.session.read(cx);
        let pad = "  ".repeat(depth);
        out.push_str(&format!("{pad}- {}\n", self.line_for(id, cx)));
        let src = sess.ws.tree.source(id);
        let note = &sess.ws.tree.node(src).note;
        for l in self.shorten_links(note, cx).lines() {
            out.push_str(&format!("{pad}  > {l}\n"));
        }
        let kids = sess.ws.tree.children(src);
        if kids.is_empty() {
            return;
        }
        if depth + 1 >= max {
            out.push_str(&format!("{pad}  - … {} more (read id:{} to expand)\n", sess.ws.tree.descendants(src).len(), self.sid(id, cx)));
            return;
        }
        for &k in kids {
            self.write_tree(k, depth + 1, max, out, cx);
        }
    }

    pub(super) fn agent_read(&mut self, p: &Value, cx: &mut Context<Self>) -> Result<String, String> {
        if let Some(ids) = p.get("ids") {
            let ids = Self::id_list(&json!({ "ids": ids }))?;
            let mut parts = Vec::new();
            for id in ids {
                let mut one = p.clone();
                if let Some(o) = one.as_object_mut() {
                    o.remove("ids");
                }
                one["id"] = id;
                parts.push(self.agent_read(&one, cx)?);
            }
            return Ok(parts.join("\n---\n\n"));
        }
        let id = if p.get("id").is_some() { self.agent_existing_node(p, "id", cx)? } else { ROOT };
        let depth = n(p, "depth").unwrap_or(3).clamp(1, 20) as usize;
        let sess = self.session.read(cx);
        let mut out = String::new();
        if id == ROOT {
            out.push_str("# Home  [id:home]\n");
            for &k in sess.ws.tree.children(ROOT) {
                self.write_tree(k, 0, depth, &mut out, cx);
            }
        } else {
            out.push_str(&format!("Path: {}\n", self.path_of(id, cx)));
            let src = sess.ws.tree.source(id);
            out.push_str(&format!("# {}\n", self.line_for(id, cx)));
            for l in self.shorten_links(&sess.ws.tree.node(src).note, cx).lines() {
                out.push_str(&format!("> {l}\n"));
            }
            for &k in sess.ws.tree.children(src) {
                self.write_tree(k, 0, depth, &mut out, cx);
            }
            let links = sess.ws.tree.backlinks(src);
            if !links.is_empty() {
                out.push_str(&format!(
                    "\nLinked from: {}\n",
                    links.iter().map(|l| format!("id:{}", self.sid(*l, cx))).collect::<Vec<_>>().join(", ")
                ));
            }
        }
        if sess.ws.tree.children(sess.ws.tree.source(id)).is_empty() && id == ROOT {
            out.push_str("(empty)\n");
        }
        Ok(out)
    }

    pub(super) fn agent_search(&mut self, p: &Value, cx: &mut Context<Self>) -> Result<String, String> {
        let q = s(p, "query").unwrap_or("").to_string();
        let limit = n(p, "limit").unwrap_or(50).clamp(1, 500) as usize;
        let sess = self.session.read(cx);
        let query = sess.parse_query(&q);
        if query.is_empty() {
            return Err("empty query".into());
        }
        let hits = flowie_doc::find::search(&sess.ws.tree, &query);
        let total = hits.len();
        let mut out = format!(
            "{total} match{} for {q:?}{}\n",
            if total == 1 { "" } else { "es" },
            if total > limit { format!(" (showing {limit})") } else { String::new() }
        );
        for id in hits.into_iter().take(limit) {
            out.push_str(&format!("- {}  — in {}\n", self.line_for(id, cx), self.path_of(id, cx)));
        }
        Ok(out)
    }

    pub(super) fn agent_starred(&self, cx: &App) -> String {
        let sess = self.session.read(cx);
        let mut out = String::from("Starred pages:\n");
        let live: Vec<NodeId> = sess.ws.tree.starred().collect();
        if live.is_empty() {
            out.push_str("(none)\n");
        }
        for id in live {
            out.push_str(&format!("- {}  — in {}\n", self.line_for(id, cx), self.path_of(id, cx)));
        }
        if !sess.saved_searches.is_empty() {
            out.push_str("Saved searches:\n");
            for q in &sess.saved_searches {
                out.push_str(&format!("- {q}\n"));
            }
        }
        out
    }

    pub(super) fn agent_current(&self, cx: &App) -> String {
        let sess = self.session.read(cx);
        let ph = self.page_host.read(cx);
        let np = ph.node_page.read(cx);
        let mut out = String::new();
        if np.zoom == ROOT {
            out.push_str("Page: Home  [id:home]\n");
        } else {
            out.push_str(&format!("Path: {}\n", self.path_of(np.zoom, cx)));
            out.push_str(&format!("Page: {}\n", self.line_for(np.zoom, cx)));
        }
        if !np.query.is_empty() {
            out.push_str(&format!("Search: {}\n", np.query));
        }
        match ph.active_route(cx) {
            PageRoute::Trash => out.push_str("View: Trash\n"),
            PageRoute::WhatsNew => out.push_str("View: What's New\n"),
            PageRoute::Settings(_) => out.push_str("View: Settings\n"),
            PageRoute::Node(_) => {}
        }
        let edit_target = np.edit.as_ref().map(|e| e.target);
        match edit_target {
            Some(Target::Text(id)) => {
                let real = sess.ws.tree.resolve(id);
                if real != ROOT && sess.ws.tree.contains(real) {
                    out.push_str(&format!("Focused bullet: {}  — in {}\n", self.line_for(real, cx), self.path_of(real, cx)));
                }
            }
            Some(Target::Note(id)) => {
                let real = sess.ws.tree.resolve(id);
                if real != ROOT && sess.ws.tree.contains(real) {
                    out.push_str(&format!("Focused bullet (note): {}  — in {}\n", self.line_for(real, cx), self.path_of(real, cx)));
                }
            }
            _ => {
                if let Some(ids) = np.block_roots(cx) {
                    let live: Vec<NodeId> =
                        ids.into_iter().map(|id| sess.ws.tree.resolve(id)).filter(|&id| id != ROOT && sess.ws.tree.contains(id)).collect();
                    if !live.is_empty() {
                        out.push_str("Selected bullets:\n");
                        for id in live {
                            out.push_str(&format!("- {}  — in {}\n", self.line_for(id, cx), self.path_of(id, cx)));
                        }
                    }
                }
            }
        }
        out
    }

    pub(super) fn agent_open(&mut self, p: &Value, cx: &mut Context<Self>) -> Result<String, String> {
        let id = self.agent_existing_node(p, "id", cx)?;
        self.page_host.update(cx, |ph, cx| {
            ph.navigate(PageRoute::Node(id), None, cx);
        });
        self.sync_cached_page_state(cx);
        Ok(format!("Showing {} in Flowie", if id == ROOT { "Home".into() } else { format!("id:{}", self.sid(id, cx)) }))
    }

    fn agent_commit(&mut self, touched: &[NodeId], focus_fallback: Option<NodeId>, cx: &mut Context<Self>) {
        let before = self.page_host.read(cx).node_page.read(cx).caret();
        let zoom_was_gone = self.session.update(cx, |sess, cx| {
            if let Some(id) = sess.editing_node() {
                if !sess.ws.tree.contains(sess.ws.tree.resolve(id)) {
                    sess.set_editing_node(None);
                }
            }
            sess.commit_structure(before, None, None, true, true, cx);
            sess.ws.history.seal();
            let z = self.page_host.read(cx).current_zoom(cx);
            z != ROOT && !sess.ws.tree.contains(z)
        });
        if zoom_was_gone {
            self.page_host.update(cx, |ph, cx| ph.navigate(PageRoute::Node(ROOT), None, cx));
        }
        if self.config.read(cx).config().agent_follow_edits {
            let target = touched.first().copied().filter(|&id| self.session.read(cx).ws.tree.contains(id)).or(focus_fallback);
            if let Some(target) = target {
                self.agent_focus_target(target, cx);
            }
        }
        self.page_host.update(cx, |ph, cx| {
            ph.node_page.update(cx, |np, cx| {
                for &id in touched {
                    if self.session.read(cx).ws.tree.contains(id) {
                        np.anims.start(id, Channel::Flash, anim::FLASH);
                    }
                }
                cx.notify();
            });
        });
        self.sync_cached_page_state(cx);
    }

    fn agent_focus_target(&mut self, target: NodeId, cx: &mut Context<Self>) {
        let contains = self.session.read(cx).ws.tree.contains(target);
        if target != ROOT && !contains {
            return;
        }
        if target == ROOT {
            self.page_host.update(cx, |ph, cx| ph.navigate(PageRoute::Node(ROOT), None, cx));
            return;
        }
        let parent = self.session.read(cx).ws.tree.parent(target);
        let expanded = self.session.update(cx, |sess, _| {
            let mut expanded = false;
            for a in sess.ws.tree.ancestors(target) {
                if sess.ws.tree.node(a).collapsed {
                    sess.ws.tree.set_collapsed(a, false);
                    expanded = true;
                }
            }
            if expanded {
                sess.ws.tree.take_journal();
                sess.ws.persist();
            }
            expanded
        });
        let cur_zoom = self.page_host.read(cx).current_zoom(cx);
        let in_view = {
            let sess = self.session.read(cx);
            target == cur_zoom || sess.ws.tree.is_ancestor(cur_zoom, target)
        };
        let route_is_node = self.page_host.read(cx).is_node_active(cx);
        if !in_view || !route_is_node {
            self.page_host.update(cx, |ph, cx| {
                ph.focus_restore_and_open(parent, target, None, cx);
            });
        } else {
            self.page_host.update(cx, |ph, cx| {
                ph.node_page.update(cx, |np, cx| {
                    // The commit already spliced the agent's rows in; read the page again only
                    // for what it didn't see: branches unfolded here, or search results left.
                    if !np.query.is_empty() && np.display_index(target).is_none() {
                        np.query.clear();
                        np.refresh_reset(cx);
                    } else if expanded || np.display_index(target).is_none() {
                        np.refresh(false, cx);
                    }
                    np.reveal_followed(target);
                });
            });
        }
    }

    pub(super) fn agent_attach_image(&mut self, p: &Value, file: Option<Vec<u8>>, cx: &mut Context<Self>) -> Result<String, String> {
        let bytes = match (file, s(p, "path")) {
            (Some(bytes), _) => bytes,
            (None, Some(_)) => return Err(NO_IMAGE_FOLDER.into()),
            (None, None) => return Err("missing `path` (an image file inside the folder chosen in Settings → Agent)".into()),
        };
        let name = self.session.update(cx, |sess, _| sess.store_image_bytes(&bytes))?;
        self.agent_write(cx, |this, cx| {
            let (parent, index) = this.agent_place(p, true, cx)?;
            let caption = this.expand_links(s(p, "caption").unwrap_or(""), cx)?;
            let id = this.session.update(cx, |sess, _| {
                let id = sess.ws.tree.create_at(parent, index, &caption.replace('\n', " "));
                let mut node = sess.ws.tree.node(id).clone();
                node.kind = BlockKind::Image;
                node.image = name;
                sess.ws.tree.put(node);
                if parent != ROOT && sess.ws.tree.node(parent).collapsed {
                    sess.ws.tree.set_collapsed(parent, false);
                }
                id
            });
            let (w, h) = {
                let sess = this.session.read(cx);
                let info = sess.ws.blobs.get(&sess.ws.tree.node(id).image);
                (info.map_or(0, |b| b.width), info.map_or(0, |b| b.height))
            };
            let msg = format!("Added image [id:{}] ({w}×{h})", this.sid(id, cx));
            Ok(Applied { msg, touched: vec![id], created: vec![id], ..Applied::default() })
        })
    }

    fn agent_place(&mut self, p: &Value, parent_optional: bool, cx: &mut Context<Self>) -> Result<(NodeId, usize), String> {
        if p.get("after").is_some() {
            let after = self.agent_node(p, "after", cx)?;
            if after == ROOT {
                return Err("can't place bullets after Home; use `parent`".into());
            }
            let sess = self.session.read(cx);
            return Ok((sess.ws.tree.parent(after), sess.ws.tree.index_in_parent(after) + 1));
        }
        let parent = if p.get("parent").is_some() || !parent_optional { self.agent_node(p, "parent", cx)? } else { ROOT };
        let sess = self.session.read(cx);
        let parent = sess.ws.tree.source(parent);
        let len = sess.ws.tree.children(parent).len();
        Ok((parent, n(p, "index").map(|i| (i as usize).min(len)).unwrap_or(len)))
    }

    fn agent_write(
        &mut self,
        cx: &mut Context<Self>,
        apply: impl FnOnce(&mut Self, &mut Context<Self>) -> Result<Applied, String>,
    ) -> Result<String, String> {
        let mark = self.session.read(cx).ws.tree.journal_mark();
        match apply(self, cx) {
            Err(e) => {
                self.session.update(cx, |sess, _| sess.ws.tree.rollback_to(mark));
                Err(e)
            }
            Ok(done) => {
                if self.session.read(cx).ws.tree.journal_mark() == mark {
                    return Ok(done.msg);
                }
                self.agent_commit(&done.touched, done.fallback, cx);
                let live_completed: Vec<NodeId> = {
                    let sess = self.session.read(cx);
                    done.completed.iter().copied().filter(|id| sess.ws.tree.contains(*id)).collect()
                };
                self.page_host.update(cx, |ph, cx| {
                    ph.node_page.update(cx, |np, _| {
                        for id in live_completed {
                            np.anims.start(id, Channel::Complete, anim::FLAG);
                        }
                    });
                });
                Ok(done.msg)
            }
        }
    }

    pub(super) fn agent_create(&mut self, p: &Value, cx: &mut Context<Self>) -> Result<String, String> {
        self.agent_write(cx, |this, cx| this.apply_create(p, cx))
    }

    fn apply_create(&mut self, p: &Value, cx: &mut Context<Self>) -> Result<Applied, String> {
        let items = self.agent_items(p, cx)?;
        let (parent, index) = self.agent_place(p, true, cx)?;
        let editing = self.page_host.read(cx).node_page.read(cx).editing_node();
        let top = self.session.update(cx, |sess, _| {
            let kids = sess.ws.tree.children(parent).to_vec();
            let placeholder = (kids.len() == 1 && journal::is_blank_placeholder(&sess.ws.tree, kids[0])).then(|| kids[0]);
            let top = sess.ws.tree.insert_items(parent, index, &items);
            if let Some(ph) = placeholder {
                if editing != Some(ph) {
                    sess.ws.tree.delete(ph);
                }
            }
            if parent != ROOT && sess.ws.tree.node(parent).collapsed {
                sess.ws.tree.set_collapsed(parent, false);
            }
            top
        });
        Ok(self.created(parent, top, cx))
    }

    fn agent_items(&mut self, p: &Value, cx: &mut Context<Self>) -> Result<Vec<io::Item>, String> {
        let markdown = self.expand_links(s(p, "markdown").ok_or("missing `markdown`")?, cx)?;
        let mut items = io::parse_any(&markdown);
        self.page_host.update(cx, |ph, cx| {
            ph.node_page.update(cx, |np, cx| np.resolve_item_images(&mut items, None, cx));
        });
        if items.is_empty() {
            return Err("`markdown` contained no bullets".into());
        }
        Ok(items)
    }

    fn created(&self, parent: NodeId, top: Vec<NodeId>, cx: &App) -> Applied {
        let sess = self.session.read(cx);
        let mut all = Vec::new();
        for &t in &top {
            all.push(t);
            all.extend(sess.ws.tree.descendants(t));
        }
        let mut msg = format!(
            "Created {} bullet{} under {}:\n",
            all.len(),
            if all.len() == 1 { "" } else { "s" },
            if parent == ROOT { "Home".to_string() } else { format!("id:{}", self.sid(parent, cx)) }
        );
        for &t in &top {
            self.write_tree(t, 0, 20, &mut msg, cx);
        }
        Applied { msg: msg.trim_end().to_string(), touched: all, created: top, ..Applied::default() }
    }

    pub(super) fn agent_update(&mut self, p: &Value, cx: &mut Context<Self>) -> Result<String, String> {
        self.agent_write(cx, |this, cx| this.apply_update(p, cx))
    }

    fn apply_update(&mut self, p: &Value, cx: &mut Context<Self>) -> Result<Applied, String> {
        let id = self.agent_node(p, "id", cx)?;
        if id == ROOT {
            return Err("Home can't be edited".into());
        }
        let kind = match s(p, "kind") {
            Some(k) => Some(
                BlockKind::from_name(k)
                    .ok_or_else(|| format!("unknown kind {k:?}; use bullet, paragraph, h1, h2, h3, todo, numbered, quote or code"))?,
            ),
            None => None,
        };
        if kind == Some(BlockKind::Image) && self.session.read(cx).ws.tree.node(self.session.read(cx).ws.tree.source(id)).image.is_empty() {
            return Err("only a bullet with an image can be kind image; add images with attach_image".into());
        }
        let text = s(p, "text").map(|t| self.expand_links(&t.replace('\n', " "), cx)).transpose()?;
        let note = s(p, "note").map(|n| self.expand_links(n, cx)).transpose()?;
        let changed = self.session.update(cx, |sess, _| {
            let mark = sess.ws.tree.journal_mark();
            let src = sess.ws.tree.source(id);
            if let Some(t) = text {
                let (old_stem, old_full) = flowie_core::markup::default_link_labels_for_text(&sess.ws.tree.node(src).text);
                sess.ws.tree.set_text(src, &t);
                let (new_stem, new_full) = flowie_core::markup::default_link_labels_for_text(&t);
                sess.ws.tree.sync_default_link_labels(src, &old_stem, &old_full, &new_stem, &new_full);
            }
            if let Some(note) = note {
                sess.ws.tree.set_note(src, &note);
            }
            if let Some(done) = p.get("completed").and_then(Value::as_bool) {
                sess.ws.tree.set_completed(src, done);
            }
            if let Some(kind) = kind {
                sess.ws.tree.set_kind(id, kind);
            }
            if let Some(c) = p.get("collapsed").and_then(Value::as_bool) {
                sess.ws.tree.set_collapsed(id, c);
            }
            sess.ws.tree.journal_mark() != mark
        });
        if !changed {
            return Ok(Applied { msg: format!("Nothing changed: {}", self.line_for(id, cx)), ..Applied::default() });
        }
        Ok(Applied { msg: format!("Updated: {}", self.line_for(id, cx)), touched: vec![id], ..Applied::default() })
    }

    pub(super) fn agent_complete(&mut self, p: &Value, cx: &mut Context<Self>) -> Result<String, String> {
        self.agent_write(cx, |this, cx| this.apply_complete(p, cx))
    }

    fn apply_complete(&mut self, p: &Value, cx: &mut Context<Self>) -> Result<Applied, String> {
        let id = self.agent_node(p, "id", cx)?;
        if id == ROOT {
            return Err("Home can't be completed".into());
        }
        let done = p.get("completed").and_then(Value::as_bool).unwrap_or(true);
        self.session.update(cx, |sess, _| {
            let src = sess.ws.tree.source(id);
            sess.ws.tree.set_completed(src, done);
        });
        let msg = format!("{}: {}", if done { "Completed" } else { "Reopened" }, self.line_for(id, cx));
        Ok(Applied { msg, touched: vec![id], completed: vec![id], ..Applied::default() })
    }

    fn id_list(p: &Value) -> Result<Vec<Value>, String> {
        match p.get("ids").or_else(|| p.get("id")) {
            Some(Value::Array(a)) if !a.is_empty() => Ok(a.clone()),
            Some(Value::Array(_)) => Err("`ids` is empty".into()),
            Some(v) => Ok(vec![v.clone()]),
            None => Err("missing `ids`".into()),
        }
    }

    pub(super) fn agent_move(&mut self, p: &Value, cx: &mut Context<Self>) -> Result<String, String> {
        self.agent_write(cx, |this, cx| this.apply_move(p, cx))
    }

    fn apply_move(&mut self, p: &Value, cx: &mut Context<Self>) -> Result<Applied, String> {
        let ids = Self::id_list(p)?.into_iter().map(|v| self.agent_node(&json!({ "id": v }), "id", cx)).collect::<Result<Vec<_>, _>>()?;
        if ids.contains(&ROOT) {
            return Err("Home can't be moved".into());
        }
        let (parent, index) = self.agent_place(p, false, cx)?;
        let moved = self.session.update(cx, |sess, _| {
            let mut prev: Option<NodeId> = None;
            for &id in &ids {
                let (to, at) = match prev {
                    None => (parent, index),
                    Some(prev) => (sess.ws.tree.parent(prev), sess.ws.tree.index_in_parent(prev) + 1),
                };
                if !sess.ws.tree.move_to(id, to, at) {
                    return Err(id);
                }
                prev = Some(id);
            }
            if parent != ROOT {
                sess.ws.tree.set_collapsed(parent, false);
            }
            Ok(())
        });
        if let Err(bad_id) = moved {
            return Err(format!("can't move id:{} into itself", self.sid(bad_id, cx)));
        }
        let msg = match ids.as_slice() {
            [id] => format!("Moved {} to {}", self.line_for(*id, cx), self.path_of(*id, cx)),
            _ => format!("Moved {} bullets to {}", ids.len(), self.path_of(ids[0], cx)),
        };
        Ok(Applied { msg, touched: ids, ..Applied::default() })
    }

    pub(super) fn agent_delete(&mut self, p: &Value, cx: &mut Context<Self>) -> Result<String, String> {
        self.agent_write(cx, |this, cx| this.apply_delete(p, cx))
    }

    fn apply_delete(&mut self, p: &Value, cx: &mut Context<Self>) -> Result<Applied, String> {
        let ids = Self::id_list(p)?
            .into_iter()
            .map(|v| self.agent_existing_node(&json!({ "id": v }), "id", cx))
            .collect::<Result<Vec<_>, _>>()?;
        let mut fallback_chain = Vec::new();
        let mut done = Vec::new();
        for id in ids {
            let alive = self.session.read(cx).ws.tree.contains(id);
            if id == ROOT || !alive {
                continue;
            }
            if fallback_chain.is_empty() {
                fallback_chain = self.session.read(cx).ws.tree.ancestors(id);
                fallback_chain.reverse();
                fallback_chain.push(ROOT);
            }
            done.push(self.line_for(id, cx));
            self.session.update(cx, |sess, _| sess.ws.tree.trash(id));
        }
        let sess = self.session.read(cx);
        let fallback = fallback_chain.into_iter().find(|&a| a == ROOT || sess.ws.tree.contains(a));
        let msg = format!("Moved {} bullet(s) to Trash (restorable from File → Trash):\n- {}", done.len(), done.join("\n- "));
        Ok(Applied { msg, fallback, ..Applied::default() })
    }

    pub(super) fn agent_journal(&mut self, p: &Value, cx: &mut Context<Self>) -> Result<String, String> {
        self.agent_write(cx, |this, cx| this.apply_journal(p, cx))
    }

    fn apply_journal(&mut self, p: &Value, cx: &mut Context<Self>) -> Result<Applied, String> {
        let date = s(p, "date").map(String::from).unwrap_or_else(today);
        if !journal::is_date(&date) {
            return Err("`date` must be YYYY-MM-DD".into());
        }
        let items = self.agent_items(p, cx)?;
        let editing = self.page_host.read(cx).node_page.read(cx).editing_node();
        let top = self.session.update(cx, |sess, _| journal::journal_append(&mut sess.ws.tree, &date, &items, editing));
        Ok(self.created(journal::day_id(&date), top, cx))
    }

    pub(super) fn agent_batch(&mut self, p: &Value, cx: &mut Context<Self>) -> Result<String, String> {
        let ops = p.get("ops").and_then(Value::as_array).ok_or("missing `ops` (an array of operations)")?;
        if ops.is_empty() {
            return Err("`ops` is empty".into());
        }
        if ops.len() > MAX_BATCH {
            return Err(format!("too many ops ({}); send at most {MAX_BATCH} per batch", ops.len()));
        }
        self.agent_write(cx, |this, cx| {
            let mut keys: Vec<(String, NodeId)> = Vec::new();
            let mut all = Applied::default();
            let mut lines = Vec::new();
            for (i, op) in ops.iter().enumerate() {
                let name = op.get("op").and_then(Value::as_str).unwrap_or("");
                let fail =
                    |e: String| format!("op {} ({}) failed: {e}. Nothing was changed.", i + 1, if name.is_empty() { "?" } else { name });
                let args = substitute_keys(op, &keys).map_err(fail)?;
                let done = match name {
                    "create" => this.apply_create(&args, cx),
                    "journal" => this.apply_journal(&args, cx),
                    "update" => this.apply_update(&args, cx),
                    "complete" => this.apply_complete(&args, cx),
                    "move" => this.apply_move(&args, cx),
                    "delete" => this.apply_delete(&args, cx),
                    "" => Err("missing `op`".into()),
                    other => Err(format!("unknown op {other:?}; use create, journal, update, complete, move or delete")),
                }
                .map_err(fail)?;
                if let Some(key) = s(op, "key") {
                    let first = *done.created.first().ok_or_else(|| fail("`key` only applies to create and journal".into()))?;
                    keys.retain(|(k, _)| k != key);
                    keys.push((key.to_string(), first));
                }
                lines.push(format!("{}. {}", i + 1, done.msg));
                all.touched.extend(done.touched);
                all.completed.extend(done.completed);
                all.fallback = all.fallback.or(done.fallback);
            }
            all.touched.retain(|id| this.session.read(cx).ws.tree.contains(*id));
            let mut msg =
                format!("Applied {} op{} (one undo step):\n{}", ops.len(), if ops.len() == 1 { "" } else { "s" }, lines.join("\n"));
            if !keys.is_empty() {
                let sess = this.session.read(cx);
                let list: Vec<String> = keys
                    .iter()
                    .filter(|(_, id)| sess.ws.tree.contains(*id))
                    .map(|(k, id)| format!("${k} = id:{}", this.sid(*id, cx)))
                    .collect();
                msg.push_str(&format!("\nKeys: {}", list.join(", ")));
            }
            all.msg = msg;
            Ok(all)
        })
    }
}

const MAX_BATCH: usize = 500;

#[derive(Default)]
struct Applied {
    msg: String,
    touched: Vec<NodeId>,
    created: Vec<NodeId>,
    completed: Vec<NodeId>,
    fallback: Option<NodeId>,
}

fn substitute_keys(op: &Value, keys: &[(String, NodeId)]) -> Result<Value, String> {
    let resolve = |v: &Value| -> Result<Value, String> {
        match v.as_str().and_then(|s| s.strip_prefix('$')) {
            Some(key) => keys
                .iter()
                .rev()
                .find(|(k, _)| k == key)
                .map(|(_, id)| json!(id.to_string()))
                .ok_or_else(|| format!("no earlier op in this batch has key {key:?}")),
            None => Ok(v.clone()),
        }
    };
    let mut out = op.clone();
    for field in ["id", "parent", "after"] {
        if let Some(v) = op.get(field) {
            out[field] = resolve(v)?;
        }
    }
    if let Some(Value::Array(ids)) = op.get("ids") {
        out["ids"] = Value::Array(ids.iter().map(resolve).collect::<Result<_, _>>()?);
    }
    Ok(out)
}
