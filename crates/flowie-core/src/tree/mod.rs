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
//!
//! Records from several devices can disagree in ways one device never produces, and the
//! derived layer settles them the same way everywhere, without writing anything back
//! (checked by `tests/sync_model.rs`):
//! - **Cycles**: concurrent moves can put A under B and B under A. The view undoes the latest
//!   move in the cycle and shows that node at the top level (`Tree::parent` says where a node
//!   shows; its record keeps the parent it was given).
//! - **Revival**: a deleted subtree comes back when something not deleted was created under it
//!   after the deletion (by a device that hadn't seen it), rather than hide that new content.
//! - **Waiting**: a record whose parent isn't there waits for it, hidden, on load as well as
//!   later, and shows under it once it arrives.

mod change;
mod id;
mod node;
mod ops;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::hlc::{Clocks, Hlc, HlcClock, Reg, ALL_REGS, REMOVED};

pub use change::{Change, Edit, Field, Patch, Value};
pub use id::{virtual_id, NodeId, NodeIdBuildHasher, NodeIdHasher, NodeIdMap, NodeIdSet, ROOT};
pub use node::{now_millis, set_clock, system_millis, BlockKind, Clock, Node, NodeSync};

/// How long a deleted subtree stays in the Trash before it is deleted for good.
pub const TRASH_DAYS: i64 = 30;

/// Most records changed since the last full reindex that [`Tree::recent_records_since`] keeps;
/// each is kept once, at its latest change, so a reader that fell behind patches what changed
/// instead of reading everything again.
const RECENT_RECORDS_CAP: usize = 1 << 16;
static NEXT_TREE_ID: AtomicU64 = AtomicU64::new(1);

#[inline]
fn hash_node_id(id: NodeId) -> u64 {
    let mixed = (id.0 as u64) ^ ((id.0 >> 64) as u64);
    mixed.wrapping_mul(0x9E37_79B9_7F4A_7C15)
}

#[inline]
fn h2_tag(hash: u64) -> u8 {
    ((hash >> 57) as u8) | 0x80
}

/// Dense node storage (`Vec<Node>`) indexed by a compact 5-byte-per-bucket open-addressed
/// `u32` table (1-byte H2 tag + 4-byte slot index, backward-shift deletion, zero tombstones).
#[derive(Debug, Clone, Default)]
struct NodeStore {
    slots: Vec<Node>,
    /// 0 = empty, non-zero = 7-bit H2 tag | 0x80. Length is 0 or a power of two.
    tags: Vec<u8>,
    /// Parallel slot index into `slots` (valid where `tags[b] != 0`).
    indices: Vec<u32>,
}

impl NodeStore {
    #[inline]
    fn len(&self) -> usize {
        self.slots.len()
    }

    fn reserve(&mut self, additional: usize) {
        self.slots.reserve(additional);
        self.ensure_table_for(self.slots.len().saturating_add(additional));
    }

    fn ensure_table_for(&mut self, target_len: usize) {
        let cap = self.tags.len();
        if cap == 0 || target_len.saturating_mul(10) > cap.saturating_mul(7) {
            let min_cap = ((target_len.saturating_mul(10) / 7) + 1).max(16).next_power_of_two();
            if min_cap > cap {
                self.rehash(min_cap);
            }
        }
    }

    fn rehash(&mut self, new_cap: usize) {
        let mut tags = vec![0u8; new_cap];
        let mut indices = vec![0u32; new_cap];
        let mask = new_cap - 1;
        for (idx, node) in self.slots.iter().enumerate() {
            let h = hash_node_id(node.id);
            let tag = h2_tag(h);
            let mut bucket = (h as usize) & mask;
            while tags[bucket] != 0 {
                bucket = (bucket + 1) & mask;
            }
            tags[bucket] = tag;
            indices[bucket] = idx as u32;
        }
        self.tags = tags;
        self.indices = indices;
    }

    #[inline]
    fn find_bucket(&self, id: NodeId) -> Option<(usize, u32)> {
        let cap = self.tags.len();
        if cap == 0 {
            return None;
        }
        let mask = cap - 1;
        let h = hash_node_id(id);
        let tag = h2_tag(h);
        let mut bucket = (h as usize) & mask;
        loop {
            let t = self.tags[bucket];
            if t == 0 {
                return None;
            }
            if t == tag {
                let idx = self.indices[bucket];
                if self.slots[idx as usize].id == id {
                    return Some((bucket, idx));
                }
            }
            bucket = (bucket + 1) & mask;
        }
    }

    #[inline]
    fn get(&self, id: &NodeId) -> Option<&Node> {
        let (_, idx) = self.find_bucket(*id)?;
        Some(&self.slots[idx as usize])
    }

    #[inline]
    fn get_mut(&mut self, id: &NodeId) -> Option<&mut Node> {
        let (_, idx) = self.find_bucket(*id)?;
        Some(&mut self.slots[idx as usize])
    }

    #[inline]
    fn contains_key(&self, id: &NodeId) -> bool {
        self.find_bucket(*id).is_some()
    }

    #[inline]
    fn values(&self) -> std::slice::Iter<'_, Node> {
        self.slots.iter()
    }

    fn insert(&mut self, id: NodeId, node: Node) -> Option<Node> {
        debug_assert_eq!(id, node.id);
        if let Some((_, idx)) = self.find_bucket(id) {
            return Some(std::mem::replace(&mut self.slots[idx as usize], node));
        }
        self.ensure_table_for(self.slots.len() + 1);
        let idx = u32::try_from(self.slots.len()).expect("tree node count exceeds u32::MAX");
        self.slots.push(node);
        let mask = self.tags.len() - 1;
        let h = hash_node_id(id);
        let tag = h2_tag(h);
        let mut bucket = (h as usize) & mask;
        while self.tags[bucket] != 0 {
            bucket = (bucket + 1) & mask;
        }
        self.tags[bucket] = tag;
        self.indices[bucket] = idx;
        None
    }

    fn remove(&mut self, id: &NodeId) -> Option<Node> {
        let (mut hole, idx) = self.find_bucket(*id)?;
        let mask = self.tags.len() - 1;
        let mut cur = (hole + 1) & mask;
        while self.tags[cur] != 0 {
            let c_idx = self.indices[cur];
            let home = (hash_node_id(self.slots[c_idx as usize].id) as usize) & mask;
            if hole.wrapping_sub(home) & mask < cur.wrapping_sub(home) & mask {
                self.tags[hole] = self.tags[cur];
                self.indices[hole] = c_idx;
                hole = cur;
            }
            cur = (cur + 1) & mask;
        }
        self.tags[hole] = 0;

        let last_idx = (self.slots.len() - 1) as u32;
        let moved_bucket = if idx != last_idx {
            let moved_id = self.slots[last_idx as usize].id;
            Some(self.find_bucket(moved_id).expect("moved slot must exist in index").0)
        } else {
            None
        };
        let removed = self.slots.swap_remove(idx as usize);
        if let Some(bucket) = moved_bucket {
            self.indices[bucket] = idx;
        }
        Some(removed)
    }
}

impl std::ops::Index<&NodeId> for NodeStore {
    type Output = Node;

    #[inline]
    fn index(&self, id: &NodeId) -> &Node {
        self.get(id).expect("node id not found in tree")
    }
}

impl treeloom::topology::RecordMap<NodeId> for NodeStore {
    type Record = Node;

    #[inline]
    fn get_record(&self, id: &NodeId) -> Option<&Node> {
        self.get(id)
    }

    #[inline]
    fn contains_record(&self, id: &NodeId) -> bool {
        self.contains_key(id)
    }

    #[inline]
    fn record_count(&self) -> usize {
        self.len()
    }

    fn push_ids_excluding(&self, root: NodeId, out: &mut Vec<NodeId>) {
        out.extend(self.slots.iter().map(|n| n.id).filter(|&id| id != root));
    }

    fn for_each_record(&self, mut f: impl FnMut(NodeId, &Node)) {
        for n in &self.slots {
            f(n.id, n);
        }
    }
}

#[derive(Debug)]
pub struct Tree {
    /// Unique identifier for this `Tree` instance so external caches detect replacements.
    instance_id: u64,
    /// The records layer: every node, reachable or not.
    nodes: NodeStore,
    /// The derived layer.
    index: Index,
    /// Changes since the last `take_journal` (undo grouping).
    journal: Vec<Change>,
    /// Whether `journal` may contain removals or Trash transitions (`journal_removed`).
    journal_has_removals: bool,
    /// Whether `journal` may have multiple changes to the same record (`history::compact`).
    journal_needs_compact: bool,
    /// Node ids changed since the last `take_dirty` (persistence).
    dirty: NodeIdSet,
    /// Nodes whose only unsaved change since `take_dirty` is `collapsed` (disjoint from `dirty`).
    dirty_collapsed: NodeIdMap<bool>,
    /// Bumped on every mutation; lets views cache derived data.
    revision: u64,
    /// Bumped on structural / reachability mutations (untouched by `set_collapsed` or pure content edits).
    structure_rev: u64,
    /// Bumped on any non-fold content or structural mutation (untouched by `set_collapsed`).
    content_rev: u64,
    /// Records modified or reachability-flipped, by the `content_rev` of their latest change
    /// (each once; at most `RECENT_RECORDS_CAP`).
    recent_records: BTreeMap<u64, NodeId>,
    /// Where each record sits in `recent_records`.
    recent_at: NodeIdMap<u64>,
    /// The `content_rev` at which a record with children last moved to another parent.
    recent_reparented: NodeIdMap<u64>,
    /// Minimum `content_rev` baseline for which `recent_records` is still complete.
    recent_floor_rev: u64,
    /// Virtual row id -> real node id (rows inside mirrors).
    virtuals: NodeIdMap<NodeId>,
    /// Stamps every local write (`Node::sync`); see `Tree::set_actor`.
    clock: HlcClock,
    /// Records removed for good, with when: they are never shown again unless written to
    /// later, and a record whose parent is here shows at the top level.
    purged: NodeIdMap<Hlc>,
    /// For the outbox: which synced fields of each record changed since the last
    /// `take_dirty` (`hlc::Reg::bit`s, or `hlc::REMOVED`).
    unsent: NodeIdMap<u16>,
    /// What records from other devices changed since the last `take_remote_changes`.
    remote: RemoteChanges,
    /// How many times the derived layer was rebuilt whole.
    #[cfg(test)]
    reindexes: usize,
}

impl Default for Tree {
    fn default() -> Self {
        Self {
            instance_id: NEXT_TREE_ID.fetch_add(1, Ordering::Relaxed),
            nodes: NodeStore::default(),
            index: Index::default(),
            journal: Vec::new(),
            journal_has_removals: false,
            journal_needs_compact: false,
            dirty: NodeIdSet::default(),
            dirty_collapsed: NodeIdMap::default(),
            revision: 0,
            structure_rev: 0,
            content_rev: 0,
            recent_records: BTreeMap::new(),
            recent_at: NodeIdMap::default(),
            recent_reparented: NodeIdMap::default(),
            recent_floor_rev: 0,
            virtuals: NodeIdMap::default(),
            clock: HlcClock::default(),
            purged: NodeIdMap::default(),
            unsent: NodeIdMap::default(),
            remote: RemoteChanges::default(),
            #[cfg(test)]
            reindexes: 0,
        }
    }
}

/// What records from other devices changed (`Tree::apply_remote`), as the changes a local
/// edit journals, so a view can update only those rows. Kept until taken, up to a bound.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct RemoteChanges {
    /// One change per field that changed, plus creations and removals.
    pub changes: Vec<Change>,
    /// Whether more changed than `changes` says: what settles the tree (children order,
    /// cycles, revivals, reachability) was derived again, or too much came to list. Read
    /// everything again.
    pub resettled: bool,
}

impl RemoteChanges {
    /// Whether nothing changed.
    pub fn is_empty(&self) -> bool {
        self.changes.is_empty() && !self.resettled
    }

    fn note(&mut self, change: impl FnOnce() -> Vec<Change>) {
        if self.resettled {
            return;
        }
        self.changes.extend(change());
        if self.changes.len() > REMOTE_CHANGES_CAP {
            self.resettle();
        }
    }

    fn resettle(&mut self) {
        self.changes = Vec::new();
        self.resettled = true;
    }
}

/// How many remote changes [`RemoteChanges`] lists before it only says "everything".
const REMOTE_CHANGES_CAP: usize = 4096;

/// What changed since the last [`Tree::take_dirty`], for saving.
#[derive(Debug, Default)]
pub struct Dirty {
    /// Records to write as they are now.
    pub upserts: Vec<Node>,
    /// Records whose only change is `collapsed`.
    pub collapsed: Vec<(NodeId, bool)>,
    /// Records removed for good, with the clock of their removal.
    pub removed: Vec<(NodeId, Hlc)>,
    /// What sync has to send: the changed fields of each record (`hlc::Reg::bit`s), or
    /// `hlc::REMOVED`.
    pub unsent: Vec<(NodeId, u16)>,
}

/// A record as another device has it, merged with this one's (`flowie-sync`).
#[derive(Debug, Clone, PartialEq)]
pub enum Remote {
    /// The node exists, as it is now.
    Put(Node),
    /// The node was removed for good then.
    Remove(NodeId, Hlc),
}

impl Dirty {
    pub fn is_empty(&self) -> bool {
        self.upserts.is_empty() && self.collapsed.is_empty() && self.removed.is_empty() && self.unsent.is_empty()
    }
}

