//! Keep the flattened rows, list positions, and row animations in sync.

use std::cell::RefCell;
use std::rc::Rc;

use flowie_core::{
    flatten_subtree, merge_leaving,
    tree::{virtual_id, Change, NodeSet},
    DisplayRow, Node, NodeId, Row, Tree, ViewOptions, ROOT,
};
use gpui::{px, ListOffset, ListState};

use super::heights::Heights;
use super::row_tree::{RowEntry, RowTree, SegmentTree};
use super::{Outline, Target, HEAD};

/// Above this many rows appearing or disappearing at once, they do without the
/// grow and shrink animation.
const MAX_ANIMATED_ROWS: usize = 150;

/// Above this many new rows at once, the list is reset rather than spliced (see
/// `Outline::row_height_hint`).
const BULK_ROWS: usize = 200;

/// Maximum rows sampled when estimating GPUI's uniform fallback height.
const HINT_SAMPLE: usize = 64;

use crate::ui::anim::{self, Channel};

/// Evenly spaced indices across `0..len`, capped at `max_samples`.
fn sample_indices(len: usize, max_samples: usize) -> impl Iterator<Item = usize> {
    let step = len.div_ceil(max_samples.max(1)).max(1);
    (0..len).step_by(step)
}

/// Above this many missed rows during inline height prediction on zoom, fall back to a full rebuild.
const MAX_INLINE_MISSES: usize = 256;

fn build_meta_entry(tree: &Tree, rt: &RowTree, r: Row, height: f64) -> RowEntry {
    let layout = rt.get_node_layout(r.id);
    if let Some((kind, _, src)) = tree.row_layout_info(r.id) {
        let has_image = kind == flowie_core::BlockKind::Image && !src.image.is_empty();
        let node_mirror = tree.get(r.id).is_some_and(|n| n.mirror != ROOT);
        let is_branch_mirror = node_mirror
            && !tree.get(r.id).is_some_and(|n| n.collapsed)
            && (!tree.children(r.id).is_empty() || !tree.children(src.id).is_empty());
        RowEntry::with_meta(DisplayRow { row: r, leaving: false }, kind, has_image, is_branch_mirror, layout, height)
    } else {
        RowEntry::with_meta(DisplayRow { row: r, leaving: false }, flowie_core::BlockKind::Bullet, false, false, layout, height)
    }
}

#[inline]
fn is_content_only(c: &Change) -> bool {
    match (&c.before, &c.after) {
        (Some(b), Some(a)) => {
            b.parent == a.parent && b.rank == a.rank && b.collapsed == a.collapsed && b.deleted_at == a.deleted_at && b.mirror == a.mirror
        }
        _ => false,
    }
}

#[inline]
fn has_mirrored_ancestor(tree: &Tree, mut id: NodeId) -> bool {
    while id != ROOT {
        if !tree.mirrors_of(id).is_empty() {
            return true;
        }
        if !tree.contains(id) {
            break;
        }
        id = tree.parent(id);
    }
    false
}

pub struct PatchEnv<'a> {
    pub tree: &'a mut Tree,
    pub zoom: NodeId,
    pub hide_completed: bool,
    pub has_query: bool,
    pub row_tree: &'a Rc<RefCell<RowTree>>,
    pub list: &'a mut ListState,
    pub heights: &'a mut Heights,
    pub anims: Option<&'a mut crate::ui::anim::Anims>,
    pub ghosts: Option<&'a std::collections::HashMap<NodeId, Node>>,
    pub row_height_hint: gpui::Pixels,
    pub animate: bool,
}

fn find_removal_fallback(rt: &mut RowTree, removed: &[(usize, usize)], top: usize, depth: u16) -> Option<NodeId> {
    if !removed.iter().any(|&(s, e)| top >= s && top < e) {
        return None;
    }
    let len = rt.len();
    for ix in (0..top).rev() {
        if let Some(d) = rt.display_at(ix) {
            if d.row.depth < depth && !removed.iter().any(|&(s, e)| ix >= s && ix < e) {
                return Some(d.row.id);
            }
        }
    }
    for ix in (top + 1)..len {
        if let Some(d) = rt.display_at(ix) {
            if !removed.iter().any(|&(s, e)| ix >= s && ix < e) {
                return Some(d.row.id);
            }
        }
    }
    for ix in (0..top).rev() {
        if let Some(d) = rt.display_at(ix) {
            if !removed.iter().any(|&(s, e)| ix >= s && ix < e) {
                return Some(d.row.id);
            }
        }
    }
    None
}

fn restore_scroll_after_patch(
    env: &mut PatchEnv<'_>,
    scroll_top: ListOffset,
    old_len: usize,
    anchor_id: Option<NodeId>,
    fallback_id: Option<NodeId>,
) {
    let Some(top) = scroll_top.item_ix.checked_sub(HEAD) else { return };
    let new_len = env.row_tree.borrow().len();
    let rt = env.row_tree.borrow();
    if let Some(ix) = anchor_id.and_then(|id| rt.display_index(id)) {
        env.list.scroll_to(ListOffset { item_ix: ix + HEAD, offset_in_item: scroll_top.offset_in_item });
    } else if old_len > 0 && top == old_len {
        env.list.scroll_to(ListOffset { item_ix: new_len + HEAD, offset_in_item: scroll_top.offset_in_item });
    } else if let Some(ix) = fallback_id.and_then(|id| rt.display_index(id)) {
        env.list.scroll_to(ListOffset { item_ix: ix + HEAD, offset_in_item: px(0.) });
    } else if top < old_len {
        env.list.scroll_to(ListOffset { item_ix: 0, offset_in_item: px(0.) });
    }
}

