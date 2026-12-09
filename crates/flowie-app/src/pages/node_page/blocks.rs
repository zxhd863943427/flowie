//! Block kinds, completion checkboxes, fold animations, and text colors.

use flowie_core::{markup, BlockKind, NodeId, NodeIdSet};
use gpui::{Context, Window};

use crate::ui::anim::{self, Channel};

use super::{BlockSel, Edit, NodePage, Target};

fn is_inline_query_node(tree: &flowie_core::Tree, id: NodeId) -> bool {
    tree.is_inline_query(id)
}

impl NodePage {
    pub fn show_levels(&mut self, levels: usize, cx: &mut Context<Self>) {
        let before = self.caret();
        let zoom = self.zoom;
        if self.session.update(cx, |s, _| s.ws.tree.expand_to_level(zoom, levels)) {
            self.commit_structure(before, false, cx);
            if self.editing_node().is_some_and(|id| id != self.zoom && self.row_index(id).is_none()) {
                self.set_edit_only(None, cx);
            }
        }
    }

    pub fn show_subtree_levels(&mut self, roots: &[NodeId], levels: usize, cx: &mut Context<Self>) {
        let before = self.caret();
        if self.session.update(cx, |s, _| s.ws.tree.expand_subtrees_to_level(roots, levels)) {
            // A bulk fold changes the view around the reader. Keep the reading anchor even
            // when the old caret is now hidden or was already far outside the viewport.
            self.commit_structure(before, false, cx);
            if self.editing_node().is_some_and(|id| id != self.zoom && self.row_index(id).is_none()) {
                self.set_edit_only(None, cx);
            }
        }
    }

    pub fn set_fold(&mut self, collapsed: bool, cx: &mut Context<Self>) {
        let ids = self.block_roots(cx).or_else(|| self.editing_node().map(|id| vec![id])).unwrap_or_default();
        let zoom = self.zoom;
        if !self.query.is_empty() {
            let mut changed = Vec::new();
            {
                let s = self.session.read(cx);
                for id in ids {
                    let src = s.ws.tree.source(id);
                    if id != zoom && s.ws.tree.has_children(src) {
                        let flipped = if collapsed {
                            self.search_expanded.remove(&id) | self.search_expanded.remove(&src)
                        } else {
                            self.search_expanded.insert(id)
                        };
                        if flipped {
                            changed.push(id);
                        }
                    }
                }
            }
            if !changed.is_empty() {
                self.refresh_search_rows(&changed, true, cx);
                cx.notify();
            }
            return;
        }
        let before = self.caret();
        let changed: Vec<NodeId> = self.session.update(cx, |s, _| {
            let mut changed = Vec::new();
            for id in ids {
                let foldable = s.ws.tree.has_children(s.ws.tree.source(id)) || is_inline_query_node(&s.ws.tree, id);
                if id != zoom && foldable && s.ws.tree.node(id).collapsed != collapsed {
                    s.ws.tree.set_collapsed(id, collapsed);
                    changed.push(id);
                }
            }
            changed
        });
        if !changed.is_empty() {
            for id in changed {
                self.anims.start(id, Channel::Fold, anim::ROW_IN);
            }
            self.commit_structure(before, false, cx);
        }
    }

    pub fn toggle_fold(&mut self, id: NodeId, cx: &mut Context<Self>) {
        if !self.query.is_empty() {
            let (has_kids, src) = {
                let s = self.session.read(cx);
                let src = s.ws.tree.source(id);
                (s.ws.tree.has_children(src), src)
            };
            if !has_kids {
                return;
            }
            let was_expanded = self.search_expanded.remove(&id) | self.search_expanded.remove(&src);
            if !was_expanded {
                self.search_expanded.insert(id);
            }
            self.refresh_search_rows(&[id], true, cx);
            cx.notify();
            return;
        }
        let before = self.caret();
        let editing = self.editing_node();
        let toggled = self.session.update(cx, |s, _| {
            let foldable = s.ws.tree.has_children(s.ws.tree.source(id)) || is_inline_query_node(&s.ws.tree, id);
            if !foldable {
                return None;
            }
            let collapsed = !s.ws.tree.node(id).collapsed;
            s.ws.tree.set_collapsed(id, collapsed);
            let reset_edit_len =
                (collapsed && editing.is_some_and(|eid| s.ws.tree.is_ancestor(id, eid))).then(|| s.ws.tree.content(id).text.len());
            Some(reset_edit_len)
        });
        let Some(reset_edit_len) = toggled else { return };
        self.anims.start(id, Channel::Fold, anim::ROW_IN);
        if let Some(len) = reset_edit_len {
            self.set_edit_only(Some(Edit::new(Target::Text(id), len)), cx);
        }
        self.commit_structure(before, true, cx);
    }

    pub fn set_kind_of_targets(&mut self, kind: BlockKind, cx: &mut Context<Self>) {
        let mut ids = self.targets(cx);
        if ids.is_empty() {
            if let Some(id) = self.editing_node() {
                ids.push(id);
            }
        }
        self.set_kind_of_ids(&ids, kind, cx);
    }

    pub fn set_kind_of_ids(&mut self, ids: &[NodeId], kind: BlockKind, cx: &mut Context<Self>) {
        if ids.is_empty() {
            return;
        }
        self.session.update(cx, |s, _| {
            let kind = if ids.iter().all(|id| s.ws.tree.kind(*id) == kind) { BlockKind::Bullet } else { kind };
            for &id in ids {
                s.ws.tree.set_kind(id, kind);
            }
        });
        self.commit_structure(None, false, cx);
    }

