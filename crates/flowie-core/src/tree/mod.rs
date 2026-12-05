//! In-memory outline tree with a change journal (for undo and persistence).
//!
//! The tree has two layers:
//! - **Records**: every node row as it is stored (`Tree::record`, `Tree::records`). Edits
//!   change records, and only records are journaled and saved.
//! - **Derived indexes**: children lists, reachability, links and mirrors, computed from the
//!   records alone and never written back. Two trees holding the same records derive the
//!   same indexes.
//!
//! What the outline shows is the reachable part: a node is reachable when its parent chain
//! leads to the root through records that exist and are not in the Trash. Deleting a subtree
//! marks only its root (`Node::deleted_at`); the nodes below keep their records unchanged and
//! are unreachable because their ancestor is. `contains`, `get`, `nodes`, `children` and
//! everything built on them see only reachable nodes; `node` reads any record.

mod id;
mod node;
mod ops;

use std::collections::{BTreeSet, HashMap, HashSet};

pub use id::{virtual_id, BuildNodeHasher, NodeHasher, NodeId, NodeMap, NodeSet, ROOT};
pub use node::{now_millis, set_clock, system_millis, BlockKind, Clock, Node};

/// How long a deleted subtree stays in the Trash before it is deleted for good.
pub const TRASH_DAYS: i64 = 30;

pub(crate) const ROOT_IX: u32 = 0;
pub(crate) const NONE_IX: u32 = u32::MAX;

/// One recorded change: the node before and after (None = absent). Undo keeps
/// only `before` (see [`Tree::revert`]).
#[derive(Debug, Clone)]
pub struct Change {
    pub id: NodeId,
    pub before: Option<Node>,
    pub after: Option<Node>,
}

/// Compact per-slot metadata stored contiguously for cache-friendly traversals.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct SlotMeta {
    pub parent: u32,
    pub kind: BlockKind,
    pub collapsed: bool,
    pub completed: bool,
    pub hidden: bool,
    pub deleted: bool,
    pub has_mirror: bool,
    pub present: bool,
    pub content_rev: u64,
}

#[derive(Debug)]
pub struct Tree {
    /// Dense record storage: slot `0` is `ROOT`.
    slots: Vec<Option<Node>>,
    /// Parallel compact metadata for fast traversal without hashing.
    meta: Vec<SlotMeta>,
    /// Recycled slot indices.
    free_slots: Vec<u32>,
    /// NodeId -> slot index.
    id_to_ix: NodeMap<u32>,
    /// The derived layer.
    index: Index,
    /// Changes since the last `take_journal` (undo grouping).
    journal: Vec<Change>,
    /// Node ids changed since the last `take_dirty` (persistence).
    dirty: NodeSet,
    /// Bumped on every mutation; lets views cache derived data.
    revision: u64,
    /// Bumped only when visible outline structure/collapse/mirror membership changes.
    outline_revision: u64,
    /// Bumped only when node membership or reachability changes.
    id_revision: u64,
    /// Monotonic counter for per-node `content_rev`.
    next_content_rev: u64,
    /// Nodes whose width-independent text/note layout needs background (re)computation.
    layout_dirty: NodeSet,
    /// Virtual row id -> real node id (rows inside mirrors).
    virtuals: NodeMap<NodeId>,
}

impl Default for Tree {
    fn default() -> Self {
        Self::new()
    }
}

/// What is derived from the records: kept in sync by every mutation so lookups never scan
/// the tree, and rebuilt from scratch (`Tree::reindex`) after bulk changes. Never saved.
#[derive(Debug, Default)]
struct Index {
    /// Parent slot -> non-deleted child NodeIds in sibling order (rank, then id).
    live: Vec<Vec<NodeId>>,
    /// Parent slot -> non-deleted child slot indices in the same order.
    live_ix: Vec<Vec<u32>>,
    /// Sparse: parent slot -> deleted child slot indices (only for parents with deleted children).
    deleted_children: HashMap<u32, Vec<u32>>,
    /// Sparse: missing parent NodeId -> waiting orphan slot indices.
    waiting_orphans: NodeMap<Vec<u32>>,
    /// Number of present slots currently hidden (`meta[ix].hidden == true`).
    hidden_count: usize,
    /// Present records with `deleted_at.is_some()`.
    deleted_nodes: NodeSet,
    /// Reverse indexes over all records: target -> nodes linking to it (`flowie:ID`),
    /// source -> mirrors of it. Readers keep the reachable ones.
    links: NodeMap<BTreeSet<NodeId>>,
    mirrors: NodeMap<BTreeSet<NodeId>>,
    /// Starred nodes in starred-list order: (star key, id).
    stars: BTreeSet<(String, NodeId)>,
}

/// Internal link targets (`flowie:ID`) in a node's text and note.
fn link_targets(node: &Node) -> NodeSet {
    let mut out = NodeSet::default();
    for text in [&node.text, &node.note] {
        // Cheap prefilter: almost no bullet contains a link.
        if !text.contains("flowie:") {
            continue;
        }
        for run in crate::markup::parse(text) {
            if let crate::markup::Kind::Link { url } = run.kind {
                if let Some(id) = url.strip_prefix("flowie:").and_then(|s| s.parse().ok()) {
                    out.insert(id);
                }
            }
        }
    }
    out
}

#[inline]
fn cmp_slot_key(slots: &[Option<Node>], a: u32, b_rank: &str, b_id: NodeId) -> std::cmp::Ordering {
    let na = slots[a as usize].as_ref().expect("present slot");
    na.rank.as_str().cmp(b_rank).then_with(|| na.id.cmp(&b_id))
}

impl Tree {
    pub fn new() -> Self {
        let mut id_to_ix = NodeMap::default();
        id_to_ix.insert(ROOT, ROOT_IX);
        let root_node = Node::new(ROOT, ROOT, String::new());
        let root_meta = SlotMeta { parent: ROOT_IX, present: true, content_rev: 1, ..Default::default() };
        Tree {
            slots: vec![Some(root_node)],
            meta: vec![root_meta],
            free_slots: Vec::new(),
            id_to_ix,
            index: Index { live: vec![Vec::new()], live_ix: vec![Vec::new()], ..Default::default() },
            journal: Vec::new(),
            dirty: NodeSet::default(),
            revision: 0,
            outline_revision: 0,
            id_revision: 0,
            next_content_rev: 2,
            layout_dirty: NodeSet::default(),
            virtuals: NodeMap::default(),
        }
    }

    #[inline]
    fn alloc_slot(&mut self) -> u32 {
        if let Some(ix) = self.free_slots.pop() {
            ix
        } else {
            let ix = self.slots.len() as u32;
            self.slots.push(None);
            self.meta.push(SlotMeta::default());
            self.index.live.push(Vec::new());
            self.index.live_ix.push(Vec::new());
            ix
        }
    }

    #[inline]
    fn bump_content_rev(&mut self) -> u64 {
        let rev = self.next_content_rev;
        self.next_content_rev += 1;
        rev
    }

    #[inline]
    pub(crate) fn slot_of(&self, id: NodeId) -> Option<u32> {
        let id = self.resolve(id);
        self.id_to_ix.get(&id).copied()
    }

    #[inline]
    pub(crate) fn slot_meta(&self, ix: u32) -> SlotMeta {
        self.meta[ix as usize]
    }

    #[inline]
    pub(crate) fn slot_node(&self, ix: u32) -> &Node {
        self.slots[ix as usize].as_ref().expect("present slot")
    }

    #[inline]
    pub(crate) fn slot_live_ix(&self, ix: u32) -> &[u32] {
        &self.index.live_ix[ix as usize]
    }

    #[inline]
    pub(crate) fn source_ix(&self, ix: u32) -> u32 {
        let m = self.meta[ix as usize];
        if !m.has_mirror || m.hidden {
            return ix;
        }
        let mirror_id = self.slot_node(ix).mirror;
        if let Some(&src_ix) = self.id_to_ix.get(&mirror_id) {
            if !self.meta[src_ix as usize].hidden {
                return src_ix;
            }
        }
        ix
    }

    /// Collect slot indices of reachable nodes matching `q` (under `root_ix`, optionally skipping completed nodes).
    pub(crate) fn search_matching_slots(&self, root_ix: u32, q: &crate::search::Query, hide_completed: bool) -> Vec<u32> {
        let now = now_millis();
        let mut out = Vec::new();
        for ix in 1..self.slots.len() {
            let m = self.meta[ix];
            if !m.present || m.hidden || (hide_completed && m.completed) {
                continue;
            }
            let Some(node) = self.slots[ix].as_ref() else { continue };
            if q.matches_at(node, now) && (root_ix == ROOT_IX || self.is_under_ix(root_ix, ix as u32)) {
                out.push(ix as u32);
            }
        }
        out
    }

    #[inline]
    pub(crate) fn is_under_ix(&self, ancestor_ix: u32, mut ix: u32) -> bool {
        if ix == ancestor_ix {
            return false;
        }
        while ix != ROOT_IX && ix != NONE_IX {
            ix = self.meta[ix as usize].parent;
            if ix == ancestor_ix {
                return true;
            }
        }
        false
    }