fn patch_collapse_toggle(env: &mut PatchEnv<'_>, id: NodeId, collapsed: bool) -> bool {
    if id == env.zoom {
        return true;
    }
    if id.is_virtual() {
        return false;
    }
    // Check if any proper ancestor is mirrored (if so, virtual rows elsewhere would diverge).
    for anc in env.tree.ancestors(id) {
        if !env.tree.mirrors_of(anc).is_empty() {
            return false;
        }
    }
    let Some(row_ix) = env.row_tree.borrow().display_index(id) else {
        return true;
    };
    let Some(base) = env.row_tree.borrow().display_at(row_ix) else {
        return false;
    };
    if base.leaving {
        return false;
    }
    let base_depth = base.row.depth;
    let sub_end = env.row_tree.borrow_mut().subtree_end(row_ix);
    let scroll_top = env.list.logical_scroll_top();
    let top_row = scroll_top.item_ix.checked_sub(HEAD);
    let anchor_id = top_row.and_then(|ix| env.row_tree.borrow().display_at(ix)).map(|d| d.row.id);
    let old_len = env.row_tree.borrow().len();

    if collapsed {
        if sub_end <= row_ix + 1 {
            return true;
        }
        let fallback_id = top_row.and_then(|top| {
            let depth = env.row_tree.borrow().display_at(top).map_or(0, |d| d.row.depth);
            find_removal_fallback(&mut env.row_tree.borrow_mut(), &[(row_ix + 1, sub_end)], top, depth)
        });
        let removed = sub_end - (row_ix + 1);
        if env.row_tree.borrow().is_slice_active() {
            let leaving_copies = if env.animate && removed <= MAX_ANIMATED_ROWS && env.anims.is_some() {
                let mut copies = Vec::with_capacity(removed);
                env.row_tree.borrow_mut().for_each_display_in((row_ix + 1)..sub_end, |_, mut e| {
                    e.d.leaving = true;
                    e.height = 0.0;
                    if let Some(anims) = &mut env.anims {
                        if anims.t(e.d.row.id, Channel::Leave).is_none() {
                            anims.start(e.d.row.id, Channel::Leave, anim::ROW_OUT);
                        }
                    }
                    copies.push(e);
                });
                Some(copies)
            } else {
                None
            };
            let animate_leaving = leaving_copies.is_some();
            env.row_tree.borrow_mut().fold_at(id, (row_ix + 1)..sub_end, leaving_copies);
            env.row_tree.borrow_mut().sync_global_revision(env.tree.outline_revision());
            let new_len = env.row_tree.borrow().len();
            if !animate_leaving {
                if env.list.item_count() == old_len + HEAD + 1 {
                    env.list.splice((row_ix + 1 + HEAD)..(sub_end + HEAD), 0);
                } else {
                    env.list.reset_with_uniform_height(new_len + HEAD + 1, env.row_height_hint);
                }
            }
        } else {
            env.row_tree.borrow_mut().splice((row_ix + 1)..sub_end, Vec::new());
            let new_len = env.row_tree.borrow().len();
            if env.list.item_count() == old_len + HEAD + 1 {
                env.list.splice((row_ix + 1 + HEAD)..(sub_end + HEAD), 0);
            } else {
                env.list.reset_with_uniform_height(new_len + HEAD + 1, env.row_height_hint);
            }
        }
        restore_scroll_after_patch(env, scroll_top, old_len, anchor_id, fallback_id);
        env.heights.mark_header_footer(env.zoom, false);
        return true;
    }

    let insert_at = row_ix + 1;
    let default_h = f64::from(env.row_height_hint);
    if env.row_tree.borrow().is_slice_active() && env.row_tree.borrow().has_segment(id) && env.tree.node(id).mirror == ROOT {
        let mut dirty_ids = Vec::new();
        let heights = &*env.heights;
        let added = env
            .row_tree
            .borrow_mut()
            .unfold_at(id, insert_at, |rel_depth, e| {
                if e.has_image {
                    dirty_ids.push(e.d.row.id);
                    default_h
                } else {
                    let mut rel_entry = *e;
                    rel_entry.d.row.depth = rel_depth;
                    if let Some(h) = heights.predict_entry_cached(rel_entry, None) {
                        h
                    } else {
                        dirty_ids.push(e.d.row.id);
                        default_h
                    }
                }
            })
            .unwrap_or(0);
        env.row_tree.borrow_mut().sync_global_revision(env.tree.outline_revision());
        if added > 0 {
            if env.animate && added <= MAX_ANIMATED_ROWS {
                if let Some(anims) = &mut env.anims {
                    env.row_tree.borrow_mut().for_each_display_in(insert_at..insert_at + added, |_, e| {
                        anims.clear_leave(e.d.row.id);
                        anims.start(e.d.row.id, Channel::Enter, anim::ROW_IN);
                    });
                }
            }
            if !dirty_ids.is_empty() && dirty_ids.len() <= 2048 && !env.heights.is_dirty() {
                env.heights.extend_dirty_unique(dirty_ids);
            } else if dirty_ids.len() > 2048 {
                env.heights.invalidate();
            }
            let new_len = env.row_tree.borrow().len();
            if added > BULK_ROWS || env.list.item_count() != old_len + HEAD + 1 {
                env.list.reset_with_uniform_height(new_len + HEAD + 1, env.row_height_hint);
            } else {
                env.list.splice((insert_at + HEAD)..(insert_at + HEAD), added);
            }
            restore_scroll_after_patch(env, scroll_top, old_len, anchor_id, None);
            env.heights.mark_header_footer(env.zoom, false);
        }
        return true;
    }

    // Expanding `id`: flatten only its children at `base_depth + 1`.
    let src_id = env.tree.source(id);
    let inside_mirror = env.tree.node(id).mirror != ROOT;
    let mirror_path = if inside_mirror { [id] } else { [ROOT; 1] };
    let path_slice = if inside_mirror { &mirror_path[..] } else { &[] };
    let kids = env.tree.children(src_id).to_vec();
    let opts = ViewOptions::default();
    let mut entries = Vec::new();
    let mut virtuals = Vec::new();
    {
        let rt = env.row_tree.borrow();
        for cid in kids {
            let (rows, vmap) = flatten_subtree(env.tree, cid, base_depth + 1, id, inside_mirror, path_slice, &opts);
            virtuals.extend(vmap);
            for r in rows {
                entries.push(build_meta_entry(env.tree, &rt, r, default_h));
            }
        }
    }
    env.tree.add_virtuals(virtuals);
    if entries.is_empty() {
        return true;
    }
    let ins_count = entries.len();
    if env.animate && ins_count <= MAX_ANIMATED_ROWS {
        if let Some(anims) = &mut env.anims {
            for e in &entries {
                anims.clear_leave(e.d.row.id);
                anims.start(e.d.row.id, Channel::Enter, anim::ROW_IN);
            }
        }
    }
    if ins_count <= 2048 && !env.heights.is_dirty() {
        env.heights.extend_dirty_unique(entries.iter().map(|e| e.d.row.id));
    } else {
        env.heights.invalidate();
    }
    env.row_tree.borrow_mut().splice(insert_at..insert_at, entries);
    let new_len = env.row_tree.borrow().len();
    if ins_count > BULK_ROWS || env.list.item_count() != old_len + HEAD + 1 {
        env.list.reset_with_uniform_height(new_len + HEAD + 1, env.row_height_hint);
    } else {
        env.list.splice((insert_at + HEAD)..(insert_at + HEAD), ins_count);
    }
    restore_scroll_after_patch(env, scroll_top, old_len, anchor_id, None);
    env.heights.mark_header_footer(env.zoom, false);
    true
}