    fn recolor_targets(&mut self, pick: impl Fn(&[Option<u8>]) -> Option<u8>, cx: &mut Context<Self>) {
        if let Some(e) = self.edit.as_ref() {
            if !self.edit_allows_inline_formatting(cx) {
                return;
            }
            let text = self.edit_text(cx);
            let sel = e.sel.clone();
            let range = if sel.is_empty() { 0..text.len() } else { sel.clone() };
            let colors = markup::colors_in(&text, range.clone());
            if colors.is_empty() {
                return;
            }
            let r = markup::recolor(&text, range, pick(&colors));
            if r.text == text {
                return;
            }
            let target = e.target;
            let final_sel = if sel.is_empty() {
                let c = r.map(sel.start);
                c..c
            } else {
                r.range.clone()
            };
            self.replace_edit_text_sealed(0..text.len(), &r.text, Some(final_sel), false, cx);
            self.close_inline();
            if let Target::Text(id) = target {
                if sel.is_empty() && id != self.zoom {
                    self.set_block_only(Some(BlockSel { anchor: id, head: id }), cx);
                    cx.notify();
                    return;
                }
            }
            cx.notify();
            return;
        }

        let changed = self.session.update(cx, |s, _| {
            let mut seen = NodeIdSet::default();
            let ids: Vec<NodeId> = self
                .targets_in_tree(&s.ws.tree)
                .into_iter()
                .map(|id| s.ws.tree.source(id))
                .filter(|&id| s.ws.tree.kind(id) != BlockKind::Code && seen.insert(id))
                .collect();
            let colors: Vec<Option<u8>> = ids
                .iter()
                .flat_map(|id| {
                    let t = &s.ws.tree.node(*id).text;
                    markup::colors_in(t, 0..t.len())
                })
                .collect();
            if colors.is_empty() {
                return false;
            }
            let color = pick(&colors);
            for id in ids {
                let text = s.ws.tree.node(id).text.clone();
                let r = markup::recolor(&text, 0..text.len(), color);
                s.ws.tree.set_text(id, &r.text);
            }
            true
        });
        if changed {
            self.commit_structure(None, false, cx);
        }
    }

    pub fn set_color(&mut self, ix: Option<u8>, cx: &mut Context<Self>) {
        match ix {
            Some(c) => self.recolor_targets(|cs| if cs.iter().all(|v| *v == Some(c)) { None } else { Some(c) }, cx),
            None => self.recolor_targets(|_| None, cx),
        }
    }

    pub fn cycle_color(&mut self, cx: &mut Context<Self>) {
        self.recolor_targets(|cs| markup::next_color(cs[0]), cx);
    }

    pub fn toggle_checkbox(&mut self, id: NodeId, cx: &mut Context<Self>) {
        let (done, src) = self.session.update(cx, |s, _| {
            let src = s.ws.tree.source(id);
            let done = !s.ws.tree.node(src).completed;
            s.ws.tree.set_completed(src, done);
            (done, src)
        });
        if done {
            self.search_sticky_nodes.remove(&id);
            self.search_sticky_nodes.remove(&src);
        }
        self.anims.start(id, Channel::Complete, anim::FLAG);
        self.commit_structure(None, false, cx);
    }

    pub fn toggle_complete(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let _ = window;
        let before = self.caret();
        let ids = self.block_roots(cx).or_else(|| self.editing_node().map(|id| vec![id])).unwrap_or_default();
        if ids.is_empty() {
            return;
        }
        let (done, hide_completed, completed_sources) = self.session.update(cx, |s, _| {
            let done = !ids.iter().all(|id| s.ws.tree.content(*id).completed);
            let mut completed_sources = NodeIdSet::default();
            for id in &ids {
                let src = s.ws.tree.source(*id);
                s.ws.tree.set_completed(src, done);
                completed_sources.insert(src);
            }
            (done, s.hide_completed, completed_sources)
        });
        if done {
            for id in &ids {
                self.search_sticky_nodes.remove(id);
            }
            for src in &completed_sources {
                self.search_sticky_nodes.remove(src);
            }
        }
        for id in &ids {
            self.anims.start(*id, Channel::Complete, anim::FLAG);
        }
        let hiding = hide_completed && (self.query.is_empty() || !self.parse_query(&self.query, cx).wants_completed());
        if done && hiding {
            if let Some(Target::Text(id) | Target::Note(id)) = self.edit_target() {
                if id != self.zoom {
                    let next = {
                        let s = self.session.read(cx);
                        let tree = &s.ws.tree;
                        let after = self.row_index(id).and_then(|ix| {
                            let base_depth = self.rows[ix].depth;
                            let mut j = ix + 1;
                            while j < self.rows.len() {
                                let row = self.rows[j];
                                if row.depth > base_depth {
                                    j += 1;
                                    continue;
                                }
                                if completed_sources.contains(&tree.source(row.id)) {
                                    let skip_depth = row.depth;
                                    j += 1;
                                    while j < self.rows.len() && self.rows[j].depth > skip_depth {
                                        j += 1;
                                    }
                                    continue;
                                }
                                return Some(row.id);
                            }
                            None
                        });
                        after.or_else(|| {
                            let mut prev = self.neighbor(id, -1);
                            while let Some(p) = prev {
                                let mut cur = tree.resolve(p);
                                let mut hidden = false;
                                while cur != flowie_core::ROOT {
                                    if completed_sources.contains(&tree.source(cur)) {
                                        hidden = true;
                                        break;
                                    }
                                    cur = tree.parent(cur);
                                }
                                if !hidden {
                                    break;
                                }
                                prev = self.neighbor(p, -1);
                            }
                            prev
                        })
                    };
                    self.set_edit_only(next.map(|n| Edit::new(Target::Text(n), 0)), cx);
                }
            }
            self.block = None;
        }
        self.commit_structure(before, false, cx);
    }
}
