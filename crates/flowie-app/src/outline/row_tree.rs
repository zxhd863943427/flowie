//! Unified Global Preorder B+tree storing `DisplayRow`, inline `NodeLayout`,
//! aggregated live counts, depths, branch-mirror presence, and height sums.
//!
//! One global set of preorder segments (ROOT plus each collapsed subtree) is built
//! once per outline revision. Normal zoom-in / zoom-out slices `[start_ix..end_ix)`
//! in O(log N) without copying rows, rebuilding a page B+tree, or populating a
//! per-page `live_leaf` map. Structural edits inside the active slice splice in
//! O(log N + k), while search/mirror/`hide_completed` views project into an
//! active `Projected` segment without disturbing the global segments.

use std::ops::Range;

use flowie_core::{tree::NodeMap, BlockKind, DisplayRow, NodeId, Row, Tree, ROOT};

use super::height_wrap::NodeLayout;

const LEAF_CAP: usize = 64;
const LEAF_BULK: usize = 48;
const LEAF_MIN: usize = LEAF_CAP / 2;
const NODE_CAP: usize = 32;
const NODE_MIN: usize = NODE_CAP / 2;
const NONE_NODE: u32 = u32::MAX;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RowEntry {
    pub d: DisplayRow,
    pub kind: BlockKind,
    pub has_image: bool,
    pub is_branch_mirror: bool,
    pub layout: Option<NodeLayout>,
    pub height: f64,
}

impl RowEntry {
    #[inline]
    pub fn new(d: DisplayRow, height: f64) -> Self {
        Self { d, kind: BlockKind::Bullet, has_image: false, is_branch_mirror: false, layout: None, height }
    }