fn patch_structural_changes(env: &mut PatchEnv<'_>, changes: &[Change]) -> bool {
    let scroll_top = env.list.logical_scroll_top();
    let top_row = scroll_top.item_ix.checked_sub(HEAD);
    let anchor_id = top_row.and_then(|ix| env.row_tree.borrow().display_at(ix)).map(|d| d.row.id);
    let old_len = env.row_tree.borrow().len();

    // 1. Collect content-only edits in-place and structural removals/moves from old positions.
    let mut content_edits: Vec<NodeId> = Vec::new();
    let mut rem_intervals: Vec<(usize, usize, bool, NodeId)> = Vec::new();
    let mut moved_away_ids: NodeSet = NodeSet::default();

    for c in changes {
        let Some(b) = &c.before else { continue };
        let Some(old_ix) = env.row_tree.borrow().display_index(c.id) else { continue };
        if is_content_only(c) {
            content_edits.push(c.id);
            continue;
        }
        let is_delete = c.after.is_none() || c.after.as_ref().is_some_and(|a| a.deleted_at.is_some());
        let _ = b;
        let sub_end = env.row_tree.borrow_mut().subtree_end(old_ix);
        rem_intervals.push((old_ix, sub_end, is_delete, c.id));
        if !is_delete {
            moved_away_ids.insert(c.id);
        }
    }

    // Deduplicate nested removal intervals (`[start, end)`).
    rem_intervals.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| b.1.cmp(&a.1)));
    let mut merged_rems: Vec<(usize, usize, bool, NodeId)> = Vec::with_capacity(rem_intervals.len());
    for iv in rem_intervals {
        if let Some(last) = merged_rems.last() {
            if iv.0 >= last.0 && iv.1 <= last.1 {
                continue;
            }
        }
        merged_rems.push(iv);
    }

    let rem_pairs: Vec<(usize, usize)> = merged_rems.iter().map(|&(s, e, _, _)| (s, e)).collect();
    let total_removed: usize = rem_pairs.iter().map(|&(s, e)| e - s).sum();
    let fallback_id = top_row.and_then(|top| {
        let depth = env.row_tree.borrow().display_at(top).map_or(0, |d| d.row.depth);
        find_removal_fallback(&mut env.row_tree.borrow_mut(), &rem_pairs, top, depth)
    });

    // Save inline layouts of moved subtrees before splicing them out.
    let mut saved_layouts = flowie_core::tree::NodeMap::default();
    let mut sync_global_ok = env.row_tree.borrow().is_slice_active();
    {
        let mut rt = env.row_tree.borrow_mut();
        let mut removed_ids = Vec::new();
        for &(start, end, is_delete, _) in &merged_rems {
            rt.for_each_display_in(start..end, |_, e| {
                if !e.d.leaving {
                    removed_ids.push(e.d.row.id);
                    if !is_delete {
                        if let Some(l) = e.layout {
                            saved_layouts.insert(e.d.row.id, l);
                        }
                    }
                }
            });
        }
        if sync_global_ok {
            for id in removed_ids {
                if rt.has_segment(id) {
                    sync_global_ok = false;
                    break;
                }
            }
        }
    }

    // Apply removals back-to-front.
    let mut need_list_reset = env.list.item_count() != old_len + HEAD + 1 || total_removed > BULK_ROWS;
    for &(start, end, is_delete, _id) in merged_rems.iter().rev() {
        let can_animate_leave =
            is_delete && env.animate && total_removed <= MAX_ANIMATED_ROWS && env.anims.is_some() && env.ghosts.is_some() && {
                let mut ok = true;
                env.row_tree.borrow_mut().for_each_display_in(start..end, |_, e| {
                    let real = env.tree.resolve(e.d.row.id);
                    if env.tree.contains(e.d.row.id) || !env.ghosts.unwrap().contains_key(&real) {
                        ok = false;
                    }
                });
                ok
            };

        if can_animate_leave {
            let mut updated_entries = Vec::with_capacity(end - start);
            env.row_tree.borrow_mut().for_each_display_in(start..end, |ix, mut e| {
                e.d.leaving = true;
                e.height = 0.0;
                updated_entries.push((ix, e));
            });
            for (ix, e) in updated_entries {
                if let Some(anims) = &mut env.anims {
                    if anims.t(e.d.row.id, Channel::Leave).is_none() {
                        anims.start(e.d.row.id, Channel::Leave, anim::ROW_OUT);
                    }
                }
                env.row_tree.borrow_mut().update_entry_at(ix, e);
            }
        } else {
            env.row_tree.borrow_mut().splice(start..end, Vec::new());
            if !need_list_reset {
                env.list.splice((start + HEAD)..(end + HEAD), 0);
            }
        }
    }

    // 2. Collect newly inserted or repositioned subtree roots in their NEW tree state.
    let mut to_insert_ids: NodeSet = NodeSet::default();
    for c in changes {
        if let Some(a) = &c.after {
            if a.deleted_at.is_none() && env.tree.contains(c.id) && !env.row_tree.borrow().contains_live(c.id) {
                to_insert_ids.insert(c.id);
            }
        }
    }

    // Keep only top-level roots under `zoom` whose non-inserted ancestor is visible and expanded.
    let mut insert_roots: Vec<(usize, NodeId, usize, NodeId)> = Vec::new();
    for &id in &to_insert_ids {
        let parent = env.tree.parent(id);
        // Check ancestor visibility and whether a proper ancestor is already in `to_insert_ids`.
        let mut cur = parent;
        let mut visible = false;
        let mut has_inserted_ancestor = false;
        while cur != ROOT {
            if cur == env.zoom {
                visible = true;
                break;
            }
            if to_insert_ids.contains(&cur) {
                has_inserted_ancestor = true;
                break;
            }
            if env.row_tree.borrow().contains_live(cur) {
                visible = !env.tree.node(cur).collapsed;
                break;
            }
            cur = env.tree.parent(cur);
        }
        if cur == env.zoom {
            visible = true;
        }
        if visible && !has_inserted_ancestor {
            insert_roots.push((env.tree.depth(parent), parent, env.tree.index_in_parent(id), id));
        }
    }

    insert_roots.sort_unstable_by_key(|&(d, p, idx, id)| (d, p.0, idx, id.0));

    let default_h = f64::from(env.row_height_hint);
    let opts = ViewOptions::default();
    let mut total_inserted = 0usize;

    for (_d, parent, _idx, id) in insert_roots {
        let base_depth = if parent == env.zoom {
            0
        } else {
            let Some(p_ix) = env.row_tree.borrow().display_index(parent) else { return false };
            let Some(pr) = env.row_tree.borrow().display_at(p_ix) else { return false };
            pr.row.depth + 1
        };

        let insert_ix = match env.tree.prev_sibling(id) {
            None => {
                if parent == env.zoom {
                    0
                } else {
                    env.row_tree.borrow().display_index(parent).unwrap() + 1
                }
            }
            Some(prev_sib) => {
                let Some(prev_ix) = env.row_tree.borrow().display_index(prev_sib) else { return false };
                env.row_tree.borrow_mut().subtree_end(prev_ix)
            }
        };

        let (rows, vmap) = flatten_subtree(env.tree, id, base_depth, parent, false, &[], &opts);
        env.tree.add_virtuals(vmap);
        if rows.is_empty() {
            continue;
        }
        let entries: Vec<RowEntry> = {
            let rt = env.row_tree.borrow();
            rows.into_iter()
                .map(|r| {
                    let mut e = build_meta_entry(env.tree, &rt, r, default_h);
                    if e.layout.is_none() {
                        if let Some(&l) = saved_layouts.get(&r.id) {
                            e.layout = Some(l);
                        }
                    }
                    e
                })
                .collect()
        };
        let n = entries.len();
        if env.animate && n <= MAX_ANIMATED_ROWS && !moved_away_ids.contains(&id) {
            if let Some(anims) = &mut env.anims {
                for e in &entries {
                    anims.clear_leave(e.d.row.id);
                    anims.start(e.d.row.id, Channel::Enter, anim::ROW_IN);
                }
            }
        }
        if total_inserted + n <= 2048 && !env.heights.is_dirty() {
            env.heights.extend_dirty_unique(entries.iter().map(|e| e.d.row.id));
        } else {
            env.heights.invalidate();
        }
        env.row_tree.borrow_mut().splice(insert_ix..insert_ix, entries);
        total_inserted += n;
        if total_inserted > BULK_ROWS {
            need_list_reset = true;
        } else if !need_list_reset {
            env.list.splice((insert_ix + HEAD)..(insert_ix + HEAD), n);
        }
    }

    // Verify all structural edits happened inside the active slice before syncing global revision.
    if sync_global_ok {
        let rt = env.row_tree.borrow();
        let all_local = changes.iter().all(|c| {
            let p_ok = |p: NodeId| rt.can_splice_in_active_slice(p);
            let before_ok = c.before.as_ref().is_none_or(|b| p_ok(b.parent));
            let after_ok = c.after.as_ref().is_none_or(|a| a.deleted_at.is_some() || p_ok(a.parent));
            let not_collapsed = !c.after.as_ref().is_some_and(|a| a.collapsed && a.deleted_at.is_none());
            let not_mirror = !c.after.as_ref().is_some_and(|a| a.mirror != ROOT);
            before_ok && after_ok && not_collapsed && not_mirror
        });
        drop(rt);
        if all_local {
            env.row_tree.borrow_mut().sync_global_revision(env.tree.outline_revision());
        }
    }

    for cid in content_edits {
        env.heights.mark_dirty(cid);
    }

    let final_len = env.row_tree.borrow().len();
    if need_list_reset || env.list.item_count() != final_len + HEAD + 1 {
        env.list.reset_with_uniform_height(final_len + HEAD + 1, env.row_height_hint);
    }
    restore_scroll_after_patch(env, scroll_top, old_len, anchor_id, fallback_id);
    env.heights.mark_header_footer(env.zoom, false);
    true
}

