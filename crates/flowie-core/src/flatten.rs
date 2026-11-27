//! Turns the tree into the flat list of rows the UI shows.

use std::collections::{HashMap, HashSet};

use crate::search::Query;
use crate::tree::{NodeId, Tree};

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
    match &opts.query {
        Some(q) if !q.is_empty() => {
            let mut scan = SearchScan::new(tree, root);
            scan.advance(tree, q, opts.hide_completed, || false);
            return scan.rows(tree);
        }
        _ => {
            let hide = opts.hide_completed;
            walk(tree, root, 0, &mut rows, &mut map, &|id| !(hide && tree.node(tree.source(id)).completed), false);
        }
    }
    (rows, map)
}

fn walk(
    tree: &Tree,
    parent: NodeId,
    depth: u16,
    rows: &mut Vec<Row>,
    map: &mut Vec<(NodeId, NodeId)>,
    keep: &dyn Fn(NodeId) -> bool,
    ignore_collapse: bool,
) {
    // Explicit stack to stay safe on very deep outlines.
    // (row id, real node, depth, inside a mirror, mirror sources on the path)
    let top_virtual = parent.is_virtual() || tree.node(parent).mirror != crate::tree::ROOT;
    let kids = tree.children(tree.source(parent));
    let mut stack: Vec<(NodeId, NodeId, u16, bool, Vec<NodeId>)> = kids
        .iter()
        .rev()
        .map(|&c| (if top_virtual { crate::tree::virtual_id(parent, c) } else { c }, c, depth, top_virtual, Vec::new()))
        .collect();
    while let Some((key, real, d, virt, path)) = stack.pop() {
        if !keep(real) {
            continue;
        }
        rows.push(Row { id: key, depth: d });
        if key != real {
            map.push((key, real));
        }
        let node = tree.node(real);
        // In search mode, don't expand mirrors (their content is found at the source).
        if ignore_collapse && node.mirror != crate::tree::ROOT {
            continue;
        }
        if node.collapsed && !ignore_collapse {
            continue;
        }
        let src = tree.source(real);
        let is_mirror = src != real;
        // A mirror whose source is already being expanded above would loop.
        if is_mirror && (path.contains(&src) || d > 60) {
            continue;
        }
        let mut path = path;
        if is_mirror {
            path.push(src);
        }
        let child_virtual = virt || is_mirror;
        for &c in tree.children(src).iter().rev() {
            let ckey = if child_virtual { crate::tree::virtual_id(key, c) } else { c };
            stack.push((ckey, c, d + 1, child_virtual, path.clone()));
        }
    }
}

/// An in-progress outline search. Use with the same tree revision and query
/// until complete.
pub struct SearchScan {
    root: NodeId,
    pending: Vec<NodeId>,
    keep: HashSet<NodeId>,
}

impl SearchScan {
    pub fn new(tree: &Tree, root: NodeId) -> Self {
        Self { root, pending: tree.children(root).iter().rev().copied().collect(), keep: HashSet::new() }
    }

    /// Return true when the scan is complete. Check the yield budget between batches.
    pub fn advance(&mut self, tree: &Tree, q: &Query, hide_completed: bool, mut should_yield: impl FnMut() -> bool) -> bool {
        loop {
            for _ in 0..128 {
                let Some(id) = self.pending.pop() else { return true };
                self.pending.extend(tree.children(id).iter().rev().copied());
                let node = tree.node(id);
                if (!hide_completed || !node.completed) && q.matches(node) {
                    let mut cur = id;
                    while cur != self.root && self.keep.insert(cur) {
                        cur = tree.parent(cur);
                    }
                }
            }
            if should_yield() {
                return false;
            }
        }
    }

    pub fn rows(self, tree: &Tree) -> (Vec<Row>, Vec<(NodeId, NodeId)>) {
        let mut rows = Vec::new();
        let mut map = Vec::new();
        if !self.keep.is_empty() {
            walk(tree, self.root, 0, &mut rows, &mut map, &|id| self.keep.contains(&id), true);
        }
        (rows, map)
    }
}

/// Streams search rows in outline order. Every batch extends the previous prefix.
pub struct SearchStream {
    stack: Vec<SearchFrame>,
    virtual_rows: bool,
    fallback: Option<SearchScan>,
    projection: Option<(HashSet<NodeId>, Vec<SearchFrame>)>,
}

struct SearchFrame {
    row: Row,
    real: NodeId,
    next_child: usize,
    entered: bool,
    emitted: bool,
    visible: bool,
}

impl SearchFrame {
    fn new(row: Row, real: NodeId, visible: bool) -> Self {
        Self { row, real, next_child: 0, entered: false, emitted: false, visible }
    }
}

#[derive(Default)]
pub struct SearchBatch {
    pub rows: Vec<Row>,
    pub virtuals: Vec<(NodeId, NodeId)>,
    pub complete: bool,
}