    #[inline]
    pub(crate) fn slot_count(&self) -> usize {
        self.slots.len()
    }

    #[inline]
    pub(crate) fn is_id_hidden(&self, id: NodeId) -> bool {
        self.id_to_ix.get(&id).is_none_or(|&ix| self.meta[ix as usize].hidden)
    }

    /// Build from loaded nodes (any order). Orphans are re-attached to the root.
    pub fn from_nodes(nodes: impl IntoIterator<Item = Node>) -> Self {
        let mut all: Vec<Node> = nodes.into_iter().filter(|n| n.id != ROOT).collect();
        let cap = all.len() + 1;
        let mut tree = Tree {
            slots: Vec::with_capacity(cap),
            meta: Vec::with_capacity(cap),
            free_slots: Vec::new(),
            id_to_ix: NodeMap::with_capacity_and_hasher(cap, BuildNodeHasher::default()),
            index: Index { live: Vec::with_capacity(cap), live_ix: Vec::with_capacity(cap), ..Default::default() },
            journal: Vec::new(),
            dirty: NodeSet::default(),
            revision: 0,
            outline_revision: 0,
            id_revision: 0,
            next_content_rev: 2,
            layout_dirty: NodeSet::default(),
            virtuals: NodeMap::default(),
        };
        let root_node = Node::new(ROOT, ROOT, String::new());
        tree.slots.push(Some(root_node));
        tree.meta.push(SlotMeta { parent: ROOT_IX, present: true, content_rev: 1, ..Default::default() });
        tree.index.live.push(Vec::new());
        tree.index.live_ix.push(Vec::new());
        tree.id_to_ix.insert(ROOT, ROOT_IX);

        for n in all.drain(..) {
            let id = n.id;
            let meta = SlotMeta {
                parent: ROOT_IX,
                kind: n.kind,
                collapsed: n.collapsed,
                completed: n.completed,
                hidden: false,
                deleted: n.deleted_at.is_some(),
                has_mirror: n.mirror != ROOT,
                present: true,
                content_rev: 1,
            };
            if let Some(&existing) = tree.id_to_ix.get(&id) {
                tree.meta[existing as usize] = meta;
                tree.slots[existing as usize] = Some(n);
            } else {
                let ix = tree.slots.len() as u32;
                tree.id_to_ix.insert(id, ix);
                tree.slots.push(Some(n));
                tree.meta.push(meta);
                tree.index.live.push(Vec::new());
                tree.index.live_ix.push(Vec::new());
            }
        }

        // Attach each node to its parent (or ROOT if orphan) and build reverse indexes.
        let count = tree.slots.len();
        for ix_usize in 1..count {
            let ix = ix_usize as u32;
            let parent_id = tree.slots[ix_usize].as_ref().unwrap().parent;
            let p_ix = if parent_id == ROOT {
                ROOT_IX
            } else if let Some(&p) = tree.id_to_ix.get(&parent_id) {
                p
            } else {
                tree.slots[ix_usize].as_mut().unwrap().parent = ROOT;
                ROOT_IX
            };
            tree.meta[ix_usize].parent = p_ix;
            if tree.meta[ix_usize].deleted {
                tree.index.deleted_children.entry(p_ix).or_default().push(ix);
                let id = tree.slots[ix_usize].as_ref().unwrap().id;
                tree.index.deleted_nodes.insert(id);
            } else {
                tree.index.live_ix[p_ix as usize].push(ix);
            }
        }

        // Sort sibling lists and materialize live NodeId slices.
        for p_ix in 0..count {
            let live_ix = &mut tree.index.live_ix[p_ix];
            if live_ix.len() > 1 {
                let slots = &tree.slots;
                live_ix.sort_by(|&a, &b| {
                    let na = slots[a as usize].as_ref().unwrap();
                    let nb = slots[b as usize].as_ref().unwrap();
                    na.rank.cmp(&nb.rank).then(na.id.cmp(&nb.id))
                });
            }
            if !live_ix.is_empty() {
                let live_ids = &mut tree.index.live[p_ix];
                live_ids.reserve_exact(live_ix.len());
                for &c_ix in live_ix.iter() {
                    live_ids.push(tree.slots[c_ix as usize].as_ref().unwrap().id);
                }
            }
        }
        for list in tree.index.deleted_children.values_mut() {
            if list.len() > 1 {
                let slots = &tree.slots;
                list.sort_by(|&a, &b| {
                    let na = slots[a as usize].as_ref().unwrap();
                    let nb = slots[b as usize].as_ref().unwrap();
                    na.rank.cmp(&nb.rank).then(na.id.cmp(&nb.id))
                });
            }
        }

        tree.repair_ranks();
        tree.break_cycles();
        tree.derive_reach();

        // Populate reverse indexes without cloning nodes.
        for ix_usize in 1..tree.slots.len() {
            let Some(node) = tree.slots[ix_usize].as_ref() else { continue };
            if !node.star.is_empty() {
                tree.index.stars.insert((node.star.clone(), node.id));
            }
            if node.mirror != ROOT {
                tree.index.mirrors.entry(node.mirror).or_default().insert(node.id);
            }
            for target in link_targets(node) {
                tree.index.links.entry(target).or_default().insert(node.id);
            }
        }
        tree
    }

    /// Add (`add`) or remove a node's entries in the reverse indexes.
    fn index_node(&mut self, node: &Node, add: bool) {
        if node.id == ROOT {
            return;
        }
        if !node.star.is_empty() {
            let key = (node.star.clone(), node.id);
            if add {
                self.index.stars.insert(key);
            } else {
                self.index.stars.remove(&key);
            }
        }
        let edit = |map: &mut NodeMap<BTreeSet<NodeId>>, key: NodeId| {
            if add {
                map.entry(key).or_default().insert(node.id);
            } else if let Some(set) = map.get_mut(&key) {
                set.remove(&node.id);
                if set.is_empty() {
                    map.remove(&key);
                }
            }
        };
        for target in link_targets(node) {
            edit(&mut self.index.links, target);
        }
        if node.mirror != ROOT {
            edit(&mut self.index.mirrors, node.mirror);
        }
    }

    /// Re-index after `before` became `after` (skips the parse when the
    /// indexed fields did not change, e.g. a move or a fold).
    fn sync_index(&mut self, before: Option<&Node>, after: Option<&Node>) {
        if let (Some(b), Some(a)) = (before, after) {
            if b.text == a.text && b.note == a.note && b.mirror == a.mirror {
                if b.star != a.star {
                    if !b.star.is_empty() {
                        self.index.stars.remove(&(b.star.clone(), b.id));
                    }
                    if !a.star.is_empty() {
                        self.index.stars.insert((a.star.clone(), a.id));
                    }
                }
                return;
            }
        }
        if let Some(b) = before {
            self.index_node(b, false);
        }
        if let Some(a) = after {
            self.index_node(a, true);
        }
    }