/// Apply `changes` incrementally to `env` without full flatten or 250k HeightMap rebuild.
/// Returns `false` if the change requires a full refresh (search, `hide_completed`, complex mirror/bulk).
pub fn patch_view_changes(env: &mut PatchEnv<'_>, changes: &[Change]) -> bool {
    if env.has_query || env.hide_completed || changes.is_empty() {
        return false;
    }
    if env.zoom != ROOT && !env.tree.contains(env.zoom) {
        return false;
    }
    for c in changes {
        if c.id == env.zoom && !is_content_only(c) {
            return false;
        }
    }

    // Fast Path 1: Content-only edits (`text`, `note`, `kind`, `completed`, `image`, `star`).
    if changes.iter().all(is_content_only) {
        let mut touched = Vec::with_capacity(changes.len() * 2);
        let rt = env.row_tree.borrow();
        for c in changes {
            if c.id == env.zoom {
                env.heights.invalidate_header();
                continue;
            }
            if rt.contains_live(c.id) {
                touched.push(c.id);
            }
            for m in env.tree.mirrors_of(c.id) {
                if rt.contains_live(m) {
                    touched.push(m);
                }
            }
            for anc in env.tree.ancestors(c.id) {
                for m in env.tree.mirrors_of(anc) {
                    if has_mirrored_ancestor(env.tree, m) {
                        return false;
                    }
                    let vid = virtual_id(m, c.id);
                    if rt.contains_live(vid) {
                        touched.push(vid);
                    }
                }
            }
        }
        drop(rt);
        for c in changes {
            let mut rt_mut = env.row_tree.borrow_mut();
            if !rt_mut.contains_live(c.id) {
                rt_mut.update_node_meta(c.id, |e| e.layout = None);
            }
            for m in env.tree.mirrors_of(c.id) {
                if !rt_mut.contains_live(m) {
                    rt_mut.update_node_meta(m, |e| e.layout = None);
                }
            }
        }
        for id in touched {
            env.heights.mark_dirty(id);
        }
        return true;
    }

    if env.row_tree.borrow().leaving_count() > 0 {
        return false;
    }

    // Fast Path 2: Single-node Collapse / Expand toggle.
    if changes.len() == 1 {
        let c = &changes[0];
        if let (Some(b), Some(a)) = (&c.before, &c.after) {
            if b.parent == a.parent
                && b.rank == a.rank
                && b.deleted_at == a.deleted_at
                && b.mirror == a.mirror
                && b.collapsed != a.collapsed
            {
                return patch_collapse_toggle(env, c.id, a.collapsed);
            }
        }
    }

    if changes.len() > 2048 {
        return false;
    }
    for c in changes {
        if let (Some(b), Some(a)) = (&c.before, &c.after) {
            if b.collapsed != a.collapsed {
                return false;
            }
        }
        let is_new_mirror = c.before.is_none() && c.after.as_ref().is_some_and(|a| a.mirror != ROOT);
        if !is_new_mirror && !env.tree.mirrors_of(c.id).is_empty() {
            return false;
        }
        if let Some(b) = &c.before {
            if b.parent != env.zoom && has_mirrored_ancestor(env.tree, b.parent) {
                return false;
            }
        }
        if let Some(a) = &c.after {
            if a.deleted_at.is_none() && a.parent != env.zoom && has_mirrored_ancestor(env.tree, a.parent) {
                return false;
            }
        }
    }

    patch_structural_changes(env, changes)
}

impl Outline {
    /// Incrementally patch `changes` into `row_tree`, `list`, and `heights`; returns `false` if full refresh is required.
    pub fn try_patch_changes(&mut self, changes: &[Change], animate: bool) -> bool {
        let hint = self.row_height_hint();
        let mut env = PatchEnv {
            tree: &mut self.ws.tree,
            zoom: self.zoom,
            hide_completed: self.hide_completed,
            has_query: !self.query.is_empty(),
            row_tree: &self.row_tree,
            list: &mut self.list,
            heights: &mut self.heights,
            anims: Some(&mut self.anims),
            ghosts: Some(&self.ghosts),
            row_height_hint: hint,
            animate,
        };
        let ok = patch_view_changes(&mut env, changes);
        if ok {
            self.view_tag = (self.zoom, self.hide_completed, self.query.is_empty());
        }
        ok
    }

    /// Recompute visible rows. With `animate`, rows that appear grow in and
    /// rows that disappear shrink out.
    pub fn refresh(&mut self, animate: bool) {
        self.refresh_with(animate, false);
    }

    /// Recompute visible rows and reset GPUI's list measurements (page zoom, search).
    pub(super) fn refresh_reset(&mut self) {
        self.refresh_with(false, true);
    }

    fn refresh_with(&mut self, animate: bool, mut reset_list: bool) {
        self.match_jump_task = None;
        self.match_jump_hits = None;
        self.search_task = None;
        self.search_edit_pending = None;
        // Never draw a page that no longer exists (deleted while zoomed into it).
        if self.zoom != ROOT && !self.ws.tree.contains(self.zoom) {
            self.zoom = ROOT;
            reset_list = true;
        }
        let opts = self.view_options();
        self.highlight_terms = opts.query.as_ref().map(|q| q.highlight_terms()).unwrap_or_default();

        if opts.query.is_none() && !opts.hide_completed && !animate && reset_list {
            let activated = self.row_tree.borrow_mut().activate_zoom(&self.ws.tree, self.zoom);
            if activated {
                let new_len = self.row_tree.borrow().len();
                let empty_hint = self.search_task.is_none() && self.row_tree.borrow().is_live_empty() && !self.query.is_empty();
                let misses = if self.heights.column() > 0.0 && self.ws.tree.contains(self.zoom) {
                    self.heights.recompute_active_readonly(&mut self.row_tree.borrow_mut(), self.zoom, empty_hint)
                } else {
                    None
                };
                if let Some(m) = misses {
                    self.heights.sync_zoom_clean(self.zoom, empty_hint);
                    if !m.is_empty() {
                        self.heights.extend_dirty_unique(m);
                    }
                } else {
                    self.heights.invalidate();
                }
                self.list.reset_with_uniform_height(new_len + HEAD + 1, self.row_height_hint());
                self.view_tag = (self.zoom, self.hide_completed, true);
                return;
            }
        }

        let (new_rows, virtuals) = flowie_core::flatten_mapped(&self.ws.tree, self.zoom, &opts);
        self.install_rows(new_rows, virtuals, animate, reset_list, opts.query.is_none());
    }

