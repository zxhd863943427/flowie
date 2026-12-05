//! Turns the tree into the flat list of rows the UI shows.

use std::collections::{HashMap, HashSet};

use crate::search::Query;
use crate::tree::{virtual_id, NodeId, Tree, ROOT_IX};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Row {
    /// Row identity: the node id, or a virtual id for rows inside a mirror.
    pub id: NodeId,
    /// 0 = direct child of the zoom root.
    pub depth: u16,
}

#[derive(Debug, Clone, Default)]
pub struct ViewOptions {
    pub hide_completed: bool,
    pub query: Option<Query>,
}

/// Visible rows under `root`. Collapsed nodes hide their children. With a
/// query, only matches and their ancestors show (collapse is ignored so
/// matches deep inside collapsed nodes are found).
pub fn flatten(tree: &Tree, root: NodeId, opts: &ViewOptions) -> Vec<Row> {
    flatten_mapped(tree, root, opts).0
}

/// Like `flatten`, also returning (virtual row id, real node) pairs for rows
/// shown inside mirrors; register them with `Tree::add_virtuals`.
pub fn flatten_mapped(tree: &Tree, root: NodeId, opts: &ViewOptions) -> (Vec<Row>, Vec<(NodeId, NodeId)>) {
    let mut rows = Vec::new();
    let mut map = Vec::new();
    let Some(root_ix) = tree.slot_of(root) else {
        return (rows, map);
    };
    let root_meta = tree.slot_meta(root_ix);
    if root_meta.hidden {
        return (rows, map);
    }
    let src_ix = tree.source_ix(root_ix);
    let top_virtual = root.is_virtual() || root_meta.has_mirror;
    let kids = tree.slot_live_ix(src_ix);

    match &opts.query {
        Some(q) if !q.is_empty() => {
            let keep = search_keep_bits(tree, src_ix, q, opts.hide_completed);
            let mut stack: Vec<(NodeId, u32, u16, bool)> = kids
                .iter()
                .rev()
                .map(|&c_ix| {
                    let cid = tree.slot_node(c_ix).id;
                    let key = if top_virtual { virtual_id(root, cid) } else { cid };
                    (key, c_ix, 0, top_virtual)
                })
                .collect();
            let mut mirror_path: Vec<(u16, u32)> = Vec::new();
            walk_filtered(tree, &mut stack, &mut mirror_path, &mut rows, &mut map, true, &|ix| {
                let w = (ix as usize) >> 6;
                w < keep.len() && ((keep[w] >> (ix & 63)) & 1) != 0
            });
        }
        _ if !opts.hide_completed => {
            let mut stack: Vec<(NodeId, u32, u16, bool)> = Vec::with_capacity(kids.len().min(4096));
            for &c_ix in kids.iter().rev() {
                let cid = tree.slot_node(c_ix).id;
                let key = if top_virtual { virtual_id(root, cid) } else { cid };
                stack.push((key, c_ix, 0, top_virtual));
            }
            let mut mirror_path: Vec<(u16, u32)> = Vec::new();
            walk_fast(tree, &mut stack, &mut mirror_path, &mut rows, &mut map);
        }
        _ => {
            let mut stack: Vec<(NodeId, u32, u16, bool)> = kids
                .iter()
                .rev()
                .map(|&c_ix| {
                    let cid = tree.slot_node(c_ix).id;
                    let key = if top_virtual { virtual_id(root, cid) } else { cid };
                    (key, c_ix, 0, top_virtual)
                })
                .collect();
            let mut mirror_path: Vec<(u16, u32)> = Vec::new();
            walk_filtered(tree, &mut stack, &mut mirror_path, &mut rows, &mut map, false, &|ix| {
                !tree.slot_meta(tree.source_ix(ix)).completed
            });
        }
    }
    (rows, map)
}