    /// Reachable nodes whose text or note links to `id`, in outline order.
    pub fn links_to(&self, id: NodeId) -> impl Iterator<Item = NodeId> + '_ {
        self.in_outline_order(self.linkers(id).collect()).into_iter()
    }

    /// Number of distinct reachable nodes linking to `id`.
    pub fn link_count(&self, id: NodeId) -> usize {
        self.linkers(id).count()
    }

    fn linkers(&self, id: NodeId) -> impl Iterator<Item = NodeId> + '_ {
        self.index.links.get(&id).into_iter().flatten().copied().filter(|n| self.contains(*n))
    }

    /// Reachable mirrors of `source`, in outline order.
    pub fn mirrors_of(&self, source: NodeId) -> Vec<NodeId> {
        let ids = self.index.mirrors.get(&source).into_iter().flatten().copied().filter(|n| self.contains(*n)).collect();
        self.in_outline_order(ids)
    }

    /// Sort `ids` the way they appear reading the outline top to bottom (ids
    /// are random, so their own order means nothing).
    fn in_outline_order(&self, mut ids: Vec<NodeId>) -> Vec<NodeId> {
        if ids.len() > 1 {
            ids.sort_by_cached_key(|&id| {
                let mut path: Vec<(&str, NodeId)> = Vec::new();
                let mut cur = self.id_to_ix.get(&id).copied();
                while let Some(ix) = cur {
                    if ix == ROOT_IX {
                        break;
                    }
                    let node = self.slot_node(ix);
                    path.push((node.rank.as_str(), node.id));
                    let p_ix = self.meta[ix as usize].parent;
                    cur = (p_ix != NONE_IX).then_some(p_ix);
                }
                path.reverse();
                path
            });
        }
        ids
    }

    /// Insert `c_ix` into parent `p_ix`'s sorted `live_ix`/`live` (or `deleted_children`),
    /// or `waiting_orphans` if `parent_id` is absent.
    fn attach_child(&mut self, p_id: NodeId, c_ix: u32, c_id: NodeId, c_rank: &str, deleted: bool) {
        let Some(&p_ix) = self.id_to_ix.get(&p_id) else {
            self.meta[c_ix as usize].parent = NONE_IX;
            self.index.waiting_orphans.entry(p_id).or_default().push(c_ix);
            return;
        };
        self.meta[c_ix as usize].parent = p_ix;
        if deleted {
            let list = self.index.deleted_children.entry(p_ix).or_default();
            if list.last().is_none_or(|&last| cmp_slot_key(&self.slots, last, c_rank, c_id).is_lt()) {
                list.push(c_ix);
            } else {
                let pos = list.binary_search_by(|&other| cmp_slot_key(&self.slots, other, c_rank, c_id)).unwrap_or_else(|e| e);
                list.insert(pos, c_ix);
            }
        } else {
            let live_ix = &mut self.index.live_ix[p_ix as usize];
            let live = &mut self.index.live[p_ix as usize];
            if live_ix.last().is_none_or(|&last| cmp_slot_key(&self.slots, last, c_rank, c_id).is_lt()) {
                live_ix.push(c_ix);
                live.push(c_id);
            } else {
                let pos = live_ix.binary_search_by(|&other| cmp_slot_key(&self.slots, other, c_rank, c_id)).unwrap_or_else(|e| e);
                live_ix.insert(pos, c_ix);
                live.insert(pos, c_id);
            }
        }
    }

    /// Detach `c_ix` from `p_id` (or `waiting_orphans`).
    fn detach_child(&mut self, p_id: NodeId, c_ix: u32, c_id: NodeId, c_rank: &str, deleted: bool) {
        let p_ix = self.meta[c_ix as usize].parent;
        if p_ix == NONE_IX {
            if let Some(list) = self.index.waiting_orphans.get_mut(&p_id) {
                if let Some(pos) = list.iter().position(|&x| x == c_ix) {
                    list.swap_remove(pos);
                }
                if list.is_empty() {
                    self.index.waiting_orphans.remove(&p_id);
                }
            }
            return;
        }
        if deleted {
            if let Some(list) = self.index.deleted_children.get_mut(&p_ix) {
                if list.last() == Some(&c_ix) {
                    list.pop();
                } else if let Ok(pos) = list.binary_search_by(|&other| cmp_slot_key(&self.slots, other, c_rank, c_id)) {
                    list.remove(pos);
                } else if let Some(pos) = list.iter().position(|&x| x == c_ix) {
                    list.remove(pos);
                }
                if list.is_empty() {
                    self.index.deleted_children.remove(&p_ix);
                }
            }
        } else {
            let live_ix = &mut self.index.live_ix[p_ix as usize];
            let live = &mut self.index.live[p_ix as usize];
            if live_ix.last() == Some(&c_ix) {
                live_ix.pop();
                live.pop();
            } else if let Ok(pos) = live_ix.binary_search_by(|&other| cmp_slot_key(&self.slots, other, c_rank, c_id)) {
                live_ix.remove(pos);
                live.remove(pos);
            } else if let Some(pos) = live_ix.iter().position(|&x| x == c_ix) {
                live_ix.remove(pos);
                live.remove(pos);
            }
        }
        self.meta[c_ix as usize].parent = NONE_IX;
    }

    /// Adopt any waiting orphans whose `parent == parent_id` into `parent_ix`.
    fn adopt_orphans(&mut self, parent_id: NodeId, parent_ix: u32) {
        let Some(orphans) = self.index.waiting_orphans.remove(&parent_id) else { return };
        for c_ix in orphans {
            let (c_id, c_rank, deleted) = {
                let n = self.slot_node(c_ix);
                (n.id, n.rank.clone(), self.meta[c_ix as usize].deleted)
            };
            self.meta[c_ix as usize].parent = parent_ix;
            if deleted {
                let list = self.index.deleted_children.entry(parent_ix).or_default();
                let pos = list.binary_search_by(|&other| cmp_slot_key(&self.slots, other, &c_rank, c_id)).unwrap_or_else(|e| e);
                list.insert(pos, c_ix);
            } else {
                let live_ix = &mut self.index.live_ix[parent_ix as usize];
                let live = &mut self.index.live[parent_ix as usize];
                let pos = live_ix.binary_search_by(|&other| cmp_slot_key(&self.slots, other, &c_rank, c_id)).unwrap_or_else(|e| e);
                live_ix.insert(pos, c_ix);
                live.insert(pos, c_id);
            }
        }
    }

    /// Defensive: give fresh keys to sibling lists holding a malformed rank
    /// (bad data; the editor never writes one), keeping their order.
    fn repair_ranks(&mut self) {
        let mut broken_live = Vec::new();
        for (p_ix, list) in self.index.live_ix.iter().enumerate() {
            if list.iter().any(|&c| !crate::rank::is_valid(&self.slot_node(c).rank)) {
                broken_live.push(p_ix as u32);
            }
        }
        let mut broken_del = Vec::new();
        for (&p_ix, list) in &self.index.deleted_children {
            if list.iter().any(|&c| !crate::rank::is_valid(&self.slot_node(c).rank)) {
                broken_del.push(p_ix);
            }
        }
        if broken_live.is_empty() && broken_del.is_empty() {
            return;
        }
        let mut touched: HashSet<u32> = broken_live.into_iter().collect();
        touched.extend(broken_del);
        for p_ix in touched {
            let mut combined: Vec<u32> = self.index.live_ix[p_ix as usize].clone();
            if let Some(del) = self.index.deleted_children.get(&p_ix) {
                combined.extend_from_slice(del);
            }
            let slots = &self.slots;
            combined.sort_by(|&a, &b| {
                let na = slots[a as usize].as_ref().unwrap();
                let nb = slots[b as usize].as_ref().unwrap();
                na.rank.cmp(&nb.rank).then(na.id.cmp(&nb.id))
            });
            for (&c_ix, rank) in combined.iter().zip(crate::rank::n_between(None, None, combined.len())) {
                let n = self.slots[c_ix as usize].as_mut().unwrap();
                n.rank = rank;
                self.dirty.insert(n.id);
            }
            self.index.live_ix[p_ix as usize].clear();
            self.index.live[p_ix as usize].clear();
            if let Some(del) = self.index.deleted_children.get_mut(&p_ix) {
                del.clear();
            }
            for c_ix in combined {
                let id = self.slot_node(c_ix).id;
                if self.meta[c_ix as usize].deleted {
                    self.index.deleted_children.entry(p_ix).or_default().push(c_ix);
                } else {
                    self.index.live_ix[p_ix as usize].push(c_ix);
                    self.index.live[p_ix as usize].push(id);
                }
            }
        }
    }

    /// Defensive: any node unreachable from the root (a parent cycle in bad data) moves to the root.
    fn break_cycles(&mut self) {
        let count = self.slots.len();
        let mut seen = vec![false; count];
        let mut seen_count = 0usize;
        let mut stack = vec![ROOT_IX];
        while let Some(ix) = stack.pop() {
            if !seen[ix as usize] {
                seen[ix as usize] = true;
                seen_count += 1;
                stack.extend(self.index.live_ix[ix as usize].iter().copied());
                if let Some(del) = self.index.deleted_children.get(&ix) {
                    stack.extend(del.iter().copied());
                }
            }
        }
        let present_count = count - self.free_slots.len();
        if seen_count == present_count {
            return;
        }
        let lost: Vec<u32> = (0..count as u32).filter(|&ix| self.meta[ix as usize].present && !seen[ix as usize]).collect();
        for ix in lost {
            let (id, old_parent_id, old_rank, deleted) = {
                let n = self.slot_node(ix);
                (n.id, n.parent, n.rank.clone(), self.meta[ix as usize].deleted)
            };
            self.detach_child(old_parent_id, ix, id, &old_rank, deleted);
            let rank = self.rank_at(ROOT, self.index.live[ROOT_IX as usize].len());
            {
                let n = self.slots[ix as usize].as_mut().unwrap();
                n.parent = ROOT;
                n.rank = rank.clone();
            }
            self.attach_child(ROOT, ix, id, &rank, deleted);
            self.dirty.insert(id);
        }
    }

    /// Whether the records put `ix` out of the root's reach, given what is already derived
    /// for its parent. The root is always reachable.
    #[inline]
    fn derive_hidden_ix(&self, ix: u32) -> bool {
        if ix == ROOT_IX || !self.meta[ix as usize].present {
            return false;
        }
        let m = self.meta[ix as usize];
        m.deleted || m.parent == NONE_IX || self.meta[m.parent as usize].hidden
    }

    /// Rebuild reachability (`meta[ix].hidden` and `index.hidden_count`) from scratch: walk down live children from ROOT.
    fn derive_reach(&mut self) {
        let count = self.slots.len();
        let mut reachable = vec![false; count];
        let mut stack = vec![ROOT_IX];
        while let Some(ix) = stack.pop() {
            if !reachable[ix as usize] {
                reachable[ix as usize] = true;
                for &c_ix in &self.index.live_ix[ix as usize] {
                    if !reachable[c_ix as usize] {
                        stack.push(c_ix);
                    }
                }
            }
        }
        let mut hidden_count = 0usize;
        for (ix, (&is_reach, meta)) in reachable.iter().zip(self.meta.iter_mut()).enumerate().take(count).skip(1) {
            let _ = ix;
            if meta.present {
                let h = !is_reach;
                meta.hidden = h;
                if h {
                    hidden_count += 1;
                }
            } else {
                meta.hidden = false;
            }
        }
        self.meta[ROOT_IX as usize].hidden = false;
        self.index.hidden_count = hidden_count;
    }

    /// Re-derive the reachability of `ix` after its record changed, and of the records below
    /// it wherever that changes theirs. `force` walks below `ix` even if its own did not
    /// change (a new record can adopt records that were waiting for their parent).
    fn update_reach(&mut self, ix: u32, force: bool) {
        let mut stack = vec![(ix, force)];
        while let Some((ix, force)) = stack.pop() {
            if !self.meta[ix as usize].present {
                continue;
            }
            let hide = self.derive_hidden_ix(ix);
            let old = self.meta[ix as usize].hidden;
            let changed = old != hide;
            if changed {
                self.meta[ix as usize].hidden = hide;
                if hide {
                    self.index.hidden_count += 1;
                } else {
                    self.index.hidden_count -= 1;
                }
            }
            if changed || force {
                for &c_ix in &self.index.live_ix[ix as usize] {
                    stack.push((c_ix, false));
                }
                if let Some(del) = self.index.deleted_children.get(&ix) {
                    for &c_ix in del {
                        stack.push((c_ix, false));
                    }
                }
            }
        }
    }

    /// Number of reachable nodes (not counting the root).
    pub fn len(&self) -> usize {
        self.slots.len() - self.free_slots.len() - 1 - self.index.hidden_count
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Bumped only when visible outline structure, collapse state, or mirror links change.
    pub fn outline_revision(&self) -> u64 {
        self.outline_revision
    }

    /// Bumped only when node membership or reachability changes (e.g. for `ShortIds`).
    pub fn id_revision(&self) -> u64 {
        self.id_revision
    }

    pub fn has_layout_dirty(&self) -> bool {
        !self.layout_dirty.is_empty()
    }

    pub fn take_layout_dirty(&mut self) -> Vec<NodeId> {
        self.layout_dirty.drain().collect()
    }

    /// Monotonic revision of the content fields (`text`, `note`, `kind`, `image`, `mirror`)
    /// of the node at `id` (resolved through virtuals if virtual).
    #[inline]
    pub fn content_rev(&self, id: NodeId) -> u64 {
        let Some(ix) = self.slot_of(id) else { return 0 };
        self.meta[ix as usize].content_rev
    }

    /// Resolve a display row id (real or virtual) in one hash lookup, returning
    /// `(row_kind, src_content_rev, src_node)`.
    #[inline]
    pub fn row_layout_info(&self, id: NodeId) -> Option<(BlockKind, u64, &Node)> {
        let ix = self.slot_of(id)?;
        if self.meta[ix as usize].hidden {
            return None;
        }
        let node = self.slots[ix as usize].as_ref()?;
        let src_ix = self.source_ix(ix);
        let src_node = self.slots[src_ix as usize].as_ref()?;
        let src_rev = self.meta[src_ix as usize].content_rev;
        Some((node.kind, src_rev, src_node))
    }

    /// Depth from ROOT (ROOT = 0, top-level child = 1, ...).
    pub fn depth(&self, id: NodeId) -> usize {
        let Some(mut ix) = self.slot_of(id) else { return 0 };
        let mut d = 0usize;
        while ix != ROOT_IX && ix != NONE_IX {
            d += 1;
            ix = self.meta[ix as usize].parent;
        }
        d
    }

    /// The real node behind a (possibly virtual) id.
    #[inline]
    pub fn resolve(&self, id: NodeId) -> NodeId {
        if id.is_virtual() {
            self.virtuals.get(&id).copied().unwrap_or(id)
        } else {
            id
        }
    }

    /// Register virtual ids produced by `flatten` (kept across refreshes so
    /// ids held by the caret stay valid).
    pub fn add_virtuals(&mut self, map: impl IntoIterator<Item = (NodeId, NodeId)>) {
        self.virtuals.extend(map);
        if self.virtuals.len() > 200_000 {
            self.virtuals.retain(|_, real| self.id_to_ix.contains_key(real));
        }
    }

    /// A reachable node.
    #[inline]
    pub fn get(&self, id: NodeId) -> Option<&Node> {
        let ix = self.slot_of(id)?;
        if self.meta[ix as usize].hidden {
            None
        } else {
            self.slots[ix as usize].as_ref()
        }
    }

    /// The record of `id`, reachable or not. Panics if there is none.
    #[inline]
    pub fn node(&self, id: NodeId) -> &Node {
        let ix = self.slot_of(id).expect("node missing from tree");
        self.slot_node(ix)
    }

    /// Whether `id` is a node the root can reach.
    #[inline]
    pub fn contains(&self, id: NodeId) -> bool {
        let Some(ix) = self.slot_of(id) else { return false };
        !self.meta[ix as usize].hidden
    }

    /// Every reachable node except the root, in no particular order.
    pub fn nodes(&self) -> impl Iterator<Item = &Node> {
        self.slots.iter().enumerate().skip(1).filter(|(ix, n)| n.is_some() && !self.meta[*ix].hidden).filter_map(|(_, n)| n.as_ref())
    }

    /// The record of `id`, reachable or not.
    pub fn record(&self, id: NodeId) -> Option<&Node> {
        let ix = self.slot_of(id)?;
        self.slots[ix as usize].as_ref()
    }

    /// Whether there is a record for `id`, reachable or not.
    pub fn has_record(&self, id: NodeId) -> bool {
        self.slot_of(id).is_some()
    }

    /// Every record except the root, reachable or not, in no particular order.
    pub fn records(&self) -> impl Iterator<Item = &Node> {
        self.slots.iter().skip(1).filter_map(Option::as_ref)
    }

    /// Reachable starred nodes, in starred-list order (star key, then id). A star on a
    /// record the root can't reach stays on the record and counts again once it is back.
    pub fn starred(&self) -> impl Iterator<Item = NodeId> + '_ {
        self.index.stars.iter().map(|(_, id)| *id).filter(|id| !self.is_id_hidden(*id))
    }

    pub fn is_starred(&self, id: NodeId) -> bool {
        self.get(id).is_some_and(|n| !n.star.is_empty())
    }

    /// The children of a reachable node, in order (none for one the root can't reach).
    #[inline]
    pub fn children(&self, id: NodeId) -> &[NodeId] {
        let Some(ix) = self.slot_of(id) else { return &[] };
        if self.meta[ix as usize].hidden {
            return &[];
        }
        &self.index.live[ix as usize]
    }

    /// Move `id` and its subtree to the Trash. Only `id`'s record changes (`deleted_at`);
    /// the nodes below keep theirs and are hidden because it is. Recorded like any edit.
    pub fn trash(&mut self, id: NodeId) {
        let id = self.resolve(id);
        if id == ROOT || !self.contains(id) {
            return;
        }
        let mut node = self.node(id).clone();
        node.deleted_at = Some(now_millis());
        self.put(node);
    }

    /// Bring a subtree back from the Trash: clear its root's `deleted_at`. If its parent is
    /// not in the outline any more (in the Trash itself, or gone), it goes to the end of the
    /// top level. Recorded like any edit. False if `id` is not in the Trash.
    pub fn untrash(&mut self, id: NodeId) -> bool {
        let id = self.resolve(id);
        let Some(node) = self.record(id).filter(|n| n.deleted_at.is_some()) else { return false };
        let mut node = node.clone();
        node.deleted_at = None;
        if !self.contains(node.parent) {
            node.rank = self.rank_at(ROOT, self.children(ROOT).len());
            node.parent = ROOT;
        }
        self.put(node);
        true
    }

    /// The Trash: roots of deleted subtrees, most recently deleted first. One deleted while
    /// already inside another deleted subtree isn't listed: it is part of that entry, and
    /// becomes an entry of its own when the outer one is restored.
    pub fn trashed(&self) -> Vec<NodeId> {
        let mut roots: Vec<(i64, NodeId)> = self
            .index
            .deleted_nodes
            .iter()
            .filter_map(|&id| {
                let ix = *self.id_to_ix.get(&id)?;
                let p_ix = self.meta[ix as usize].parent;
                let outermost = p_ix == NONE_IX || !self.meta[p_ix as usize].hidden;
                if !outermost {
                    return None;
                }
                let n = self.slot_node(ix);
                Some((n.deleted_at?, n.id))
            })
            .collect();
        roots.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        roots.into_iter().map(|(_, id)| id).collect()
    }

    /// The records of the deleted subtree at `id`: `id` first, then everything below it,
    /// parents before children, but not other deleted subtrees inside it (they stay in the
    /// Trash when it is restored). What restoring it brings back. Empty if `id` is not in
    /// the Trash.
    pub fn trashed_subtree(&self, id: NodeId) -> Vec<NodeId> {
        let id = self.resolve(id);
        let Some(&root_ix) = self.id_to_ix.get(&id) else { return Vec::new() };
        if !self.meta[root_ix as usize].deleted {
            return Vec::new();
        }
        let mut out = Vec::new();
        let mut stack = vec![root_ix];
        while let Some(ix) = stack.pop() {
            out.push(self.slot_node(ix).id);
            stack.extend(self.index.live_ix[ix as usize].iter().rev().copied());
        }
        out
    }

    /// Delete the subtree at `id` (which must be in the Trash) for good, with every record
    /// below it: they are removed and saved as deletes, but not recorded for undo. Returns
    /// the removed ids, for `History::forget`.
    pub fn purge(&mut self, id: NodeId) -> Vec<NodeId> {
        let id = self.resolve(id);
        let Some(&root_ix) = self.id_to_ix.get(&id) else { return Vec::new() };
        if !self.meta[root_ix as usize].deleted {
            return Vec::new();
        }
        let mut ids = Vec::new();
        let mut stack = vec![root_ix];
        while let Some(ix) = stack.pop() {
            ids.push(self.slot_node(ix).id);
            stack.extend(self.index.live_ix[ix as usize].iter().copied());
            if let Some(del) = self.index.deleted_children.get(&ix) {
                stack.extend(del.iter().copied());
            }
        }
        for &n in ids.iter().rev() {
            self.remove_record(n);
        }
        let gone: NodeSet = ids.iter().copied().collect();
        self.journal.retain(|c| !gone.contains(&c.id));
        ids
    }

    /// Delete for good every Trash entry older than `TRASH_DAYS` at `now`. Returns the
    /// removed ids.
    pub fn purge_expired(&mut self, now: i64) -> Vec<NodeId> {
        if self.index.deleted_nodes.is_empty() {
            return Vec::new();
        }
        let cutoff = now - TRASH_DAYS * 86_400_000;
        let expired: Vec<NodeId> = self
            .index
            .deleted_nodes
            .iter()
            .copied()
            .filter(|id| self.record(*id).is_some_and(|n| n.deleted_at.is_some_and(|at| at < cutoff)))
            .collect();
        expired.into_iter().flat_map(|id| self.purge(id)).collect()
    }

    #[inline]
    pub fn has_children(&self, id: NodeId) -> bool {
        !self.children(id).is_empty()
    }

    #[inline]
    pub fn parent(&self, id: NodeId) -> NodeId {
        self.record(id).map(|n| n.parent).unwrap_or(ROOT)
    }

    pub fn index_in_parent(&self, id: NodeId) -> usize {
        let id = self.resolve(id);
        let Some(&ix) = self.id_to_ix.get(&id) else { return 0 };
        let m = self.meta[ix as usize];
        let p_ix = m.parent;
        if p_ix == NONE_IX || m.hidden || self.meta[p_ix as usize].hidden {
            return 0;
        }
        let rank = self.slot_node(ix).rank.as_str();
        self.index.live_ix[p_ix as usize].binary_search_by(|&c| cmp_slot_key(&self.slots, c, rank, id)).unwrap_or(0)
    }

    pub fn prev_sibling(&self, id: NodeId) -> Option<NodeId> {
        let id = self.resolve(id);
        let &ix = self.id_to_ix.get(&id)?;
        let m = self.meta[ix as usize];
        let p_ix = m.parent;
        if p_ix == NONE_IX || m.hidden || self.meta[p_ix as usize].hidden {
            return None;
        }
        let rank = self.slot_node(ix).rank.as_str();
        let i = self.index.live_ix[p_ix as usize].binary_search_by(|&c| cmp_slot_key(&self.slots, c, rank, id)).ok()?;
        (i > 0).then(|| self.index.live[p_ix as usize][i - 1])
    }

    pub fn next_sibling(&self, id: NodeId) -> Option<NodeId> {
        let id = self.resolve(id);
        let &ix = self.id_to_ix.get(&id)?;
        let m = self.meta[ix as usize];
        let p_ix = m.parent;
        if p_ix == NONE_IX || m.hidden || self.meta[p_ix as usize].hidden {
            return None;
        }
        let rank = self.slot_node(ix).rank.as_str();
        let i = self.index.live_ix[p_ix as usize].binary_search_by(|&c| cmp_slot_key(&self.slots, c, rank, id)).ok()?;
        self.index.live[p_ix as usize].get(i + 1).copied()
    }

    /// Ancestors from the root (exclusive) down to the parent of `id`.
    pub fn ancestors(&self, id: NodeId) -> Vec<NodeId> {
        let mut out = Vec::new();
        let Some(mut ix) = self.slot_of(id) else { return out };
        loop {
            let p_ix = self.meta[ix as usize].parent;
            if p_ix == ROOT_IX || p_ix == NONE_IX || self.meta[p_ix as usize].hidden {
                break;
            }
            out.push(self.slot_node(p_ix).id);
            ix = p_ix;
        }
        out.reverse();
        out
    }

    pub fn is_ancestor(&self, ancestor: NodeId, id: NodeId) -> bool {
        let ancestor = self.resolve(ancestor);
        let Some(&anc_ix) = self.id_to_ix.get(&ancestor) else { return false };
        let Some(mut ix) = self.id_to_ix.get(&self.resolve(id)).copied() else { return false };
        while ix != ROOT_IX && ix != NONE_IX {
            ix = self.meta[ix as usize].parent;
            if ix == anc_ix {
                return true;
            }
        }
        false
    }

    /// Depth-first ids of the subtree below `id` (exclusive).
    pub fn descendants(&self, id: NodeId) -> Vec<NodeId> {
        let Some(root_ix) = self.slot_of(id) else { return Vec::new() };
        if self.meta[root_ix as usize].hidden {
            return Vec::new();
        }
        let mut out = Vec::new();
        let mut stack: Vec<u32> = self.index.live_ix[root_ix as usize].iter().rev().copied().collect();
        while let Some(ix) = stack.pop() {
            out.push(self.slot_node(ix).id);
            stack.extend(self.index.live_ix[ix as usize].iter().rev().copied());
        }
        out
    }

    /// A new id no node in this tree has.
    pub fn alloc_id(&mut self) -> NodeId {
        loop {
            let id = NodeId::random();
            if !self.id_to_ix.contains_key(&id) {
                return id;
            }
        }
    }

    /// A new rank that sorts at position `index` among the current children
    /// of `parent`. Only the neighbours' keys are read; no other node changes.
    pub fn rank_at(&self, parent: NodeId, index: usize) -> String {
        self.rank_at_excluding(parent, index, None)
    }

    /// Like `rank_at`, but computed as if `exclude` were not among the children
    /// (`index` counts siblings without it).
    pub fn rank_at_excluding(&self, parent: NodeId, index: usize, exclude: Option<NodeId>) -> String {
        let (before, after) = self.rank_bounds(parent, index, exclude);
        crate::rank::between(before, after)
    }

    /// `n` new ranks, in order, for a run of nodes inserted at `index` among
    /// `parent`'s children (short, evenly spread keys for pastes and imports).
    pub fn ranks_at(&self, parent: NodeId, index: usize, n: usize) -> Vec<String> {
        let (before, after) = self.rank_bounds(parent, index, None);
        crate::rank::n_between(before, after, n)
    }

    /// The keys a new rank at `index` must fall strictly between. Siblings
    /// sharing one key are ordered by id, so no key fits between them: a new
    /// node there goes after the whole tied run instead.
    fn rank_bounds(&self, parent: NodeId, index: usize, exclude: Option<NodeId>) -> (Option<&str>, Option<&str>) {
        let Some(p_ix) = self.slot_of(parent) else { return (None, None) };
        if self.meta[p_ix as usize].hidden {
            return (None, None);
        }
        let kids = &self.index.live_ix[p_ix as usize];
        let ex_ix = exclude.and_then(|e| self.id_to_ix.get(&self.resolve(e)).copied());
        // Fast zero-alloc scan without `exclude` present in `kids`.
        if let Some(ex) = ex_ix {
            let has_ex = kids.iter().position(|&c| c == ex);
            if let Some(ex_pos) = has_ex {
                let len = kids.len() - 1;
                let index = index.min(len);
                // Split in logical (excluded) coordinates: items < split are before, >= split are after.
                let split = if index <= ex_pos { index } else { index + 1 };
                let before = kids[..split]
                    .iter()
                    .rev()
                    .filter(|&&c| c != ex)
                    .map(|&c| self.slot_node(c).rank.as_str())
                    .find(|r| crate::rank::is_valid(r));
                let after = kids[split..]
                    .iter()
                    .filter(|&&c| c != ex)
                    .map(|&c| self.slot_node(c).rank.as_str())
                    .filter(|r| crate::rank::is_valid(r))
                    .find(|r| before.is_none_or(|b| b < *r));
                return (before, after);
            }
        }
        let index = index.min(kids.len());
        let before = kids[..index].iter().rev().map(|&c| self.slot_node(c).rank.as_str()).find(|r| crate::rank::is_valid(r));
        let after = kids[index..]
            .iter()
            .map(|&c| self.slot_node(c).rank.as_str())
            .filter(|r| crate::rank::is_valid(r))
            .find(|r| before.is_none_or(|b| b < *r));
        (before, after)
    }

    /// Insert or replace a node, keeping the children index sorted and recording the change.
    pub fn put(&mut self, mut node: Node) {
        assert!(node.id != ROOT, "the root is immutable");
        let existing_ix = self.id_to_ix.get(&node.id).copied();
        if let Some(ix) = existing_ix {
            let old = self.slot_node(ix);
            if old == &node {
                return;
            }
            if old.text != node.text
                || old.note != node.note
                || old.completed != node.completed
                || old.kind != node.kind
                || old.image != node.image
            {
                node.modified = now_millis();
            }
            let layout_changed = old.text != node.text
                || old.note != node.note
                || old.kind != node.kind
                || old.image != node.image
                || old.mirror != node.mirror;
            let same_structure =
                old.parent == node.parent && old.rank == node.rank && old.deleted_at.is_some() == node.deleted_at.is_some();
            if same_structure {
                let before = old.clone();
                let id = node.id;
                let outline_changed = before.collapsed != node.collapsed || before.mirror != node.mirror;
                let next_rev = if layout_changed { self.bump_content_rev() } else { self.meta[ix as usize].content_rev };
                let meta = &mut self.meta[ix as usize];
                meta.kind = node.kind;
                meta.collapsed = node.collapsed;
                meta.completed = node.completed;
                meta.has_mirror = node.mirror != ROOT;
                meta.content_rev = next_rev;
                self.sync_index(Some(&before), Some(&node));
                self.journal.push(Change { id, before: Some(before), after: Some(node.clone()) });
                self.dirty.insert(id);
                if layout_changed {
                    self.layout_dirty.insert(id);
                }
                self.slots[ix as usize] = Some(node);
                self.revision += 1;
                if outline_changed {
                    self.outline_revision += 1;
                }
                return;
            }

            // Structural / trash state change on existing node.
            let before = old.clone();
            let id = node.id;
            let old_deleted = before.deleted_at.is_some();
            let new_deleted = node.deleted_at.is_some();
            self.detach_child(before.parent, ix, id, &before.rank, old_deleted);
            if old_deleted != new_deleted {
                if new_deleted {
                    self.index.deleted_nodes.insert(id);
                } else {
                    self.index.deleted_nodes.remove(&id);
                }
            }
            self.attach_child(node.parent, ix, id, &node.rank, new_deleted);
            self.sync_index(Some(&before), Some(&node));
            let next_rev = if layout_changed { self.bump_content_rev() } else { self.meta[ix as usize].content_rev };
            {
                let meta = &mut self.meta[ix as usize];
                meta.kind = node.kind;
                meta.collapsed = node.collapsed;
                meta.completed = node.completed;
                meta.deleted = new_deleted;
                meta.has_mirror = node.mirror != ROOT;
                meta.content_rev = next_rev;
            }
            self.journal.push(Change { id, before: Some(before), after: Some(node.clone()) });
            self.dirty.insert(id);
            if layout_changed {
                self.layout_dirty.insert(id);
            }
            self.slots[ix as usize] = Some(node);
            self.update_reach(ix, false);
            self.revision += 1;
            self.outline_revision += 1;
            self.id_revision += 1;
            return;
        }

        // New node insertion.
        let id = node.id;
        let ix = self.alloc_slot();
        self.id_to_ix.insert(id, ix);
        let new_deleted = node.deleted_at.is_some();
        if new_deleted {
            self.index.deleted_nodes.insert(id);
        }
        let rev = self.bump_content_rev();
        self.meta[ix as usize] = SlotMeta {
            parent: NONE_IX,
            kind: node.kind,
            collapsed: node.collapsed,
            completed: node.completed,
            hidden: false,
            deleted: new_deleted,
            has_mirror: node.mirror != ROOT,
            present: true,
            content_rev: rev,
        };
        let parent_id = node.parent;
        let rank = node.rank.clone();
        self.sync_index(None, Some(&node));
        let after_clone = node.clone();
        self.slots[ix as usize] = Some(node);
        self.attach_child(parent_id, ix, id, &rank, new_deleted);
        self.adopt_orphans(id, ix);
        self.journal.push(Change { id, before: None, after: Some(after_clone) });
        self.dirty.insert(id);
        self.layout_dirty.insert(id);
        self.update_reach(ix, true);
        self.revision += 1;
        self.outline_revision += 1;
        self.id_revision += 1;
    }

    /// Remove a single node (its children must already be gone or moved).
    pub fn remove(&mut self, id: NodeId) {
        let id = self.resolve(id);
        let Some(before) = self.remove_record(id) else { return };
        self.journal.push(Change { id, before: Some(before), after: None });
    }

    /// Remove a record and save that, without journaling it.
    fn remove_record(&mut self, id: NodeId) -> Option<Node> {
        let ix = self.id_to_ix.remove(&id)?;
        let was_deleted = self.meta[ix as usize].deleted;
        let was_hidden = self.meta[ix as usize].hidden;
        let (parent_id, rank) = {
            let n = self.slot_node(ix);
            (n.parent, n.rank.clone())
        };
        // Detach while `self.slots[ix]` is still `Some` so binary_search_by can read its key.
        self.detach_child(parent_id, ix, id, &rank, was_deleted);
        let before = self.slots[ix as usize].take()?;
        if was_deleted {
            self.index.deleted_nodes.remove(&id);
        }
        if was_hidden {
            self.index.hidden_count -= 1;
        }
        self.meta[ix as usize].present = false;
        self.meta[ix as usize].hidden = false;

        // Records still under it (callers normally remove them first) lose the root's reach.
        let live_orphans = std::mem::take(&mut self.index.live_ix[ix as usize]);
        self.index.live[ix as usize].clear();
        let del_orphans = self.index.deleted_children.remove(&ix).unwrap_or_default();
        if !live_orphans.is_empty() || !del_orphans.is_empty() {
            for &c_ix in live_orphans.iter().chain(del_orphans.iter()) {
                self.meta[c_ix as usize].parent = NONE_IX;
            }
            let combined: Vec<u32> = live_orphans.into_iter().chain(del_orphans).collect();
            self.index.waiting_orphans.entry(id).or_default().extend_from_slice(&combined);
            for c_ix in combined {
                self.update_reach(c_ix, false);
            }
        }
        self.meta[ix as usize] = SlotMeta::default();
        self.free_slots.push(ix);
        self.sync_index(Some(&before), None);
        self.dirty.insert(id);
        self.layout_dirty.insert(id);
        self.revision += 1;
        self.outline_revision += 1;
        self.id_revision += 1;
        Some(before)
    }

    /// Apply a node state incrementally without full `reindex`.
    /// Stars are not part of undo: a node that stays keeps the star it has now.
    fn apply_state_incremental(&mut self, id: NodeId, state: Option<Node>) {
        let old_ix = self.id_to_ix.get(&id).copied();
        if let Some(ix) = old_ix {
            let old_deleted = self.meta[ix as usize].deleted;
            let (old_parent, old_rank) = {
                let n = self.slot_node(ix);
                (n.parent, n.rank.clone())
            };
            // Detach while `self.slots[ix]` is still `Some`.
            self.detach_child(old_parent, ix, id, &old_rank, old_deleted);
            let old = self.slots[ix as usize].take().expect("present slot");
            let state = match state {
                Some(mut node) => {
                    node.star.clone_from(&old.star);
                    Some(node)
                }
                None => None,
            };
            self.sync_index(Some(&old), state.as_ref());
            if old_deleted {
                self.index.deleted_nodes.remove(&id);
            }
            match state {
                Some(node) => {
                    let new_deleted = node.deleted_at.is_some();
                    if new_deleted {
                        self.index.deleted_nodes.insert(id);
                    }
                    let rev = self.bump_content_rev();
                    let was_hidden = self.meta[ix as usize].hidden;
                    self.meta[ix as usize] = SlotMeta {
                        parent: NONE_IX,
                        kind: node.kind,
                        collapsed: node.collapsed,
                        completed: node.completed,
                        hidden: was_hidden,
                        deleted: new_deleted,
                        has_mirror: node.mirror != ROOT,
                        present: true,
                        content_rev: rev,
                    };
                    let parent_id = node.parent;
                    let rank = node.rank.clone();
                    self.slots[ix as usize] = Some(node);
                    self.attach_child(parent_id, ix, id, &rank, new_deleted);
                }
                None => {
                    if self.meta[ix as usize].hidden {
                        self.index.hidden_count -= 1;
                    }
                    self.meta[ix as usize].present = false;
                    self.meta[ix as usize].hidden = false;
                    let live_orphans = std::mem::take(&mut self.index.live_ix[ix as usize]);
                    self.index.live[ix as usize].clear();
                    let del_orphans = self.index.deleted_children.remove(&ix).unwrap_or_default();
                    if !live_orphans.is_empty() || !del_orphans.is_empty() {
                        for &c_ix in live_orphans.iter().chain(del_orphans.iter()) {
                            self.meta[c_ix as usize].parent = NONE_IX;
                        }
                        let combined: Vec<u32> = live_orphans.into_iter().chain(del_orphans).collect();
                        self.index.waiting_orphans.entry(id).or_default().extend_from_slice(&combined);
                        for c_ix in combined {
                            self.update_reach(c_ix, false);
                        }
                    }
                    self.meta[ix as usize] = SlotMeta::default();
                    self.id_to_ix.remove(&id);
                    self.free_slots.push(ix);
                }
            }
        } else if let Some(node) = state {
            let ix = self.alloc_slot();
            self.id_to_ix.insert(id, ix);
            self.sync_index(None, Some(&node));
            let new_deleted = node.deleted_at.is_some();
            if new_deleted {
                self.index.deleted_nodes.insert(id);
            }
            let rev = self.bump_content_rev();
            self.meta[ix as usize] = SlotMeta {
                parent: NONE_IX,
                kind: node.kind,
                collapsed: node.collapsed,
                completed: node.completed,
                hidden: false,
                deleted: new_deleted,
                has_mirror: node.mirror != ROOT,
                present: true,
                content_rev: rev,
            };
            let parent_id = node.parent;
            let rank = node.rank.clone();
            self.slots[ix as usize] = Some(node);
            self.attach_child(parent_id, ix, id, &rank, new_deleted);
            self.adopt_orphans(id, ix);
        }
        self.dirty.insert(id);
        self.layout_dirty.insert(id);
        self.revision += 1;
        self.outline_revision += 1;
        self.id_revision += 1;
    }

    /// Bulk state application before `reindex` (used only for huge reverts).
    fn apply_state_bulk(&mut self, id: NodeId, state: Option<Node>) {
        let old_ix = self.id_to_ix.get(&id).copied();
        let old = old_ix.and_then(|ix| self.slots[ix as usize].take());
        let state = match (state, &old) {
            (Some(mut node), Some(old)) => {
                node.star.clone_from(&old.star);
                Some(node)
            }
            (state, _) => state,
        };
        self.sync_index(old.as_ref(), state.as_ref());
        match (old_ix, state) {
            (Some(ix), Some(node)) => {
                let rev = self.bump_content_rev();
                self.meta[ix as usize] = SlotMeta {
                    parent: NONE_IX,
                    kind: node.kind,
                    collapsed: node.collapsed,
                    completed: node.completed,
                    hidden: false,
                    deleted: node.deleted_at.is_some(),
                    has_mirror: node.mirror != ROOT,
                    present: true,
                    content_rev: rev,
                };
                self.slots[ix as usize] = Some(node);
            }
            (Some(ix), None) => {
                self.meta[ix as usize] = SlotMeta::default();
                self.id_to_ix.remove(&id);
                self.free_slots.push(ix);
            }
            (None, Some(node)) => {
                let ix = self.alloc_slot();
                self.id_to_ix.insert(id, ix);
                let rev = self.bump_content_rev();
                self.meta[ix as usize] = SlotMeta {
                    parent: NONE_IX,
                    kind: node.kind,
                    collapsed: node.collapsed,
                    completed: node.completed,
                    hidden: false,
                    deleted: node.deleted_at.is_some(),
                    has_mirror: node.mirror != ROOT,
                    present: true,
                    content_rev: rev,
                };
                self.slots[ix as usize] = Some(node);
            }
            (None, None) => {}
        }
        self.dirty.insert(id);
        self.layout_dirty.insert(id);
        self.revision += 1;
        self.outline_revision += 1;
        self.id_revision += 1;
    }

    pub fn take_journal(&mut self) -> Vec<Change> {
        std::mem::take(&mut self.journal)
    }

    /// Read-only view of uncommitted changes since the last `take_journal`.
    pub fn journal_slice(&self) -> &[Change] {
        &self.journal
    }

    /// Nodes removed or moved to the Trash since the last `take_journal` (as they were).
    pub fn journal_removed(&self) -> Vec<Node> {
        let gone = |c: &&Change| match (&c.before, &c.after) {
            (Some(_), None) => true,
            (Some(b), Some(a)) => b.deleted_at.is_none() && a.deleted_at.is_some(),
            _ => false,
        };
        self.journal.iter().filter(gone).filter_map(|c| c.before.clone()).collect()
    }

    pub fn journal_is_empty(&self) -> bool {
        self.journal.is_empty()
    }

    /// Drop the journal entries made since `mark`, keeping the changes (they are
    /// still saved, but not undone). For edits outside undo, such as stars.
    pub fn forget_since(&mut self, mark: usize) {
        self.journal.truncate(mark);
    }

    /// A point in the journal to roll back to with `rollback_to`.
    pub fn journal_mark(&self) -> usize {
        self.journal.len()
    }

    /// Undo every change made since `mark` and drop it from the journal, as if
    /// it never happened (an all-or-nothing group of edits that failed midway).
    pub fn rollback_to(&mut self, mark: usize) {
        if mark >= self.journal.len() {
            return;
        }
        let changes = self.journal.split_off(mark);
        self.revert(&changes);
    }

    /// Ids changed since last call, split into (present nodes, deleted ids).
    pub fn take_dirty(&mut self) -> (Vec<Node>, Vec<NodeId>) {
        let mut upserts = Vec::new();
        let mut deletes = Vec::new();
        for id in self.dirty.drain() {
            if id == ROOT {
                continue;
            }
            match self.id_to_ix.get(&id).and_then(|&ix| self.slots[ix as usize].as_ref()) {
                Some(n) => upserts.push(n.clone()),
                None => deletes.push(id),
            }
        }
        (upserts, deletes)
    }

    /// Revert a list of changes (newest first), returning the inverse list.
    ///
    /// Only each change's `before` is read: the tree must be in the state the
    /// changes left it in, so a node's current state is its `after`. The inverse
    /// takes that state from the tree as it goes and leaves its own `after` empty,
    /// so a step kept for undo and redo holds one copy of each node, not two (an
    /// import, whose `before`s are all absent, holds next to nothing).
    pub fn revert(&mut self, changes: &[Change]) -> Vec<Change> {
        let mut stars: NodeMap<String> = NodeMap::default();
        let mut inverse = Vec::with_capacity(changes.len());
        let incremental = changes.len() <= 2048 && changes.len() * 8 < self.slots.len();
        if incremental {
            let mut touched: Vec<NodeId> = Vec::with_capacity(changes.len());
            let mut seen: NodeSet = NodeSet::default();
            for change in changes.iter().rev() {
                let now = self.id_to_ix.get(&change.id).and_then(|&ix| self.slots[ix as usize].as_ref()).cloned().map(|mut node| {
                    let star = stars.entry(change.id).or_insert_with(|| node.star.clone());
                    node.star.clone_from(star);
                    node
                });
                self.apply_state_incremental(change.id, change.before.clone());
                if seen.insert(change.id) {
                    touched.push(change.id);
                }
                inverse.push(Change { id: change.id, before: now, after: None });
            }
            for id in touched {
                if let Some(&ix) = self.id_to_ix.get(&id) {
                    self.update_reach(ix, true);
                }
            }
        } else {
            for change in changes.iter().rev() {
                let now = self.id_to_ix.get(&change.id).and_then(|&ix| self.slots[ix as usize].as_ref()).cloned().map(|mut node| {
                    let star = stars.entry(change.id).or_insert_with(|| node.star.clone());
                    node.star.clone_from(star);
                    node
                });
                self.apply_state_bulk(change.id, change.before.clone());
                inverse.push(Change { id: change.id, before: now, after: None });
            }
            self.reindex();
        }
        inverse
    }

    /// Rebuild the children index and reachability from the records (after bulk state changes).
    fn reindex(&mut self) {
        let count = self.slots.len();
        for p_ix in 0..count {
            self.index.live_ix[p_ix].clear();
            self.index.live[p_ix].clear();
        }
        self.index.deleted_children.clear();
        self.index.waiting_orphans.clear();
        self.index.deleted_nodes.clear();

        for ix_usize in 1..count {
            let Some(n) = self.slots[ix_usize].as_ref() else { continue };
            let ix = ix_usize as u32;
            let deleted = n.deleted_at.is_some();
            self.meta[ix_usize].deleted = deleted;
            if deleted {
                self.index.deleted_nodes.insert(n.id);
            }
            if let Some(&p_ix) = self.id_to_ix.get(&n.parent) {
                self.meta[ix_usize].parent = p_ix;
                if deleted {
                    self.index.deleted_children.entry(p_ix).or_default().push(ix);
                } else {
                    self.index.live_ix[p_ix as usize].push(ix);
                }
            } else {
                self.meta[ix_usize].parent = NONE_IX;
                self.index.waiting_orphans.entry(n.parent).or_default().push(ix);
            }
        }

        for p_ix in 0..count {
            let live_ix = &mut self.index.live_ix[p_ix];
            if live_ix.len() > 1 {
                let slots = &self.slots;
                live_ix.sort_by(|&a, &b| {
                    let na = slots[a as usize].as_ref().unwrap();
                    let nb = slots[b as usize].as_ref().unwrap();
                    na.rank.cmp(&nb.rank).then(na.id.cmp(&nb.id))
                });
            }
            let live_ids = &mut self.index.live[p_ix];
            for &c_ix in live_ix.iter() {
                live_ids.push(self.slots[c_ix as usize].as_ref().unwrap().id);
            }
        }
        for list in self.index.deleted_children.values_mut() {
            if list.len() > 1 {
                let slots = &self.slots;
                list.sort_by(|&a, &b| {
                    let na = slots[a as usize].as_ref().unwrap();
                    let nb = slots[b as usize].as_ref().unwrap();
                    na.rank.cmp(&nb.rank).then(na.id.cmp(&nb.id))
                });
            }
        }
        self.derive_reach();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::History;

    /// The incrementally kept index must equal a fresh derivation from the records.
    fn assert_derived(t: &Tree) {
        let mut fresh = Tree::new();
        for n in t.records() {
            let ix = fresh.alloc_slot();
            fresh.id_to_ix.insert(n.id, ix);
            fresh.meta[ix as usize] = SlotMeta {
                present: true,
                deleted: n.deleted_at.is_some(),
                kind: n.kind,
                collapsed: n.collapsed,
                completed: n.completed,
                has_mirror: n.mirror != ROOT,
                ..Default::default()
            };
            fresh.slots[ix as usize] = Some(n.clone());
        }
        fresh.reindex();
        assert_eq!(t.len(), fresh.len());
        assert_eq!(t.index.hidden_count, fresh.index.hidden_count);
        for n in t.records() {
            assert_eq!(t.contains(n.id), fresh.contains(n.id), "reachability mismatch for {}", n.id);
            assert_eq!(t.children(n.id), fresh.children(n.id), "children mismatch for {}", n.id);
        }
        assert_eq!(t.children(ROOT), fresh.children(ROOT));
        assert_eq!(t.trashed(), fresh.trashed());
    }

    const TARGET: &str = "0000000000000000000000000000abcd";

    fn sample() -> (Tree, [NodeId; 4]) {
        let mut t = Tree::new();
        let a = t.create_at(ROOT, 0, "a");
        let b = t.create_at(a, 0, "b");
        let c = t.create_at(b, 0, &format!("c [x](flowie:{TARGET})"));
        let d = t.create_at(ROOT, 1, "d");
        (t, [a, b, c, d])
    }

    #[test]
    fn everything_is_reachable_in_a_whole_tree() {
        let (t, ids) = sample();
        for id in ids {
            assert!(t.contains(id) && t.has_record(id) && t.get(id).is_some());
        }
        assert_eq!(t.len(), 4);
        assert_eq!(t.nodes().count(), t.records().count());
        assert_derived(&t);
    }

    #[test]
    fn records_below_a_missing_parent_are_unreachable_and_come_back_with_it() {
        let (mut t, [a, b, c, d]) = sample();
        t.take_dirty();
        let mark = t.journal_mark();
        // Remove `b` but leave `c` behind: `c` is still a record, but nothing reaches it.
        t.remove(b);
        assert!(!t.contains(c) && t.has_record(c) && t.get(c).is_none());
        assert_eq!(t.node(c).parent, b, "the record is untouched");
        assert!(!t.take_dirty().0.iter().any(|n| n.id == c), "nothing is written back");
        assert!(t.contains(a) && t.contains(d));
        assert_eq!(t.len(), 2);
        assert_eq!(t.records().count(), 3);
        assert!(!t.nodes().any(|n| n.id == c));
        assert!(t.descendants(a).is_empty());
        assert!(t.children(c).is_empty());
        assert_derived(&t);

        // Putting the parent record back (here by rolling back) makes the subtree reachable.
        t.rollback_to(mark);
        assert!(t.contains(b) && t.contains(c));
        assert_eq!(t.descendants(a), [b, c]);
        assert_derived(&t);

        // A new record with the missing parent's id adopts the waiting records.
        t.remove(b);
        let mut again = Node::new(b, d, "a0".into());
        again.text = "b again".into();
        t.put(again);
        assert!(t.contains(c));
        assert_eq!(t.descendants(d), [b, c]);
        assert_derived(&t);
    }

    #[test]
    fn links_and_mirrors_from_unreachable_records_are_not_counted() {
        let (mut t, [a, b, c, d]) = sample();
        let target: NodeId = TARGET.parse().unwrap();
        assert_eq!(t.link_count(target), 1);
        let kept = t.create_mirror(d, a, 1).unwrap();
        let lost = t.create_mirror(d, b, 1).unwrap();
        assert_eq!(t.mirrors_of(d), [lost, kept]);
        t.remove(b);
        assert_eq!(t.link_count(target), 0);
        assert_eq!(t.links_to(target).count(), 0);
        assert!(t.has_record(c) && t.has_record(lost));
        assert_eq!(t.mirrors_of(d), [kept]);
        assert_derived(&t);
    }

    #[test]
    fn stars_on_unreachable_records_are_not_listed() {
        let (mut t, [a, b, c, d]) = sample();
        for (id, star) in [(c, "a0"), (d, "a1")] {
            let mut node = t.node(id).clone();
            node.star = star.into();
            t.put(node);
        }
        assert_eq!(t.starred().collect::<Vec<_>>(), [c, d]);
        let mark = t.journal_mark();
        t.remove(b);
        assert_eq!(t.starred().collect::<Vec<_>>(), [d]);
        assert!(!t.is_starred(c) && !t.node(c).star.is_empty(), "the star stays on the record");
        t.rollback_to(mark);
        assert_eq!(t.starred().collect::<Vec<_>>(), [c, d]);
        assert!(t.contains(a));
    }

    #[test]
    fn incremental_revert_matches_fresh_reindex_across_undo_redo() {
        let mut t = Tree::new();
        let mut h = History::new();
        // Make > 16 nodes so incremental revert path triggers (changes.len() * 8 < slots.len()).
        let mut ids = Vec::new();
        for i in 0..30 {
            ids.push(t.create_at(ROOT, i, &format!("item {i}")));
        }
        let sub = t.create_at(ids[5], 0, "child");
        let grand = t.create_at(sub, 0, "grand");
        h.commit(&mut t, crate::HistoryKind::Structure, None, None);

        // Edit text, move, trash, untrash, delete, and undo/redo each.
        t.set_text(ids[2], "edited");
        h.commit(&mut t, crate::HistoryKind::Structure, None, None);
        t.move_to(ids[0], ids[10], 0);
        h.commit(&mut t, crate::HistoryKind::Structure, None, None);
        t.trash(ids[5]);
        h.commit(&mut t, crate::HistoryKind::Structure, None, None);
        assert!(!t.contains(sub) && !t.contains(grand));
        assert_derived(&t);

        while h.undo(&mut t).is_some() {
            assert_derived(&t);
        }
        assert_eq!(t.len(), 0);
        while h.redo(&mut t).is_some() {
            assert_derived(&t);
        }
        assert!(!t.contains(sub) && !t.contains(grand));
        assert_eq!(t.node(ids[2]).text, "edited");
        assert_eq!(t.parent(ids[0]), ids[10]);
    }

    #[test]
    fn in_outline_order_sorts_mirrors_and_backlinks_across_deep_branches() {
        let mut t = Tree::new();
        let p1 = t.create_at(ROOT, 0, "p1");
        let p2 = t.create_at(ROOT, 1, "p2");
        let target = t.create_at(p2, 0, "target");
        let mut refs = Vec::new();
        for i in 0..20 {
            let parent = if i % 2 == 0 { p1 } else { p2 };
            let r = t.create_at(parent, t.children(parent).len(), &format!("ref [t](flowie:{target})"));
            refs.push(r);
        }
        let backlinks = t.backlinks(target);
        // All p1 children appear before p2 children.
        let p1_count = backlinks.iter().filter(|id| t.parent(**id) == p1).count();
        assert!(backlinks[..p1_count].iter().all(|id| t.parent(*id) == p1));
        assert!(backlinks[p1_count..].iter().all(|id| t.parent(*id) == p2));
    }

    #[test]
    fn outline_revision_and_layout_dirty_track_content_vs_structure() {
        let mut t = Tree::new();
        let a = t.create_at(ROOT, 0, "hello");
        let b = t.create_at(ROOT, 1, "world");
        let _ = t.take_layout_dirty();
        let rev0 = t.revision();
        let orev0 = t.outline_revision();

        // Pure text and note edits do not bump `outline_revision`, but mark `layout_dirty`.
        t.set_text(a, "hello updated");
        t.set_note(a, "a note");
        assert!(t.revision() > rev0);
        assert_eq!(t.outline_revision(), orev0);
        assert!(t.has_layout_dirty());
        assert_eq!(t.take_layout_dirty(), vec![a]);
        assert!(!t.has_layout_dirty());

        // Collapse bumps `outline_revision` without dirtying layout if text/note/kind unchanged.
        t.set_collapsed(a, true);
        let orev1 = t.outline_revision();
        assert!(orev1 > orev0);
        assert!(!t.has_layout_dirty());

        // Move / create / delete bump `outline_revision`.
        t.move_to(b, a, 0);
        assert!(t.outline_revision() > orev1);
        let orev2 = t.outline_revision();
        let c = t.create_at(ROOT, 1, "new");
        assert!(t.outline_revision() > orev2);
        assert!(t.take_layout_dirty().contains(&c));
        let orev3 = t.outline_revision();
        t.delete(c);
        assert!(t.outline_revision() > orev3);
    }
}