impl SearchBatch {
    fn push(&mut self, frame: &SearchFrame) {
        self.rows.push(frame.row);
        if frame.row.id != frame.real {
            self.virtuals.push((frame.row.id, frame.real));
        }
    }
}

impl SearchStream {
    pub fn new(tree: &Tree, root: NodeId) -> Self {
        let real = tree.resolve(root);
        let source = tree.source(root);
        Self {
            stack: vec![SearchFrame::new(Row { id: root, depth: 0 }, real, true)],
            virtual_rows: root.is_virtual() || tree.node(root).mirror != crate::tree::ROOT,
            fallback: (real != source).then(|| SearchScan::new(tree, root)),
            projection: None,
        }
    }

    pub fn advance(&mut self, tree: &Tree, q: &Query, hide_completed: bool, mut should_yield: impl FnMut() -> bool) -> SearchBatch {
        if let Some(scan) = &mut self.fallback {
            if !scan.advance(tree, q, hide_completed, &mut should_yield) {
                return SearchBatch::default();
            }
            let scan = self.fallback.take().unwrap();
            let root = scan.root;
            let source = tree.source(root);
            self.projection = Some((scan.keep, vec![SearchFrame::new(Row { id: root, depth: 0 }, source, true)]));
        }

        let mut batch = SearchBatch::default();
        let (keep, stack) = match &mut self.projection {
            Some((keep, stack)) => (Some(&*keep), stack),
            None => (None, &mut self.stack),
        };
        while !stack.is_empty() {
            let is_root = stack.len() == 1;
            let frame = stack.last_mut().unwrap();
            let node = tree.node(frame.real);
            if !frame.entered {
                if !is_root {
                    if let Some(keep) = keep {
                        if !keep.contains(&frame.real) {
                            stack.pop();
                            if should_yield() {
                                break;
                            }
                            continue;
                        }
                        batch.push(frame);
                    } else if (!hide_completed || !node.completed) && q.matches(node) {
                        // Walk back only over ancestors that have not already been published.
                        let path = &mut stack[1..];
                        let start = path.iter().rposition(|f| f.emitted).map_or(0, |i| i + 1);
                        for ancestor in &mut path[start..] {
                            if ancestor.visible {
                                batch.push(ancestor);
                            }
                            ancestor.emitted = true;
                        }
                    }
                }
                stack.last_mut().unwrap().entered = true;
            } else if let Some(&real) =
                tree.children(frame.real).get(frame.next_child).filter(|_| keep.is_none() || is_root || node.mirror == crate::tree::ROOT)
            {
                frame.next_child += 1;
                let id = if self.virtual_rows { crate::tree::virtual_id(frame.row.id, real) } else { real };
                let depth = if is_root { 0 } else { frame.row.depth + 1 };
                let visible = frame.visible && (is_root || node.mirror == crate::tree::ROOT);
                stack.push(SearchFrame::new(Row { id, depth }, real, visible));
            } else {
                stack.pop();
            }
            if batch.rows.len() >= 512 || should_yield() {
                break;
            }
        }
        batch.complete = stack.is_empty();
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
    use crate::tree::ROOT;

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
        let mut virtuals = Vec::new();
        walk(&tree, mirror, 0, &mut Vec::new(), &mut virtuals, &|_| true, false);
        let virtual_root = virtuals[0].0;
        tree.add_virtuals(virtuals);
        let query = Query::parse("needle");
        for root in [ROOT, parent, mirror, virtual_root] {
            let expected = flatten_mapped(&tree, root, &ViewOptions { query: Some(query.clone()), ..Default::default() });
            let mut stream = SearchStream::new(&tree, root);
            let mut rows = Vec::new();
            let mut virtuals = Vec::new();
            loop {
                let batch = stream.advance(&tree, &query, false, || true);
                if root == ROOT && rows.is_empty() && !batch.rows.is_empty() {
                    assert!(!batch.complete);
                    assert_eq!(batch.rows, [Row { id: parent, depth: 0 }, Row { id: first, depth: 1 }]);
                }
                rows.extend(batch.rows);
                virtuals.extend(batch.virtuals);
                assert!(expected.0.starts_with(&rows));
                if batch.complete {
                    break;
                }
            }
            assert_eq!((rows, virtuals), expected);
        }
    }

    #[test]
    fn search_resumes_across_batches_and_keeps_matching_ancestors() {
        let mut tree = Tree::new();
        let parent = tree.create_at(ROOT, 0, "parent");
        for index in 0..256 {
            tree.create_at(parent, index, "other");
        }
        let hit = tree.create_at(parent, 256, "needle");
        let query = Query::parse("needle");
        let mut scan = SearchScan::new(&tree, ROOT);
        assert!(!scan.advance(&tree, &query, false, || true));
        assert!(!scan.advance(&tree, &query, false, || true));
        assert!(scan.advance(&tree, &query, false, || true));
        assert_eq!(scan.rows(&tree).0, [Row { id: parent, depth: 0 }, Row { id: hit, depth: 1 }]);
    }
}