/// What is derived from the records: kept in sync by every mutation so lookups never scan
/// the tree, and rebuilt from scratch (`Tree::reindex`) after bulk changes. Never saved.
#[derive(Debug, Default)]
struct Index {
    /// Parent -> every record under it, in the Trash or not, in sibling order (rank, then id).
    children: NodeIdMap<Vec<NodeId>>,
    /// Parent -> sparse live-children override, only populated for parents whose live children
    /// differ from `children` (at least one standing-deleted direct child). Absent parents
    /// inherit `children[parent]` directly.
    live: NodeIdMap<Vec<NodeId>>,
    /// Records the root cannot reach: deleted subtree roots, everything below them, and
    /// records whose parent chain hits a missing record.
    hidden: NodeIdSet,
    /// Records the view shows somewhere other than under their parent: the latest move in a
    /// parent cycle, undone to the top level (`Tree::undo_cycles`). Usually empty.
    moved: NodeIdMap<NodeId>,
    /// Deleted records whose deletion doesn't stand: something not deleted was created under
    /// them afterwards (`Tree::revivals`). Usually empty.
    revived: NodeIdSet,
    /// Reverse indexes over all records: target -> nodes linking to it (`flowie:ID`),
    /// source -> mirrors of it. Readers keep the reachable ones.
    links: NodeIdMap<BTreeSet<NodeId>>,
    mirrors: NodeIdMap<BTreeSet<NodeId>>,
    /// Starred nodes in starred-list order: (star key, id).
    stars: BTreeSet<(String, NodeId)>,
    /// Source nodes (`mirror == ROOT`) whose `text` parses as `{{query …}}`.
    inline_queries: NodeIdSet,
}

impl treeloom::topology::TopologyNode<NodeId> for Node {
    #[inline]
    fn parent(&self) -> NodeId {
        self.parent
    }

    #[inline]
    fn moved_from(&self) -> NodeId {
        self.sync.moved_from
    }

    #[inline]
    fn rank(&self) -> &str {
        &self.rank
    }

    #[inline]
    fn pos_at(&self) -> Hlc {
        self.sync.clocks.get(Reg::Position)
    }

    #[inline]
    fn created_at(&self) -> Hlc {
        self.sync.clocks.created
    }

    #[inline]
    fn deleted_at(&self) -> Option<Hlc> {
        self.deleted_at.map(|_| self.sync.clocks.get(Reg::Deleted))
    }
}

/// Where `id`, listed with `rank`, is in a sibling list sorted by (rank, id): `Ok` where it
/// is, `Err` where it would go.
fn sibling_pos(nodes: &NodeStore, list: &[NodeId], rank: &str, id: NodeId) -> Result<usize, usize> {
    let pos = list.partition_point(|c| (nodes[c].rank.as_str(), *c) < (rank, id));
    if list.get(pos) == Some(&id) {
        Ok(pos)
    } else {
        Err(pos)
    }
}

/// Whether two versions of a record sit in the same place for everything the derived layer
/// settles from them (children order, cycles, revivals, reachability), so replacing one with
/// the other leaves that layer as it is.
fn settles_alike(a: &Node, b: &Node) -> bool {
    use treeloom::topology::TopologyNode;
    a.parent == b.parent
        && a.rank == b.rank
        && a.created == b.created
        && a.deleted_at == b.deleted_at
        && a.moved_from() == b.moved_from()
        && a.pos_at() == b.pos_at()
        && a.created_at() == b.created_at()
        && a.deleted_at() == b.deleted_at()
}

/// Internal link targets (`flowie:ID`) in a node's text and note.
fn link_targets(node: &Node) -> NodeIdSet {
    let mut out = NodeIdSet::default();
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

impl Index {
    #[inline]
    pub(super) fn live_children(&self, parent: NodeId) -> &[NodeId] {
        if !self.live.is_empty() {
            if let Some(list) = self.live.get(&parent) {
                return list.as_slice();
            }
        }
        self.children.get(&parent).map(Vec::as_slice).unwrap_or(&[])
    }

    /// Add (`add`) or remove a node's entries in the reverse indexes.
    fn apply(&mut self, node: &Node, add: bool) {
        if node.id == ROOT {
            return;
        }
        if !node.star.is_empty() {
            let key = (node.star.clone(), node.id);
            if add {
                self.stars.insert(key);
            } else {
                self.stars.remove(&key);
            }
        }
        let edit = |map: &mut NodeIdMap<BTreeSet<NodeId>>, key: NodeId| {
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
            edit(&mut self.links, target);
        }
        if node.mirror != ROOT {
            edit(&mut self.mirrors, node.mirror);
        } else if node.text.contains("{{") && crate::markup::parse_inline_query(&node.text).is_some() {
            if add {
                self.inline_queries.insert(node.id);
            } else {
                self.inline_queries.remove(&node.id);
            }
        }
    }
}

/// Scoped batch inserter for bulk imports/pastes (`Tree::insert_batch`).
///
/// Inserts brand-new nodes under live parents without repeating `sort_siblings` and
/// `relist` per child, then sorts and relists each touched parent once on completion.
pub(crate) struct BatchInserter<'a> {
    tree: &'a mut Tree,
    now: i64,
    touched_parents: NodeIdSet,
    inserted: usize,
}

impl BatchInserter<'_> {
    #[inline]
    pub(crate) fn now(&self) -> i64 {
        self.now
    }

    #[inline]
    pub(crate) fn contains(&self, id: NodeId) -> bool {
        self.tree.contains(id)
    }

    #[inline]
    pub(crate) fn alloc_id(&mut self) -> NodeId {
        self.tree.alloc_id()
    }

    pub(crate) fn put(&mut self, mut node: Node) {
        assert!(node.id != ROOT, "the root is immutable");
        let id = node.id;
        let parent = node.parent;
        // A new record under a shown parent ends no deletion above it and joins no cycle.
        let fast = node.deleted_at.is_none()
            && !self.tree.nodes.contains_key(&id)
            && !self.tree.purged.contains_key(&id)
            && !self.tree.is_hidden(parent)
            && self.tree.nodes.contains_key(&parent)
            && self.tree.index.children.get(&id).is_none_or(|c| c.is_empty());
        if !fast {
            self.flush_touched();
            self.tree.put(node);
            return;
        }
        let at = self.tree.clock.tick(self.now);
        node.sync.clocks = Clocks::new(at);
        node.sync.moved_from = parent;
        self.tree.unsent.insert(id, ALL_REGS);
        self.tree.index.apply(&node, true);
        if !self.tree.journal.is_empty() {
            self.tree.journal_needs_compact = true;
        }
        self.tree.journal.push(Change { id, edit: Edit::Create { parent } });
        if !self.tree.dirty_collapsed.is_empty() {
            self.tree.dirty_collapsed.remove(&id);
        }
        self.tree.dirty.insert(id);
        self.tree.index.children.entry(parent).or_default().push(id);
        self.touched_parents.insert(parent);
        self.tree.nodes.insert(id, node);
        self.tree.revision += 1;
        self.tree.structure_rev += 1;
        if self.inserted < RECENT_RECORDS_CAP {
            self.tree.record_recent(id);
        } else if self.inserted == RECENT_RECORDS_CAP {
            self.tree.reset_recent_records();
        }
        self.inserted += 1;
    }

    fn flush_touched(&mut self) {
        if self.touched_parents.is_empty() {
            return;
        }
        let all_live = self.tree.index.hidden.is_empty();
        for parent in self.touched_parents.drain() {
            if let Some(list) = self.tree.index.children.get_mut(&parent) {
                treeloom::topology::sort_siblings(&self.tree.nodes, list);
                if all_live {
                    if !self.tree.index.live.is_empty() {
                        self.tree.index.live.remove(&parent);
                    }
                    continue;
                }
            }
            self.tree.relist(parent);
        }
    }
}

impl Tree {
    pub fn new() -> Self {
        let mut tree = Tree::default();
        tree.nodes.insert(ROOT, Node::new(ROOT, ROOT, String::new()));
        tree.index.children.insert(ROOT, Vec::new());
        tree
    }

    /// Build from loaded nodes (any order). Nothing is rewritten: records whose parent is
    /// missing wait for it, and parent cycles are settled in the view (see the module docs).
    pub fn from_nodes(nodes: impl IntoIterator<Item = Node>) -> Self {
        Self::from_nodes_with_purged(nodes, std::iter::empty())
    }

    /// Build from loaded nodes and purged tombstones in a single topology pass.
    pub fn from_nodes_with_purged(nodes: impl IntoIterator<Item = Node>, purged: impl IntoIterator<Item = (NodeId, Hlc)>) -> Self {
        let mut tree = Tree::new();
        let nodes = nodes.into_iter();
        let (lo, _) = nodes.size_hint();
        if lo > 0 {
            tree.nodes.reserve(lo);
        }
        for n in nodes {
            if n.id != ROOT {
                tree.nodes.insert(n.id, n);
            }
        }
        let purged = purged.into_iter();
        let (plo, _) = purged.size_hint();
        if plo > 0 {
            tree.purged.reserve(plo);
        }
        for (id, at) in purged {
            tree.purged.insert(id, at);
        }
        let latest_node = tree.nodes.values().map(|n| n.sync.clocks.max()).max().unwrap_or_default();
        let latest_purged = tree.purged.values().copied().max().unwrap_or_default();
        tree.clock.observe(latest_node.max(latest_purged));
        tree.reindex();
        if tree.repair_ranks() {
            tree.reindex();
        }
        for n in tree.nodes.values() {
            tree.index.apply(n, true);
        }
        tree
    }

    /// Run a bulk-insert session that pre-reserves storage and defers sibling sorting and
    /// `relist` to once per affected parent.
    pub(crate) fn insert_batch<R>(&mut self, expected: usize, f: impl FnOnce(&mut BatchInserter<'_>) -> R) -> R {
        if expected > 0 {
            self.nodes.reserve(expected);
            self.dirty.reserve(expected);
            self.unsent.reserve(expected);
            self.journal.reserve(expected);
        }
        let now = now_millis();
        let mut inserter = BatchInserter { tree: self, now, touched_parents: NodeIdSet::default(), inserted: 0 };
        let result = f(&mut inserter);
        inserter.flush_touched();
        result
    }

    /// Who writes through this tree: its process's actor id, stamped
    /// in the clock of every field it writes. 0 (the default) is for trees that never sync.
    pub fn set_actor(&mut self, actor: u64) {
        self.clock.set_actor(actor);
    }

    /// A clock for a write outside the records (a synced preference), later than any so far.
    pub fn tick(&mut self) -> Hlc {
        self.clock.tick(now_millis())
    }

    /// Catch up with a clock seen from another device outside the records.
    pub fn observe(&mut self, at: Hlc) {
        self.clock.observe(at);
    }

    /// Stamp a local write that takes a record from `before` (None: new) to `node`: the
    /// fields it changes get a new clock, and a move remembers the parent it left.
    fn stamp(&mut self, before: Option<&Node>, node: &mut Node) {
        match before {
            None => {
                let at = self.clock.tick(now_millis());
                node.sync.clocks = Clocks::new(at);
                node.sync.moved_from = node.parent;
                self.unsent.insert(node.id, ALL_REGS);
                self.purged.remove(&node.id);
            }
            Some(b) => {
                let regs = change::changed_regs(b, node);
                if regs.is_empty() {
                    return;
                }
                let at = self.clock.tick(now_millis());
                let unsent = self.unsent.entry(node.id).or_default();
                for reg in regs {
                    node.sync.clocks.set(reg, at);
                    *unsent = (*unsent & !REMOVED) | reg.bit();
                }
                if b.parent != node.parent {
                    node.sync.moved_from = b.parent;
                }
            }
        }
    }

    /// Where the view shows `node`: under its parent, unless that closes a cycle or its
    /// missing parent was purged.
    fn view_parent(&self, node: &Node) -> NodeId {
        treeloom::topology::settled_parent_raw(&self.nodes, &self.purged, &self.index.moved, ROOT, node.id, node.parent)
    }

    /// The records removed for good that this tree knows of (loaded from the database), with
    /// when they were removed. Records under them show at the top level.
    pub fn set_purged(&mut self, purged: impl IntoIterator<Item = (NodeId, Hlc)>) {
        let was_empty = self.purged.is_empty();
        self.purged = purged.into_iter().collect();
        if let Some(latest) = self.purged.values().max() {
            self.clock.observe(*latest);
        }
        if !(was_empty && self.purged.is_empty()) {
            self.reindex();
        }
    }

    /// Every record this tree knows was removed for good, with when.
    pub fn purged(&self) -> impl Iterator<Item = (NodeId, Hlc)> + '_ {
        self.purged.iter().map(|(id, at)| (*id, *at))
    }

    /// When `id` was removed for good, if this tree knows it was.
    pub fn removed_at(&self, id: NodeId) -> Option<Hlc> {
        self.purged.get(&id).copied()
    }

    /// Take records from another device, already merged with this tree's (`flowie-sync`).
    /// Unlike a local edit, this is no undo step and nothing to send: the records are saved
    /// as they are, and this tree's clock only catches up with theirs. The view is derived
    /// again once for the whole batch, and only when a record moved, came, went or changed
    /// what settles it: text, notes and other fields of a record already here leave it as it
    /// is. Returns the ids whose record changed.
    pub fn apply_remote(&mut self, records: impl IntoIterator<Item = Remote>) -> Vec<NodeId> {
        let mut changed = Vec::new();
        // A tombstone for a record this tree never had still changes what shows: records
        // waiting for it go to the top level.
        let mut rederive = false;
        // Records whose own record didn't change move too (they waited for a record now
        // removed for good): the changes listed can't say where.
        let mut moves_others = false;
        // Records placed one by one, already in the recent window.
        let mut placed = NodeIdSet::default();
        for record in records {
            match record {
                Remote::Put(node) => {
                    if node.id == ROOT {
                        continue;
                    }
                    self.clock.observe(node.sync.clocks.max());
                    let id = node.id;
                    let old = self.nodes.get(&id).cloned();
                    if old.as_ref() == Some(&node) {
                        continue;
                    }
                    let revived = self.purged.remove(&id).is_some();
                    moves_others |= revived;
                    let alike = !revived && old.as_ref().is_some_and(|old| settles_alike(old, &node));
                    let alone = !alike && !revived && !rederive && self.places_alone(old.as_ref(), &node);
                    rederive |= !alike && !alone;
                    self.remote.note(|| match &old {
                        Some(old) => Change::diff(old, &node),
                        None => vec![Change { id, edit: Edit::Create { parent: node.parent } }],
                    });
                    self.sync_index(old.as_ref(), Some(&node));
                    self.dirty_collapsed.remove(&id);
                    self.dirty.insert(id);
                    changed.push(id);
                    if alone {
                        self.place(old.as_ref(), node);
                        placed.insert(id);
                    } else {
                        self.nodes.insert(id, node);
                    }
                }
                Remote::Remove(id, at) => {
                    self.clock.observe(at);
                    let at = self.purged.get(&id).map_or(at, |known| (*known).max(at));
                    rederive |= self.purged.insert(id, at).is_none();
                    moves_others |= self.index.children.get(&id).is_some_and(|kids| !kids.is_empty());
                    if let Some(old) = self.nodes.remove(&id) {
                        self.sync_index(Some(&old), None);
                        self.dirty_collapsed.remove(&id);
                        self.dirty.insert(id);
                        changed.push(id);
                        rederive = true;
                        self.remote.note(|| vec![Change { id, edit: Edit::Remove(Box::new(old)) }]);
                    }
                }
            }
        }
        if rederive {
            let listable = !moves_others && !self.remote.resettled && self.index.moved.is_empty() && self.index.revived.is_empty();
            let hidden_before = listable.then(|| self.index.hidden.clone());
            self.reindex();
            if !hidden_before.is_some_and(|before| self.settled_alone(&before, &changed)) {
                self.remote.resettle();
            }
        } else {
            for &id in changed.iter().filter(|id| !placed.contains(id)) {
                self.record_recent(id);
            }
        }
        if rederive || !changed.is_empty() {
            self.revision += 1;
        }
        changed
    }