    pub(super) fn remeasure_search_edit(&mut self, id: NodeId) {
        if self.ws.tree.source(self.zoom) == id {
            self.list.remeasure_items(0..HEAD);
            self.heights.invalidate_header();
        }
        let editing = self.editing_node();
        for row in std::iter::once(id).chain(editing).chain(self.ws.tree.mirrors_of(id)) {
            self.heights.mark_dirty(row);
            if let Some(ix) = self.display_index(row) {
                let item = ix + HEAD;
                self.list.remeasure_items(item..item + 1);
            }
        }
    }

    pub(super) fn clear_search_rows(&mut self, terms: Vec<String>) {
        self.highlight_terms = terms;
        self.row_tree.borrow_mut().set_projected(SegmentTree::new());
        self.list.reset_with_uniform_height(HEAD + 1, self.row_height_hint());
        self.heights.invalidate();
        self.view_tag = (self.zoom, self.hide_completed, false);
    }

    pub(super) fn append_search_rows(&mut self, rows: Vec<Row>, virtuals: Vec<(NodeId, NodeId)>) {
        if rows.is_empty() {
            return;
        }
        if !virtuals.is_empty() {
            self.ws.tree.add_virtuals(virtuals);
        }
        let start = self.row_tree.borrow().len();
        let count = rows.len();
        let default_h = f64::from(self.row_height_hint());
        let mut ids = Vec::with_capacity(count);
        let entries: Vec<RowEntry> = {
            let rt = self.row_tree.borrow();
            rows.into_iter()
                .map(|row| {
                    ids.push(row.id);
                    build_meta_entry(&self.ws.tree, &rt, row, default_h)
                })
                .collect()
        };
        self.row_tree.borrow_mut().splice(start..start, entries);
        let footer = start + HEAD;
        let top = self.list.logical_scroll_top();
        self.list.splice(footer..footer, count);
        if top.item_ix == footer {
            self.list.scroll_to(gpui::ListOffset { item_ix: footer, offset_in_item: px(0.) });
        }
        if !self.heights.is_dirty() {
            self.heights.extend_dirty_unique(ids);
        }
    }

    pub(super) fn install_rows(
        &mut self,
        new_rows: Vec<Row>,
        virtuals: Vec<(NodeId, NodeId)>,
        animate: bool,
        reset_list: bool,
        query_empty: bool,
    ) {
        self.ws.tree.add_virtuals(virtuals);
        let shown = self.row_tree.borrow().live_len();
        let animate = animate && new_rows.len().abs_diff(shown) <= MAX_ANIMATED_ROWS;

        let old_entries_snapshot = if animate { Some(self.row_tree.borrow_mut().collect_display_rows()) } else { None };
        let old_projected = if !animate && !reset_list { self.row_tree.borrow_mut().take_active_projected() } else { None };
        let old_len = self.row_tree.borrow().len();
        let need_slice_diff = !animate && !reset_list && old_projected.is_none();

        let (mut new_seg, dirty_misses) = if animate {
            let old_entries = old_entries_snapshot.unwrap();
            let old: Vec<Row> = old_entries
                .iter()
                .filter(|d| !d.leaving || !self.anims.is_leaving_done(d.row.id))
                .filter(|d| self.ws.tree.contains(d.row.id) || self.ghosts.contains_key(&self.ws.tree.resolve(d.row.id)) || d.leaving)
                .map(|d| d.row)
                .collect();
            let old_ids: NodeSet = old_entries.iter().filter(|d| !d.leaving).map(|d| d.row.id).collect();
            let merged = merge_leaving(&old, &new_rows);
            for d in &merged {
                if d.leaving {
                    if self.anims.t(d.row.id, Channel::Leave).is_none() {
                        self.anims.start(d.row.id, Channel::Leave, anim::ROW_OUT);
                    }
                } else {
                    self.anims.clear_leave(d.row.id);
                    if !old_ids.contains(&d.row.id) {
                        self.anims.start(d.row.id, Channel::Enter, anim::ROW_IN);
                    }
                }
            }
            let rt = self.row_tree.borrow();
            let entries: Vec<RowEntry> = merged
                .into_iter()
                .filter(|d| !d.leaving || self.ws.tree.contains(d.row.id) || self.ghosts.contains_key(&self.ws.tree.resolve(d.row.id)))
                .map(|d| {
                    let mut e = build_meta_entry(&self.ws.tree, &rt, d.row, 0.0);
                    e.d.leaving = d.leaving;
                    e
                })
                .collect();
            (SegmentTree::from_entries(entries), None)
        } else {
            let inline_ok = self.heights.column() > 0.0 && self.ws.tree.contains(self.zoom);
            let mut dirty_misses = inline_ok.then(Vec::new);
            let default_h = if inline_ok { 26.0 } else { 0.0 };
            let ws = &self.ws;
            let heights = &self.heights;
            let rt = self.row_tree.borrow();
            let entries: Vec<RowEntry> = new_rows
                .into_iter()
                .map(|row| {
                    let mut e = build_meta_entry(&ws.tree, &rt, row, default_h);
                    if let Some(ref mut misses) = dirty_misses {
                        let img = if e.has_image { super::heights::ws_image_box(ws, row.id) } else { None };
                        if let Some(h) = heights.predict_entry_cached(e, img) {
                            e.height = h;
                        } else {
                            misses.push(row.id);
                            if misses.len() > MAX_INLINE_MISSES {
                                dirty_misses = None;
                            }
                        }
                    }
                    e
                })
                .collect();
            (SegmentTree::from_entries(entries), dirty_misses)
        };

        let new_len = new_seg.len();
        if reset_list || self.list.item_count() != old_len + HEAD + 1 || new_len.abs_diff(old_len) > BULK_ROWS {
            self.row_tree.borrow_mut().set_projected(new_seg);
            self.list.reset_with_uniform_height(new_len + HEAD + 1, self.row_height_hint());
        } else if need_slice_diff {
            let scroll_top = self.list.logical_scroll_top();
            let top = scroll_top.item_ix.checked_sub(HEAD);
            let anchor = top.and_then(|ix| self.row_tree.borrow().display_at(ix)).map(|d| d.row.id);
            let (prefix, old_end) = self.row_tree.borrow_mut().diff_edges_with_segment(&mut new_seg);
            let new_count = new_len.saturating_sub(old_len - old_end + prefix);
            if new_count > BULK_ROWS {
                self.row_tree.borrow_mut().set_projected(new_seg);
                self.list.reset_with_uniform_height(new_len + HEAD + 1, self.row_height_hint());
            } else {
                let fallback = top.and_then(|t| self.row_tree.borrow_mut().find_anchor_fallback_in_segment(&new_seg, t));
                self.row_tree.borrow_mut().set_projected(new_seg);
                if !(old_end == prefix && new_count == 0) {
                    self.list.splice(prefix + HEAD..old_end + HEAD, new_count);
                }
                if let Some(top) = top {
                    let rt_r = self.row_tree.borrow();
                    if let Some(ix) = anchor.and_then(|id| rt_r.display_index(id)) {
                        self.list.scroll_to(gpui::ListOffset { item_ix: ix + HEAD, offset_in_item: scroll_top.offset_in_item });
                    } else if old_len > 0 && top == old_len {
                        self.list.scroll_to(gpui::ListOffset { item_ix: new_len + HEAD, offset_in_item: scroll_top.offset_in_item });
                    } else if let Some(ix) = fallback {
                        self.list.scroll_to(gpui::ListOffset { item_ix: ix + HEAD, offset_in_item: px(0.) });
                    }
                }
            }
        } else if let Some(mut old_seg) = old_projected {
            self.row_tree.borrow_mut().set_projected(new_seg);
            self.splice_projected_list(&mut old_seg);
        } else {
            self.row_tree.borrow_mut().set_projected(new_seg);
            self.list.reset_with_uniform_height(new_len + HEAD + 1, self.row_height_hint());
        }

        if let Some(misses) = dirty_misses {
            let empty_hint = self.search_task.is_none() && self.row_tree.borrow().is_live_empty() && !self.query.is_empty();
            self.heights.sync_zoom_clean(self.zoom, empty_hint);
            if !misses.is_empty() {
                self.heights.extend_dirty_unique(misses);
            }
        } else {
            self.heights.invalidate();
        }
        self.view_tag = (self.zoom, self.hide_completed, query_empty);
    }