/// Flatten a single node `id` (at `base_depth`, under `parent_key`) and its visible descendants.
/// Matches `flatten_mapped` output for that subtree.
pub fn flatten_subtree(
    tree: &Tree,
    id: NodeId,
    base_depth: u16,
    parent_key: NodeId,
    inside_mirror: bool,
    mirror_path_ids: &[NodeId],
    opts: &ViewOptions,
) -> (Vec<Row>, Vec<(NodeId, NodeId)>) {
    let mut rows = Vec::new();
    let mut map = Vec::new();
    let Some(ix) = tree.slot_of(id) else {
        return (rows, map);
    };
    let meta = tree.slot_meta(ix);
    if meta.hidden {
        return (rows, map);
    }
    let real_id = tree.slot_node(ix).id;
    let key = if inside_mirror { virtual_id(parent_key, real_id) } else { real_id };
    let mut mirror_path: Vec<(u16, u32)> = mirror_path_ids.iter().filter_map(|&mid| tree.slot_of(mid).map(|mix| (0u16, mix))).collect();
    let mut stack = vec![(key, ix, base_depth, inside_mirror)];

    match &opts.query {
        Some(q) if !q.is_empty() => {
            let p_ix = tree.slot_of(parent_key).unwrap_or(ROOT_IX);
            let keep = search_keep_bits(tree, p_ix, q, opts.hide_completed);
            walk_filtered(tree, &mut stack, &mut mirror_path, &mut rows, &mut map, true, &|c_ix| {
                let w = (c_ix as usize) >> 6;
                w < keep.len() && ((keep[w] >> (c_ix & 63)) & 1) != 0
            });
        }
        _ if !opts.hide_completed => {
            walk_fast(tree, &mut stack, &mut mirror_path, &mut rows, &mut map);
        }
        _ => {
            walk_filtered(tree, &mut stack, &mut mirror_path, &mut rows, &mut map, false, &|c_ix| {
                !tree.slot_meta(tree.source_ix(c_ix)).completed
            });
        }
    }
    (rows, map)
}

#[inline]
fn pop_mirror_path(mirror_path: &mut Vec<(u16, u32)>, d: u16) {
    while mirror_path.last().is_some_and(|&(md, _)| md >= d) {
        mirror_path.pop();
    }
}

fn walk_fast(
    tree: &Tree,
    stack: &mut Vec<(NodeId, u32, u16, bool)>,
    mirror_path: &mut Vec<(u16, u32)>,
    rows: &mut Vec<Row>,
    map: &mut Vec<(NodeId, NodeId)>,
) {
    while let Some((key, real_ix, d, virt)) = stack.pop() {
        let real_id = tree.slot_node(real_ix).id;
        rows.push(Row { id: key, depth: d });
        if virt {
            map.push((key, real_id));
        }
        let meta = tree.slot_meta(real_ix);
        if meta.collapsed {
            continue;
        }
        if !meta.has_mirror {
            let kids = tree.slot_live_ix(real_ix);
            if !kids.is_empty() {
                if !virt {
                    for &c_ix in kids.iter().rev() {
                        let cid = tree.slot_node(c_ix).id;
                        stack.push((cid, c_ix, d + 1, false));
                    }
                } else {
                    for &c_ix in kids.iter().rev() {
                        let cid = tree.slot_node(c_ix).id;
                        stack.push((virtual_id(key, cid), c_ix, d + 1, true));
                    }
                }
            }
            continue;
        }
        pop_mirror_path(mirror_path, d);
        let src_ix = tree.source_ix(real_ix);
        let is_mirror = src_ix != real_ix;
        if is_mirror && (mirror_path.iter().any(|&(_, s)| s == src_ix) || d > 60) {
            continue;
        }
        if is_mirror {
            mirror_path.push((d, src_ix));
        }
        let child_virtual = virt || is_mirror;
        for &c_ix in tree.slot_live_ix(src_ix).iter().rev() {
            let cid = tree.slot_node(c_ix).id;
            let ckey = if child_virtual { virtual_id(key, cid) } else { cid };
            stack.push((ckey, c_ix, d + 1, child_virtual));
        }
    }
}