    /// Whether a record from another device can be placed by itself (`place`): a new record,
    /// or a move of one that stays in the outline, under a parent that shows, away from
    /// cycles and without taking records from under a revival. Deletions coming and going
    /// stay with `reindex`: their clocks can be older than what was created below them.
    fn places_alone(&self, before: Option<&Node>, after: &Node) -> bool {
        use treeloom::topology::TopologyNode;
        let shown = self.nodes.contains_key(&after.parent) && !self.index.hidden.contains(&after.parent);
        if !shown || after.deleted_at.is_some() || self.touches_cycles(after.id) || self.touches_cycles(after.parent) {
            return false;
        }
        let Some(before) = before else {
            // Records that waited for it come into the outline with it, as they are.
            return true;
        };
        before.deleted_at.is_none()
            && before.created == after.created
            && before.created_at() == after.created_at()
            && !self.index.hidden.contains(&after.id)
            && (before.parent == after.parent || (!self.closes_cycle(after) && !self.under_revival(self.view_parent(before))))
    }

    /// After a `reindex` for remote records: whether everything it settled differently from
    /// `hidden_before` is at or below one of the `changed` records, so their own changes say
    /// which rows came and went. A cycle or a revival standing moves records whose own record
    /// didn't change.
    fn settled_alone(&self, hidden_before: &NodeIdSet, changed: &[NodeId]) -> bool {
        if !self.index.moved.is_empty() || !self.index.revived.is_empty() {
            return false;
        }
        let changed: NodeIdSet = changed.iter().copied().collect();
        let below_changed = |id: NodeId| {
            let mut cur = id;
            for _ in 0..4096 {
                if changed.contains(&cur) {
                    return true;
                }
                match self.nodes.get(&cur) {
                    Some(node) if cur != ROOT => cur = node.parent,
                    _ => return false,
                }
            }
            false
        };
        hidden_before
            .symmetric_difference(&self.index.hidden)
            .take(REMOTE_CHANGES_CAP + 1)
            .enumerate()
            .all(|(ix, &id)| ix < REMOTE_CHANGES_CAP && below_changed(id))
    }

    /// What records from other devices changed since the last call (`apply_remote`).
    pub fn take_remote_changes(&mut self) -> RemoteChanges {
        std::mem::take(&mut self.remote)
    }

    /// Remove `id`'s record for good, remembering when (for sync, and for the records under
    /// it). Indexes are the caller's to update.
    fn tombstone(&mut self, id: NodeId) -> Option<Node> {
        let node = self.nodes.remove(&id)?;
        let at = self.clock.tick(now_millis());
        self.purged.insert(id, at);
        self.unsent.insert(id, REMOVED);
        self.dirty_collapsed.remove(&id);
        self.dirty.insert(id);
        Some(node)
    }

    /// Whether `node` is the root of a deletion that stands (deleted, and not revived).
    fn is_deleted(&self, node: &Node) -> bool {
        node.deleted_at.is_some() && !self.index.revived.contains(&node.id)
    }

    /// Add (`add`) or remove a node's entries in the reverse indexes.
    fn index(&mut self, node: &Node, add: bool) {
        self.index.apply(node, add);
    }

    /// True when at least one reachable record in the outline has `{{query …}}` text.
    #[inline]
    pub fn has_inline_queries(&self) -> bool {
        self.inline_query_sources().next().is_some()
    }

    /// True when at least one record in the outline is a mirror (`mirror != ROOT`).
    #[inline]
    pub fn has_mirrors(&self) -> bool {
        !self.index.mirrors.is_empty()
    }

    /// Whether a reachable mirror sits at `id` or below it, so rows under `id` can show a
    /// mirror's virtual rows. Answers `true` past a bound of mirrors, rather than walk up
    /// from each of them.
    pub fn has_mirror_within(&self, id: NodeId) -> bool {
        const BOUND: usize = 256;
        if self.index.mirrors.is_empty() {
            return false;
        }
        let id = self.resolve(id);
        let mut checked = 0;
        for &mirror in self.index.mirrors.values().flatten() {
            checked += 1;
            if checked > BOUND {
                return true;
            }
            if self.contains(mirror) && (mirror == id || self.is_ancestor(id, mirror)) {
                return true;
            }
        }
        false
    }