    /// Tell the list which items changed from an old `Projected` segment, preserving scroll position.
    fn splice_projected_list(&self, old: &mut SegmentTree) {
        let scroll_top = self.list.logical_scroll_top();
        let top = scroll_top.item_ix.checked_sub(HEAD);
        let anchor = top.and_then(|ix| old.display_at(ix)).map(|d| d.row.id);
        let old_len = old.len();
        let mut new_rt = self.row_tree.borrow_mut();
        let new_len = new_rt.len();
        let (prefix, old_end) = {
            let mut cur_new = new_rt.take_active_projected().unwrap_or_default();
            let res = old.diff_edges(&mut cur_new);
            new_rt.set_projected(cur_new);
            res
        };
        drop(new_rt);
        let new_count = new_len.saturating_sub(old_len - old_end + prefix);
        if self.list.item_count() != old_len + HEAD + 1 {
            self.list.reset_with_uniform_height(new_len + HEAD + 1, self.row_height_hint());
            return;
        }
        if old_end == prefix && new_count == 0 {
            return;
        }
        if new_count > BULK_ROWS {
            self.list.reset_with_uniform_height(new_len + HEAD + 1, self.row_height_hint());
        } else {
            self.list.splice(prefix + HEAD..old_end + HEAD, new_count);
        }
        let Some(top) = top else { return };
        let new_rt = self.row_tree.borrow();
        if let Some(ix) = anchor.and_then(|id| new_rt.display_index(id)) {
            self.list.scroll_to(gpui::ListOffset { item_ix: ix + HEAD, offset_in_item: scroll_top.offset_in_item });
        } else if old_len > 0 && top == old_len {
            self.list.scroll_to(gpui::ListOffset { item_ix: new_len + HEAD, offset_in_item: scroll_top.offset_in_item });
        } else if let Some(ix) = RowTree::find_anchor_fallback_from_segment(old, &new_rt, top) {
            self.list.scroll_to(gpui::ListOffset { item_ix: ix + HEAD, offset_in_item: px(0.) });
        } else if old.display_at(top).is_some() {
            self.list.scroll_to(gpui::ListOffset { item_ix: 0, offset_in_item: px(0.) });
        }
    }

    /// Uniform fallback height for GPUI's `ListState` before items are measured
    /// (so wheel scrolling and `scroll_to` have a sensible scale before the real
    /// `HeightMap` takes over). Reuses cached heights when available and samples
    /// at most `HINT_SAMPLE` rows so bulk refreshes stay O(1).
    pub fn row_height_hint(&self) -> gpui::Pixels {
        let rt = self.row_tree.borrow();
        let len = rt.len();
        if len == 0 {
            return px(super::LINE_H + 6.0);
        }
        let tree = &self.ws.tree;
        // The text column's width: the list's (or a typical window's before the
        // first layout), at most the content width setting.
        let list_w = f32::from(self.list.viewport_bounds().size.width);
        let list_w = if list_w > 0. { list_w } else { 900. };
        let column = self.config.content_width.max_px().map_or(list_w, |max| list_w.min(max));
        let (mut total, mut count) = (0.0f32, 0usize);
        for ix in sample_indices(len, HINT_SAMPLE) {
            let e_h = rt.height_at(ix);
            if e_h > 0.0 {
                total += e_h as f32;
                count += 1;
                continue;
            }
            let Some(d) = rt.display_at(ix) else { continue };
            if d.leaving {
                continue;
            }
            if let Some(h) = self.heights.cached_height(d.row.id, d.row.depth) {
                total += h;
                count += 1;
                continue;
            }
            let Some(node) = tree.get(d.row.id) else { continue };
            let src = tree.node(tree.source(d.row.id));
            let (font_size, line_h, top_pad) = super::row_metrics(node.kind);
            // About half an em per character of the system font.
            let text_w = column - 2. * super::PAD_X - d.row.depth as f32 * super::INDENT - 24.;
            let per_line = (text_w / (font_size * 0.5)).max(20.);
            let lines = (src.text.chars().count() as f32 / per_line).ceil().max(1.);
            let note = if src.note.is_empty() { 0.0 } else { 20.0 };
            let image = self.row_image(d.row.id).map_or(0.0, |(_, info)| Self::image_box(info).1 + 6.0);
            total += line_h * lines + top_pad + 3.0 + note + image;
            count += 1;
        }
        px(if count == 0 { super::LINE_H + 6.0 } else { total / count as f32 })
    }

    /// Called each frame while animating: drop rows that finished leaving.
    pub fn tick(&mut self) {
        let has_done = self.row_tree.borrow().any_leaving_done(|id| self.anims.is_leaving_done(id));
        if has_done {
            let (cleared_ids, splices) = self.row_tree.borrow_mut().clear_leaving_done(|id| self.anims.is_leaving_done(id));
            let new_len = self.row_tree.borrow().len();
            let old_len = new_len + cleared_ids.len();
            if self.list.item_count() == old_len + HEAD + 1 {
                for (pos, count) in splices {
                    self.list.splice(pos + HEAD..pos + HEAD + count, 0);
                }
            } else {
                self.list.reset_with_uniform_height(new_len + HEAD + 1, self.row_height_hint());
            }
            for id in cleared_ids {
                self.anims.clear_leave(id);
                let real = self.ws.tree.resolve(id);
                if !self.ws.tree.contains(real) {
                    self.ghosts.remove(&real);
                }
            }
            self.heights.invalidate();
        }
        self.anims.gc();
        if !self.ghosts.is_empty() && self.row_tree.borrow().leaving_count() == 0 {
            self.ghosts.clear();
        }
        if self.zoom_tween.is_some_and(|t| t.done()) {
            self.zoom_tween = None;
        }
        if self.search_tween.is_some_and(|(t, _)| t.done()) {
            self.search_tween = None;
        }
    }

    pub fn is_animating(&self) -> bool {
        self.anims.any_running()
            || self.zoom_tween.is_some()
            || self.search_tween.is_some()
            || self.row_tree.borrow().leaving_count() > 0
            || self.wheel.running()
            || self.follow_edit > 0
    }

    pub fn row_count(&self) -> usize {
        self.row_tree.borrow().live_len()
    }

    pub fn display_len(&self) -> usize {
        self.row_tree.borrow().len()
    }

    pub fn first_row(&self) -> Option<Row> {
        self.row_tree.borrow().first_live()
    }

    pub fn last_row(&self) -> Option<Row> {
        self.row_tree.borrow().last_live()
    }

    pub fn row_at(&self, ix: usize) -> Option<Row> {
        self.row_tree.borrow().live_at(ix)
    }

    pub fn display_at(&self, ix: usize) -> Option<DisplayRow> {
        self.row_tree.borrow().display_at(ix)
    }

    pub fn row_index(&self, id: NodeId) -> Option<usize> {
        self.row_tree.borrow().live_index(id)
    }