fn walk_filtered(
    tree: &Tree,
    stack: &mut Vec<(NodeId, u32, u16, bool)>,
    mirror_path: &mut Vec<(u16, u32)>,
    rows: &mut Vec<Row>,
    map: &mut Vec<(NodeId, NodeId)>,
    ignore_collapse: bool,
    keep: &dyn Fn(u32) -> bool,
) {
    while let Some((key, real_ix, d, virt)) = stack.pop() {
        if !keep(real_ix) {
            continue;
        }
        let real_id = tree.slot_node(real_ix).id;
        rows.push(Row { id: key, depth: d });
        if virt {
            map.push((key, real_id));
        }
        let meta = tree.slot_meta(real_ix);
        // In search mode, don't expand mirrors (their content is found at the source).
        if ignore_collapse && meta.has_mirror {
            continue;
        }
        if meta.collapsed && !ignore_collapse {
            continue;
        }
        let src_ix = if meta.has_mirror { tree.source_ix(real_ix) } else { real_ix };
        let is_mirror = src_ix != real_ix;
        if is_mirror {
            pop_mirror_path(mirror_path, d);
            if mirror_path.iter().any(|&(_, s)| s == src_ix) || d > 60 {
                continue;
            }
            mirror_path.push((d, src_ix));
        }
        let child_virtual = virt || is_mirror;
        for &c_ix in tree.slot_live_ix(src_ix).iter().rev() {
            let cid = tree.slot_node(c_ix).id;
            let ckey = if child_virtual { virtual_id(key, cid) } else { cid };
            stack.push((ckey, c_ix, d + 1, child_virtual));
        }
    }
}

/// Bitset of matching nodes and all their ancestors up to `root_ix`.
fn search_keep_bits(tree: &Tree, root_ix: u32, q: &Query, hide_completed: bool) -> Vec<u64> {
    let words = tree.slot_count().div_ceil(64);
    let mut keep = vec![0u64; words];
    let matches = tree.search_matching_slots(root_ix, q, hide_completed);
    for ix in matches {
        let mut cur = ix;
        while cur != root_ix && cur != ROOT_IX {
            let w = (cur as usize) >> 6;
            let bit = 1u64 << (cur & 63);
            if (keep[w] & bit) != 0 {
                break;
            }
            keep[w] |= bit;
            cur = tree.slot_meta(cur).parent;
        }
    }
    keep
}

/// Incremental batch returned by [`SearchStream::advance`].
#[derive(Default)]
pub struct SearchBatch {
    pub rows: Vec<Row>,
    pub virtuals: Vec<(NodeId, NodeId)>,
    pub complete: bool,
}

struct SearchFrame {
    row: Row,
    real_ix: u32,
    next_child: usize,
    entered: bool,
    emitted: bool,
}

/// Streams search rows in outline order using bounded per-turn work. Every batch extends the previous prefix.
pub struct SearchStream {
    stack: Vec<SearchFrame>,
    virtual_rows: bool,
}

impl SearchStream {
    pub fn new(tree: &Tree, root: NodeId) -> Self {
        let Some(root_ix) = tree.slot_of(root) else {
            return Self { stack: Vec::new(), virtual_rows: false };
        };
        let root_meta = tree.slot_meta(root_ix);
        if root_meta.hidden {
            return Self { stack: Vec::new(), virtual_rows: false };
        }
        let src_ix = tree.source_ix(root_ix);
        let virtual_rows = root.is_virtual() || root_meta.has_mirror;
        Self {
            stack: vec![SearchFrame { row: Row { id: root, depth: 0 }, real_ix: src_ix, next_child: 0, entered: false, emitted: false }],
            virtual_rows,
        }
    }