    /// Reachable source node IDs whose `text` parses as `{{query …}}`.
    pub fn inline_query_sources(&self) -> impl Iterator<Item = NodeId> + '_ {
        let has_hidden = !self.index.hidden.is_empty();
        self.index.inline_queries.iter().copied().filter(move |id| !has_hidden || !self.index.hidden.contains(id))
    }

    /// Whether `id` (including mirrors or virtual rows) is an active inline query row.
    #[inline]
    pub fn is_inline_query(&self, id: NodeId) -> bool {
        if self.index.inline_queries.is_empty() || !self.contains(id) {
            return false;
        }
        let src = self.source(id);
        if self.node(src).kind == BlockKind::Code {
            return false;
        }
        self.index.inline_queries.contains(&src)
    }

    /// Re-index after `before` became `after` (skips the parse when the
    /// indexed fields did not change, e.g. a move or a fold).
    fn sync_index(&mut self, before: Option<&Node>, after: Option<&Node>) {
        if let (Some(b), Some(a)) = (before, after) {
            if b.text == a.text && b.note == a.note && b.mirror == a.mirror {
                if b.star != a.star {
                    self.index.stars.remove(&(b.star.clone(), b.id));
                    if !a.star.is_empty() {
                        self.index.stars.insert((a.star.clone(), a.id));
                    }
                }
                return;
            }
        }
        if let Some(b) = before {
            self.index(b, false);
        }
        if let Some(a) = after {
            self.index(a, true);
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
                let mut path = Vec::new();
                let mut n = id;
                while n != ROOT {
                    let Some(node) = self.nodes.get(&n) else { break };
                    let parent = self.view_parent(node);
                    path.push(self.children(parent).iter().position(|c| *c == n).unwrap_or(usize::MAX));
                    n = parent;
                }
                path.reverse();
                path
            });
        }
        ids
    }

    /// Defensive: give fresh keys to sibling lists holding a malformed rank
    /// (bad data; the editor never writes one), keeping their order. True if any changed.
    fn repair_ranks(&mut self) -> bool {
        let broken: Vec<NodeId> = self
            .index
            .children
            .iter()
            .filter(|(_, list)| list.iter().any(|c| !crate::rank::is_valid(&self.nodes[c].rank)))
            .map(|(parent, _)| *parent)
            .collect();
        let repaired = !broken.is_empty();
        for parent in broken {
            let list = self.index.children[&parent].clone();
            for (id, rank) in list.iter().zip(crate::rank::n_between(None, None, list.len())) {
                self.nodes.get_mut(id).unwrap().rank = rank;
                self.dirty_collapsed.remove(id);
                self.dirty.insert(*id);
            }
        }
        repaired
    }

    /// Whether giving `node` its parent would put it below itself.
    fn closes_cycle(&self, node: &Node) -> bool {
        treeloom::topology::closes_cycle(&self.nodes, &self.purged, &self.index.moved, ROOT, node.id, node.parent)
    }

    /// Whether the records put `id` out of the root's reach, given what is already derived
    /// for its parent. The root is always reachable.
    fn derive_hidden(&self, id: NodeId) -> bool {
        let Some(node) = self.nodes.get(&id) else { return true };
        let parent = self.view_parent(node);
        id != ROOT && (self.is_deleted(node) || !self.nodes.contains_key(&parent) || self.index.hidden.contains(&parent))
    }

    /// Re-derive `parent`'s sparse live-children override from its records.
    fn relist(&mut self, parent: NodeId) {
        let Some(kids) = self.index.children.get(&parent) else {
            self.index.live.remove(&parent);
            return;
        };
        let is_live = |c: &NodeId| self.nodes.get(c).is_some_and(|n| !self.is_deleted(n));
        if kids.iter().any(|c| !is_live(c)) {
            let live: Vec<NodeId> = kids.iter().copied().filter(is_live).collect();
            self.index.live.insert(parent, live);
        } else {
            self.index.live.remove(&parent);
        }
    }

    /// Re-derive the reachability of `id` after its record changed, and of the records below
    /// it wherever that changes theirs. `force` walks below `id` even if its own did not
    /// change (a new record can adopt records that were waiting for their parent).
    fn update_reach(&mut self, id: NodeId, force: bool) {
        let mut stack = vec![(id, force)];
        let mut flipped = 0usize;
        while let Some((cur, force)) = stack.pop() {
            let hide = self.derive_hidden(cur);
            let changed = if hide { self.index.hidden.insert(cur) } else { self.index.hidden.remove(&cur) };
            if changed {
                flipped += 1;
                if flipped <= RECENT_RECORDS_CAP {
                    self.record_recent(cur);
                }
            }
            if changed || force {
                stack.extend(self.index.children.get(&cur).into_iter().flatten().map(|&c| (c, false)));
            }
        }
        if flipped > RECENT_RECORDS_CAP {
            self.reset_recent_records();
        }
    }

    fn record_recent(&mut self, id: NodeId) {
        self.record_recent_with_flag(id, false);
    }

    fn record_recent_with_flag(&mut self, id: NodeId, reparented_subtree: bool) {
        self.content_rev += 1;
        let rev = self.content_rev;
        if reparented_subtree {
            self.recent_reparented.insert(id, rev);
        }
        if let Some(old) = self.recent_at.insert(id, rev) {
            self.recent_records.remove(&old);
        } else if self.recent_records.len() == RECENT_RECORDS_CAP {
            if let Some((evicted_rev, evicted)) = self.recent_records.pop_first() {
                self.recent_at.remove(&evicted);
                self.recent_reparented.remove(&evicted);
                self.recent_floor_rev = evicted_rev;
            }
        }
        self.recent_records.insert(rev, id);
    }

    fn reset_recent_records(&mut self) {
        self.content_rev += 1;
        self.recent_records.clear();
        self.recent_at.clear();
        self.recent_reparented.clear();
        self.recent_floor_rev = self.content_rev;
    }

    /// Number of reachable nodes (not counting the root).
    pub fn len(&self) -> usize {
        self.nodes.len() - 1 - self.index.hidden.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[inline]
    pub fn instance_id(&self) -> u64 {
        self.instance_id
    }

    #[inline]
    pub fn revision(&self) -> u64 {
        self.revision
    }

    #[inline]
    pub fn structure_rev(&self) -> u64 {
        self.structure_rev
    }

    #[inline]
    pub fn content_rev(&self) -> u64 {
        self.content_rev
    }

    /// Records modified or reachability-flipped since `since_content_rev` when incremental
    /// replay is still complete. Returns `None` if `recent_records` overflowed or a full
    /// reindex invalidated the window.
    pub fn recent_records_since(&self, since_content_rev: u64) -> Option<impl Iterator<Item = NodeId> + '_> {
        self.recent_records_with_subtree_flag_since(since_content_rev).map(|it| it.map(|(id, _)| id))
    }

    /// Like [`Self::recent_records_since`], also yielding `true` when the record is a non-leaf
    /// node moved to a different parent (so its descendants' depths changed).
    pub fn recent_records_with_subtree_flag_since(&self, since_content_rev: u64) -> Option<impl Iterator<Item = (NodeId, bool)> + '_> {
        (since_content_rev >= self.recent_floor_rev && since_content_rev <= self.content_rev).then(|| {
            self.recent_records
                .range(since_content_rev + 1..)
                .map(move |(_, &id)| (id, self.recent_reparented.get(&id).is_some_and(|&rev| rev > since_content_rev)))
        })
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
            self.virtuals.retain(|_, real| self.nodes.contains_key(real));
        }
    }

    #[inline]
    fn is_hidden(&self, id: NodeId) -> bool {
        !self.index.hidden.is_empty() && self.index.hidden.contains(&id)
    }

    /// A reachable node.
    #[inline]
    pub fn get(&self, id: NodeId) -> Option<&Node> {
        let id = self.resolve(id);
        if self.is_hidden(id) {
            return None;
        }
        self.nodes.get(&id)
    }

    /// The record of `id`, reachable or not. Panics if there is none.
    #[inline]
    pub fn node(&self, id: NodeId) -> &Node {
        &self.nodes[&self.resolve(id)]
    }

    /// Whether `id` is a node the root can reach.
    #[inline]
    pub fn contains(&self, id: NodeId) -> bool {
        let id = self.resolve(id);
        !self.is_hidden(id) && self.nodes.contains_key(&id)
    }

    /// Every reachable node except the root, in no particular order.
    pub fn nodes(&self) -> impl Iterator<Item = &Node> {
        let has_hidden = !self.index.hidden.is_empty();
        self.nodes.values().filter(move |n| n.id != ROOT && (!has_hidden || !self.index.hidden.contains(&n.id)))
    }

    /// The record of `id`, reachable or not.
    #[inline]
    pub fn record(&self, id: NodeId) -> Option<&Node> {
        self.nodes.get(&self.resolve(id))
    }

    /// Whether there is a record for `id`, reachable or not.
    #[inline]
    pub fn has_record(&self, id: NodeId) -> bool {
        self.nodes.contains_key(&self.resolve(id))
    }

    /// Every record except the root, reachable or not, in no particular order.
    pub fn records(&self) -> impl Iterator<Item = &Node> {
        self.nodes.values().filter(|n| n.id != ROOT)
    }

    /// Reachable starred nodes, in starred-list order (star key, then id). A star on a
    /// record the root can't reach stays on the record and counts again once it is back.
    pub fn starred(&self) -> impl Iterator<Item = NodeId> + '_ {
        let has_hidden = !self.index.hidden.is_empty();
        self.index.stars.iter().map(|(_, id)| *id).filter(move |id| !has_hidden || !self.index.hidden.contains(id))
    }

    pub fn is_starred(&self, id: NodeId) -> bool {
        self.get(id).is_some_and(|n| !n.star.is_empty())
    }

    /// The children of a reachable node, in order (none for one the root can't reach).
    #[inline]
    pub fn children(&self, id: NodeId) -> &[NodeId] {
        let id = self.resolve(id);
        if self.is_hidden(id) {
            return &[];
        }
        self.index.live_children(id)
    }

    /// The record of a known-real `id`, without virtual resolution.
    #[inline]
    pub(crate) fn node_real(&self, real: NodeId) -> &Node {
        &self.nodes[&real]
    }

    /// Live children of a known-reachable real `id`.
    #[inline]
    pub(crate) fn children_unchecked(&self, real: NodeId) -> &[NodeId] {
        self.index.live_children(real)
    }

    /// Fast live-children check for a known-reachable real node (`OutlineCursor`).
    #[inline]
    pub(crate) fn has_children_unchecked(&self, id: NodeId) -> bool {
        !self.index.live_children(id).is_empty()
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

    /// Bring a subtree back from the Trash: clear its root's `deleted_at`. If the parent it
    /// shows under is not in the outline any more (in the Trash itself, or gone), it goes to
    /// the end of the top level. Recorded like any edit. False if `id` is not in the Trash
    /// (a revived deletion isn't).
    pub fn untrash(&mut self, id: NodeId) -> bool {
        let id = self.resolve(id);
        let Some(node) = self.nodes.get(&id).filter(|n| self.is_deleted(n)) else { return false };
        let mut node = node.clone();
        node.deleted_at = None;
        if !self.contains(self.view_parent(&node)) {
            node.rank = self.rank_at(ROOT, self.children(ROOT).len());
            node.parent = ROOT;
        }
        self.put(node);
        true
    }

    /// The Trash: roots of deleted subtrees (deletions that stand), most recently deleted
    /// first. One with another standing deletion above it, up to the root or to a missing
    /// record it waits for, isn't listed: it is part of that entry, and becomes an entry of its
    /// own when the outer one is restored.
    pub fn trashed(&self) -> Vec<NodeId> {
        let mut roots: Vec<(i64, NodeId)> = self
            .nodes
            .values()
            .filter(|n| {
                treeloom::topology::is_outermost_deletion(
                    &self.nodes,
                    &self.purged,
                    &self.index.moved,
                    &self.index.hidden,
                    &self.index.revived,
                    ROOT,
                    n.id,
                )
            })
            .filter_map(|n| Some((n.deleted_at?, n.id)))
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
        treeloom::topology::trashed_subtree(&self.nodes, &self.index.children, &self.index.revived, id)
    }

    /// Delete the subtree at `id` (which must be in the Trash) for good, with every record
    /// below it: they are removed and saved as deletes, but not recorded for undo. Returns
    /// the removed ids, for `History::forget`.
    pub fn purge(&mut self, id: NodeId) -> Vec<NodeId> {
        let id = self.resolve(id);
        let Some(root_node) = self.nodes.get(&id).filter(|n| self.is_deleted(n)) else {
            return Vec::new();
        };
        let root_parent = self.view_parent(root_node);
        let mut ids = Vec::new();
        let mut stack = vec![id];
        while let Some(n) = stack.pop() {
            ids.push(n);
            stack.extend(self.index.children.get(&n).into_iter().flatten().copied());
        }
        // A standing deletion counts for nothing above it: only a cycle settled through the
        // records going settles anew.
        let incremental = self.index.moved.is_empty() || {
            let going: NodeIdSet = ids.iter().copied().collect();
            !self.index.moved.iter().any(|(id, to)| {
                going.contains(id)
                    || going.contains(to)
                    || self.nodes.get(id).is_some_and(|n| going.contains(&n.parent) || going.contains(&n.sync.moved_from))
            })
        };
        if incremental {
            if let Some(list) = self.index.children.get_mut(&root_parent) {
                if list.len() > 32 {
                    let target_rank = self.nodes[&id].rank.as_str();
                    if let Ok(pos) = list.binary_search_by(|&c| (self.nodes[&c].rank.as_str(), c).cmp(&(target_rank, id))) {
                        list.remove(pos);
                    } else {
                        list.retain(|c| *c != id);
                    }
                } else {
                    list.retain(|c| *c != id);
                }
                if list.is_empty() && root_parent != ROOT {
                    self.index.children.remove(&root_parent);
                }
            }
            debug_assert!(!self.index.live_children(root_parent).contains(&id));
            self.relist(root_parent);
        }
        let now = now_millis();
        self.purged.reserve(ids.len());
        self.unsent.reserve(ids.len());
        self.dirty.reserve(ids.len());
        let has_dirty_collapsed = !self.dirty_collapsed.is_empty();
        for &n in ids.iter().rev() {
            let Some(node) = self.nodes.remove(&n) else { continue };
            let at = self.clock.tick(now);
            self.purged.insert(n, at);
            self.unsent.insert(n, REMOVED);
            if has_dirty_collapsed {
                self.dirty_collapsed.remove(&n);
            }
            self.dirty.insert(n);
            self.index.apply(&node, false);
            self.index.revived.remove(&n);
            self.index.hidden.remove(&n);
            self.index.children.remove(&n);
            self.index.live.remove(&n);
        }
        if !self.journal.is_empty() {
            let gone: NodeIdSet = ids.iter().copied().collect();
            self.journal.retain(|c| !gone.contains(&c.id));
            if self.journal.is_empty() {
                self.journal_has_removals = false;
                self.journal_needs_compact = false;
            }
        }
        self.revision += ids.len() as u64;
        if incremental {
            self.structure_rev += 1;
            if ids.len() <= RECENT_RECORDS_CAP {
                for &n in &ids {
                    self.record_recent(n);
                }
            } else {
                self.reset_recent_records();
            }
        } else {
            self.reindex();
        }
        ids
    }

    /// Delete for good every Trash entry older than `TRASH_DAYS` at `now`. Returns the
    /// removed ids.
    pub fn purge_expired(&mut self, now: i64) -> Vec<NodeId> {
        let cutoff = now - TRASH_DAYS * 86_400_000;
        let expired: Vec<NodeId> =
            self.nodes.values().filter(|n| self.is_deleted(n) && n.deleted_at.is_some_and(|at| at < cutoff)).map(|n| n.id).collect();
        expired.into_iter().flat_map(|id| self.purge(id)).collect()
    }

    #[inline]
    pub fn has_children(&self, id: NodeId) -> bool {
        !self.children(id).is_empty()
    }

    /// Where `id` shows: its record's parent, unless the view moved it to break a cycle.
    pub fn parent(&self, id: NodeId) -> NodeId {
        self.nodes.get(&self.resolve(id)).map(|n| self.view_parent(n)).unwrap_or(ROOT)
    }

    pub fn index_in_parent(&self, id: NodeId) -> usize {
        let id = self.resolve(id);
        let Some(node) = self.nodes.get(&id) else { return 0 };
        let parent = self.view_parent(node);
        let sibs = self.children(parent);
        if sibs.len() <= 32 {
            sibs.iter().position(|&c| c == id).unwrap_or(0)
        } else {
            sibs.binary_search_by(|&c| (self.node_real(c).rank.as_str(), c).cmp(&(node.rank.as_str(), id))).unwrap_or(0)
        }
    }

    pub fn prev_sibling(&self, id: NodeId) -> Option<NodeId> {
        let i = self.index_in_parent(id);
        (i > 0).then(|| self.children(self.parent(id))[i - 1])
    }

    pub fn next_sibling(&self, id: NodeId) -> Option<NodeId> {
        let siblings = self.children(self.parent(id));
        let i = self.index_in_parent(id);
        siblings.get(i + 1).copied()
    }

    /// Ancestors from the root (exclusive) down to the parent of `id`.
    pub fn ancestors(&self, id: NodeId) -> Vec<NodeId> {
        let mut out = Vec::new();
        let mut cur = self.parent(id);
        while cur != ROOT && self.contains(cur) {
            out.push(cur);
            cur = self.parent(cur);
        }
        out.reverse();
        out
    }

    pub fn is_ancestor(&self, ancestor: NodeId, id: NodeId) -> bool {
        let ancestor = self.resolve(ancestor);
        let mut id = self.resolve(id);
        while id != ROOT {
            id = self.parent(id);
            if id == ancestor {
                return true;
            }
        }
        false
    }

    /// Depth-first ids of the subtree below `id` (exclusive).
    pub fn descendants(&self, id: NodeId) -> Vec<NodeId> {
        let mut out = Vec::new();
        let mut stack: Vec<NodeId> = self.children(id).iter().rev().copied().collect();
        while let Some(n) = stack.pop() {
            out.push(n);
            stack.extend(self.children(n).iter().rev().copied());
        }
        out
    }

    /// A new id no node in this tree has.
    pub fn alloc_id(&mut self) -> NodeId {
        loop {
            let id = NodeId::random();
            if !self.nodes.contains_key(&id) {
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
        // Read outwards from `index`, normally just the two neighbours: collecting every
        // sibling's rank made each create and move under a wide parent O(children).
        let kids = self.children(parent);
        let skip = exclude.and_then(|e| self.nodes.get(&e).and_then(|n| sibling_pos(&self.nodes, kids, &n.rank, e).ok()));
        let len = kids.len() - usize::from(skip.is_some());
        let at = |i: usize| self.nodes[&kids[if skip.is_some_and(|s| i >= s) { i + 1 } else { i }]].rank.as_str();
        let index = index.min(len);
        let valid = |r: &&str| crate::rank::is_valid(r);
        let before = (0..index).rev().map(at).find(valid);
        let after = (index..len).map(at).filter(valid).find(|r| before.is_none_or(|b| b < *r));
        (before, after)
    }

    /// Insert or replace a node, keeping the children index sorted and recording the change.
    pub fn put(&mut self, mut node: Node) {
        assert!(node.id != ROOT, "the root is immutable");
        let before = self.nodes.get(&node.id).cloned();
        if before.as_ref() == Some(&node) {
            return;
        }
        if let Some(b) = &before {
            if b.text != node.text || b.note != node.note || b.completed != node.completed || b.kind != node.kind || b.image != node.image {
                node.modified = now_millis();
            }
        }
        let full = self.needs_reindex(before.as_ref(), &node);
        self.stamp(before.as_ref(), &mut node);
        let id = node.id;
        self.sync_index(before.as_ref(), Some(&node));
        self.journal_put(before.as_ref(), &node);
        self.dirty_collapsed.remove(&id);
        self.dirty.insert(id);
        self.revision += 1;
        if full {
            self.nodes.insert(id, node);
            self.reindex();
        } else {
            self.place(before.as_ref(), node);
        }
    }

    /// Store `node` over `before` (None: it is new) and update the derived layer for it
    /// alone: its siblings' order, its parents' live lists and what it makes reachable.
    /// Only for writes that settle nothing else (`needs_reindex`, `places_alone`).
    fn place(&mut self, before: Option<&Node>, node: Node) {
        let id = node.id;
        let old_parent = before.map(|b| self.view_parent(b));
        let parent = self.view_parent(&node);
        let reordered = before.is_none_or(|b| b.parent != node.parent || b.rank != node.rank);
        let visibility_changed = before.is_none_or(|b| b.deleted_at != node.deleted_at);
        if let (Some(b), Some(p), true) = (before, old_parent, reordered || visibility_changed) {
            self.unlist(p, &b.rank, id, reordered);
        }
        if reordered {
            self.insert_sorted(&node);
        }
        let rank = (reordered || visibility_changed).then(|| node.rank.clone());
        self.nodes.insert(id, node);
        if let Some(rank) = rank {
            // Text and fold edits leave sibling order and reachability intact. Relisting a
            // wide parent per changed child made bulk edits quadratic in its child count.
            self.structure_rev += 1;
            self.relist_one(parent, id, &rank);
            if let Some(p) = old_parent.filter(|p| *p != parent) {
                self.settle_live(p);
            }
            if old_parent.is_none() {
                self.relist(id); // A new record may adopt children waiting for it.
            }
            let reparented_subtree = old_parent.is_some_and(|p| p != parent) && self.has_children_unchecked(id);
            self.record_recent_with_flag(id, reparented_subtree);
            self.update_reach(id, old_parent.is_none());
        } else {
            self.record_recent(id);
        }
    }

    /// Whether changing a record from `before` to `after` can touch what is settled across
    /// the whole tree (cycles, revivals), which the incremental update in `put` doesn't
    /// handle. Cycles and revivals standing elsewhere don't count: only the records the
    /// change takes or brings, and the chains above where it leaves and where it goes.
    /// `created` is written once by the editor, but a record put as a whole (an import, a
    /// sync) can change it, and with it what revives.
    fn needs_reindex(&self, before: Option<&Node>, after: &Node) -> bool {
        let parent_shown = self.nodes.contains_key(&after.parent) && !self.index.hidden.contains(&after.parent);
        let Some(before) = before else {
            // A new record under a shown parent is newer than every deletion above it, so it
            // ends none; one adopting records that waited for it can join a cycle or a revival.
            let adopts = self.index.children.get(&after.id).is_some_and(|c| !c.is_empty());
            return after.deleted_at.is_some()
                || !parent_shown
                || self.purged.contains_key(&after.id)
                || self.index.hidden.contains(&after.id)
                || (adopts && (!self.index.moved.is_empty() || !self.index.revived.is_empty()));
        };
        if before.created != after.created {
            return true;
        }
        let reparents = before.parent != after.parent;
        let placed = reparents || before.rank != after.rank;
        let (was, is) = (before.deleted_at.is_some(), after.deleted_at.is_some());
        if !placed && before.deleted_at == after.deleted_at {
            return false;
        }
        if was && is {
            return reparents || before.deleted_at != after.deleted_at || (placed && !self.index.moved.is_empty());
        }
        // Any write to the position of a record in a cycle can change which move is the latest.
        if placed && (self.touches_cycles(after.id) || (reparents && self.touches_cycles(after.parent))) {
            return true;
        }
        if reparents && (!parent_shown || self.purged.contains_key(&after.id) || self.closes_cycle(after)) {
            return true;
        }
        // Taking a record's subtree from under a revived deletion can end the revival.
        let leaves_revival = || self.under_revival(self.view_parent(before));
        match (was, is) {
            (false, false) => reparents && (self.index.hidden.contains(&after.id) || leaves_revival()),
            // Deleting here stamps the deletion with a clock newer than every creation below
            // it, so it revives nothing; only what is reachable changes (the Trash).
            (false, true) => reparents || leaves_revival(),
            // Bringing a standing deletion back: nothing below it counted for the records
            // above, so only what is reachable changes, if it comes back somewhere shown.
            _ => self.index.revived.contains(&after.id) || !parent_shown,
        }
    }

    /// Whether `id` is in or under a cycle the view settled (a record of `moved`), or where
    /// one such record shows or would go back to: moving, removing or restoring it can settle
    /// the cycle anew.
    fn touches_cycles(&self, id: NodeId) -> bool {
        !self.index.moved.is_empty()
            && (self.index.moved.iter().any(|(k, &to)| to == id || self.nodes.get(k).is_some_and(|n| n.sync.moved_from == id))
                || self.view_chain_hits(id, |t, n| t.index.moved.contains_key(&n)))
    }

    /// Whether a revived deletion is at or above `id`: taking records from under it can end
    /// the revival.
    fn under_revival(&self, id: NodeId) -> bool {
        !self.index.revived.is_empty() && self.view_chain_hits(id, |t, n| t.index.revived.contains(&n))
    }

    /// Whether `hit` holds for `id` or a record above it where the view shows it, up to the
    /// root or a missing record. A chain too long to walk counts as a hit.
    fn view_chain_hits(&self, id: NodeId, hit: impl Fn(&Self, NodeId) -> bool) -> bool {
        let mut cur = id;
        for _ in 0..4096 {
            if cur == ROOT {
                return false;
            }
            if hit(self, cur) {
                return true;
            }
            match self.nodes.get(&cur) {
                Some(node) => cur = self.view_parent(node),
                None => return false,
            }
        }
        true
    }

    /// Journal the patches that took a record from `before` (None: it is new) to `after`.
    fn journal_put(&mut self, before: Option<&Node>, after: &Node) {
        let was_empty = self.journal.is_empty();
        match before {
            None => self.journal.push(Change { id: after.id, edit: Edit::Create { parent: after.parent } }),
            Some(before) => {
                if after.deleted_at.is_some() && before.deleted_at != after.deleted_at {
                    self.journal_has_removals = true;
                }
                let diffs = Change::diff(before, after);
                if diffs.len() > 1 {
                    self.journal_needs_compact = true;
                }
                self.journal.extend(diffs);
            }
        }
        if !was_empty && self.journal.len() > 1 {
            self.journal_needs_compact = true;
        }
    }

    /// Take `id` (sorted by `rank`, the rank it was listed with) out of `parent`'s live list
    /// and, with `children`, out of its children too.
    fn unlist(&mut self, parent: NodeId, rank: &str, id: NodeId, children: bool) {
        let nodes = &self.nodes;
        let lists = [children.then(|| self.index.children.get_mut(&parent)).flatten(), self.index.live.get_mut(&parent)];
        for list in lists.into_iter().flatten() {
            match sibling_pos(nodes, list, rank, id) {
                Ok(pos) => {
                    list.remove(pos);
                }
                Err(_) => list.retain(|c| *c != id),
            }
        }
    }

    /// What `relist` does for one child of `parent` that came or changed (already in the
    /// children list, sorted by `rank`), without walking its siblings: a live list is only
    /// kept while some child isn't live.
    fn relist_one(&mut self, parent: NodeId, id: NodeId, rank: &str) {
        let Some(kids) = self.index.children.get(&parent) else {
            self.index.live.remove(&parent);
            return;
        };
        let live = self.nodes.get(&id).is_some_and(|n| !self.is_deleted(n));
        match self.index.live.get_mut(&parent) {
            None if !live => {
                let list = kids.iter().copied().filter(|c| *c != id).collect();
                self.index.live.insert(parent, list);
            }
            None => {}
            Some(list) => {
                if live {
                    if let Err(pos) = sibling_pos(&self.nodes, list, rank, id) {
                        list.insert(pos, id);
                    }
                }
                self.settle_live(parent);
            }
        }
    }

    /// Drop `parent`'s live list once every child is live again.
    fn settle_live(&mut self, parent: NodeId) {
        let kids = self.index.children.get(&parent).map_or(0, Vec::len);
        if self.index.live.get(&parent).is_some_and(|list| list.len() == kids) {
            self.index.live.remove(&parent);
        }
    }

    fn insert_sorted(&mut self, node: &Node) {
        let parent = self.view_parent(node);
        let nodes = &self.nodes;
        let list = self.index.children.entry(parent).or_default();
        let pos = list.partition_point(|c| (nodes[c].rank.as_str(), *c) < (node.rank.as_str(), node.id));
        list.insert(pos, node.id);
    }

    /// Remove a single node (its children must already be gone or moved).
    pub fn remove(&mut self, id: NodeId) {
        let id = self.resolve(id);
        let settles = self.nodes.get(&id).is_some_and(|n| self.under_revival(self.view_parent(n))) || self.touches_cycles(id);
        let Some(before) = self.remove_record(id) else { return };
        let had_children = self.index.children.get(&id).is_some_and(|c| !c.is_empty());
        if had_children || before.deleted_at.is_some() || settles {
            self.reindex();
        }
        if !self.journal.is_empty() {
            self.journal_needs_compact = true;
        }
        self.journal_has_removals = true;
        self.journal.push(Change { id, edit: Edit::Remove(Box::new(before)) });
    }

    /// Remove a record and save that, without journaling it. Updates the indexes
    /// incrementally; callers reindex when it may settle cycles or revivals differently.
    fn remove_record(&mut self, id: NodeId) -> Option<Node> {
        let (parent, rank) = self.nodes.get(&id).map(|n| (self.view_parent(n), n.rank.clone()))?;
        self.unlist(parent, &rank, id, true);
        let before = self.tombstone(id)?;
        self.settle_live(parent);
        self.index.hidden.remove(&id);
        // Records still under it (callers normally remove them first) lose the root's reach.
        self.structure_rev += 1;
        self.record_recent(id);
        let orphans = self.index.children.remove(&id).unwrap_or_default();
        if !orphans.is_empty() {
            for &c in &orphans {
                self.update_reach(c, false);
            }
            self.index.children.insert(id, orphans);
            self.reset_recent_records();
        }
        self.relist(id);
        self.sync_index(Some(&before), None);
        self.revision += 1;
        Some(before)
    }

    pub fn take_journal(&mut self) -> Vec<Change> {
        self.take_journal_with_compact().0
    }

    pub(crate) fn take_journal_with_compact(&mut self) -> (Vec<Change>, bool) {
        let needs_compact = self.journal_needs_compact;
        self.journal_has_removals = false;
        self.journal_needs_compact = false;
        (std::mem::take(&mut self.journal), needs_compact)
    }

    /// Nodes removed or moved to the Trash since the last `take_journal` (as they were). A
    /// revived deletion deleted again counts too: it was showing.
    pub fn journal_removed(&self) -> Vec<Node> {
        if !self.journal_has_removals {
            return Vec::new();
        }
        self.journal
            .iter()
            .filter_map(|c| match &c.edit {
                Edit::Remove(node) => Some((**node).clone()),
                Edit::Set(patch) if matches!(patch.after, Value::Deleted(Some(_))) && patch.before != patch.after => {
                    self.nodes.get(&c.id).map(|n| Node { deleted_at: None, ..n.clone() })
                }
                _ => None,
            })
            .collect()
    }

    /// The changes since the last `take_journal`, oldest first: what the next commit records.
    pub fn journal(&self) -> &[Change] {
        &self.journal
    }

    pub fn journal_is_empty(&self) -> bool {
        self.journal.is_empty()
    }

    /// Drop the journal entries made since `mark`, keeping the changes (they are
    /// still saved, but not undone). For edits outside undo, such as stars.
    pub fn forget_since(&mut self, mark: usize) {
        self.journal.truncate(mark);
        if self.journal.is_empty() {
            self.journal_has_removals = false;
            self.journal_needs_compact = false;
        }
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
        if self.journal.is_empty() {
            self.journal_has_removals = false;
            self.journal_needs_compact = false;
        }
        self.revert(&changes);
    }

    /// Ids changed since last call, split into (present nodes, deleted ids).
    /// What changed since the last call: records to write, records removed for good, and
    /// what sync has to send.
    pub fn take_dirty(&mut self) -> Dirty {
        let mut dirty = Dirty::default();
        for id in self.dirty.drain() {
            match self.nodes.get(&id) {
                Some(n) if id != ROOT => dirty.upserts.push(n.clone()),
                Some(_) => {}
                None => dirty.removed.extend(self.purged.get(&id).map(|at| (id, *at))),
            }
        }
        dirty.collapsed = self.dirty_collapsed.drain().filter(|&(id, _)| id != ROOT && self.nodes.contains_key(&id)).collect();
        dirty.unsent = self.unsent.drain().collect();
        dirty
    }

    /// Clear persistence dirty sets without cloning `Node`s when no database writer is attached,
    /// returning the changed outbox masks for sync.
    pub fn clear_dirty_take_unsent(&mut self) -> Vec<(NodeId, u16)> {
        self.dirty.clear();
        self.dirty_collapsed.clear();
        self.unsent.drain().collect()
    }

    /// Undo `changes` (in journal order; the newest is undone first) and return what redoes
    /// them, in the same form.
    ///
    /// A field goes back only while it still holds the value the change set: one changed
    /// since (by another device, say) keeps that newer value, and the other fields of the
    /// node are left alone. Undoing a creation removes the record; undoing a removal brings
    /// it back as it was, unless a record with its id exists again. Changes skipped this way
    /// are left out of the result, so redoing doesn't touch them either. Stars aren't part of
    /// undo: a record removed here takes its current star along, and one brought back has
    /// the star it had.
    pub fn revert(&mut self, changes: &[Change]) -> Vec<Change> {
        const INCREMENTAL_REVERT_LIMIT: usize = 128;
        let structural_count = changes.iter().filter(|c| matches!(c.field(), None | Some(Field::Position | Field::Deleted))).count();
        let mut incremental = structural_count <= INCREMENTAL_REVERT_LIMIT;
        let settled = !self.index.moved.is_empty() || !self.index.revived.is_empty();
        let mut need_reindex = false;
        let mut inverse = Vec::with_capacity(changes.len());
        for change in changes.iter().rev() {
            let id = change.id;
            if let Edit::Fold { before, after } = change.edit {
                if let Some(node) = self.nodes.get_mut(&id) {
                    if node.collapsed == after {
                        node.collapsed = before;
                        if !self.dirty.contains(&id) {
                            self.dirty_collapsed.insert(id, before);
                        }
                        inverse.push(Change { id, edit: Edit::Fold { before: after, after: before } });
                    }
                }
                continue;
            }
            let old = self.nodes.get(&id).cloned();
            let old_parent = old.as_ref().map(|n| self.view_parent(n));
            let was_purged = self.purged.contains_key(&id);
            // What the record leaves can settle anew: a cycle it's in, a revival it counted for.
            let (in_cycles, leaves_revival) =
                if settled { (self.touches_cycles(id), old_parent.is_some_and(|p| self.under_revival(p))) } else { (false, false) };
            let undo = match &change.edit {
                Edit::Create { .. } => self.tombstone(id).map(|node| Edit::Remove(Box::new(node))),
                Edit::Remove(node) if old.is_none() => {
                    // Bringing a record back is a new write of all its fields.
                    let mut node = (**node).clone();
                    let at = self.clock.tick(now_millis());
                    for reg in Reg::ALL {
                        node.sync.clocks.set(reg, at);
                    }
                    self.purged.remove(&id);
                    self.unsent.insert(id, ALL_REGS);
                    let parent = node.parent;
                    self.nodes.insert(id, node);
                    Some(Edit::Create { parent })
                }
                Edit::Remove(_) | Edit::Fold { .. } => None,
                Edit::Set(patch) => match &old {
                    Some(current) if Value::of(current, patch.after.field()) == patch.after => {
                        let mut node = current.clone();
                        patch.before.apply(&mut node);
                        self.stamp(Some(current), &mut node);
                        self.nodes.insert(id, node);
                        Some(Edit::set(patch.after.clone(), patch.before.clone()))
                    }
                    _ => None,
                },
            };
            let Some(undo) = undo else { continue };
            let new = self.nodes.get(&id).cloned();
            self.sync_index(old.as_ref(), new.as_ref());
            self.dirty_collapsed.remove(&id);
            self.dirty.insert(id);

            match &change.edit {
                Edit::Create { .. } => {
                    let old_node = old.as_ref().expect("tombstoned node existed");
                    let old_parent = old_parent.expect("tombstoned node had parent");
                    let can_inc = incremental
                        && !in_cycles
                        && !leaves_revival
                        && old_node.deleted_at.is_none()
                        && !self.index.hidden.contains(&id)
                        && self.index.children.get(&id).is_none_or(|c| c.is_empty());
                    if can_inc {
                        if let Some(list) = self.index.children.get_mut(&old_parent) {
                            list.retain(|c| *c != id);
                        }
                        self.index.children.remove(&id);
                        self.relist(old_parent);
                        self.structure_rev += 1;
                        self.record_recent(id);
                    } else {
                        incremental = false;
                        need_reindex = true;
                    }
                }
                Edit::Remove(_) => {
                    let new_node = new.as_ref().expect("restored node inserted");
                    let parent = new_node.parent;
                    let can_inc = incremental
                        && !in_cycles
                        && new_node.deleted_at.is_none()
                        && !self.index.hidden.contains(&id)
                        && parent != id
                        && (parent == ROOT || (self.nodes.contains_key(&parent) && !self.index.hidden.contains(&parent)))
                        && self.index.children.get(&id).is_none_or(|c| c.is_empty())
                        && (!was_purged
                            || !self
                                .index
                                .children
                                .get(&ROOT)
                                .is_some_and(|roots| roots.iter().any(|r| self.nodes.get(r).is_some_and(|n| n.parent == id))));
                    if can_inc {
                        self.insert_sorted(new_node);
                        self.relist(parent);
                        self.structure_rev += 1;
                        self.record_recent(id);
                    } else {
                        incremental = false;
                        need_reindex = true;
                    }
                }
                Edit::Set(patch) if patch.after.field() == Field::Position => {
                    let old_node = old.as_ref().expect("positioned node existed");
                    let new_node = new.as_ref().expect("positioned node updated");
                    let old_parent = old_parent.expect("positioned node had parent");
                    let new_parent = new_node.parent;
                    let can_inc = incremental
                        && !in_cycles
                        && !self.touches_cycles(new_parent)
                        && (old_parent == new_parent || !leaves_revival)
                        && old_node.deleted_at.is_none()
                        && new_node.deleted_at.is_none()
                        && !self.index.hidden.contains(&id)
                        && (new_parent == ROOT || (self.nodes.contains_key(&new_parent) && !self.index.hidden.contains(&new_parent)))
                        && !self.closes_cycle(new_node);
                    if can_inc {
                        if let Some(list) = self.index.children.get_mut(&old_parent) {
                            list.retain(|c| *c != id);
                        }
                        self.insert_sorted(new_node);
                        self.relist(new_parent);
                        if old_parent != new_parent {
                            self.relist(old_parent);
                        }
                        self.structure_rev += 1;
                        let reparented_subtree = old_parent != new_parent && self.has_children_unchecked(id);
                        self.record_recent_with_flag(id, reparented_subtree);
                    } else {
                        incremental = false;
                        need_reindex = true;
                    }
                }
                Edit::Set(patch) if patch.after.field() == Field::Deleted => {
                    let new_node = new.as_ref().expect("deleted node updated");
                    let parent = self.view_parent(new_node);
                    // Deleting again here is newer than everything below; bringing back a
                    // deletion that stood counted for nothing above.
                    let can_inc = incremental
                        && !(new_node.deleted_at.is_some() && leaves_revival)
                        && !(new_node.deleted_at.is_none() && self.index.revived.contains(&id))
                        && parent != id
                        && (parent == ROOT || (self.nodes.contains_key(&parent) && !self.index.hidden.contains(&parent)));
                    if can_inc {
                        self.relist(parent);
                        self.structure_rev += 1;
                        self.record_recent(id);
                        self.update_reach(id, false);
                    } else {
                        incremental = false;
                        need_reindex = true;
                    }
                }
                Edit::Set(patch) => {
                    if !need_reindex && patch.after.field() != Field::Collapsed {
                        self.record_recent(id);
                    }
                }
                Edit::Fold { .. } => {}
            }

            inverse.push(Change { id, edit: undo });
        }
        if !inverse.is_empty() {
            if need_reindex {
                self.reindex();
            }
            self.revision += 1;
        }
        inverse
    }

    /// Rebuild the derived layer from the records: settle cycles, the children index,
    /// revivals and reachability (on load, after bulk state changes, and on the rare edits
    /// `needs_reindex` sends here).
    fn reindex(&mut self) {
        #[cfg(test)]
        {
            self.reindexes += 1;
        }
        let mut topo = treeloom::topology::TopologyIndex::<NodeId, NodeIdBuildHasher> {
            children: std::mem::take(&mut self.index.children),
            live: std::mem::take(&mut self.index.live),
            hidden: std::mem::take(&mut self.index.hidden),
            moved: std::mem::take(&mut self.index.moved),
            revived: std::mem::take(&mut self.index.revived),
        };
        topo.rebuild(ROOT, &self.nodes, &self.purged);
        self.index.children = topo.children;
        self.index.live = topo.live;
        self.index.hidden = topo.hidden;
        self.index.moved = topo.moved;
        self.index.revived = topo.revived;
        self.structure_rev += 1;
        self.reset_recent_records();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The incrementally kept index must equal a fresh derivation from the records.
    fn assert_derived(t: &Tree) {
        let mut fresh = Tree { nodes: t.nodes.clone(), purged: t.purged.clone(), ..Tree::default() };
        fresh.reindex();
        assert_eq!(t.index.hidden, fresh.index.hidden);
        assert_eq!(t.index.moved, fresh.index.moved);
        assert_eq!(t.index.revived, fresh.index.revived);
        let order_children =
            |m: &NodeIdMap<Vec<NodeId>>| m.iter().filter(|(_, v)| !v.is_empty()).map(|(k, v)| (*k, v.clone())).collect::<Vec<_>>();
        let (mut ca, mut cb) = (order_children(&t.index.children), order_children(&fresh.index.children));
        ca.sort();
        cb.sort();
        assert_eq!(ca, cb);
        let order_live = |m: &NodeIdMap<Vec<NodeId>>| m.iter().map(|(k, v)| (*k, v.clone())).collect::<Vec<_>>();
        let (mut la, mut lb) = (order_live(&t.index.live), order_live(&fresh.index.live));
        la.sort();
        lb.sort();
        assert_eq!(la, lb);
    }

    #[test]
    fn deleting_without_a_reindex_matches_one() {
        let (mut t, [a, b, c, d]) = sample();
        let e = t.create_at(c, 0, "e");
        // Deletions inside a deleted subtree, of a parent and then its child, and of a leaf.
        for id in [b, a, e, d] {
            t.trash(id);
            assert_derived(&t);
        }
        assert!(t.index.revived.is_empty() && t.index.moved.is_empty());
        assert!(!t.contains(c) && !t.contains(d));
        // Bringing them back takes the full path, which this checks against too.
        assert!(t.untrash(a));
        assert_derived(&t);
        assert!(t.contains(a) && !t.contains(b));
    }

    const TARGET: &str = "0000000000000000000000000000abcd";

    #[test]
    fn a_mirror_is_within_its_ancestors_only_while_it_shows() {
        let (mut t, [a, b, c, d]) = sample();
        assert!(!t.has_mirror_within(a));
        let m = t.create_mirror(d, b, 1).unwrap();
        assert!(t.has_mirror_within(m) && t.has_mirror_within(b) && t.has_mirror_within(a));
        assert!(!t.has_mirror_within(c) && !t.has_mirror_within(d), "not below the source or a sibling");
        t.trash(m);
        assert!(!t.has_mirror_within(a), "a mirror in the Trash shows nowhere");
    }

    #[test]
    fn remote_text_leaves_the_derived_layer_and_the_recent_window_alone() {
        let (mut t, [a, b, c, d]) = sample();
        t.take_dirty();
        let (structure, content) = (t.structure_rev(), t.content_rev());
        let mut edited = t.record(b).unwrap().clone();
        edited.text = "b from another device".into();
        edited.sync.clocks.set(Reg::Text, Hlc { wall: 1 << 40, counter: 0, actor: 7 });
        assert_eq!(t.apply_remote([Remote::Put(edited)]), [b]);
        assert_eq!(t.node(b).text, "b from another device");
        assert_eq!(t.structure_rev(), structure, "nothing moved");
        assert_eq!(t.recent_records_since(content).map(|ids| ids.collect::<Vec<_>>()), Some(vec![b]));
        assert_derived(&t);
        let remote = t.take_remote_changes();
        assert!(!remote.resettled);
        assert_eq!(remote.changes.iter().map(|c| (c.id, c.field())).collect::<Vec<_>>(), [(b, Some(Field::Text))]);
        assert!(t.take_remote_changes().is_empty(), "taken");

        // A move is settled again, as before.
        let mut moved = t.record(c).unwrap().clone();
        moved.parent = d;
        moved.sync.clocks.set(Reg::Position, Hlc { wall: 1 << 41, counter: 0, actor: 7 });
        assert_eq!(t.apply_remote([Remote::Put(moved)]), [c]);
        assert!(t.structure_rev() > structure);
        assert_eq!(t.children(d), [c]);
        assert!(t.children(b).is_empty() && t.contains(a));
        assert_derived(&t);
        let remote = t.take_remote_changes();
        assert!(!remote.resettled, "a move settles nothing else");
        assert!(remote.changes.iter().any(|ch| ch.id == c && ch.field() == Some(Field::Position)));
    }

    #[test]
    fn remote_rows_coming_and_going_are_listed_unless_others_move_with_them() {
        let (mut t, [a, b, c, d]) = sample();
        t.take_dirty();
        let at = |wall| Hlc { wall, counter: 0, actor: 7 };

        // A new record from another device, and a subtree deleted there.
        let mut node = t.record(d).unwrap().clone();
        node.id = NodeId::random();
        node.parent = d;
        node.text = "new elsewhere".into();
        node.sync.clocks = Clocks::new(at(1 << 40));
        let new = node.id;
        let mut deleted = t.record(a).unwrap().clone();
        deleted.deleted_at = Some(1);
        deleted.sync.clocks.set(Reg::Deleted, at(1 << 41));
        t.apply_remote([Remote::Put(node), Remote::Put(deleted)]);
        assert!(t.contains(new) && !t.contains(b) && !t.contains(c));
        assert_derived(&t);
        let remote = t.take_remote_changes();
        assert!(!remote.resettled, "everything that came or went is at or below a listed record");
        assert!(remote.changes.iter().any(|ch| ch.id == new && matches!(ch.edit, Edit::Create { .. })));
        assert!(remote.changes.iter().any(|ch| ch.id == a && ch.field() == Some(Field::Deleted)));

        // A record removed for good with records still under it: they move to the top level.
        t.apply_remote([Remote::Remove(d, at(1 << 42))]);
        assert!(t.contains(new), "shown at the top level");
        assert!(t.take_remote_changes().resettled);
    }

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
    fn records_below_a_removed_parent_show_at_the_top_until_it_comes_back() {
        let (mut t, [a, b, c, d]) = sample();
        t.take_dirty();
        let mark = t.journal_mark();
        // Remove `b` for good but leave `c` behind: rather than hide `c` with it, the view
        // shows it at the top level. Its record still names `b`.
        t.remove(b);
        assert!(t.contains(c));
        assert_eq!((t.parent(c), t.node(c).parent), (ROOT, b));
        let dirty = t.take_dirty();
        assert!(!dirty.upserts.iter().any(|n| n.id == c), "nothing is written back");
        assert!(matches!(dirty.removed.as_slice(), [(id, _)] if *id == b), "the removal is saved, with its clock");
        assert_eq!(dirty.unsent, [(b, crate::hlc::REMOVED)]);
        // Where `c` sorts among them depends on the rank it had under `b`.
        let mut top = t.children(ROOT).to_vec();
        top.sort();
        let mut expected = vec![a, c, d];
        expected.sort();
        assert_eq!(top, expected);
        assert!(t.descendants(a).is_empty());
        assert_derived(&t);

        // Putting the parent record back (here by rolling back) puts `c` back under it.
        t.rollback_to(mark);
        assert_eq!(t.descendants(a), [b, c]);
        assert!(t.take_dirty().removed.is_empty());
        assert_derived(&t);

        // So does a new record with the removed parent's id.
        t.remove(b);
        let mut again = Node::new(b, d, "a0".into());
        again.text = "b again".into();
        t.put(again);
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
        t.trash(b);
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
        t.trash(b);
        assert_eq!(t.starred().collect::<Vec<_>>(), [d]);
        assert!(!t.is_starred(c) && !t.node(c).star.is_empty(), "the star stays on the record");
        t.rollback_to(mark);
        assert_eq!(t.starred().collect::<Vec<_>>(), [c, d]);
        assert!(t.contains(a));
    }

    #[test]
    fn a_parent_cycle_in_the_records_is_settled_in_the_view_alone() {
        let (x, y, z) = (NodeId::random(), NodeId::random(), NodeId::random());
        // `x` under `y` and `y` under `x`, with `z` below `x`.
        let nodes = vec![Node::new(x, y, "a0".into()), Node::new(y, x, "a0".into()), Node::new(z, x, "a0".into())];
        let mut t = Tree::from_nodes(nodes.clone());
        assert!(t.take_dirty().upserts.is_empty(), "nothing is written back");
        let (latest, other) = (x.max(y), x.min(y));
        assert_eq!(t.parent(latest), ROOT, "the latest move is undone in the view");
        assert_eq!(t.node(latest).parent, other, "its record keeps its parent");
        assert_eq!(t.parent(other), latest);
        assert!(t.contains(x) && t.contains(y) && t.contains(z));
        assert_derived(&t);
        // Loading the records in another order settles it the same way.
        let t2 = Tree::from_nodes(nodes.into_iter().rev());
        assert_eq!(t2.children(ROOT), t.children(ROOT));
        assert_eq!(t2.descendants(latest), t.descendants(latest));
    }

    #[test]
    fn a_record_that_closes_a_cycle_is_settled_until_a_later_move_resolves_it() {
        let (mut t, [a, b, _c, d]) = sample();
        // As a sync could deliver it: `a` moved under `b`, which is under `a`.
        let mut moved = t.node(a).clone();
        moved.parent = b;
        t.put(moved);
        assert!(t.contains(a) && t.contains(b));
        assert_eq!((t.parent(a), t.parent(b)), (ROOT, a), "the latest move, a's, is undone: a goes back where it came from");
        assert!(!t.is_ancestor(a, a) && !t.is_ancestor(b, b));
        assert_derived(&t);
        // Moving `b` elsewhere ends the cycle, and with it the view's override.
        let mut back = t.node(b).clone();
        back.parent = d;
        t.put(back);
        assert!(t.index.moved.is_empty());
        assert_eq!((t.parent(a), t.parent(b)), (b, d));
        assert_derived(&t);
    }

    #[test]
    fn records_waiting_for_their_parent_on_load_are_not_rewritten() {
        let (parent, child, other) = (NodeId::random(), NodeId::random(), NodeId::random());
        let mut t = Tree::from_nodes([Node::new(child, parent, "a0".into()), Node::new(other, ROOT, "a0".into())]);
        assert!(!t.contains(child) && t.has_record(child));
        assert_eq!(t.node(child).parent, parent);
        assert!(t.take_dirty().upserts.is_empty(), "nothing is written back");
        t.put(Node::new(parent, ROOT, "a1".into()));
        assert_eq!(t.children(parent), [child]);
        assert_derived(&t);
    }

    #[test]
    fn something_created_under_a_deleted_subtree_after_the_deletion_brings_it_back() {
        let (mut t, [a, b, c, _d]) = sample();
        t.trash(a);
        assert!(!t.contains(c));
        let deleted_at = t.node(a).deleted_at.unwrap();
        // A device that hadn't seen the deletion added a bullet under `b`.
        let mut new = Node::new(NodeId::random(), b, "a5".into());
        new.created = deleted_at + 1;
        let id = new.id;
        t.put(new);
        let new = id;
        assert!(t.contains(a) && t.contains(b) && t.contains(c) && t.contains(new));
        assert!(t.trashed().is_empty());
        assert_eq!(t.node(a).deleted_at, Some(deleted_at), "the record stays deleted");
        assert!(t.purge_expired(deleted_at + TRASH_DAYS * 86_400_000 + 1).is_empty(), "nothing revived is purged");
        assert_derived(&t);
        // Once the new bullet is deleted too, the deletion stands again.
        t.trash(new);
        assert!(!t.contains(a) && !t.contains(new));
        assert_eq!(t.trashed(), [a]);
        assert_derived(&t);
    }

    #[test]
    fn something_created_before_the_deletion_stays_in_the_trash_with_it() {
        let (a, b, old) = (NodeId::random(), NodeId::random(), NodeId::random());
        let t = Tree::from_nodes([record(a, ROOT, 10, Some(100)), record(b, a, 10, None), record(old, b, 50, None)]);
        assert!(!t.contains(a) && !t.contains(old));
        assert_eq!(t.trashed(), [a]);
        assert_derived(&t);
    }

    #[test]
    fn removing_half_of_a_cycle_leaves_the_other_half_in_view() {
        let (x, y, z) = (NodeId::random(), NodeId::random(), NodeId::random());
        let mut t = Tree::from_nodes([Node::new(x, y, "a0".into()), Node::new(y, x, "a0".into()), Node::new(z, ROOT, "a1".into())]);
        let (top, below) = (x.max(y), x.min(y));
        assert_eq!(t.parent(below), top);
        // Removing the half the view shows at the top level: the other half's parent is gone
        // for good, so it shows at the top level rather than wait for it.
        t.remove(top);
        assert!(t.contains(below));
        assert_eq!(t.parent(below), ROOT);
        assert_derived(&t);
    }

    /// A record as another device could have written it: created at `created` and deleted at
    /// `deleted_at` (both clocks and times), for `Tree::from_nodes`, since a local `put`
    /// stamps the clocks of now.
    fn record(id: NodeId, parent: NodeId, created: i64, deleted_at: Option<i64>) -> Node {
        let mut node = Node { created, deleted_at, ..Node::new(id, parent, "a0".into()) };
        node.sync.clocks = Clocks::derived(created, created);
        if let Some(at) = deleted_at {
            node.sync.clocks.set(Reg::Deleted, Hlc::at_millis(at));
        }
        node
    }

    #[test]
    fn reordering_a_node_the_view_moved_out_of_a_cycle_reorders_the_top_level() {
        let (x, y, d) = (NodeId(3), NodeId(1), NodeId(2));
        // `x` under `y` and `y` under `x`: `x` is the latest move and shows at the top, before `d`.
        let mut t = Tree::from_nodes([Node::new(x, y, "a0".into()), Node::new(y, x, "a0".into()), Node::new(d, ROOT, "a1".into())]);
        assert_eq!(t.children(ROOT), [x, d]);
        let mut later = t.node(x).clone();
        later.rank = "a2".into();
        t.put(later);
        assert_eq!(t.children(ROOT), [d, x]);
        assert_derived(&t);
    }

    #[test]
    fn an_undone_move_goes_back_under_the_parent_it_left() {
        let (mut t, [a, b, c, _d]) = sample();
        // `b` (under `a`) moved under its own child `c`, as another device could have.
        let mut moved = t.node(b).clone();
        moved.parent = c;
        t.put(moved);
        assert_eq!(t.node(b).sync.moved_from, a);
        assert_eq!((t.parent(b), t.parent(c)), (a, b), "b shows back under a, not at the top level");
        assert_eq!(t.node(b).parent, c, "its record keeps the move");
        assert_derived(&t);
    }

    #[test]
    fn content_hidden_by_a_nested_deletion_does_not_bring_back_the_outer_one() {
        // `a` deleted at 100. A device that hadn't seen that added `c` under `b` at 200, then
        // deleted `b` at 300: nothing new would show, so `a` stays deleted.
        let (a, b, c) = (NodeId::random(), NodeId::random(), NodeId::random());
        let t = Tree::from_nodes([record(a, ROOT, 50, Some(100)), record(b, a, 50, Some(300)), record(c, b, 200, None)]);
        assert!(t.index.revived.is_empty());
        assert!(!t.contains(a) && !t.contains(b) && !t.contains(c));
        assert_eq!(t.trashed(), [a]);
        assert_derived(&t);
        // Created after both deletions, `c` brings both back.
        let t = Tree::from_nodes([record(a, ROOT, 50, Some(100)), record(b, a, 50, Some(300)), record(c, b, 400, None)]);
        assert!(t.contains(a) && t.contains(b) && t.contains(c));
        assert!(t.trashed().is_empty());
        assert_derived(&t);
        // A revived deletion passes on what revives it, not its own creation: `c` (200) brings
        // `b` (deleted at 100) back but not `a` (deleted at 300), though the record of `b` says
        // it was created at 350.
        let t = Tree::from_nodes([record(a, ROOT, 50, Some(300)), record(b, a, 350, Some(100)), record(c, b, 200, None)]);
        assert_eq!(t.index.revived, NodeIdSet::from_iter([b]));
        assert!(!t.contains(a) && !t.contains(b) && !t.contains(c));
        assert_eq!(t.trashed(), [a]);
        assert_derived(&t);
    }

    #[test]
    fn edits_away_from_a_revival_or_a_cycle_stay_incremental_and_match_a_reindex() {
        // `a` was deleted (100) before a device that hadn't seen that added `b` below it (200):
        // a revival. `x` and `y` were moved under each other: a cycle. Both stay standing
        // while other edits happen around them, and inside them.
        let (a, b, x, y) = (NodeId::random(), NodeId::random(), NodeId(2), NodeId(1));
        let mut t =
            Tree::from_nodes([record(a, ROOT, 10, Some(100)), record(b, a, 200, None), record(x, y, 1, None), record(y, x, 1, None)]);
        assert_eq!(t.index.revived, NodeIdSet::from_iter([a]));
        assert!(!t.index.moved.is_empty());
        let p = t.create_at(ROOT, 0, "p");
        let q = t.create_at(ROOT, 1, "q");
        let reindexes = t.reindexes;
        // Away from both: creating, moving, reordering, deleting and restoring.
        let n = t.create_at(p, 0, "n");
        t.move_to(n, q, 0);
        let m = t.create_at(q, 1, "m");
        t.move_to(m, q, 0);
        t.trash(n);
        assert!(t.untrash(n));
        t.take_journal();
        t.remove(m);
        // Adding under the revived deletion only keeps it revived.
        let under = t.create_at(b, 0, "under b");
        assert_eq!(t.reindexes, reindexes, "nothing settled anew");
        assert_derived(&t);

        // Taking records from under the revival, or moving in the cycle, settles anew.
        t.move_to(under, p, 0);
        assert_derived(&t);
        t.move_to(b, q, 0);
        assert!(!t.contains(a), "nothing revives `a` any more");
        assert_derived(&t);
        let before = t.reindexes;
        t.move_to(x, p, 0);
        assert!(t.reindexes > before);
        assert_derived(&t);
    }

    #[test]
    fn random_local_edits_around_revivals_and_cycles_match_a_reindex() {
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut next = |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n.max(1) as u64) as usize
        };
        for round in 0..40 {
            let ids: Vec<NodeId> = (0..6).map(|_| NodeId::random()).collect();
            let mut t = Tree::from_nodes([
                record(ids[0], ROOT, 10, Some(100)),
                record(ids[1], ids[0], 200, None),
                record(ids[2], ids[1], 300, Some(250)),
                record(ids[3], ids[2], 400, None),
                record(ids[4], ids[5], 1, None),
                record(ids[5], ids[4], 1, None),
            ]);
            for step in 0..150 {
                let mut shown: Vec<NodeId> = t.nodes.values().map(|n| n.id).filter(|&id| id != ROOT && t.contains(id)).collect();
                shown.sort();
                let pick = |k: usize| shown.get(k).copied();
                let op = next(11);
                match op {
                    7 => {
                        // Undo everything since the last undo.
                        let journal = t.take_journal();
                        t.revert(&journal);
                        t.take_journal();
                    }
                    8 => {
                        let trashed = t.trashed();
                        if let Some(&id) = trashed.get(next(trashed.len())) {
                            t.purge(id);
                        }
                    }
                    9 | 10 => {
                        // A record from another device, with clocks older or newer than ours.
                        let mut all: Vec<NodeId> = t.nodes.values().map(|n| n.id).filter(|&id| id != ROOT).collect();
                        all.sort();
                        let at = Hlc::at_millis(next(600) as i64 + 1);
                        let parent = if all.is_empty() || next(4) == 0 { ROOT } else { all[next(all.len())] };
                        let node = match (next(3), all.get(next(all.len().max(1)))) {
                            (0, Some(&id)) => {
                                let mut node = t.nodes.get(&id).unwrap().clone();
                                node.sync.moved_from = node.parent;
                                node.parent = parent;
                                node.sync.clocks.set(Reg::Position, at);
                                node
                            }
                            (1, Some(&id)) => {
                                let mut node = t.nodes.get(&id).unwrap().clone();
                                node.deleted_at = if node.deleted_at.is_some() && next(2) == 0 { None } else { Some(1) };
                                node.sync.clocks.set(Reg::Deleted, at);
                                node
                            }
                            _ => {
                                let mut node = Node { created: 1, ..Node::new(NodeId::random(), parent, "a0".into()) };
                                node.sync.clocks = Clocks::derived(1, 1);
                                node.sync.clocks.created = at;
                                node
                            }
                        };
                        t.apply_remote([Remote::Put(node)]);
                    }
                    0 | 1 => {
                        let parent = if shown.is_empty() || next(4) == 0 { ROOT } else { shown[next(shown.len())] };
                        let at = next(t.children(parent).len() + 1);
                        t.create_at(parent, at, "n");
                    }
                    2 | 3 => {
                        let id = pick(next(shown.len()));
                        let parent = if next(3) == 0 { Some(ROOT) } else { pick(next(shown.len())) };
                        if let (Some(id), Some(parent)) = (id, parent) {
                            let at = next(t.children(parent).len() + 1);
                            t.move_to(id, parent, at);
                        }
                    }
                    4 => {
                        if let Some(id) = pick(next(shown.len())) {
                            t.trash(id);
                        }
                    }
                    5 => {
                        let trashed = t.trashed();
                        if let Some(&id) = trashed.get(next(trashed.len())) {
                            t.untrash(id);
                        }
                    }
                    _ => {
                        let leaves: Vec<NodeId> =
                            shown.iter().copied().filter(|&id| t.index.children.get(&id).is_none_or(|c| c.is_empty())).collect();
                        if let Some(&id) = leaves.get(next(leaves.len())) {
                            t.remove(id);
                        }
                    }
                }
                let mut fresh = Tree { nodes: t.nodes.clone(), purged: t.purged.clone(), ..Tree::default() };
                fresh.reindex();
                assert_eq!(t.index.revived, fresh.index.revived, "round {round} step {step} op {op}: revivals");
                assert_eq!(t.index.moved, fresh.index.moved, "round {round} step {step} op {op}: cycles");
                assert_derived(&t);
            }
        }
    }

    #[test]
    #[ignore = "timing, run with --release --ignored --nocapture"]
    fn time_bulk_edits_under_a_wide_parent() {
        let mut t = Tree::new();
        let p = t.create_at(ROOT, 0, "p");
        let q = t.create_at(ROOT, 1, "q");
        let n = 20_000;
        let kids: Vec<NodeId> = (0..n).map(|i| t.create_at(p, i, "k")).collect();
        let start = std::time::Instant::now();
        for &id in kids.iter().take(2000) {
            t.move_to(id, q, t.children(q).len());
        }
        eprintln!("move 2000 out of {n}: {:?}", start.elapsed());
        let start = std::time::Instant::now();
        for &id in &kids[2000..] {
            t.trash(id);
        }
        eprintln!("trash {}: {:?}", n - 2000, start.elapsed());
    }

    #[test]
    fn edits_under_wide_parents_keep_the_lists_a_reindex_builds() {
        let mut t = Tree::new();
        let (p, q) = (t.create_at(ROOT, 0, "p"), t.create_at(ROOT, 1, "q"));
        let kids: Vec<NodeId> = (0..300).map(|i| t.create_at(if i % 3 == 0 { q } else { p }, 0, "k")).collect();
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n as u64) as usize
        };
        for step in 0..600 {
            let id = kids[next(kids.len())];
            match next(4) {
                0 => t.trash(id),
                1 => {
                    t.untrash(id);
                }
                _ => {
                    let to = if next(2) == 0 { p } else { q };
                    if t.contains(id) {
                        let at = next(t.children(to).len() + 1);
                        t.move_to(id, to, at);
                    }
                }
            }
            if step % 50 == 0 {
                assert_derived(&t);
            }
        }
        assert_derived(&t);
        assert_eq!(t.reindexes, 0);
    }

    #[test]
    fn untrash_leaves_revived_and_cycled_records_alone() {
        // A revived deletion isn't in the Trash: there is nothing to restore.
        let (mut t, [a, b, _c, _d]) = sample();
        t.trash(a);
        let deleted_at = t.node(a).deleted_at;
        t.put(record(NodeId::random(), b, deleted_at.unwrap() + 1, None));
        assert!(t.contains(a));
        assert!(!t.untrash(a));
        assert_eq!(t.node(a).deleted_at, deleted_at);

        // A deleted record the view moved out of a cycle is restored where it shows, and its
        // record keeps its parent.
        let (x, y) = (NodeId(2), NodeId(1));
        let mut t = Tree::from_nodes([record(x, y, 1, None), record(y, x, 1, None)]);
        t.trash(x);
        assert_eq!(t.trashed(), [x]);
        assert!(t.untrash(x));
        assert_eq!(t.node(x).parent, y, "the record keeps its parent");
        assert_eq!(t.parent(x), ROOT);
        assert!(t.contains(x) && t.contains(y));
        assert_derived(&t);
    }

    #[test]
    fn revival_follows_the_clocks_not_the_recorded_times() {
        let (a, c) = (NodeId::random(), NodeId::random());
        let mut t = Tree::from_nodes([record(a, ROOT, 10, Some(100)), record(c, a, 200, None)]);
        assert!(t.contains(a) && t.contains(c), "c's creation clock is after a's deletion");
        // The creation time a record shows is just data: changing it changes nothing here.
        let earlier = Node { created: 50, ..t.node(c).clone() };
        t.put(earlier);
        assert!(t.contains(a));
        assert_derived(&t);
    }

    #[test]
    fn deleting_a_revived_record_again_counts_as_a_removal() {
        // `a` was deleted before `b` was created below it (by a device that hadn't seen that).
        let (a, b) = (NodeId::random(), NodeId::random());
        let mut t = Tree::from_nodes([record(a, ROOT, 10, Some(100)), record(b, a, 200, None)]);
        assert!(t.contains(a));
        t.trash(a);
        assert!(!t.contains(a));
        assert_eq!(t.journal_removed().iter().map(|n| n.id).collect::<Vec<_>>(), [a]);
    }

    #[test]
    fn deletions_below_a_missing_ancestor_are_trash_entries() {
        let (gone, p, d, inner, e) = (NodeId::random(), NodeId::random(), NodeId::random(), NodeId::random(), NodeId::random());
        // `d` waits below `p`, which waits for `gone`; `e` waits for `gone` directly. `inner` is
        // part of `d`'s entry.
        let t = Tree::from_nodes([
            record(p, gone, 1, None),
            record(d, p, 1, Some(20)),
            record(inner, d, 1, Some(30)),
            record(e, gone, 1, Some(10)),
        ]);
        assert_eq!(t.trashed(), [d, e]);
    }

    #[test]
    fn fold_leaves_structure_and_content_revs_untouched_while_edits_track_recent_records() {
        let (mut t, [a, b, c, d]) = sample();
        let s0 = t.structure_rev();
        let c0 = t.content_rev();
        let r0 = t.revision();

        // Folding, bulk level changes, and reverting folds must not touch structure_rev,
        // content_rev, or recent_records.
        let mark = t.journal_mark();
        t.set_collapsed(a, true);
        t.expand_to_level(ROOT, 1);
        assert!(t.revision() > r0);
        assert_eq!((t.structure_rev(), t.content_rev()), (s0, c0));
        assert_eq!(t.recent_records_since(c0).unwrap().count(), 0);
        t.rollback_to(mark);
        assert_eq!((t.structure_rev(), t.content_rev()), (s0, c0));

        // Consecutive text edits on the same node keep structure_rev steady and coalesce in recent_records.
        t.set_text(c, "t1");
        t.set_text(c, "t2");
        t.set_note(c, "n1");
        assert_eq!(t.structure_rev(), s0);
        assert_eq!(t.content_rev(), c0 + 3);
        assert_eq!(t.recent_records_since(c0).unwrap().collect::<Vec<_>>(), [c]);

        // Hundreds of edits later every baseline still replays exactly, each record once at its
        // latest change.
        let mut created = Vec::new();
        for i in 0..300 {
            created.push(t.create_at(b, i, "leaf"));
        }
        t.set_text(c, "t3");
        assert!(t.structure_rev() > s0);
        let since_c0: Vec<NodeId> = t.recent_records_since(c0).unwrap().collect();
        assert_eq!(since_c0.len(), 301);
        assert_eq!(since_c0[..300], created[..]);
        assert_eq!(since_c0[300], c);
        let before_last_two = t.content_rev() - 2;
        assert_eq!(t.recent_records_since(before_last_two).unwrap().collect::<Vec<_>>(), [created[299], c]);

        // A record with children moved to another parent says so only to readers from before it moved.
        let moved_at = t.content_rev();
        assert!(t.move_to(b, d, 0));
        let flag = |t: &Tree, since: u64| t.recent_records_with_subtree_flag_since(since).unwrap().find(|&(id, _)| id == b).map(|(_, f)| f);
        assert_eq!(flag(&t, moved_at), Some(true));
        let after_move = t.content_rev();
        t.set_text(b, "renamed");
        assert_eq!(flag(&t, moved_at), Some(true));
        assert_eq!(flag(&t, after_move), Some(false));
    }

    #[test]
    fn incremental_revert_matches_full_rebuild_across_all_structural_operations() {
        fn verify_roundtrip(t: &mut Tree, expect_incremental: bool, op: impl FnOnce(&mut Tree)) {
            t.take_journal();
            op(t);
            let changes = t.take_journal();
            assert!(!changes.is_empty());
            assert_derived(t);

            let rev_before_undo = t.content_rev();
            let redo = t.revert(&changes);
            assert_derived(t);
            if expect_incremental {
                assert!(t.recent_records_since(rev_before_undo).is_some(), "expected incremental undo without reindex");
            }

            let rev_before_redo = t.content_rev();
            let undo_again = t.revert(&redo);
            assert_derived(t);
            if expect_incremental {
                assert!(t.recent_records_since(rev_before_redo).is_some(), "expected incremental redo without reindex");
            }

            // Leave state undone for clean chaining when desired by re-undoing.
            t.revert(&undo_again);
            assert_derived(t);
        }

        // create_at
        let (mut t, [_, b, _, _]) = sample();
        verify_roundtrip(&mut t, true, |t| {
            let e = t.create_at(b, 0, "e");
            t.create_at(e, 0, "f");
        });

        // split
        let (mut t, [a, ..]) = sample();
        t.set_text(a, "hello world");
        verify_roundtrip(&mut t, true, |t| {
            t.split(a, 5);
        });

        // delete (hard delete of subtree)
        let (mut t, [a, ..]) = sample();
        verify_roundtrip(&mut t, true, |t| {
            t.delete(a);
        });
        assert!(t.contains(a));

        // indent & outdent
        let (mut t, [_, _, _, d]) = sample();
        verify_roundtrip(&mut t, true, |t| {
            assert!(t.indent(d));
        });
        let (mut t, [_, b, ..]) = sample();
        verify_roundtrip(&mut t, true, |t| {
            assert!(t.outdent(b, ROOT));
        });

        // move_up & move_down (within parent and across parents)
        let (mut t, [a, b, c, d]) = sample();
        verify_roundtrip(&mut t, true, |t| {
            assert!(t.move_up(d, ROOT));
        });
        verify_roundtrip(&mut t, true, |t| {
            assert!(t.move_down(a, ROOT));
        });
        verify_roundtrip(&mut t, true, |t| {
            assert!(t.move_down(b, ROOT));
        });
        let _ = c;

        // trash with a nested already-trashed descendant + untrash
        let (mut t, [a, b, c, _]) = sample();
        let e = t.create_at(a, 1, "live sibling of b");
        t.trash(c); // nested deletion under b -> a
        assert_derived(&t);
        t.take_journal();
        t.trash(a);
        let trash_changes = t.take_journal();
        assert_derived(&t);
        assert!(!t.contains(a) && !t.contains(b) && !t.contains(c) && !t.contains(e));

        let rev_before = t.content_rev();
        let redo_trash = t.revert(&trash_changes);
        assert_derived(&t);
        assert!(t.recent_records_since(rev_before).is_some(), "undo trash should be incremental");
        assert!(t.contains(a) && t.contains(b) && t.contains(e));
        assert!(!t.contains(c), "nested already-trashed descendant stays hidden");
        assert_eq!(t.trashed(), [c]);

        let rev_before = t.content_rev();
        t.revert(&redo_trash);
        assert_derived(&t);
        assert!(t.recent_records_since(rev_before).is_some(), "redo trash should be incremental");
        assert!(!t.contains(a) && !t.contains(b) && !t.contains(c) && !t.contains(e));

        // untrash (normal live parent)
        verify_roundtrip(&mut t, true, |t| {
            assert!(t.untrash(a));
        });
        assert!(!t.contains(a));

        // untrash when parent is also trashed (moves to ROOT -> undo falls back cleanly to reindex)
        let (mut t, [a, b, ..]) = sample();
        t.trash(b);
        t.trash(a);
        t.take_journal();
        assert!(t.untrash(b));
        let untrash_changes = t.take_journal();
        assert_derived(&t);
        let redo_untrash = t.revert(&untrash_changes);
        assert_derived(&t);
        assert!(!t.contains(b));
        assert_eq!(t.node(b).parent, a);
        t.revert(&redo_untrash);
        assert_derived(&t);
        assert!(t.contains(b) && t.parent(b) == ROOT);

        // duplicate
        let (mut t, [a, ..]) = sample();
        verify_roundtrip(&mut t, true, |t| {
            let copies = t.duplicate(&[a]);
            assert_eq!(copies.len(), 1);
        });

        // Bulk structural revert (> 128) cleanly falls back to full reindex
        let mut t = Tree::new();
        t.take_journal();
        for i in 0..140 {
            t.create_at(ROOT, i, &format!("row {i}"));
        }
        let bulk = t.take_journal();
        let rev_before = t.content_rev();
        let redo_bulk = t.revert(&bulk);
        assert_derived(&t);
        assert!(t.is_empty());
        assert!(t.recent_records_since(rev_before).is_none(), "bulk revert should fall back to reindex");
        t.revert(&redo_bulk);
        assert_derived(&t);
        assert_eq!(t.len(), 140);
    }

    #[test]
    fn from_nodes_with_purged_and_wide_purge_match_full_rebuild() {
        let gone = NodeId::random();
        let orphan = NodeId::random();
        let purged_at = Hlc { wall: 500, counter: 2, actor: 9 };
        let mut t = Tree::from_nodes_with_purged([record(orphan, gone, 100, None)], [(gone, purged_at)]);
        assert!(t.contains(orphan));
        assert_eq!(t.parent(orphan), ROOT);
        assert_eq!(t.removed_at(gone), Some(purged_at));
        assert!(t.tick() > purged_at);
        assert_derived(&t);

        // Wide parent (> 32 children) exercising binary-search removal in incremental purge.
        let wide_children: Vec<NodeId> = (0..80).map(|i| t.create_at(ROOT, i, &format!("wide {i}"))).collect();
        let target = wide_children[40];
        let sub_a = t.create_at(target, 0, "sub a");
        let _sub_b = t.create_at(sub_a, 0, "sub b");
        t.trash(target);
        assert_derived(&t);
        let purged = t.purge(target);
        assert_eq!(purged.len(), 3);
        assert!(!t.has_record(target) && !t.has_record(sub_a));
        assert_derived(&t);
    }

    #[test]
    fn node_store_dense_churn_and_subtree_reparent_flag() {
        let mut store = NodeStore::default();
        let mut expected = std::collections::HashMap::new();
        for i in 1..=200u128 {
            let id = NodeId(i);
            let mut n = Node::new(id, ROOT, format!("r{i:04}"));
            n.text = format!("node {i}");
            assert!(store.insert(id, n.clone()).is_none());
            expected.insert(id, n);
        }
        // Overwrite existing entries
        for i in (1..=200u128).step_by(3) {
            let id = NodeId(i);
            let mut n = expected[&id].clone();
            n.text = format!("updated {i}");
            let old = store.insert(id, n.clone()).unwrap();
            assert_eq!(old.text, format!("node {i}"));
            expected.insert(id, n);
        }
        // Delete in varied order (head, middle, tail) to exercise backward-shift + swap_remove
        for i in [1u128, 200, 100, 50, 51, 52, 199, 2, 150, 75] {
            let id = NodeId(i);
            assert_eq!(store.remove(&id).map(|n| n.id), Some(id));
            expected.remove(&id);
            assert!(!store.contains_key(&id));
        }
        assert_eq!(store.len(), expected.len());
        for (id, node) in &expected {
            assert_eq!(store.get(id), Some(node));
        }

        // Subtree reparent flag: leaf move => false; non-leaf reparent => true (survives coalesced text edit).
        let (mut t, [a, b, c, d]) = sample();
        assert!(t.index.live.is_empty(), "live overrides must stay empty without deletions");
        let rev0 = t.content_rev();
        assert!(t.indent(d)); // `d` is a leaf
        assert_eq!(t.recent_records_with_subtree_flag_since(rev0).unwrap().collect::<Vec<_>>(), [(d, false)]);

        let rev1 = t.content_rev();
        assert!(t.move_to(b, d, 0)); // `b` has child `c` -> reparented_subtree = true
        t.set_text(b, "b renamed"); // coalesces into same recent entry, must keep flag = true
        assert_eq!(t.recent_records_with_subtree_flag_since(rev1).unwrap().collect::<Vec<_>>(), [(b, true)]);
        assert_eq!(t.parent(c), b);
        assert_derived(&t);
        let _ = a;
    }
}