    pub fn display_index(&self, id: NodeId) -> Option<usize> {
        self.row_tree.borrow().display_index(id)
    }

    /// Whether the row of `id` is (at least partly) in the viewport.
    /// The list item showing `id`: its row, or the page header for the zoomed node (its title).
    fn list_item(&self, id: NodeId) -> Option<usize> {
        if id == self.zoom && id != ROOT {
            return Some(0);
        }
        self.display_index(id).map(|ix| ix + HEAD)
    }

    pub fn row_on_screen(&self, id: NodeId) -> bool {
        let Some(ix) = self.list_item(id) else { return false };
        let view = self.list.viewport_bounds();
        self.list.bounds_for_item(ix).is_some_and(|b| b.top() < view.bottom() && b.bottom() > view.top())
    }

    pub(crate) fn reveal(&self, id: NodeId) {
        if let Some(ix) = self.list_item(id) {
            self.list.scroll_to_reveal_item(ix);
        }
    }

    pub fn reveal_edit(&self) {
        if let Some(Target::Text(id) | Target::Note(id)) = self.edit.as_ref().map(|e| e.target) {
            self.reveal(id);
        }
    }

    /// Reveal the edited row now and over the next frames. A row that was
    /// just added hasn't been measured, so the list counts it as 0 px tall
    /// and the first reveal stops short of it (with the row still growing in).
    pub fn follow_edit(&mut self) {
        self.reveal_edit();
        self.follow_edit = 30;
    }

    /// One frame of [`Outline::follow_edit`]: stop once the edited row is
    /// fully in view at its full height, or after a few frames.
    pub fn follow_edit_frame(&mut self) {
        let Some(Target::Text(id) | Target::Note(id)) = self.edit.as_ref().map(|e| e.target) else {
            self.follow_edit = 0;
            return;
        };
        let growing = self.anims.t(id, Channel::Enter).is_some_and(|t| t < 1.0);
        if !growing && self.row_fully_on_screen(id) {
            self.follow_edit = 0;
            return;
        }
        self.reveal(id);
        self.follow_edit = self.follow_edit.saturating_sub(1);
    }

    fn row_fully_on_screen(&self, id: NodeId) -> bool {
        let Some(ix) = self.list_item(id) else { return true };
        let view = self.list.viewport_bounds();
        self.list.bounds_for_item(ix).is_some_and(|b| b.top() >= view.top() && b.bottom() <= view.bottom())
    }
}

#[cfg(test)]
mod tests {
    use gpui::ListAlignment;

    use super::*;

    #[test]
    fn sample_indices_is_bounded_and_spread() {
        assert_eq!(sample_indices(0, HINT_SAMPLE).collect::<Vec<_>>(), Vec::<usize>::new());
        assert_eq!(sample_indices(10, HINT_SAMPLE).collect::<Vec<_>>(), (0..10).collect::<Vec<_>>());
        assert_eq!(sample_indices(HINT_SAMPLE, HINT_SAMPLE).collect::<Vec<_>>(), (0..HINT_SAMPLE).collect::<Vec<_>>());

        let big: Vec<usize> = sample_indices(100_000, HINT_SAMPLE).collect();
        assert!(big.len() <= HINT_SAMPLE);
        assert_eq!(big.first(), Some(&0));
        assert!(big.last().is_some_and(|&last| last > 90_000));
    }

    #[test]
    fn incremental_patch_matches_full_flatten_across_all_operations_and_undo_redo() {
        let mut tree = Tree::new();
        let p1 = tree.create_at(ROOT, 0, "p1");
        let a = tree.create_at(p1, 0, "alpha");
        let a1 = tree.create_at(a, 0, "a1");
        let _a2 = tree.create_at(a, 1, "a2");
        let b = tree.create_at(p1, 1, "beta");
        let p2 = tree.create_at(ROOT, 1, "p2");
        let p2_child = tree.create_at(p2, 0, "p2-child");
        let src_orig = tree.create_at(p2, 1, "mirrored-source");
        let src_kid = tree.create_at(src_orig, 0, "mirrored-kid");
        let _ = tree.take_journal();

        let opts = ViewOptions::default();
        let zoom = p1;
        let (init_rows, init_v) = flowie_core::flatten_mapped(&tree, zoom, &opts);
        tree.add_virtuals(init_v);
        let rt = Rc::new(RefCell::new(RowTree::from_entries(
            init_rows.into_iter().map(|r| RowEntry::new(DisplayRow { row: r, leaving: false }, 26.0)).collect(),
        )));
        let mut list = ListState::new(rt.borrow().len() + HEAD + 1, ListAlignment::Top, px(600.));
        let mut heights = Heights::with_row_tree(rt.clone());
        let adv = |_: char, size: f32, _: bool, _: bool| size * 0.5;
        heights.update_headless(&tree, &rt, zoom, false, 600.0, |_| None, adv);

        let check_parity = |label: &str, t: &mut Tree, rtree: &Rc<RefCell<RowTree>>, h: &mut Heights| {
            let (expected, virt) = flowie_core::flatten_mapped(t, zoom, &opts);
            t.add_virtuals(virt);
            let actual = rtree.borrow_mut().collect_live_rows();
            assert_eq!(actual, expected, "row parity mismatch after {label}");
            let mut ref_rt =
                RowTree::from_entries(expected.iter().map(|&r| RowEntry::new(DisplayRow { row: r, leaving: false }, 0.0)).collect());
            let mut ref_h = Heights::with_row_tree(Rc::new(RefCell::new(RowTree::new())));
            ref_h.invalidate();
            let ref_rc = Rc::new(RefCell::new(ref_rt));
            ref_h.update_headless(t, &ref_rc, zoom, false, 600.0, |_| None, adv);
            ref_rt = ref_rc.borrow().clone();
            assert!((h.total_height() - ref_h.total_height()).abs() < 1e-4, "height total mismatch after {label}");
            let _ = &mut ref_rt;
        };

        let mut hist = flowie_core::History::new();
        let apply = |label: &str,
                     t: &mut Tree,
                     hist: &mut flowie_core::History,
                     rtree: &Rc<RefCell<RowTree>>,
                     lst: &mut ListState,
                     h: &mut Heights| {
            let changes = t.journal_slice().to_vec();
            hist.commit(t, flowie_core::HistoryKind::Structure, None, None);
            let mut env = PatchEnv {
                tree: t,
                zoom,
                hide_completed: false,
                has_query: false,
                row_tree: rtree,
                list: lst,
                heights: h,
                anims: None,
                ghosts: None,
                row_height_hint: px(26.),
                animate: false,
            };
            assert!(patch_view_changes(&mut env, &changes), "expected fast patch for {label}");
            h.update_headless(t, rtree, zoom, false, 600.0, |_| None, adv);
            check_parity(label, t, rtree, h);
        };

        // 1. Text edit (wrapping expansion)
        tree.set_text(a, &"wrapped-word ".repeat(20));
        apply("text-edit", &mut tree, &mut hist, &rt, &mut list, &mut heights);

        // 2. Split node
        let (split_new, _) = tree.split(b, 2);
        apply("split", &mut tree, &mut hist, &rt, &mut list, &mut heights);

        // 3. Create mirror under zoom + edit mirrored source + edit nested mirrored child
        let mirror = tree.create_mirror(src_orig, p1, 2).expect("mirror");
        apply("create-mirror", &mut tree, &mut hist, &rt, &mut list, &mut heights);
        tree.set_text(src_orig, &"updated-mirrored-source ".repeat(15));
        apply("edit-mirrored-source", &mut tree, &mut hist, &rt, &mut list, &mut heights);
        tree.set_text(src_kid, &"updated-mirrored-kid ".repeat(15));
        apply("edit-mirrored-kid", &mut tree, &mut hist, &rt, &mut list, &mut heights);

        // 4. Move cross-parent & move into zoom from another page
        tree.move_to(a1, split_new, 0);
        apply("move-cross-parent", &mut tree, &mut hist, &rt, &mut list, &mut heights);
        tree.move_to(p2_child, p1, 0);
        apply("move-into-page", &mut tree, &mut hist, &rt, &mut list, &mut heights);

        // 5. Collapse and expand
        tree.set_collapsed(a, true);
        apply("collapse", &mut tree, &mut hist, &rt, &mut list, &mut heights);
        tree.set_collapsed(a, false);
        apply("expand", &mut tree, &mut hist, &rt, &mut list, &mut heights);

        // 6. Duplicate subtree then trash it
        let items = tree.to_items(&[a]);
        let dup = tree.insert_items(p1, 1, &items)[0];
        apply("duplicate-subtree", &mut tree, &mut hist, &rt, &mut list, &mut heights);
        tree.trash(dup);
        apply("trash-subtree", &mut tree, &mut hist, &rt, &mut list, &mut heights);

        // 7. Undo all the way back, then redo step by step
        while let Some((_, changes)) = hist.undo_with_changes(&mut tree) {
            let mut env = PatchEnv {
                tree: &mut tree,
                zoom,
                hide_completed: false,
                has_query: false,
                row_tree: &rt,
                list: &mut list,
                heights: &mut heights,
                anims: None,
                ghosts: None,
                row_height_hint: px(26.),
                animate: false,
            };
            if !patch_view_changes(&mut env, &changes) {
                let (rows, virt) = flowie_core::flatten_mapped(&tree, zoom, &opts);
                tree.add_virtuals(virt);
                *rt.borrow_mut() =
                    RowTree::from_entries(rows.into_iter().map(|r| RowEntry::new(DisplayRow { row: r, leaving: false }, 0.0)).collect());
                heights.invalidate();
            }
            heights.update_headless(&tree, &rt, zoom, false, 600.0, |_| None, adv);
            check_parity("undo", &mut tree, &rt, &mut heights);
        }
        while let Some((_, changes)) = hist.redo_with_changes(&mut tree) {
            let mut env = PatchEnv {
                tree: &mut tree,
                zoom,
                hide_completed: false,
                has_query: false,
                row_tree: &rt,
                list: &mut list,
                heights: &mut heights,
                anims: None,
                ghosts: None,
                row_height_hint: px(26.),
                animate: false,
            };
            if !patch_view_changes(&mut env, &changes) {
                let (rows, virt) = flowie_core::flatten_mapped(&tree, zoom, &opts);
                tree.add_virtuals(virt);
                *rt.borrow_mut() =
                    RowTree::from_entries(rows.into_iter().map(|r| RowEntry::new(DisplayRow { row: r, leaving: false }, 0.0)).collect());
                heights.invalidate();
            }
            heights.update_headless(&tree, &rt, zoom, false, 600.0, |_| None, adv);
            check_parity("redo", &mut tree, &rt, &mut heights);
        }
        let _ = mirror;
    }