    pub fn advance(&mut self, tree: &Tree, q: &Query, hide_completed: bool, mut should_yield: impl FnMut() -> bool) -> SearchBatch {
        if q.is_empty() || self.stack.is_empty() {
            self.stack.clear();
            return SearchBatch { complete: true, ..Default::default() };
        }
        let now = crate::tree::now_millis();
        let mut batch = SearchBatch::default();
        while !self.stack.is_empty() {
            let is_root = self.stack.len() == 1;
            let (entered, real_ix, next_child) = {
                let frame = self.stack.last().unwrap();
                (frame.entered, frame.real_ix, frame.next_child)
            };
            if !entered {
                if !is_root {
                    let meta = tree.slot_meta(real_ix);
                    let node = tree.slot_node(real_ix);
                    if (!hide_completed || !meta.completed) && q.matches_at(node, now) {
                        let path = &mut self.stack[1..];
                        let start = path.iter().rposition(|f| f.emitted).map_or(0, |i| i + 1);
                        for ancestor in &mut path[start..] {
                            batch.rows.push(ancestor.row);
                            let real_id = tree.slot_node(ancestor.real_ix).id;
                            if ancestor.row.id != real_id {
                                batch.virtuals.push((ancestor.row.id, real_id));
                            }
                            ancestor.emitted = true;
                        }
                    }
                }
                self.stack.last_mut().unwrap().entered = true;
            } else if is_root || !tree.slot_meta(real_ix).has_mirror {
                if let Some(&child_ix) = tree.slot_live_ix(real_ix).get(next_child) {
                    let (parent_row_id, parent_depth) = {
                        let frame = self.stack.last_mut().unwrap();
                        frame.next_child += 1;
                        (frame.row.id, frame.row.depth)
                    };
                    let child_real_id = tree.slot_node(child_ix).id;
                    let depth = if is_root { 0 } else { parent_depth + 1 };
                    let row_id = if self.virtual_rows { virtual_id(parent_row_id, child_real_id) } else { child_real_id };
                    self.stack.push(SearchFrame {
                        row: Row { id: row_id, depth },
                        real_ix: child_ix,
                        next_child: 0,
                        entered: false,
                        emitted: false,
                    });
                } else {
                    self.stack.pop();
                }
            } else {
                self.stack.pop();
            }
            if batch.rows.len() >= 512 || should_yield() {
                break;
            }
        }
        batch.complete = self.stack.is_empty();
        batch
    }
}

/// A row in the displayed list: present rows plus rows animating out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DisplayRow {
    pub row: Row,
    pub leaving: bool,
}