    #[inline]
    pub fn with_meta(
        d: DisplayRow,
        kind: BlockKind,
        has_image: bool,
        is_branch_mirror: bool,
        layout: Option<NodeLayout>,
        height: f64,
    ) -> Self {
        Self { d, kind, has_image, is_branch_mirror, layout, height }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ChildRef {
    Leaf(u32),
    Internal(u32),
}

#[derive(Clone, Debug)]
struct Leaf {
    parent: u32,
    entries: Vec<RowEntry>,
}

impl Leaf {
    fn new(parent: u32) -> Self {
        Self { parent, entries: Vec::with_capacity(LEAF_CAP) }
    }

    #[inline]
    fn live_count(&self) -> u32 {
        self.entries.iter().filter(|e| !e.d.leaving).count() as u32
    }

    #[inline]
    fn height_sum(&self) -> f64 {
        self.entries.iter().map(|e| e.height).sum()
    }

    #[inline]
    fn min_depth(&self) -> u16 {
        self.entries.iter().map(|e| e.d.row.depth).min().unwrap_or(u16::MAX)
    }

    #[inline]
    fn has_branch_mirror(&self) -> bool {
        self.entries.iter().any(|e| e.is_branch_mirror)
    }
}

#[derive(Clone, Debug)]
struct Internal {
    parent: u32,
    children: Vec<ChildRef>,
    counts: Vec<u32>,
    live_counts: Vec<u32>,
    heights: Vec<f64>,
    min_depths: Vec<u16>,
    branch_mirrors: Vec<bool>,
}

impl Internal {
    fn new(parent: u32) -> Self {
        Self {
            parent,
            children: Vec::with_capacity(NODE_CAP),
            counts: Vec::with_capacity(NODE_CAP),
            live_counts: Vec::with_capacity(NODE_CAP),
            heights: Vec::with_capacity(NODE_CAP),
            min_depths: Vec::with_capacity(NODE_CAP),
            branch_mirrors: Vec::with_capacity(NODE_CAP),
        }
    }

    #[inline]
    fn total_count(&self) -> u32 {
        self.counts.iter().sum()
    }

    #[inline]
    fn total_live(&self) -> u32 {
        self.live_counts.iter().sum()
    }

    #[inline]
    fn total_height(&self) -> f64 {
        self.heights.iter().sum()
    }

    #[inline]
    fn min_depth(&self) -> u16 {
        self.min_depths.iter().copied().min().unwrap_or(u16::MAX)
    }

    #[inline]
    fn has_branch_mirror(&self) -> bool {
        self.branch_mirrors.iter().any(|&b| b)
    }

    #[inline]
    fn index_of_child(&self, child: ChildRef) -> Option<usize> {
        self.children.iter().position(|&c| c == child)
    }
}

#[derive(Clone, Copy, Debug)]
struct Summary {
    count: u32,
    live: u32,
    height: f64,
    min_depth: u16,
    has_branch_mirror: bool,
}

#[derive(Clone, Debug)]
pub struct SegmentTree {
    root: Option<ChildRef>,
    leaves: Vec<Option<Leaf>>,
    free_leaves: Vec<u32>,
    internals: Vec<Option<Internal>>,
    free_internals: Vec<u32>,
    /// Leaf index containing each non-leaving `NodeId`.
    live_leaf: NodeMap<u32>,
    /// Deduplicated leaf indices that currently hold at least one `leaving` row.
    leaving_leaves: Vec<u32>,
    leaving_count: usize,
    total_count: usize,
    total_live: usize,
    total_height: f64,
    /// Ordered sequence of leaf indices for fast cursor iteration without tree walks.
    leaf_order: Vec<u32>,
    leaf_order_dirty: bool,
}

impl Default for SegmentTree {
    fn default() -> Self {
        Self::new()
    }
}

impl SegmentTree {
    pub fn new() -> Self {
        Self {
            root: None,
            leaves: Vec::new(),
            free_leaves: Vec::new(),
            internals: Vec::new(),
            free_internals: Vec::new(),
            live_leaf: NodeMap::default(),
            leaving_leaves: Vec::new(),
            leaving_count: 0,
            total_count: 0,
            total_live: 0,
            total_height: 0.0,
            leaf_order: Vec::new(),
            leaf_order_dirty: false,
        }
    }

    /// Build a balanced tree in O(N) from entries in display order.
    pub fn from_entries(entries: Vec<RowEntry>) -> Self {
        let mut tree = Self::new();
        if entries.is_empty() {
            return tree;
        }
        tree.live_leaf.reserve(entries.len());
        let mut cur_refs: Vec<(ChildRef, Summary)> = Vec::with_capacity(entries.len().div_ceil(LEAF_BULK));
        for chunk in entries.chunks(LEAF_BULK) {
            let mut leaf = Leaf::new(NONE_NODE);
            let mut live = 0u32;
            let mut height = 0.0f64;
            let mut min_depth = u16::MAX;
            let mut has_branch_mirror = false;
            let mut has_leaving = false;
            leaf.entries.extend_from_slice(chunk);
            let leaf_ix = tree.alloc_leaf(leaf);
            for e in chunk {
                height += e.height;
                min_depth = min_depth.min(e.d.row.depth);
                has_branch_mirror |= e.is_branch_mirror;
                if e.d.leaving {
                    has_leaving = true;
                    tree.leaving_count += 1;
                } else {
                    live += 1;
                    tree.live_leaf.insert(e.d.row.id, leaf_ix);
                }
            }
            if has_leaving {
                tree.leaving_leaves.push(leaf_ix);
            }
            tree.total_count += chunk.len();
            tree.total_live += live as usize;
            tree.total_height += height;
            tree.leaf_order.push(leaf_ix);
            cur_refs.push((ChildRef::Leaf(leaf_ix), Summary { count: chunk.len() as u32, live, height, min_depth, has_branch_mirror }));
        }

        const NODE_BULK: usize = 24;
        while cur_refs.len() > 1 {
            let mut next_refs = Vec::with_capacity(cur_refs.len().div_ceil(NODE_BULK));
            for chunk in cur_refs.chunks(NODE_BULK) {
                let node = Internal::new(NONE_NODE);
                let node_ix = tree.alloc_internal(node);
                let mut sum = Summary { count: 0, live: 0, height: 0.0, min_depth: u16::MAX, has_branch_mirror: false };
                for &(cref, cs) in chunk {
                    tree.set_child_parent(cref, node_ix);
                    let n = tree.internal_mut(node_ix);
                    n.children.push(cref);
                    n.counts.push(cs.count);
                    n.live_counts.push(cs.live);
                    n.heights.push(cs.height);
                    n.min_depths.push(cs.min_depth);
                    n.branch_mirrors.push(cs.has_branch_mirror);
                    sum.count += cs.count;
                    sum.live += cs.live;
                    sum.height += cs.height;
                    sum.min_depth = sum.min_depth.min(cs.min_depth);
                    sum.has_branch_mirror |= cs.has_branch_mirror;
                }
                next_refs.push((ChildRef::Internal(node_ix), sum));
            }
            cur_refs = next_refs;
        }
        tree.root = cur_refs.first().map(|&(r, _)| r);
        tree
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.total_count
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.total_count == 0
    }

    #[inline]
    pub fn live_len(&self) -> usize {
        self.total_live
    }

    #[inline]
    pub fn leaving_count(&self) -> usize {
        self.leaving_count
    }

    #[inline]
    pub fn total_height(&self) -> f64 {
        self.total_height
    }

    #[inline]
    pub fn contains_live(&self, id: NodeId) -> bool {
        self.live_leaf.contains_key(&id)
    }

    pub fn display_entry_at(&self, ix: usize) -> Option<RowEntry> {
        let (leaf_ix, in_leaf) = self.locate_display(ix)?;
        self.leaf(leaf_ix).entries.get(in_leaf).copied()
    }

    pub fn display_at(&self, ix: usize) -> Option<DisplayRow> {
        self.display_entry_at(ix).map(|e| e.d)
    }

    pub fn height_at(&self, ix: usize) -> f64 {
        self.display_entry_at(ix).map_or(0.0, |e| e.height)
    }

    pub fn live_at(&self, live_ix: usize) -> Option<Row> {
        if live_ix >= self.total_live {
            return None;
        }
        let mut cur = self.root?;
        let mut rem = live_ix;
        loop {
            match cur {
                ChildRef::Leaf(leaf_ix) => {
                    for e in &self.leaf(leaf_ix).entries {
                        if !e.d.leaving {
                            if rem == 0 {
                                return Some(e.d.row);
                            }
                            rem -= 1;
                        }
                    }
                    return None;
                }
                ChildRef::Internal(node_ix) => {
                    let node = self.internal(node_ix);
                    let mut chosen = None;
                    for (i, &c) in node.live_counts.iter().enumerate() {
                        let cu = c as usize;
                        if rem < cu {
                            chosen = Some(node.children[i]);
                            break;
                        }
                        rem -= cu;
                    }
                    cur = chosen?;
                }
            }
        }
    }

    pub fn display_index(&self, id: NodeId) -> Option<usize> {
        let &leaf_ix = self.live_leaf.get(&id)?;
        let leaf = self.leaf(leaf_ix);
        let in_leaf = leaf.entries.iter().position(|e| !e.d.leaving && e.d.row.id == id)?;
        let mut offset = in_leaf;
        let mut cur = ChildRef::Leaf(leaf_ix);
        let mut parent = leaf.parent;
        while parent != NONE_NODE {
            let p = self.internal(parent);
            let slot = p.index_of_child(cur)?;
            for i in 0..slot {
                offset += p.counts[i] as usize;
            }
            cur = ChildRef::Internal(parent);
            parent = p.parent;
        }
        Some(offset)
    }

    pub fn live_index(&self, id: NodeId) -> Option<usize> {
        let &leaf_ix = self.live_leaf.get(&id)?;
        let leaf = self.leaf(leaf_ix);
        let mut in_leaf = 0usize;
        let mut found = false;
        for e in &leaf.entries {
            if !e.d.leaving {
                if e.d.row.id == id {
                    found = true;
                    break;
                }
                in_leaf += 1;
            }
        }
        if !found {
            return None;
        }
        let mut offset = in_leaf;
        let mut cur = ChildRef::Leaf(leaf_ix);
        let mut parent = leaf.parent;
        while parent != NONE_NODE {
            let p = self.internal(parent);
            let slot = p.index_of_child(cur)?;
            for i in 0..slot {
                offset += p.live_counts[i] as usize;
            }
            cur = ChildRef::Internal(parent);
            parent = p.parent;
        }
        Some(offset)
    }

    /// Count non-leaving entries strictly before display index `ix` (`0..ix`) in O(log N).
    pub fn prefix_live(&self, ix: usize) -> usize {
        if ix == 0 || self.total_count == 0 {
            return 0;
        }
        if ix >= self.total_count {
            return self.total_live;
        }
        let mut cur = match self.root {
            Some(r) => r,
            None => return 0,
        };
        let mut rem = ix;
        let mut sum = 0usize;
        loop {
            match cur {
                ChildRef::Leaf(leaf_ix) => {
                    for e in self.leaf(leaf_ix).entries.iter().take(rem) {
                        if !e.d.leaving {
                            sum += 1;
                        }
                    }
                    return sum;
                }
                ChildRef::Internal(node_ix) => {
                    let node = self.internal(node_ix);
                    let mut next = None;
                    for (i, &c) in node.counts.iter().enumerate() {
                        let cu = c as usize;
                        if rem < cu {
                            next = Some(node.children[i]);
                            break;
                        }
                        rem -= cu;
                        sum += node.live_counts[i] as usize;
                        if rem == 0 {
                            return sum;
                        }
                    }
                    cur = match next {
                        Some(n) => n,
                        None => return sum,
                    };
                }
            }
        }
    }

    /// Return the prefix sum of heights strictly before display index `ix` (`0..ix`).
    pub fn prefix_height(&self, ix: usize) -> f64 {
        if ix == 0 || self.total_count == 0 {
            return 0.0;
        }
        if ix >= self.total_count {
            return self.total_height;
        }
        let mut cur = match self.root {
            Some(r) => r,
            None => return 0.0,
        };
        let mut rem = ix;
        let mut sum = 0.0f64;
        loop {
            match cur {
                ChildRef::Leaf(leaf_ix) => {
                    for e in self.leaf(leaf_ix).entries.iter().take(rem) {
                        sum += e.height;
                    }
                    return sum;
                }
                ChildRef::Internal(node_ix) => {
                    let node = self.internal(node_ix);
                    let mut next = None;
                    for (i, &c) in node.counts.iter().enumerate() {
                        let cu = c as usize;
                        if rem < cu {
                            next = Some(node.children[i]);
                            break;
                        }
                        rem -= cu;
                        sum += node.heights[i];
                        if rem == 0 {
                            return sum;
                        }
                    }
                    cur = match next {
                        Some(n) => n,
                        None => return sum,
                    };
                }
            }
        }
    }

    /// Return `(display_ix, offset_into_item)` for pixel offset `y`.
    pub fn find_height(&self, y: f64) -> (usize, f64) {
        if self.total_count == 0 {
            return (0, 0.0);
        }
        let mut rest = y.max(0.0);
        if rest >= self.total_height {
            let last_ix = self.total_count - 1;
            return (last_ix, self.height_at(last_ix));
        }
        let mut cur = match self.root {
            Some(r) => r,
            None => return (0, 0.0),
        };
        let mut base_ix = 0usize;
        loop {
            match cur {
                ChildRef::Leaf(leaf_ix) => {
                    let leaf = self.leaf(leaf_ix);
                    for e in &leaf.entries {
                        if e.height <= rest {
                            rest -= e.height;
                            base_ix += 1;
                        } else {
                            return (base_ix, rest);
                        }
                    }
                    let last_ix = self.total_count - 1;
                    return (last_ix, self.height_at(last_ix));
                }
                ChildRef::Internal(node_ix) => {
                    let node = self.internal(node_ix);
                    let mut next = None;
                    for (i, &h) in node.heights.iter().enumerate() {
                        if h <= rest {
                            rest -= h;
                            base_ix += node.counts[i] as usize;
                        } else {
                            next = Some(node.children[i]);
                            break;
                        }
                    }
                    cur = match next {
                        Some(n) => n,
                        None => {
                            let last_ix = self.total_count - 1;
                            return (last_ix, self.height_at(last_ix));
                        }
                    };
                }
            }
        }
    }

    pub fn set_height(&mut self, ix: usize, height: f64) -> bool {
        let Some((leaf_ix, in_leaf)) = self.locate_display(ix) else { return false };
        let old = self.leaf(leaf_ix).entries[in_leaf].height;
        if (old - height).abs() < 0.5 {
            return false;
        }
        self.leaf_mut(leaf_ix).entries[in_leaf].height = height;
        let summary = self.leaf_summary(leaf_ix);
        self.propagate_summary(ChildRef::Leaf(leaf_ix), summary);
        true
    }

    pub fn entry_mut_by_id(&mut self, id: NodeId) -> Option<&mut RowEntry> {
        let leaf_ix = *self.live_leaf.get(&id)?;
        let leaf = self.leaves[leaf_ix as usize].as_mut()?;
        leaf.entries.iter_mut().find(|e| !e.d.leaving && e.d.row.id == id)
    }

    pub fn entry_by_id(&self, id: NodeId) -> Option<&RowEntry> {
        let leaf_ix = *self.live_leaf.get(&id)?;
        let leaf = self.leaves[leaf_ix as usize].as_ref()?;
        leaf.entries.iter().find(|e| !e.d.leaving && e.d.row.id == id)
    }

    pub fn for_each_entry_mut(&mut self, mut f: impl FnMut(&mut RowEntry)) {
        for slot in &mut self.leaves {
            if let Some(leaf) = slot.as_mut() {
                for e in &mut leaf.entries {
                    f(e);
                }
            }
        }
    }

    /// Recompute heights sequentially for leaves overlapping `range`, refreshing tree sums.
    pub fn reset_heights_range(
        &mut self,
        range: Range<usize>,
        base_depth: u16,
        mut height_for: impl FnMut(usize, u16, &mut RowEntry) -> f64,
    ) {
        let start = range.start.min(self.total_count);
        let end = range.end.clamp(start, self.total_count);
        if start >= end {
            return;
        }
        self.ensure_leaf_order();
        let leaf_order = std::mem::take(&mut self.leaf_order);
        if start == 0 && end == self.total_count {
            let mut ix = 0usize;
            let mut total_h = 0.0f64;
            for &leaf_ix in &leaf_order {
                let mut sum = 0.0f64;
                let entries = &mut self.leaf_mut(leaf_ix).entries;
                for e in entries.iter_mut() {
                    let h = if e.d.leaving { 0.0 } else { height_for(ix, e.d.row.depth.saturating_sub(base_depth), e) };
                    e.height = h;
                    sum += h;
                    ix += 1;
                }
                total_h += sum;
            }
            self.leaf_order = leaf_order;
            self.total_height = total_h;
            if let Some(root) = self.root {
                self.recompute_subtree_heights(root);
            }
            return;
        }

        let Some((first_leaf, in_leaf)) = self.locate_display(start) else {
            self.leaf_order = leaf_order;
            return;
        };
        let Some(mut order_ix) = leaf_order.iter().position(|&x| x == first_leaf) else {
            self.leaf_order = leaf_order;
            return;
        };

        let mut touched_leaves = Vec::new();
        let mut cur_ix = start;
        let mut skip = in_leaf;
        while cur_ix < end && order_ix < leaf_order.len() {
            let lix = leaf_order[order_ix];
            let entries = &mut self.leaf_mut(lix).entries;
            let len = entries.len();
            let take = (len - skip).min(end - cur_ix);
            let mut sum = 0.0f64;
            let mut live = 0u32;
            let mut min_depth = u16::MAX;
            let mut has_branch_mirror = false;
            for e in &entries[..skip] {
                sum += e.height;
                if !e.d.leaving {
                    live += 1;
                }
                min_depth = min_depth.min(e.d.row.depth);
                has_branch_mirror |= e.is_branch_mirror;
            }
            for e in &mut entries[skip..skip + take] {
                let h = if e.d.leaving { 0.0 } else { height_for(cur_ix - start, e.d.row.depth.saturating_sub(base_depth), e) };
                e.height = h;
                sum += h;
                if !e.d.leaving {
                    live += 1;
                }
                min_depth = min_depth.min(e.d.row.depth);
                has_branch_mirror |= e.is_branch_mirror;
                cur_ix += 1;
            }
            for e in &entries[skip + take..] {
                sum += e.height;
                if !e.d.leaving {
                    live += 1;
                }
                min_depth = min_depth.min(e.d.row.depth);
                has_branch_mirror |= e.is_branch_mirror;
            }
            touched_leaves.push((lix, Summary { count: len as u32, live, height: sum, min_depth, has_branch_mirror }));
            skip = 0;
            order_ix += 1;
        }
        let leaf_count = leaf_order.len();
        self.leaf_order = leaf_order;

        if touched_leaves.len() * 4 >= leaf_count {
            if let Some(root) = self.root {
                self.total_height = self.recompute_subtree_heights(root);
            }
        } else {
            for (lix, sum) in touched_leaves {
                self.propagate_summary(ChildRef::Leaf(lix), sum);
            }
        }
    }

    fn recompute_subtree_heights(&mut self, r: ChildRef) -> f64 {
        match r {
            ChildRef::Leaf(leaf_ix) => self.leaf(leaf_ix).height_sum(),
            ChildRef::Internal(node_ix) => {
                let children = self.internal(node_ix).children.clone();
                let mut sum = 0.0f64;
                for (i, c) in children.into_iter().enumerate() {
                    let h = self.recompute_subtree_heights(c);
                    self.internal_mut(node_ix).heights[i] = h;
                    sum += h;
                }
                sum
            }
        }
    }

    pub fn update_entry_at(&mut self, ix: usize, entry: RowEntry) {
        let Some((leaf_ix, in_leaf)) = self.locate_display(ix) else { return };
        let prev = self.leaf(leaf_ix).entries[in_leaf];
        if prev == entry {
            return;
        }
        let leaf = self.leaf_mut(leaf_ix);
        leaf.entries[in_leaf] = entry;
        let still_leaving_in_leaf = prev.d.leaving || entry.d.leaving;
        if prev.d.leaving != entry.d.leaving || (!entry.d.leaving && prev.d.row.id != entry.d.row.id) {
            if prev.d.leaving {
                self.leaving_count -= 1;
            } else if leaf.entries.iter().enumerate().all(|(i, e)| i == in_leaf || e.d.leaving || e.d.row.id != prev.d.row.id) {
                self.live_leaf.remove(&prev.d.row.id);
            }
            if entry.d.leaving {
                self.leaving_count += 1;
                if !self.leaving_leaves.contains(&leaf_ix) {
                    self.leaving_leaves.push(leaf_ix);
                }
            } else {
                self.live_leaf.insert(entry.d.row.id, leaf_ix);
            }
            if still_leaving_in_leaf && !self.leaf(leaf_ix).entries.iter().any(|e| e.d.leaving) {
                self.leaving_leaves.retain(|&x| x != leaf_ix);
            }
        }
        let summary = self.leaf_summary(leaf_ix);
        self.propagate_summary(ChildRef::Leaf(leaf_ix), summary);
    }

    pub fn live_range(&self, lo: usize, hi: usize) -> Vec<Row> {
        if lo > hi || lo >= self.total_live {
            return Vec::new();
        }
        let hi = hi.min(self.total_live - 1);
        let need = hi - lo + 1;
        let mut out = Vec::with_capacity(need);
        let Some((mut leaf_ix, mut skip_live)) = self.locate_live_leaf(lo) else { return out };
        loop {
            let leaf = self.leaf(leaf_ix);
            for e in &leaf.entries {
                if !e.d.leaving {
                    if skip_live > 0 {
                        skip_live -= 1;
                    } else {
                        out.push(e.d.row);
                        if out.len() == need {
                            return out;
                        }
                    }
                }
            }
            let Some(next) = self.find_next_leaf(leaf_ix) else { break };
            leaf_ix = next as u32;
            skip_live = 0;
        }
        out
    }

    pub fn for_each_display_in(&mut self, range: Range<usize>, mut f: impl FnMut(usize, RowEntry)) {
        let start = range.start.min(self.total_count);
        let end = range.end.min(self.total_count);
        if start >= end {
            return;
        }
        self.ensure_leaf_order();
        let Some((leaf_ix, in_leaf)) = self.locate_display(start) else { return };
        let Ok(mut order_ix) = self.leaf_order_pos(leaf_ix) else { return };
        let mut cur_ix = start;
        let mut first_skip = in_leaf;
        while cur_ix < end && order_ix < self.leaf_order.len() {
            let lix = self.leaf_order[order_ix];
            for &e in self.leaf(lix).entries.iter().skip(first_skip) {
                if cur_ix >= end {
                    return;
                }
                f(cur_ix, e);
                cur_ix += 1;
            }
            first_skip = 0;
            order_ix += 1;
        }
    }

    pub fn collect_entries_in(&mut self, range: Range<usize>) -> Vec<RowEntry> {
        let mut out = Vec::with_capacity(range.len());
        self.for_each_display_in(range, |_, e| out.push(e));
        out
    }

    pub fn extract_range(&mut self, range: Range<usize>) -> Vec<RowEntry> {
        let moved = self.collect_entries_in(range.clone());
        self.splice(range, Vec::new());
        moved
    }

    pub fn any_leaving_done(&self, mut is_done: impl FnMut(NodeId) -> bool) -> bool {
        if self.leaving_count == 0 {
            return false;
        }
        for &leaf_ix in &self.leaving_leaves {
            for e in &self.leaf(leaf_ix).entries {
                if e.d.leaving && is_done(e.d.row.id) {
                    return true;
                }
            }
        }
        false
    }

    pub fn clear_leaving_done(&mut self, mut is_done: impl FnMut(NodeId) -> bool) -> (Vec<NodeId>, Vec<(usize, usize)>) {
        if self.leaving_count == 0 {
            return (Vec::new(), Vec::new());
        }
        let mut done_indices = Vec::new();
        let mut cleared_ids = Vec::new();
        let mut candidate_leaves = self.leaving_leaves.clone();
        candidate_leaves.sort_unstable_by_key(|&leaf_ix| self.leaf_display_start(leaf_ix));
        for leaf_ix in candidate_leaves {
            let base = self.leaf_display_start(leaf_ix);
            for (i, e) in self.leaf(leaf_ix).entries.iter().enumerate() {
                if e.d.leaving && is_done(e.d.row.id) {
                    done_indices.push(base + i);
                    cleared_ids.push(e.d.row.id);
                }
            }
        }
        if done_indices.is_empty() {
            return (cleared_ids, Vec::new());
        }
        let mut runs: Vec<(usize, usize)> = Vec::new();
        for ix in done_indices {
            if let Some(last) = runs.last_mut() {
                if last.0 + last.1 == ix {
                    last.1 += 1;
                    continue;
                }
            }
            runs.push((ix, 1));
        }
        let mut list_splices = Vec::with_capacity(runs.len());
        let mut shifted = 0usize;
        for &(start, count) in &runs {
            list_splices.push((start - shifted, count));
            shifted += count;
        }
        for &(start, count) in runs.iter().rev() {
            self.remove_range(start..start + count);
        }
        (cleared_ids, list_splices)
    }

    /// O(log N) subtree end strictly using aggregated `min_depths`.
    pub fn subtree_end_fast(&self, root_ix: usize, base_depth: u16) -> usize {
        let start = root_ix + 1;
        if start >= self.total_count {
            return self.total_count;
        }
        let Some(root) = self.root else { return self.total_count };
        self.find_first_le_depth(root, 0, start, base_depth).unwrap_or(self.total_count)
    }

    fn find_first_le_depth(&self, r: ChildRef, offset: usize, start: usize, limit: u16) -> Option<usize> {
        let count = self.ref_count(r);
        if offset + count <= start {
            return None;
        }
        match r {
            ChildRef::Leaf(leaf_ix) => {
                let leaf = self.leaf(leaf_ix);
                let skip = start.saturating_sub(offset);
                for (i, e) in leaf.entries.iter().enumerate().skip(skip) {
                    if e.d.row.depth <= limit {
                        return Some(offset + i);
                    }
                }
                None
            }
            ChildRef::Internal(node_ix) => {
                let node = self.internal(node_ix);
                let mut child_off = offset;
                for i in 0..node.children.len() {
                    let c_len = node.counts[i] as usize;
                    if child_off + c_len > start && node.min_depths[i] <= limit {
                        if let Some(found) = self.find_first_le_depth(node.children[i], child_off, start, limit) {
                            return Some(found);
                        }
                    }
                    child_off += c_len;
                }
                None
            }
        }
    }

    /// O(log N) branch-mirror check over `range` using aggregated `branch_mirrors`.
    pub fn range_has_branch_mirror(&self, range: Range<usize>) -> bool {
        let q_start = range.start;
        let q_end = range.end.min(self.total_count);
        if q_start >= q_end {
            return false;
        }
        let Some(root) = self.root else { return false };
        if !self.ref_has_branch_mirror(root) {
            return false;
        }
        self.has_mirror_in(root, 0, q_start, q_end)
    }

    fn has_mirror_in(&self, r: ChildRef, offset: usize, q_start: usize, q_end: usize) -> bool {
        match r {
            ChildRef::Leaf(leaf_ix) => {
                let leaf = self.leaf(leaf_ix);
                let start = q_start.saturating_sub(offset);
                let end = (q_end - offset).min(leaf.entries.len());
                leaf.entries[start..end].iter().any(|e| e.is_branch_mirror)
            }
            ChildRef::Internal(node_ix) => {
                let node = self.internal(node_ix);
                let mut child_off = offset;
                for i in 0..node.children.len() {
                    let c_len = node.counts[i] as usize;
                    if child_off >= q_end {
                        break;
                    }
                    if child_off + c_len > q_start
                        && node.branch_mirrors[i]
                        && self.has_mirror_in(node.children[i], child_off, q_start, q_end)
                    {
                        return true;
                    }
                    child_off += c_len;
                }
                false
            }
        }
    }

    pub fn subtree_end(&mut self, root_ix: usize) -> usize {
        let Some(root_entry) = self.display_entry_at(root_ix) else {
            return self.total_count;
        };
        self.subtree_end_fast(root_ix, root_entry.d.row.depth)
    }

    pub fn diff_edges(&mut self, other: &mut SegmentTree) -> (usize, usize) {
        self.ensure_leaf_order();
        other.ensure_leaf_order();
        let a_len = self.len();
        let b_len = other.len();
        let max_common = a_len.min(b_len);
        if max_common == 0 {
            return (0, a_len);
        }
        let mut prefix = 0usize;
        let (mut la, mut ia) = (0usize, 0usize);
        let (mut lb, mut ib) = (0usize, 0usize);
        while prefix < max_common {
            while ia >= self.leaf(self.leaf_order[la]).entries.len() {
                la += 1;
                ia = 0;
            }
            while ib >= other.leaf(other.leaf_order[lb]).entries.len() {
                lb += 1;
                ib = 0;
            }
            if self.leaf(self.leaf_order[la]).entries[ia].d != other.leaf(other.leaf_order[lb]).entries[ib].d {
                break;
            }
            prefix += 1;
            ia += 1;
            ib += 1;
        }
        let max_suffix = max_common - prefix;
        let mut suffix = 0usize;
        if max_suffix > 0 {
            let mut ra = self.leaf_order.len() - 1;
            let mut ria = self.leaf(self.leaf_order[ra]).entries.len();
            let mut rb = other.leaf_order.len() - 1;
            let mut rib = other.leaf(other.leaf_order[rb]).entries.len();
            while suffix < max_suffix {
                while ria == 0 {
                    ra -= 1;
                    ria = self.leaf(self.leaf_order[ra]).entries.len();
                }
                while rib == 0 {
                    rb -= 1;
                    rib = other.leaf(other.leaf_order[rb]).entries.len();
                }
                if self.leaf(self.leaf_order[ra]).entries[ria - 1].d != other.leaf(other.leaf_order[rb]).entries[rib - 1].d {
                    break;
                }
                suffix += 1;
                ria -= 1;
                rib -= 1;
            }
        }
        (prefix, a_len - suffix)
    }

    pub fn splice(&mut self, range: Range<usize>, new_entries: Vec<RowEntry>) {
        let start = range.start.min(self.total_count);
        let end = range.end.clamp(start, self.total_count);
        let old_len = end - start;
        let new_len = new_entries.len();

        if start == 0 && old_len == self.total_count {
            *self = Self::from_entries(new_entries);
            return;
        }

        let common = old_len.min(new_len);
        if common > 0 {
            self.overwrite_entries(start, &new_entries[..common]);
        }
        if new_len > old_len {
            self.insert_entries(start + common, &new_entries[common..]);
        } else if old_len > new_len {
            self.remove_range((start + common)..end);
        }
    }

    fn overwrite_entries(&mut self, mut start: usize, mut slice: &[RowEntry]) {
        while !slice.is_empty() {
            let Some((leaf_ix, in_leaf)) = self.locate_display(start) else { break };
            let leaf_len = self.leaf(leaf_ix).entries.len();
            let take = (leaf_len - in_leaf).min(slice.len());
            let mut touched_index = false;
            {
                let entries = &mut self.leaves[leaf_ix as usize].as_mut().expect("live leaf slot").entries;
                for (i, &new_e) in slice[..take].iter().enumerate() {
                    let old_e = entries[in_leaf + i];
                    if old_e.d.leaving != new_e.d.leaving || (!new_e.d.leaving && old_e.d.row.id != new_e.d.row.id) || old_e.d.leaving {
                        touched_index = true;
                        if old_e.d.leaving {
                            self.leaving_count -= 1;
                        } else {
                            self.live_leaf.remove(&old_e.d.row.id);
                        }
                        if new_e.d.leaving {
                            self.leaving_count += 1;
                            if !self.leaving_leaves.contains(&leaf_ix) {
                                self.leaving_leaves.push(leaf_ix);
                            }
                        } else {
                            self.live_leaf.insert(new_e.d.row.id, leaf_ix);
                        }
                    }
                    entries[in_leaf + i] = new_e;
                }
            }
            if touched_index {
                let entries = &self.leaves[leaf_ix as usize].as_ref().expect("live leaf slot").entries;
                let mut has_leaving = false;
                for e in entries {
                    if e.d.leaving {
                        has_leaving = true;
                    } else {
                        self.live_leaf.insert(e.d.row.id, leaf_ix);
                    }
                }
                if !has_leaving {
                    self.leaving_leaves.retain(|&x| x != leaf_ix);
                }
            }
            let summary = self.leaf_summary(leaf_ix);
            self.propagate_summary(ChildRef::Leaf(leaf_ix), summary);
            start += take;
            slice = &slice[take..];
        }
    }

    fn insert_entries(&mut self, pos: usize, entries: &[RowEntry]) {
        if entries.is_empty() {
            return;
        }
        if self.root.is_none() {
            *self = Self::from_entries(entries.to_vec());
            return;
        }
        let mut cursor = pos;
        for chunk in entries.chunks(LEAF_MIN) {
            self.insert_small_chunk(cursor, chunk);
            cursor += chunk.len();
        }
    }

    fn insert_small_chunk(&mut self, pos: usize, chunk: &[RowEntry]) {
        self.leaf_order_dirty = true;
        let (leaf_ix, in_leaf) = if pos >= self.total_count {
            let last_ix = self.rightmost_leaf().unwrap();
            let len = self.leaf(last_ix).entries.len();
            (last_ix, len)
        } else {
            self.locate_display(pos).unwrap()
        };

        let mut has_leaving = false;
        let mut add_live = 0usize;
        let mut add_h = 0.0f64;
        for &e in chunk {
            add_h += e.height;
            if e.d.leaving {
                has_leaving = true;
                self.leaving_count += 1;
            } else {
                add_live += 1;
                self.live_leaf.insert(e.d.row.id, leaf_ix);
            }
        }
        if has_leaving && !self.leaving_leaves.contains(&leaf_ix) {
            self.leaving_leaves.push(leaf_ix);
        }
        self.leaf_mut(leaf_ix).entries.splice(in_leaf..in_leaf, chunk.iter().copied());
        self.total_count += chunk.len();
        self.total_live += add_live;
        self.total_height += add_h;

        let summary = self.leaf_summary(leaf_ix);
        self.propagate_summary_only_ancestors(ChildRef::Leaf(leaf_ix), summary);

        if self.leaf(leaf_ix).entries.len() > LEAF_CAP {
            self.split_leaf(leaf_ix);
        }
    }

    fn remove_range(&mut self, range: Range<usize>) {
        let start = range.start;
        let mut rem = range.end.saturating_sub(start);
        if rem == 0 {
            return;
        }
        if start == 0 && rem >= self.total_count {
            *self = Self::new();
            return;
        }
        self.leaf_order_dirty = true;
        while rem > 0 {
            let Some((leaf_ix, in_leaf)) = self.locate_display(start) else { break };
            let leaf_len = self.leaf(leaf_ix).entries.len();
            let take = (leaf_len - in_leaf).min(rem);
            let removed: Vec<RowEntry> = self.leaf_mut(leaf_ix).entries.drain(in_leaf..in_leaf + take).collect();
            for e in &removed {
                self.total_count -= 1;
                self.total_height -= e.height;
                if e.d.leaving {
                    self.leaving_count -= 1;
                } else {
                    self.total_live -= 1;
                    self.live_leaf.remove(&e.d.row.id);
                }
            }
            let remaining_entries = &self.leaves[leaf_ix as usize].as_ref().expect("live leaf slot").entries;
            let mut has_leaving = false;
            for e in remaining_entries {
                if e.d.leaving {
                    has_leaving = true;
                } else {
                    self.live_leaf.insert(e.d.row.id, leaf_ix);
                }
            }
            let empty_now = remaining_entries.is_empty();
            if !has_leaving {
                self.leaving_leaves.retain(|&x| x != leaf_ix);
            }
            if empty_now {
                let parent = self.leaf(leaf_ix).parent;
                self.detach_child(parent, ChildRef::Leaf(leaf_ix));
                self.free_leaf(leaf_ix);
            } else {
                let summary = self.leaf_summary(leaf_ix);
                self.propagate_summary_only_ancestors(ChildRef::Leaf(leaf_ix), summary);
                if self.leaf(leaf_ix).entries.len() < LEAF_MIN {
                    self.rebalance_leaf(leaf_ix);
                }
            }
            rem -= take;
        }
    }

    fn split_leaf(&mut self, left_ix: u32) {
        let parent = self.leaf(left_ix).parent;
        let total = self.leaf(left_ix).entries.len();
        let mid = total / 2;
        let moved: Vec<RowEntry> = self.leaf_mut(left_ix).entries.drain(mid..).collect();
        let mut right_leaf = Leaf::new(parent);
        let mut right_has_leaving = false;
        let mut left_has_leaving = false;
        for e in &self.leaf(left_ix).entries {
            if e.d.leaving {
                left_has_leaving = true;
            }
        }
        right_leaf.entries.extend(moved);
        let right_ix = self.alloc_leaf(right_leaf);
        for e in &self.leaves[right_ix as usize].as_ref().expect("live leaf slot").entries {
            if e.d.leaving {
                right_has_leaving = true;
            } else {
                self.live_leaf.insert(e.d.row.id, right_ix);
            }
        }
        if !left_has_leaving {
            self.leaving_leaves.retain(|&x| x != left_ix);
        }
        if right_has_leaving && !self.leaving_leaves.contains(&right_ix) {
            self.leaving_leaves.push(right_ix);
        }

        let left_sum = self.leaf_summary(left_ix);
        let right_sum = self.leaf_summary(right_ix);
        self.propagate_summary_only_ancestors(ChildRef::Leaf(left_ix), left_sum);
        self.insert_sibling_after(ChildRef::Leaf(left_ix), ChildRef::Leaf(right_ix), right_sum);
    }

    fn insert_sibling_after(&mut self, left: ChildRef, right: ChildRef, right_sum: Summary) {
        let parent = self.child_parent(left);
        if parent == NONE_NODE {
            let left_sum = self.ref_summary(left);
            let mut root = Internal::new(NONE_NODE);
            root.children.extend([left, right]);
            root.counts.extend([left_sum.count, right_sum.count]);
            root.live_counts.extend([left_sum.live, right_sum.live]);
            root.heights.extend([left_sum.height, right_sum.height]);
            root.min_depths.extend([left_sum.min_depth, right_sum.min_depth]);
            root.branch_mirrors.extend([left_sum.has_branch_mirror, right_sum.has_branch_mirror]);
            let root_ix = self.alloc_internal(root);
            self.set_child_parent(left, root_ix);
            self.set_child_parent(right, root_ix);
            self.root = Some(ChildRef::Internal(root_ix));
            return;
        }
        self.set_child_parent(right, parent);
        let p = self.internal_mut(parent);
        let slot = p.index_of_child(left).expect("left child present in parent") + 1;
        p.children.insert(slot, right);
        p.counts.insert(slot, right_sum.count);
        p.live_counts.insert(slot, right_sum.live);
        p.heights.insert(slot, right_sum.height);
        p.min_depths.insert(slot, right_sum.min_depth);
        p.branch_mirrors.insert(slot, right_sum.has_branch_mirror);
        let sum = self.internal_summary(parent);
        self.propagate_summary_only_ancestors(ChildRef::Internal(parent), sum);
        if self.internal(parent).children.len() > NODE_CAP {
            self.split_internal(parent);
        }
    }

    fn split_internal(&mut self, left_ix: u32) {
        let parent = self.internal(left_ix).parent;
        let mid = self.internal(left_ix).children.len() / 2;
        let moved_children: Vec<ChildRef> = self.internal_mut(left_ix).children.drain(mid..).collect();
        let moved_counts: Vec<u32> = self.internal_mut(left_ix).counts.drain(mid..).collect();
        let moved_live: Vec<u32> = self.internal_mut(left_ix).live_counts.drain(mid..).collect();
        let moved_heights: Vec<f64> = self.internal_mut(left_ix).heights.drain(mid..).collect();
        let moved_min_depths: Vec<u16> = self.internal_mut(left_ix).min_depths.drain(mid..).collect();
        let moved_branch_mirrors: Vec<bool> = self.internal_mut(left_ix).branch_mirrors.drain(mid..).collect();

        let mut right = Internal::new(parent);
        right.children = moved_children;
        right.counts = moved_counts;
        right.live_counts = moved_live;
        right.heights = moved_heights;
        right.min_depths = moved_min_depths;
        right.branch_mirrors = moved_branch_mirrors;
        let right_ix = self.alloc_internal(right);
        let rc = self.internal(right_ix).children.clone();
        for c in rc {
            self.set_child_parent(c, right_ix);
        }
        let left_sum = self.internal_summary(left_ix);
        let right_sum = self.internal_summary(right_ix);
        self.propagate_summary_only_ancestors(ChildRef::Internal(left_ix), left_sum);
        self.insert_sibling_after(ChildRef::Internal(left_ix), ChildRef::Internal(right_ix), right_sum);
    }

    fn detach_child(&mut self, parent: u32, child: ChildRef) {
        if parent == NONE_NODE {
            self.root = None;
            return;
        }
        let p = self.internal_mut(parent);
        let Some(slot) = p.index_of_child(child) else { return };
        p.children.remove(slot);
        p.counts.remove(slot);
        p.live_counts.remove(slot);
        p.heights.remove(slot);
        p.min_depths.remove(slot);
        p.branch_mirrors.remove(slot);
        if p.children.is_empty() {
            let gp = p.parent;
            self.detach_child(gp, ChildRef::Internal(parent));
            self.free_internal(parent);
            return;
        }
        let sum = self.internal_summary(parent);
        self.propagate_summary_only_ancestors(ChildRef::Internal(parent), sum);
        if parent != self.root_internal_idx().unwrap_or(NONE_NODE) && self.internal(parent).children.len() < NODE_MIN {
            self.rebalance_internal(parent);
        } else if self.root == Some(ChildRef::Internal(parent)) && self.internal(parent).children.len() == 1 {
            let only = self.internal(parent).children[0];
            self.set_child_parent(only, NONE_NODE);
            self.root = Some(only);
            self.free_internal(parent);
        }
    }

    fn rebalance_leaf(&mut self, leaf_ix: u32) {
        let parent = self.leaf(leaf_ix).parent;
        if parent == NONE_NODE {
            return;
        }
        let Some(slot) = self.internal(parent).index_of_child(ChildRef::Leaf(leaf_ix)) else { return };
        let sibling_count = self.internal(parent).children.len();
        if slot + 1 < sibling_count {
            if let ChildRef::Leaf(right_ix) = self.internal(parent).children[slot + 1] {
                if self.leaf(right_ix).entries.len() > LEAF_MIN {
                    let e = self.leaf_mut(right_ix).entries.remove(0);
                    self.move_entry_leaf_index(e, right_ix, leaf_ix);
                    self.leaf_mut(leaf_ix).entries.push(e);
                    let ls = self.leaf_summary(leaf_ix);
                    let rs = self.leaf_summary(right_ix);
                    self.propagate_summary_only_ancestors(ChildRef::Leaf(leaf_ix), ls);
                    self.propagate_summary_only_ancestors(ChildRef::Leaf(right_ix), rs);
                    return;
                }
            }
        }
        if slot > 0 {
            if let ChildRef::Leaf(left_ix) = self.internal(parent).children[slot - 1] {
                if self.leaf(left_ix).entries.len() > LEAF_MIN {
                    let e = self.leaf_mut(left_ix).entries.pop().unwrap();
                    self.move_entry_leaf_index(e, left_ix, leaf_ix);
                    self.leaf_mut(leaf_ix).entries.insert(0, e);
                    let ls = self.leaf_summary(left_ix);
                    let cs = self.leaf_summary(leaf_ix);
                    self.propagate_summary_only_ancestors(ChildRef::Leaf(left_ix), ls);
                    self.propagate_summary_only_ancestors(ChildRef::Leaf(leaf_ix), cs);
                    return;
                }
                if self.leaf(left_ix).entries.len() + self.leaf(leaf_ix).entries.len() <= LEAF_CAP {
                    let moved: Vec<RowEntry> = std::mem::take(&mut self.leaf_mut(leaf_ix).entries);
                    for &e in &moved {
                        self.move_entry_leaf_index(e, leaf_ix, left_ix);
                    }
                    self.leaf_mut(left_ix).entries.extend(moved);
                    let ls = self.leaf_summary(left_ix);
                    self.propagate_summary_only_ancestors(ChildRef::Leaf(left_ix), ls);
                    self.detach_child(parent, ChildRef::Leaf(leaf_ix));
                    self.free_leaf(leaf_ix);
                    return;
                }
            }
        }
        if slot + 1 < sibling_count {
            if let ChildRef::Leaf(right_ix) = self.internal(parent).children[slot + 1] {
                if self.leaf(leaf_ix).entries.len() + self.leaf(right_ix).entries.len() <= LEAF_CAP {
                    let moved: Vec<RowEntry> = std::mem::take(&mut self.leaf_mut(right_ix).entries);
                    for &e in &moved {
                        self.move_entry_leaf_index(e, right_ix, leaf_ix);
                    }
                    self.leaf_mut(leaf_ix).entries.extend(moved);
                    let cs = self.leaf_summary(leaf_ix);
                    self.propagate_summary_only_ancestors(ChildRef::Leaf(leaf_ix), cs);
                    self.detach_child(parent, ChildRef::Leaf(right_ix));
                    self.free_leaf(right_ix);
                }
            }
        }
    }

    fn rebalance_internal(&mut self, node_ix: u32) {
        let parent = self.internal(node_ix).parent;
        if parent == NONE_NODE {
            if self.internal(node_ix).children.len() == 1 {
                let only = self.internal(node_ix).children[0];
                self.set_child_parent(only, NONE_NODE);
                self.root = Some(only);
                self.free_internal(node_ix);
            }
            return;
        }
        let Some(slot) = self.internal(parent).index_of_child(ChildRef::Internal(node_ix)) else { return };
        let sibling_count = self.internal(parent).children.len();
        if slot + 1 < sibling_count {
            if let ChildRef::Internal(right_ix) = self.internal(parent).children[slot + 1] {
                if self.internal(right_ix).children.len() > NODE_MIN {
                    let r = self.internal_mut(right_ix);
                    let ch = r.children.remove(0);
                    let c = r.counts.remove(0);
                    let l = r.live_counts.remove(0);
                    let h = r.heights.remove(0);
                    let md = r.min_depths.remove(0);
                    let bm = r.branch_mirrors.remove(0);
                    self.set_child_parent(ch, node_ix);
                    let cur = self.internal_mut(node_ix);
                    cur.children.push(ch);
                    cur.counts.push(c);
                    cur.live_counts.push(l);
                    cur.heights.push(h);
                    cur.min_depths.push(md);
                    cur.branch_mirrors.push(bm);
                    let cs = self.internal_summary(node_ix);
                    let rs = self.internal_summary(right_ix);
                    self.propagate_summary_only_ancestors(ChildRef::Internal(node_ix), cs);
                    self.propagate_summary_only_ancestors(ChildRef::Internal(right_ix), rs);
                    return;
                }
            }
        }
        if slot > 0 {
            if let ChildRef::Internal(left_ix) = self.internal(parent).children[slot - 1] {
                if self.internal(left_ix).children.len() > NODE_MIN {
                    let l = self.internal_mut(left_ix);
                    let ch = l.children.pop().unwrap();
                    let c = l.counts.pop().unwrap();
                    let lv = l.live_counts.pop().unwrap();
                    let h = l.heights.pop().unwrap();
                    let md = l.min_depths.pop().unwrap();
                    let bm = l.branch_mirrors.pop().unwrap();
                    self.set_child_parent(ch, node_ix);
                    let cur = self.internal_mut(node_ix);
                    cur.children.insert(0, ch);
                    cur.counts.insert(0, c);
                    cur.live_counts.insert(0, lv);
                    cur.heights.insert(0, h);
                    cur.min_depths.insert(0, md);
                    cur.branch_mirrors.insert(0, bm);
                    let ls = self.internal_summary(left_ix);
                    let cs = self.internal_summary(node_ix);
                    self.propagate_summary_only_ancestors(ChildRef::Internal(left_ix), ls);
                    self.propagate_summary_only_ancestors(ChildRef::Internal(node_ix), cs);
                    return;
                }
                if self.internal(left_ix).children.len() + self.internal(node_ix).children.len() <= NODE_CAP {
                    let chs = std::mem::take(&mut self.internal_mut(node_ix).children);
                    let cs = std::mem::take(&mut self.internal_mut(node_ix).counts);
                    let lvs = std::mem::take(&mut self.internal_mut(node_ix).live_counts);
                    let hs = std::mem::take(&mut self.internal_mut(node_ix).heights);
                    let mds = std::mem::take(&mut self.internal_mut(node_ix).min_depths);
                    let bms = std::mem::take(&mut self.internal_mut(node_ix).branch_mirrors);
                    for &ch in &chs {
                        self.set_child_parent(ch, left_ix);
                    }
                    let l = self.internal_mut(left_ix);
                    l.children.extend(chs);
                    l.counts.extend(cs);
                    l.live_counts.extend(lvs);
                    l.heights.extend(hs);
                    l.min_depths.extend(mds);
                    l.branch_mirrors.extend(bms);
                    let ls = self.internal_summary(left_ix);
                    self.propagate_summary_only_ancestors(ChildRef::Internal(left_ix), ls);
                    self.detach_child(parent, ChildRef::Internal(node_ix));
                    self.free_internal(node_ix);
                    return;
                }
            }
        }
        if slot + 1 < sibling_count {
            if let ChildRef::Internal(right_ix) = self.internal(parent).children[slot + 1] {
                if self.internal(node_ix).children.len() + self.internal(right_ix).children.len() <= NODE_CAP {
                    let chs = std::mem::take(&mut self.internal_mut(right_ix).children);
                    let cs = std::mem::take(&mut self.internal_mut(right_ix).counts);
                    let lvs = std::mem::take(&mut self.internal_mut(right_ix).live_counts);
                    let hs = std::mem::take(&mut self.internal_mut(right_ix).heights);
                    let mds = std::mem::take(&mut self.internal_mut(right_ix).min_depths);
                    let bms = std::mem::take(&mut self.internal_mut(right_ix).branch_mirrors);
                    for &ch in &chs {
                        self.set_child_parent(ch, node_ix);
                    }
                    let cur = self.internal_mut(node_ix);
                    cur.children.extend(chs);
                    cur.counts.extend(cs);
                    cur.live_counts.extend(lvs);
                    cur.heights.extend(hs);
                    cur.min_depths.extend(mds);
                    cur.branch_mirrors.extend(bms);
                    let sum = self.internal_summary(node_ix);
                    self.propagate_summary_only_ancestors(ChildRef::Internal(node_ix), sum);
                    self.detach_child(parent, ChildRef::Internal(right_ix));
                    self.free_internal(right_ix);
                }
            }
        }
    }

    fn move_entry_leaf_index(&mut self, e: RowEntry, from_leaf: u32, to_leaf: u32) {
        if e.d.leaving {
            if !self.leaving_leaves.contains(&to_leaf) {
                self.leaving_leaves.push(to_leaf);
            }
            if !self.leaf(from_leaf).entries.iter().any(|x| x.d.leaving) {
                self.leaving_leaves.retain(|&x| x != from_leaf);
            }
        } else {
            self.live_leaf.insert(e.d.row.id, to_leaf);
        }
    }

    fn propagate_summary(&mut self, child: ChildRef, sum: Summary) {
        self.propagate_summary_only_ancestors(child, sum);
        if let Some(root) = self.root {
            self.total_height = self.ref_summary(root).height;
        } else {
            self.total_height = 0.0;
        }
    }

    fn propagate_summary_only_ancestors(&mut self, mut child: ChildRef, mut sum: Summary) {
        let mut parent = self.child_parent(child);
        while parent != NONE_NODE {
            let p = self.internal_mut(parent);
            let slot = p.index_of_child(child).expect("child exists in parent");
            p.counts[slot] = sum.count;
            p.live_counts[slot] = sum.live;
            p.heights[slot] = sum.height;
            p.min_depths[slot] = sum.min_depth;
            p.branch_mirrors[slot] = sum.has_branch_mirror;
            sum = Summary {
                count: p.total_count(),
                live: p.total_live(),
                height: p.total_height(),
                min_depth: p.min_depth(),
                has_branch_mirror: p.has_branch_mirror(),
            };
            child = ChildRef::Internal(parent);
            parent = p.parent;
        }
        self.total_count = sum.count as usize;
        self.total_live = sum.live as usize;
        self.total_height = sum.height;
    }

    fn locate_display(&self, ix: usize) -> Option<(u32, usize)> {
        if ix >= self.total_count {
            return None;
        }
        let mut cur = self.root?;
        let mut rem = ix;
        loop {
            match cur {
                ChildRef::Leaf(leaf_ix) => return Some((leaf_ix, rem)),
                ChildRef::Internal(node_ix) => {
                    let node = self.internal(node_ix);
                    let mut next = None;
                    for (i, &c) in node.counts.iter().enumerate() {
                        let cu = c as usize;
                        if rem < cu {
                            next = Some(node.children[i]);
                            break;
                        }
                        rem -= cu;
                    }
                    cur = next?;
                }
            }
        }
    }

    fn locate_live_leaf(&self, live_ix: usize) -> Option<(u32, usize)> {
        if live_ix >= self.total_live {
            return None;
        }
        let mut cur = self.root?;
        let mut rem = live_ix;
        loop {
            match cur {
                ChildRef::Leaf(leaf_ix) => return Some((leaf_ix, rem)),
                ChildRef::Internal(node_ix) => {
                    let node = self.internal(node_ix);
                    let mut next = None;
                    for (i, &c) in node.live_counts.iter().enumerate() {
                        let cu = c as usize;
                        if rem < cu {
                            next = Some(node.children[i]);
                            break;
                        }
                        rem -= cu;
                    }
                    cur = next?;
                }
            }
        }
    }

    fn rightmost_leaf(&self) -> Option<u32> {
        let mut cur = self.root?;
        loop {
            match cur {
                ChildRef::Leaf(leaf_ix) => return Some(leaf_ix),
                ChildRef::Internal(node_ix) => cur = *self.internal(node_ix).children.last()?,
            }
        }
    }

    fn find_next_leaf(&self, leaf_ix: u32) -> Option<usize> {
        let mut cur = ChildRef::Leaf(leaf_ix);
        let mut parent = self.leaf(leaf_ix).parent;
        while parent != NONE_NODE {
            let p = self.internal(parent);
            let slot = p.index_of_child(cur)?;
            if slot + 1 < p.children.len() {
                let mut down = p.children[slot + 1];
                loop {
                    match down {
                        ChildRef::Leaf(next_ix) => return Some(next_ix as usize),
                        ChildRef::Internal(n) => down = self.internal(n).children[0],
                    }
                }
            }
            cur = ChildRef::Internal(parent);
            parent = p.parent;
        }
        None
    }

    fn leaf_display_start(&self, leaf_ix: u32) -> usize {
        let mut offset = 0usize;
        let mut cur = ChildRef::Leaf(leaf_ix);
        let mut parent = self.leaf(leaf_ix).parent;
        while parent != NONE_NODE {
            let p = self.internal(parent);
            if let Some(slot) = p.index_of_child(cur) {
                for i in 0..slot {
                    offset += p.counts[i] as usize;
                }
            }
            cur = ChildRef::Internal(parent);
            parent = p.parent;
        }
        offset
    }

    fn ensure_leaf_order(&mut self) {
        if !self.leaf_order_dirty {
            return;
        }
        self.leaf_order.clear();
        if let Some(root) = self.root {
            self.collect_leaf_order(root);
        }
        self.leaf_order_dirty = false;
    }

    fn collect_leaf_order(&mut self, r: ChildRef) {
        match r {
            ChildRef::Leaf(leaf_ix) => self.leaf_order.push(leaf_ix),
            ChildRef::Internal(node_ix) => {
                let children = self.internal(node_ix).children.clone();
                for c in children {
                    self.collect_leaf_order(c);
                }
            }
        }
    }

    fn leaf_order_pos(&self, leaf_ix: u32) -> Result<usize, ()> {
        self.leaf_order.iter().position(|&x| x == leaf_ix).ok_or(())
    }

    #[inline]
    fn leaf(&self, ix: u32) -> &Leaf {
        self.leaves[ix as usize].as_ref().expect("live leaf slot")
    }

    #[inline]
    fn leaf_mut(&mut self, ix: u32) -> &mut Leaf {
        self.leaves[ix as usize].as_mut().expect("live leaf slot")
    }

    #[inline]
    fn internal(&self, ix: u32) -> &Internal {
        self.internals[ix as usize].as_ref().expect("live internal slot")
    }

    #[inline]
    fn internal_mut(&mut self, ix: u32) -> &mut Internal {
        self.internals[ix as usize].as_mut().expect("live internal slot")
    }

    fn alloc_leaf(&mut self, leaf: Leaf) -> u32 {
        if let Some(ix) = self.free_leaves.pop() {
            self.leaves[ix as usize] = Some(leaf);
            ix
        } else {
            let ix = self.leaves.len() as u32;
            self.leaves.push(Some(leaf));
            ix
        }
    }

    fn free_leaf(&mut self, ix: u32) {
        self.leaves[ix as usize] = None;
        self.leaving_leaves.retain(|&x| x != ix);
        self.free_leaves.push(ix);
    }

    fn alloc_internal(&mut self, node: Internal) -> u32 {
        if let Some(ix) = self.free_internals.pop() {
            self.internals[ix as usize] = Some(node);
            ix
        } else {
            let ix = self.internals.len() as u32;
            self.internals.push(Some(node));
            ix
        }
    }

    fn free_internal(&mut self, ix: u32) {
        self.internals[ix as usize] = None;
        self.free_internals.push(ix);
    }

    #[inline]
    fn root_internal_idx(&self) -> Option<u32> {
        match self.root {
            Some(ChildRef::Internal(ix)) => Some(ix),
            _ => None,
        }
    }

    #[inline]
    fn child_parent(&self, c: ChildRef) -> u32 {
        match c {
            ChildRef::Leaf(ix) => self.leaf(ix).parent,
            ChildRef::Internal(ix) => self.internal(ix).parent,
        }
    }

    #[inline]
    fn set_child_parent(&mut self, c: ChildRef, parent: u32) {
        match c {
            ChildRef::Leaf(ix) => self.leaf_mut(ix).parent = parent,
            ChildRef::Internal(ix) => self.internal_mut(ix).parent = parent,
        }
    }

    #[inline]
    fn leaf_summary(&self, ix: u32) -> Summary {
        let l = self.leaf(ix);
        Summary {
            count: l.entries.len() as u32,
            live: l.live_count(),
            height: l.height_sum(),
            min_depth: l.min_depth(),
            has_branch_mirror: l.has_branch_mirror(),
        }
    }

    #[inline]
    fn internal_summary(&self, ix: u32) -> Summary {
        let n = self.internal(ix);
        Summary {
            count: n.total_count(),
            live: n.total_live(),
            height: n.total_height(),
            min_depth: n.min_depth(),
            has_branch_mirror: n.has_branch_mirror(),
        }
    }

    #[inline]
    fn ref_summary(&self, c: ChildRef) -> Summary {
        match c {
            ChildRef::Leaf(ix) => self.leaf_summary(ix),
            ChildRef::Internal(ix) => self.internal_summary(ix),
        }
    }

    #[inline]
    fn ref_count(&self, c: ChildRef) -> usize {
        match c {
            ChildRef::Leaf(ix) => self.leaf(ix).entries.len(),
            ChildRef::Internal(ix) => self.internal(ix).total_count() as usize,
        }
    }

    #[inline]
    fn ref_has_branch_mirror(&self, c: ChildRef) -> bool {
        match c {
            ChildRef::Leaf(ix) => self.leaf(ix).has_branch_mirror(),
            ChildRef::Internal(ix) => self.internal(ix).has_branch_mirror(),
        }
    }

    #[cfg(test)]
    pub(crate) fn verify_invariants(&mut self) {
        let flat: Vec<DisplayRow> = self.collect_entries_in(0..self.total_count).into_iter().map(|e| e.d).collect();
        assert_eq!(flat.len(), self.total_count);
        let live_flat: Vec<Row> = flat.iter().filter(|d| !d.leaving).map(|d| d.row).collect();
        assert_eq!(live_flat.len(), self.total_live);
        assert_eq!(self.leaving_count, flat.iter().filter(|d| d.leaving).count());
        let expected_h: f64 = (0..self.total_count).map(|i| self.height_at(i)).sum();
        assert!((expected_h - self.total_height).abs() < 1e-6);

        for (ix, d) in flat.iter().enumerate() {
            if !d.leaving {
                assert_eq!(self.display_index(d.row.id), Some(ix), "display_index mismatch at {ix}");
            }
        }
        for (live_ix, r) in live_flat.iter().enumerate() {
            assert_eq!(self.live_index(r.id), Some(live_ix), "live_index mismatch at {live_ix}");
            assert_eq!(self.live_at(live_ix), Some(*r));
        }

        if let Some(root) = self.root {
            self.verify_node(root, NONE_NODE);
        }
    }

    #[cfg(test)]
    fn verify_node(&self, r: ChildRef, expected_parent: u32) -> Summary {
        match r {
            ChildRef::Leaf(ix) => {
                let l = self.leaf(ix);
                assert_eq!(l.parent, expected_parent);
                for e in &l.entries {
                    if !e.d.leaving {
                        assert_eq!(self.live_leaf.get(&e.d.row.id), Some(&ix));
                    } else {
                        assert!(self.leaving_leaves.contains(&ix));
                    }
                }
                self.leaf_summary(ix)
            }
            ChildRef::Internal(ix) => {
                let n = self.internal(ix);
                assert_eq!(n.parent, expected_parent);
                let mut sum = Summary { count: 0, live: 0, height: 0.0, min_depth: u16::MAX, has_branch_mirror: false };
                for (i, &c) in n.children.iter().enumerate() {
                    let cs = self.verify_node(c, ix);
                    assert_eq!(n.counts[i], cs.count);
                    assert_eq!(n.live_counts[i], cs.live);
                    assert!((n.heights[i] - cs.height).abs() < 1e-6);
                    assert_eq!(n.min_depths[i], cs.min_depth);
                    assert_eq!(n.branch_mirrors[i], cs.has_branch_mirror);
                    sum.count += cs.count;
                    sum.live += cs.live;
                    sum.height += cs.height;
                    sum.min_depth = sum.min_depth.min(cs.min_depth);
                    sum.has_branch_mirror |= cs.has_branch_mirror;
                }
                sum
            }
        }
    }
}

#[derive(Clone, Debug)]
enum ActiveView {
    Slice {
        seg_root: NodeId,
        start_ix: usize,
        end_ix: usize,
        base_depth: u16,
        base_height: f64,
        end_height: f64,
        base_live: usize,
        end_live: usize,
    },
    Projected(SegmentTree),
}

/// Unified global preorder B+tree plus the currently active zoom/search view.
#[derive(Clone, Debug)]
pub struct RowTree {
    segments: NodeMap<SegmentTree>,
    seg_base_depth: NodeMap<u16>,
    node_seg: NodeMap<NodeId>,
    global_revision: u64,
    global_ready: bool,
    active: ActiveView,
}

impl Default for RowTree {
    fn default() -> Self {
        Self::new()
    }
}

impl RowTree {
    pub fn new() -> Self {
        Self {
            segments: NodeMap::default(),
            seg_base_depth: NodeMap::default(),
            node_seg: NodeMap::default(),
            global_revision: 0,
            global_ready: false,
            active: ActiveView::Projected(SegmentTree::new()),
        }
    }

    pub fn from_entries(entries: Vec<RowEntry>) -> Self {
        Self {
            segments: NodeMap::default(),
            seg_base_depth: NodeMap::default(),
            node_seg: NodeMap::default(),
            global_revision: 0,
            global_ready: false,
            active: ActiveView::Projected(SegmentTree::from_entries(entries)),
        }
    }

    /// Build or refresh global preorder segments for `tree`, preserving all cached `NodeLayout`s.
    pub fn rebuild_global(&mut self, tree: &Tree) {
        let mut preserved: NodeMap<NodeLayout> = NodeMap::default();
        self.for_each_all_entries_mut(|e| {
            if !e.d.leaving {
                if let Some(l) = e.layout {
                    preserved.entry(e.d.row.id).or_insert(l);
                }
            }
        });
        if let ActiveView::Projected(ref mut p) = self.active {
            p.for_each_entry_mut(|e| {
                if !e.d.leaving {
                    if let Some(l) = e.layout {
                        preserved.entry(e.d.row.id).or_insert(l);
                    }
                }
            });
        }
        self.segments.clear();
        self.seg_base_depth.clear();
        self.node_seg.clear();
        self.node_seg.reserve(tree.len());

        struct Frame<'a> {
            children: &'a [NodeId],
            idx: usize,
            depth: u16,
        }

        let mut pending = vec![(ROOT, 0u16)];
        while let Some((seg_root, base_d)) = pending.pop() {
            let root_children = tree.children(seg_root);
            let mut seg_entries = Vec::new();
            let mut stack = vec![Frame { children: root_children, idx: 0, depth: base_d }];
            while let Some(top) = stack.last_mut() {
                if top.idx >= top.children.len() {
                    stack.pop();
                    continue;
                }
                let id = top.children[top.idx];
                top.idx += 1;
                let depth = top.depth;
                let node = tree.node(id);
                let src_id = tree.source(id);
                let src = tree.node(src_id);
                let children = tree.children(id);
                let is_branch_mirror =
                    node.mirror != ROOT && !node.collapsed && (!children.is_empty() || !tree.children(src_id).is_empty());
                let has_image = node.kind == BlockKind::Image && !src.image.is_empty();
                let layout = preserved.get(&id).copied();
                seg_entries.push(RowEntry::with_meta(
                    DisplayRow { row: Row { id, depth }, leaving: false },
                    node.kind,
                    has_image,
                    is_branch_mirror,
                    layout,
                    0.0,
                ));
                self.node_seg.insert(id, seg_root);
                if !children.is_empty() {
                    if node.collapsed {
                        pending.push((id, depth + 1));
                    } else {
                        stack.push(Frame { children, idx: 0, depth: depth + 1 });
                    }
                }
            }
            self.segments.insert(seg_root, SegmentTree::from_entries(seg_entries));
            self.seg_base_depth.insert(seg_root, base_d);
        }

        self.global_revision = tree.outline_revision();
        self.global_ready = true;
    }

    pub fn ensure_global(&mut self, tree: &Tree) {
        if !self.global_ready || self.global_revision != tree.outline_revision() {
            self.rebuild_global(tree);
        }
    }

    /// Clear any active leaving animation rows cleanly across whichever view owns them.
    pub fn clear_all_leaving(&mut self) {
        match &mut self.active {
            ActiveView::Slice { seg_root, start_ix, end_ix, .. } => {
                if let Some(seg) = self.segments.get_mut(seg_root) {
                    if seg.leaving_count() > 0 {
                        let (cleared, _) = seg.clear_leaving_done(|_| true);
                        *end_ix = end_ix.saturating_sub(cleared.len()).max(*start_ix);
                    }
                }
            }
            ActiveView::Projected(seg) => {
                if seg.leaving_count() > 0 {
                    seg.clear_leaving_done(|_| true);
                }
            }
        }
        self.refresh_slice_edges();
    }

    /// Activate `zoom` as a zero-copy O(log N) slice over the global preorder B+tree.
    /// Returns `false` if `zoom` must fall back to `flatten_mapped` (virtual/mirror zoom or contains branch mirrors).
    pub fn activate_zoom(&mut self, tree: &Tree, zoom: NodeId) -> bool {
        self.clear_all_leaving();
        self.ensure_global(tree);
        if zoom.is_virtual() || (zoom != ROOT && tree.get(zoom).is_none_or(|n| n.mirror != ROOT)) {
            return false;
        }
        let (seg_root, start_ix, end_ix, base_depth) = if let Some(seg) = self.segments.get(&zoom) {
            (zoom, 0, seg.len(), self.seg_base_depth.get(&zoom).copied().unwrap_or(0))
        } else if zoom == ROOT {
            (ROOT, 0, 0, 0)
        } else if let Some(&seg_root) = self.node_seg.get(&zoom) {
            if tree.get(zoom).is_some_and(|n| n.collapsed) {
                (seg_root, 0, 0, 0)
            } else {
                let Some(seg) = self.segments.get(&seg_root) else { return false };
                let Some(pos) = seg.display_index(zoom) else { return false };
                let Some(z_row) = seg.display_at(pos) else { return false };
                let z_depth = z_row.row.depth;
                let end_ix = seg.subtree_end_fast(pos, z_depth);
                (seg_root, pos + 1, end_ix, z_depth + 1)
            }
        } else {
            return false;
        };

        if start_ix < end_ix {
            if let Some(seg) = self.segments.get(&seg_root) {
                if seg.range_has_branch_mirror(start_ix..end_ix) {
                    return false;
                }
            }
        }

        self.active =
            ActiveView::Slice { seg_root, start_ix, end_ix, base_depth, base_height: 0.0, end_height: 0.0, base_live: 0, end_live: 0 };
        self.refresh_slice_edges();
        true
    }

    pub fn is_slice_active(&self) -> bool {
        matches!(self.active, ActiveView::Slice { .. })
    }

    pub fn set_projected(&mut self, seg: SegmentTree) {
        self.active = ActiveView::Projected(seg);
    }

    pub fn set_projected_entries(&mut self, entries: Vec<RowEntry>) {
        self.active = ActiveView::Projected(SegmentTree::from_entries(entries));
    }

    pub fn sync_global_revision(&mut self, rev: u64) {
        if self.global_ready {
            self.global_revision = rev;
        }
    }

    pub fn invalidate_global(&mut self) {
        self.global_ready = false;
    }

    #[inline]
    fn refresh_slice_edges(&mut self) {
        if let ActiveView::Slice { seg_root, start_ix, end_ix, base_height, end_height, base_live, end_live, .. } = &mut self.active {
            if let Some(seg) = self.segments.get(seg_root) {
                *start_ix = (*start_ix).min(seg.len());
                *end_ix = (*end_ix).clamp(*start_ix, seg.len());
                *base_height = seg.prefix_height(*start_ix);
                *end_height = seg.prefix_height(*end_ix);
                *base_live = seg.prefix_live(*start_ix);
                *end_live = seg.prefix_live(*end_ix);
            }
        }
    }

    #[inline]
    fn active_seg(&self) -> Option<(&SegmentTree, usize, usize, u16)> {
        match &self.active {
            ActiveView::Slice { seg_root, start_ix, end_ix, base_depth, .. } => {
                self.segments.get(seg_root).map(|s| (s, *start_ix, *end_ix, *base_depth))
            }
            ActiveView::Projected(seg) => Some((seg, 0, seg.len(), 0)),
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        match &self.active {
            ActiveView::Slice { start_ix, end_ix, .. } => end_ix.saturating_sub(*start_ix),
            ActiveView::Projected(seg) => seg.len(),
        }
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[inline]
    pub fn live_len(&self) -> usize {
        match &self.active {
            ActiveView::Slice { base_live, end_live, .. } => end_live.saturating_sub(*base_live),
            ActiveView::Projected(seg) => seg.live_len(),
        }
    }

    #[inline]
    pub fn is_live_empty(&self) -> bool {
        self.live_len() == 0
    }

    #[inline]
    pub fn leaving_count(&self) -> usize {
        match &self.active {
            ActiveView::Slice { seg_root, .. } => self.segments.get(seg_root).map_or(0, |s| s.leaving_count()),
            ActiveView::Projected(seg) => seg.leaving_count(),
        }
    }

    #[inline]
    pub fn total_height(&self) -> f64 {
        match &self.active {
            ActiveView::Slice { base_height, end_height, .. } => (*end_height - *base_height).max(0.0),
            ActiveView::Projected(seg) => seg.total_height(),
        }
    }

    #[inline]
    pub fn contains_live(&self, id: NodeId) -> bool {
        self.display_index(id).is_some()
    }

    pub fn display_entry_at(&self, ix: usize) -> Option<RowEntry> {
        let (seg, start_ix, end_ix, base_depth) = self.active_seg()?;
        let g = start_ix + ix;
        if g >= end_ix {
            return None;
        }
        let mut e = seg.display_entry_at(g)?;
        e.d.row.depth = e.d.row.depth.saturating_sub(base_depth);
        Some(e)
    }

    pub fn display_at(&self, ix: usize) -> Option<DisplayRow> {
        self.display_entry_at(ix).map(|e| e.d)
    }

    pub fn height_at(&self, ix: usize) -> f64 {
        let Some((seg, start_ix, end_ix, _)) = self.active_seg() else { return 0.0 };
        let g = start_ix + ix;
        if g >= end_ix {
            return 0.0;
        }
        seg.height_at(g)
    }

    pub fn live_at(&self, live_ix: usize) -> Option<Row> {
        match &self.active {
            ActiveView::Slice { seg_root, base_depth, base_live, end_live, .. } => {
                if *base_live + live_ix >= *end_live {
                    return None;
                }
                let mut r = self.segments.get(seg_root)?.live_at(*base_live + live_ix)?;
                r.depth = r.depth.saturating_sub(*base_depth);
                Some(r)
            }
            ActiveView::Projected(seg) => seg.live_at(live_ix),
        }
    }

    pub fn first_live(&self) -> Option<Row> {
        self.live_at(0)
    }

    pub fn last_live(&self) -> Option<Row> {
        self.live_len().checked_sub(1).and_then(|ix| self.live_at(ix))
    }

    pub fn display_index(&self, id: NodeId) -> Option<usize> {
        match &self.active {
            ActiveView::Slice { seg_root, start_ix, end_ix, .. } => {
                let seg = self.segments.get(seg_root)?;
                let g = seg.display_index(id)?;
                (g >= *start_ix && g < *end_ix).then(|| g - *start_ix)
            }
            ActiveView::Projected(seg) => seg.display_index(id),
        }
    }

    pub fn live_index(&self, id: NodeId) -> Option<usize> {
        match &self.active {
            ActiveView::Slice { seg_root, base_live, end_live, .. } => {
                let seg = self.segments.get(seg_root)?;
                let l = seg.live_index(id)?;
                (l >= *base_live && l < *end_live).then(|| l - *base_live)
            }
            ActiveView::Projected(seg) => seg.live_index(id),
        }
    }

    pub fn prefix_height(&self, ix: usize) -> f64 {
        match &self.active {
            ActiveView::Slice { seg_root, start_ix, end_ix, base_height, end_height, .. } => {
                let len = end_ix.saturating_sub(*start_ix);
                if ix == 0 || len == 0 {
                    return 0.0;
                }
                if ix >= len {
                    return (*end_height - *base_height).max(0.0);
                }
                let Some(seg) = self.segments.get(seg_root) else { return 0.0 };
                (seg.prefix_height(*start_ix + ix) - *base_height).max(0.0)
            }
            ActiveView::Projected(seg) => seg.prefix_height(ix),
        }
    }

    pub fn find_height(&self, y: f64) -> (usize, f64) {
        match &self.active {
            ActiveView::Slice { seg_root, start_ix, end_ix, base_height, end_height, .. } => {
                let len = end_ix.saturating_sub(*start_ix);
                if len == 0 || y <= 0.0 {
                    return (0, 0.0);
                }
                let Some(seg) = self.segments.get(seg_root) else { return (0, 0.0) };
                let total = (*end_height - *base_height).max(0.0);
                if y >= total {
                    let last = len - 1;
                    return (last, seg.height_at(*start_ix + last));
                }
                let (g, into) = seg.find_height(*base_height + y);
                if g < *start_ix {
                    (0, 0.0)
                } else if g >= *end_ix {
                    let last = len - 1;
                    (last, seg.height_at(*start_ix + last))
                } else {
                    (g - *start_ix, into)
                }
            }
            ActiveView::Projected(seg) => seg.find_height(y),
        }
    }

    pub fn set_height(&mut self, ix: usize, height: f64) -> bool {
        let changed = match &mut self.active {
            ActiveView::Slice { seg_root, start_ix, end_ix, .. } => {
                let g = *start_ix + ix;
                if g >= *end_ix {
                    return false;
                }
                self.segments.get_mut(seg_root).is_some_and(|s| s.set_height(g, height))
            }
            ActiveView::Projected(seg) => seg.set_height(ix, height),
        };
        if changed {
            self.refresh_slice_edges();
        }
        changed
    }

    /// Sequentially update active view heights, passing `(local_ix, rel_depth, &mut RowEntry)`.
    pub fn recompute_active_heights(&mut self, height_for: impl FnMut(usize, u16, &mut RowEntry) -> f64) {
        match &mut self.active {
            ActiveView::Slice { seg_root, start_ix, end_ix, base_depth, .. } => {
                if let Some(seg) = self.segments.get_mut(seg_root) {
                    seg.reset_heights_range(*start_ix..*end_ix, *base_depth, height_for);
                }
                self.refresh_slice_edges();
            }
            ActiveView::Projected(seg) => {
                let len = seg.len();
                seg.reset_heights_range(0..len, 0, height_for);
            }
        }
    }

    pub fn update_entry_at(&mut self, ix: usize, mut entry: RowEntry) {
        match &mut self.active {
            ActiveView::Slice { seg_root, start_ix, end_ix, base_depth, .. } => {
                let g = *start_ix + ix;
                if g >= *end_ix {
                    return;
                }
                entry.d.row.depth += *base_depth;
                if let Some(seg) = self.segments.get_mut(seg_root) {
                    seg.update_entry_at(g, entry);
                }
                self.refresh_slice_edges();
            }
            ActiveView::Projected(seg) => seg.update_entry_at(ix, entry),
        }
    }

    pub fn live_range(&self, lo: usize, hi: usize) -> Vec<Row> {
        match &self.active {
            ActiveView::Slice { seg_root, base_depth, base_live, end_live, .. } => {
                let active_live = end_live.saturating_sub(*base_live);
                if lo > hi || lo >= active_live {
                    return Vec::new();
                }
                let hi = hi.min(active_live - 1);
                let Some(seg) = self.segments.get(seg_root) else { return Vec::new() };
                let mut rows = seg.live_range(*base_live + lo, *base_live + hi);
                for r in &mut rows {
                    r.depth = r.depth.saturating_sub(*base_depth);
                }
                rows
            }
            ActiveView::Projected(seg) => seg.live_range(lo, hi),
        }
    }

    pub fn for_each_display(&mut self, mut f: impl FnMut(usize, RowEntry)) {
        match &mut self.active {
            ActiveView::Slice { seg_root, start_ix, end_ix, base_depth, .. } => {
                let s = *start_ix;
                let e = *end_ix;
                let bd = *base_depth;
                if let Some(seg) = self.segments.get_mut(seg_root) {
                    seg.for_each_display_in(s..e, |g, mut entry| {
                        entry.d.row.depth = entry.d.row.depth.saturating_sub(bd);
                        f(g - s, entry);
                    });
                }
            }
            ActiveView::Projected(seg) => {
                let len = seg.len();
                seg.for_each_display_in(0..len, f);
            }
        }
    }

    pub fn collect_live_rows(&mut self) -> Vec<Row> {
        let mut out = Vec::with_capacity(self.live_len());
        self.for_each_display(|_, e| {
            if !e.d.leaving {
                out.push(e.d.row);
            }
        });
        out
    }

    pub fn collect_display_rows(&mut self) -> Vec<DisplayRow> {
        let mut out = Vec::with_capacity(self.len());
        self.for_each_display(|_, e| out.push(e.d));
        out
    }

    pub fn for_each_display_in(&mut self, range: Range<usize>, mut f: impl FnMut(usize, RowEntry)) {
        match &mut self.active {
            ActiveView::Slice { seg_root, start_ix, end_ix, base_depth, .. } => {
                let len = end_ix.saturating_sub(*start_ix);
                let rs = (*start_ix + range.start.min(len)).min(*end_ix);
                let re = (*start_ix + range.end.min(len)).min(*end_ix);
                let s = *start_ix;
                let bd = *base_depth;
                if let Some(seg) = self.segments.get_mut(seg_root) {
                    seg.for_each_display_in(rs..re, |g, mut entry| {
                        entry.d.row.depth = entry.d.row.depth.saturating_sub(bd);
                        f(g - s, entry);
                    });
                }
            }
            ActiveView::Projected(seg) => seg.for_each_display_in(range, f),
        }
    }

    pub fn any_leaving_done(&self, is_done: impl FnMut(NodeId) -> bool) -> bool {
        match &self.active {
            ActiveView::Slice { seg_root, .. } => self.segments.get(seg_root).is_some_and(|s| s.any_leaving_done(is_done)),
            ActiveView::Projected(seg) => seg.any_leaving_done(is_done),
        }
    }

    pub fn clear_leaving_done(&mut self, is_done: impl FnMut(NodeId) -> bool) -> (Vec<NodeId>, Vec<(usize, usize)>) {
        let (cleared, mut splices) = match &mut self.active {
            ActiveView::Slice { seg_root, start_ix, end_ix, .. } => {
                let Some(seg) = self.segments.get_mut(seg_root) else { return (Vec::new(), Vec::new()) };
                let (cleared, splices) = seg.clear_leaving_done(is_done);
                *end_ix = end_ix.saturating_sub(cleared.len()).max(*start_ix);
                let base = *start_ix;
                let local_splices: Vec<(usize, usize)> =
                    splices.into_iter().filter_map(|(pos, cnt)| pos.checked_sub(base).map(|lp| (lp, cnt))).collect();
                (cleared, local_splices)
            }
            ActiveView::Projected(seg) => seg.clear_leaving_done(is_done),
        };
        if !cleared.is_empty() {
            self.refresh_slice_edges();
        }
        let _ = &mut splices;
        (cleared, splices)
    }

    pub fn subtree_end(&mut self, root_ix: usize) -> usize {
        match &self.active {
            ActiveView::Slice { seg_root, start_ix, end_ix, .. } => {
                let g = *start_ix + root_ix;
                if g >= *end_ix {
                    return end_ix.saturating_sub(*start_ix);
                }
                let Some(seg) = self.segments.get(seg_root) else { return 0 };
                let Some(root_entry) = seg.display_entry_at(g) else { return end_ix.saturating_sub(*start_ix) };
                seg.subtree_end_fast(g, root_entry.d.row.depth).min(*end_ix) - *start_ix
            }
            ActiveView::Projected(seg) => {
                let Some(root_entry) = seg.display_entry_at(root_ix) else { return seg.len() };
                seg.subtree_end_fast(root_ix, root_entry.d.row.depth)
            }
        }
    }

    pub fn splice(&mut self, range: Range<usize>, mut new_entries: Vec<RowEntry>) {
        match &mut self.active {
            ActiveView::Slice { seg_root, start_ix, end_ix, base_depth, .. } => {
                let seg_root_id = *seg_root;
                let s_ix = *start_ix;
                let bd = *base_depth;
                let active_len = end_ix.saturating_sub(s_ix);
                let local_start = range.start.min(active_len);
                let local_end = range.end.clamp(local_start, active_len);
                let abs_start = s_ix + local_start;
                let abs_end = s_ix + local_end;

                if let Some(seg) = self.segments.get_mut(&seg_root_id) {
                    seg.for_each_display_in(abs_start..abs_end, |_, e| {
                        if !e.d.leaving {
                            self.node_seg.remove(&e.d.row.id);
                        }
                    });
                }
                for e in &mut new_entries {
                    e.d.row.depth += bd;
                    if !e.d.leaving {
                        self.node_seg.insert(e.d.row.id, seg_root_id);
                    }
                }
                let new_len = new_entries.len();
                let old_len = abs_end - abs_start;
                if let Some(seg) = self.segments.get_mut(&seg_root_id) {
                    seg.splice(abs_start..abs_end, new_entries);
                }
                *end_ix = (*end_ix + new_len).saturating_sub(old_len);
                self.refresh_slice_edges();
            }
            ActiveView::Projected(seg) => {
                seg.splice(range, new_entries);
            }
        }
    }

    /// Move `local_range` (collapsed children of `parent_id`) out of the active slice into
    /// `self.segments[parent_id]` without rebuilding global preorder segments.
    pub fn fold_at(&mut self, parent_id: NodeId, local_range: Range<usize>, leaving_copies: Option<Vec<RowEntry>>) -> bool {
        let ActiveView::Slice { seg_root, start_ix, end_ix, base_depth, .. } = &mut self.active else {
            return false;
        };
        let seg_root_id = *seg_root;
        let s_ix = *start_ix;
        let bd = *base_depth;
        let active_len = end_ix.saturating_sub(s_ix);
        if local_range.start > local_range.end || local_range.end > active_len {
            return false;
        }
        let abs_start = s_ix + local_range.start;
        let abs_end = s_ix + local_range.end;

        let Some(seg) = self.segments.get_mut(&seg_root_id) else { return false };
        let parent_abs_depth = abs_start.checked_sub(1).and_then(|p| seg.display_at(p)).map_or(bd, |d| d.row.depth);
        let moved = seg.extract_range(abs_start..abs_end);
        let clean_moved: Vec<RowEntry> = moved
            .into_iter()
            .filter(|e| !e.d.leaving)
            .inspect(|e| {
                self.node_seg.insert(e.d.row.id, parent_id);
            })
            .collect();
        self.segments.insert(parent_id, SegmentTree::from_entries(clean_moved));
        self.seg_base_depth.insert(parent_id, parent_abs_depth + 1);

        let removed = abs_end - abs_start;
        let mut added = 0usize;
        if let Some(mut copies) = leaving_copies {
            for e in &mut copies {
                e.d.row.depth += bd;
            }
            added = copies.len();
            if let Some(seg) = self.segments.get_mut(&seg_root_id) {
                seg.splice(abs_start..abs_start, copies);
            }
        }
        *end_ix = (*end_ix + added).saturating_sub(removed);
        self.refresh_slice_edges();
        true
    }

    /// Re-attach collapsed segment `parent_id` back into the active slice at `local_insert_ix`.
    pub fn unfold_at(
        &mut self,
        parent_id: NodeId,
        local_insert_ix: usize,
        mut height_for: impl FnMut(u16, &mut RowEntry) -> f64,
    ) -> Option<usize> {
        let ActiveView::Slice { seg_root, start_ix, end_ix, base_depth, .. } = &mut self.active else {
            return None;
        };
        let bd = *base_depth;
        let mut child_seg = self.segments.remove(&parent_id)?;
        let old_base = self.seg_base_depth.remove(&parent_id).unwrap_or(0);
        let seg_root_id = *seg_root;
        let abs_insert = *start_ix + local_insert_ix.min(end_ix.saturating_sub(*start_ix));
        let seg = self.segments.get(&seg_root_id)?;
        let parent_abs_depth = abs_insert.checked_sub(1).and_then(|p| seg.display_at(p)).map_or(0, |d| d.row.depth);
        let target_base = parent_abs_depth + 1;
        let depth_delta = i32::from(target_base) - i32::from(old_base);

        let total = child_seg.len();
        let mut entries = child_seg.collect_entries_in(0..total);
        for e in &mut entries {
            e.d.row.depth = (i32::from(e.d.row.depth) + depth_delta).max(0) as u16;
            self.node_seg.insert(e.d.row.id, seg_root_id);
            let rel_depth = e.d.row.depth.saturating_sub(bd);
            e.height = height_for(rel_depth, e);
        }
        let added = entries.len();
        if let Some(seg) = self.segments.get_mut(&seg_root_id) {
            seg.splice(abs_insert..abs_insert, entries);
        }
        *end_ix += added;
        self.refresh_slice_edges();
        Some(added)
    }

    pub fn diff_edges_with_segment(&mut self, other: &mut SegmentTree) -> (usize, usize) {
        match &mut self.active {
            ActiveView::Projected(seg) => seg.diff_edges(other),
            ActiveView::Slice { .. } => {
                let a_len = self.len();
                let b_len = other.len();
                let max_common = a_len.min(b_len);
                let mut prefix = 0;
                while prefix < max_common && self.display_at(prefix) == other.display_at(prefix) {
                    prefix += 1;
                }
                let max_suffix = max_common - prefix;
                let mut suffix = 0;
                while suffix < max_suffix && self.display_at(a_len - 1 - suffix) == other.display_at(b_len - 1 - suffix) {
                    suffix += 1;
                }
                (prefix, a_len - suffix)
            }
        }
    }

    pub fn find_anchor_fallback_in_segment(&mut self, new_seg: &SegmentTree, old_top: usize) -> Option<usize> {
        let len = self.len();
        let row = self.display_at(old_top)?;
        for ix in (0..old_top).rev() {
            if let Some(d) = self.display_at(ix) {
                if d.row.depth < row.row.depth {
                    if let Some(pos) = new_seg.display_index(d.row.id) {
                        return Some(pos);
                    }
                }
            }
        }
        for ix in old_top..len {
            if let Some(d) = self.display_at(ix) {
                if let Some(pos) = new_seg.display_index(d.row.id) {
                    return Some(pos);
                }
            }
        }
        for ix in (0..old_top).rev() {
            if let Some(d) = self.display_at(ix) {
                if let Some(pos) = new_seg.display_index(d.row.id) {
                    return Some(pos);
                }
            }
        }
        None
    }

    pub fn find_anchor_fallback_from_segment(old_seg: &mut SegmentTree, new_rt: &RowTree, old_top: usize) -> Option<usize> {
        let row = old_seg.display_at(old_top)?;
        old_seg.ensure_leaf_order();
        let (leaf_ix, in_leaf) = old_seg.locate_display(old_top)?;
        let start_order = old_seg.leaf_order_pos(leaf_ix).ok()?;

        for lo in (0..=start_order).rev() {
            let entries = &old_seg.leaf(old_seg.leaf_order[lo]).entries;
            let end = if lo == start_order { in_leaf } else { entries.len() };
            for e in entries[..end].iter().rev() {
                if e.d.row.depth < row.row.depth {
                    if let Some(pos) = new_rt.display_index(e.d.row.id) {
                        return Some(pos);
                    }
                }
            }
        }
        for lo in start_order..old_seg.leaf_order.len() {
            let entries = &old_seg.leaf(old_seg.leaf_order[lo]).entries;
            let begin = if lo == start_order { in_leaf } else { 0 };
            for e in &entries[begin..] {
                if let Some(pos) = new_rt.display_index(e.d.row.id) {
                    return Some(pos);
                }
            }
        }
        for lo in (0..=start_order).rev() {
            let entries = &old_seg.leaf(old_seg.leaf_order[lo]).entries;
            let end = if lo == start_order { in_leaf } else { entries.len() };
            for e in entries[..end].iter().rev() {
                if let Some(pos) = new_rt.display_index(e.d.row.id) {
                    return Some(pos);
                }
            }
        }
        None
    }

    /// Look up cached `NodeLayout` for `id` in global segments or the active view.
    pub fn get_node_layout(&self, id: NodeId) -> Option<NodeLayout> {
        if let Some(&seg_root) = self.node_seg.get(&id) {
            if let Some(entry) = self.segments.get(&seg_root).and_then(|s| s.entry_by_id(id)) {
                return entry.layout;
            }
        }
        if let ActiveView::Projected(ref seg) = self.active {
            if let Some(entry) = seg.entry_by_id(id) {
                return entry.layout;
            }
        }
        None
    }

    /// Mutate inline metadata on `id` in both its global segment and active `Projected` view (if present).
    pub fn update_node_meta(&mut self, id: NodeId, mut f: impl FnMut(&mut RowEntry)) {
        if let Some(&seg_root) = self.node_seg.get(&id) {
            if let Some(seg) = self.segments.get_mut(&seg_root) {
                if let Some(entry) = seg.entry_mut_by_id(id) {
                    f(entry);
                }
            }
        }
        if let ActiveView::Projected(ref mut seg) = self.active {
            if let Some(entry) = seg.entry_mut_by_id(id) {
                f(entry);
            }
        }
    }

    pub fn clear_layouts(&mut self) {
        self.for_each_all_entries_mut(|e| e.layout = None);
    }

    pub fn for_each_all_entries_mut(&mut self, mut f: impl FnMut(&mut RowEntry)) {
        for seg in self.segments.values_mut() {
            seg.for_each_entry_mut(&mut f);
        }
        if let ActiveView::Projected(ref mut seg) = self.active {
            seg.for_each_entry_mut(&mut f);
        }
    }

    pub fn take_active_projected(&mut self) -> Option<SegmentTree> {
        match &mut self.active {
            ActiveView::Projected(seg) => Some(std::mem::take(seg)),
            ActiveView::Slice { .. } => None,
        }
    }

    pub fn has_segment(&self, id: NodeId) -> bool {
        self.segments.contains_key(&id)
    }

    pub fn can_splice_in_active_slice(&self, id: NodeId) -> bool {
        match &self.active {
            ActiveView::Slice { seg_root, .. } => *seg_root == id || self.display_index(id).is_some(),
            ActiveView::Projected(_) => true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flowie_core::{flatten, ViewOptions};

    fn row(id: NodeId, depth: u16) -> DisplayRow {
        DisplayRow { row: Row { id, depth }, leaving: false }
    }

    fn leaving_row(id: NodeId, depth: u16) -> DisplayRow {
        DisplayRow { row: Row { id, depth }, leaving: true }
    }

    #[test]
    fn bulk_build_splices_heights_and_leaving_invariants() {
        let mut expected: Vec<RowEntry> = (0..500)
            .map(|i| {
                let id = NodeId::random();
                RowEntry::new(row(id, (i % 5) as u16), 26.0 + (i % 7) as f64 * 4.0)
            })
            .collect();
        let mut tree = SegmentTree::from_entries(expected.clone());
        tree.verify_invariants();

        let mut acc = 0.0;
        for (i, e) in expected.iter().enumerate() {
            assert!((tree.prefix_height(i) - acc).abs() < 1e-6);
            let (found_ix, into) = tree.find_height(acc + 0.5);
            assert_eq!(found_ix, i);
            assert!((into - 0.5).abs() < 1e-6);
            acc += e.height;
        }
        assert!((tree.total_height() - acc).abs() < 1e-6);

        assert!(tree.set_height(123, 99.0));
        expected[123].height = 99.0;
        tree.verify_invariants();

        let inserted: Vec<RowEntry> = (0..90)
            .map(|i| {
                let id = NodeId::random();
                if i % 3 == 0 {
                    RowEntry::new(leaving_row(id, 1), 0.0)
                } else {
                    RowEntry::new(row(id, 2), 34.0)
                }
            })
            .collect();
        tree.splice(100..220, inserted.clone());
        expected.splice(100..220, inserted);
        tree.verify_invariants();
        assert_eq!(tree.len(), expected.len());
        assert_eq!(
            tree.live_range(10, 45),
            expected.iter().filter(|e| !e.d.leaving).map(|e| e.d.row).skip(10).take(36).collect::<Vec<_>>()
        );

        let mut keep = true;
        let to_clear: Vec<NodeId> = expected
            .iter()
            .filter(|e| e.d.leaving)
            .filter(|_| {
                keep = !keep;
                !keep
            })
            .map(|e| e.d.row.id)
            .collect();
        let to_clear_set: std::collections::HashSet<NodeId> = to_clear.iter().copied().collect();
        let (cleared, list_splices) = tree.clear_leaving_done(|id| to_clear_set.contains(&id));
        assert_eq!(cleared.len(), to_clear.len());
        assert!(!list_splices.is_empty());
        expected.retain(|e| !(e.d.leaving && to_clear_set.contains(&e.d.row.id)));
        tree.verify_invariants();
        assert_eq!(
            tree.collect_entries_in(0..tree.len()).into_iter().map(|e| e.d).collect::<Vec<_>>(),
            expected.iter().map(|e| e.d).collect::<Vec<_>>()
        );

        tree.splice(20..320, Vec::new());
        expected.splice(20..320, Vec::new());
        tree.verify_invariants();
        assert_eq!(
            tree.collect_entries_in(0..tree.len()).into_iter().map(|e| e.d).collect::<Vec<_>>(),
            expected.iter().map(|e| e.d).collect::<Vec<_>>()
        );
    }

    #[test]
    fn global_row_tree_slices_zooms_folds_and_matches_flatten_and_fenwick() {
        let mut doc = Tree::new();
        let a = doc.create_at(ROOT, 0, "A");
        let a1 = doc.create_at(a, 0, "A1");
        let _a11 = doc.create_at(a1, 0, "A11");
        let _a2 = doc.create_at(a, 1, "A2");
        let b = doc.create_at(ROOT, 1, "B");
        let _b1 = doc.create_at(b, 0, "B1");
        doc.set_collapsed(b, true);
        let leaf = doc.create_at(ROOT, 2, "Leaf");
        let c = doc.create_at(ROOT, 3, "C");
        let leaf_m = doc.create_mirror(leaf, c, 0).unwrap();
        let branch_m = doc.create_mirror(a, c, 1).unwrap();

        let mut rt = RowTree::new();
        rt.rebuild_global(&doc);

        // ROOT contains `branch_m` which expands -> must fall back to flatten_mapped
        assert!(!rt.activate_zoom(&doc, ROOT));
        // `c` also contains `branch_m` -> fall back
        assert!(!rt.activate_zoom(&doc, c));
        // `a`, `a1`, `b` (collapsed root!), `leaf`, `leaf_m`'s non-branch views: `a`, `a1`, `b` activate directly!
        for zoom in [a, a1, b, leaf] {
            assert!(rt.activate_zoom(&doc, zoom), "expected O(log N) slice at {zoom}");
            let got = rt.collect_live_rows();
            let expected = flatten(&doc, zoom, &ViewOptions::default());
            assert_eq!(got, expected, "slice mismatch at {zoom}");
        }
        assert!(!rt.activate_zoom(&doc, leaf_m), "mirror zoom itself must fall back");
        assert!(!rt.activate_zoom(&doc, branch_m), "branch mirror zoom must fall back");

        // Test heights & fold/unfold inside `a`
        assert!(rt.activate_zoom(&doc, a));
        rt.recompute_active_heights(|ix, depth, e| {
            assert_eq!(e.d.row.id, flatten(&doc, a, &ViewOptions::default())[ix].id);
            26.0 + depth as f64 * 10.0
        });
        let a_total = rt.total_height();
        let mut ref_sum = 0.0;
        for i in 0..rt.len() {
            assert!((rt.prefix_height(i) - ref_sum).abs() < 1e-6);
            let h = rt.height_at(i);
            let (found, into) = rt.find_height(ref_sum + 1.0);
            assert_eq!(found, i);
            assert!((into - 1.0).abs() < 1e-6);
            ref_sum += h;
        }
        assert!((a_total - ref_sum).abs() < 1e-6);

        // Fold `a1` inside `a` via `fold_at`, check slice updated & layout/segment preserved, then unfold_at
        let a1_ix = rt.display_index(a1).unwrap();
        let sub_end = rt.subtree_end(a1_ix);
        assert!(rt.fold_at(a1, (a1_ix + 1)..sub_end, None));
        doc.set_collapsed(a1, true);
        rt.sync_global_revision(doc.outline_revision());
        assert_eq!(rt.collect_live_rows(), flatten(&doc, a, &ViewOptions::default()));
        // Now zooming into `a1` reads the folded segment directly!
        assert!(rt.activate_zoom(&doc, a1));
        assert_eq!(rt.collect_live_rows(), flatten(&doc, a1, &ViewOptions::default()));

        // Back to `a` and unfold `a1`
        assert!(rt.activate_zoom(&doc, a));
        let a1_ix2 = rt.display_index(a1).unwrap();
        let added = rt.unfold_at(a1, a1_ix2 + 1, |depth, _| 26.0 + depth as f64 * 10.0).unwrap();
        assert_eq!(added, 1);
        doc.set_collapsed(a1, false);
        rt.sync_global_revision(doc.outline_revision());
        assert_eq!(rt.collect_live_rows(), flatten(&doc, a, &ViewOptions::default()));
    }
}