    #[test]
    fn scrollbar_height_map_remains_synced_with_fenwick_after_patches_and_restore() {
        let mut tree = Tree::new();
        let p = tree.create_at(ROOT, 0, "page");
        let n1 = tree.create_at(p, 0, "first");
        let n2 = tree.create_at(p, 1, &"wrap ".repeat(40));
        let _n3 = tree.create_at(p, 2, "一二三四五六七八九十十一");
        let _ = tree.take_journal();

        let (init_rows, init_v) = flowie_core::flatten_mapped(&tree, p, &ViewOptions::default());
        tree.add_virtuals(init_v);
        let rt = Rc::new(RefCell::new(RowTree::from_entries(
            init_rows.into_iter().map(|r| RowEntry::new(DisplayRow { row: r, leaving: false }, 0.0)).collect(),
        )));
        let mut list = ListState::new(rt.borrow().len() + HEAD + 1, ListAlignment::Top, px(600.));
        let mut heights = Heights::with_row_tree(rt.clone());
        let adv = |_: char, size: f32, _: bool, _: bool| size * 0.5;
        heights.update_headless(&tree, &rt, p, false, 400.0, |_| None, adv);

        // Incremental insert + edit
        tree.create_after(n1, &"inserted ".repeat(30));
        tree.set_text(n2, "short");
        let changes = tree.take_journal();
        let mut env = PatchEnv {
            tree: &mut tree,
            zoom: p,
            hide_completed: false,
            has_query: false,
            row_tree: &rt,
            list: &mut list,
            heights: &mut heights,
            anims: None,
            ghosts: None,
            row_height_hint: px(26.),
            animate: false,
        };
        assert!(patch_view_changes(&mut env, &changes));
        heights.update_headless(&tree, &rt, p, false, 400.0, |_| None, adv);

        // Compare HeightMap prefix sums & find_offset against reference Fenwick
        let mut flat_vals = vec![64.0];
        rt.borrow_mut().for_each_display(|_, e| flat_vals.push(e.height));
        flat_vals.push(40.0);
        let fen = super::super::heights::Fenwick::new(flat_vals);
        assert!((heights.total_height() - fen.total()).abs() < 1e-6);
        for i in 0..=fen.len() {
            assert!((heights.prefix_height(i) - fen.prefix(i)).abs() < 1e-6);
        }
        let mid = fen.total() * 0.5;
        assert_eq!(heights.find_offset(mid).0, fen.find(mid).0);

        // Pre-warm L1/L2 wraps, then inline recompute + `sync_zoom_clean` keeps heights clean and exact
        heights.precompute_all_headless(&tree, &rt, adv);
        let misses = heights.recompute_active_readonly(&mut rt.borrow_mut(), p, false).unwrap();
        assert!(misses.is_empty(), "pre-warmed L1/L2 wraps must satisfy single-pass zoom height prediction");
        heights.sync_zoom_clean(p, false);
        assert!(!heights.is_dirty());
        assert!((heights.total_height() - fen.total()).abs() < 1e-6);
    }

    #[test]
    fn global_zoom_slice_matches_flatten_across_zooms_and_mirrors() {
        let mut tree = Tree::new();
        let a = tree.create_at(ROOT, 0, "A");
        let a1 = tree.create_at(a, 0, "A1");
        let _a11 = tree.create_at(a1, 0, "A11");
        let b_id = tree.create_at(ROOT, 1, "B");
        let _b1 = tree.create_at(b_id, 0, "B1");
        tree.set_collapsed(b_id, true);
        let c = tree.create_at(ROOT, 2, "C");
        let m_id = tree.create_mirror(a, c, 0).unwrap();

        let mut rt = RowTree::new();
        rt.rebuild_global(&tree);

        for zoom in [a, a1, b_id] {
            assert!(rt.activate_zoom(&tree, zoom));
            assert_eq!(rt.collect_live_rows(), flowie_core::flatten(&tree, zoom, &ViewOptions::default()));
        }
        assert!(!rt.activate_zoom(&tree, ROOT), "ROOT containing branch mirror falls back cleanly");
        assert!(!rt.activate_zoom(&tree, c), "c containing branch mirror falls back cleanly");
        assert!(!rt.activate_zoom(&tree, m_id), "mirror zoom itself falls back cleanly");
    }
}