/// Merge the new rows with rows that disappeared since `old`, keeping each
/// leaving row right after the row that preceded it before, so it can
/// shrink in place instead of vanishing.
pub fn merge_leaving(old: &[Row], new: &[Row]) -> Vec<DisplayRow> {
    let new_ids: HashSet<NodeId> = new.iter().map(|r| r.id).collect();
    // anchor (an id present in `new`, or None for the top) -> leaving rows after it
    let mut after: HashMap<Option<NodeId>, Vec<Row>> = HashMap::new();
    let mut anchor = None;
    for r in old {
        if new_ids.contains(&r.id) {
            anchor = Some(r.id);
        } else {
            after.entry(anchor).or_default().push(*r);
        }
    }
    let mut out = Vec::with_capacity(new.len() + after.values().map(Vec::len).sum::<usize>());
    if let Some(top) = after.remove(&None) {
        out.extend(top.into_iter().map(|row| DisplayRow { row, leaving: true }));
    }
    for r in new {
        out.push(DisplayRow { row: *r, leaving: false });
        if let Some(gone) = after.remove(&Some(r.id)) {
            out.extend(gone.into_iter().map(|row| DisplayRow { row, leaving: true }));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{History, HistoryKind, ROOT};

    #[test]
    fn flatten_subtree_matches_full_flatten_for_normal_and_mirror_trees() {
        let mut t = Tree::new();
        let a = t.create_at(ROOT, 0, "alpha");
        let b = t.create_at(a, 0, "beta");
        let b1 = t.create_at(b, 0, "beta-1");
        let b2 = t.create_at(b, 1, "beta-2");
        let c = t.create_at(ROOT, 1, "gamma");
        let m = t.create_mirror(a, c, 0).unwrap();

        let opts = ViewOptions::default();
        let (full, full_map) = flatten_mapped(&t, ROOT, &opts);
        // Subtree for `a` at ROOT
        let (sub_a, sub_a_map) = flatten_subtree(&t, a, 0, ROOT, false, &[], &opts);
        assert_eq!(sub_a, full[0..4]);
        assert!(sub_a_map.is_empty());

        // Subtree for mirror `m` under `c` (depth 1, parent_key = c)
        let (sub_m, sub_m_map) = flatten_subtree(&t, m, 1, c, false, &[], &opts);
        let m_pos = full.iter().position(|r| r.id == m).unwrap();
        assert_eq!(sub_m, full[m_pos..]);
        assert!(!sub_m_map.is_empty());
        for pair in sub_m_map {
            assert!(full_map.contains(&pair));
        }
        let _ = (b1, b2);
    }

    #[test]
    fn filtered_flatten_matches_bruteforce_across_mutations_and_undo() {
        let mut t = Tree::new();
        let mut h = History::new();
        let a = t.create_at(ROOT, 0, "Research on **Chinese** 中文研究 #todo");
        let b = t.create_at(a, 0, "System architecture @alex");
        let c = t.create_at(a, 1, "Completed item");
        t.set_completed(c, true);
        let d = t.create_at(ROOT, 1, "Hidden in **ma**rkup");
        h.commit(&mut t, HistoryKind::Structure, None, None);

        let queries = [
            "chinese",
            "中文",
            "研究",
            "system architecture",
            "\"system architecture\"",
            "#todo",
            "@alex",
            "-completed",
            "is:done",
            "is:open chinese",
            "missing_xyz",
        ];
        let check_all = |t: &Tree| {
            for qs in queries {
                let q = Query::parse(qs);
                let opts = ViewOptions { query: Some(q.clone()), hide_completed: false };
                let indexed = flatten(t, ROOT, &opts);
                // Brute force check every node with Query::matches
                let mut expected_ids = HashSet::new();
                for id in t.descendants(ROOT) {
                    if q.matches(t.node(id)) {
                        let mut cur = id;
                        while cur != ROOT && expected_ids.insert(cur) {
                            cur = t.parent(cur);
                        }
                    }
                }
                let indexed_ids: HashSet<NodeId> = indexed.iter().map(|r| r.id).collect();
                assert_eq!(indexed_ids, expected_ids, "mismatch for query {qs:?}");
            }
        };

        check_all(&t);

        t.set_text(b, "Updated system 中文");
        t.trash(d);
        h.commit(&mut t, HistoryKind::Structure, None, None);
        check_all(&t);

        assert!(h.undo(&mut t).is_some());
        check_all(&t);

        assert!(h.redo(&mut t).is_some());
        check_all(&t);
    }

    #[test]
    fn streaming_search_publishes_a_stable_prefix() {
        let mut tree = Tree::new();
        let parent = tree.create_at(ROOT, 0, "parent");
        let first = tree.create_at(parent, 0, "needle");
        for index in 1..256 {
            tree.create_at(parent, index, "other");
        }
        tree.create_at(parent, 256, "needle");
        let other = tree.create_at(ROOT, 1, "other");
        let mirror = tree.create_mirror(parent, other, 0).unwrap();
        let (_, mut virtuals) = flatten_mapped(&tree, mirror, &ViewOptions::default());
        let virtual_root = virtuals.drain(..).find(|(_, real)| *real == first).unwrap().0;
        let _ = flatten_mapped(&tree, mirror, &ViewOptions::default());
        // Pick the virtual row representing `parent`'s child inside `mirror`, plus mirror itself.
        let (mirror_rows, mirror_map) = flatten_mapped(&tree, ROOT, &ViewOptions::default());
        let _ = mirror_rows;
        tree.add_virtuals(mirror_map.clone());
        let mirror_child_virtual = mirror_map.iter().find(|(_, real)| *real == first).map(|&(vid, _)| vid).unwrap_or(virtual_root);

        let query = Query::parse("needle");
        for root in [ROOT, parent, mirror, mirror_child_virtual] {
            let expected = flatten_mapped(&tree, root, &ViewOptions { query: Some(query.clone()), ..Default::default() });
            let mut stream = SearchStream::new(&tree, root);
            let mut rows = Vec::new();
            let mut vmap = Vec::new();
            loop {
                let batch = stream.advance(&tree, &query, false, || true);
                if root == ROOT && rows.is_empty() && !batch.rows.is_empty() {
                    assert!(!batch.complete);
                    assert_eq!(batch.rows, [Row { id: parent, depth: 0 }, Row { id: first, depth: 1 }]);
                }
                rows.extend(batch.rows);
                vmap.extend(batch.virtuals);
                assert!(expected.0.starts_with(&rows));
                if batch.complete {
                    break;
                }
            }
            assert_eq!((rows, vmap), expected);
        }
    }
}
