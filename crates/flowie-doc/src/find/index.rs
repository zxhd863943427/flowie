//! Lazy incremental index of `#tag`s, `@mention`s, and normalized plain-text page labels.
//!
//! Built on first completion query rather than on workspace load, and updated in O(1) per
//! edited record via [`Tree::recent_records_since`]. Folding (`set_collapsed`) leaves
//! [`Tree::structure_rev`] and [`Tree::content_rev`] untouched, so fold operations never
//! invalidate or touch this index.

use std::collections::HashMap;
use std::hash::Hasher;
use std::sync::{Arc, Mutex};

use flowie_core::search::{contains_any_byte2, fold_into, TextMatcher};
use flowie_core::{markup, Node, NodeId, NodeIdMap, NodeIdSet, Tree, ROOT};

#[derive(Debug)]
struct NodeFindEntry {
    tokens: Box<[(Arc<str>, u32)]>,
    label: Option<u64>,
}

/// A page label by a 64-bit hash of its folded text, so the index keeps no copy of every
/// bullet's text (a collision among a million labels is about one in ten million).
#[inline]
fn label_key(folded: &str) -> u64 {
    let mut h = std::hash::DefaultHasher::new();
    h.write(folded.as_bytes());
    h.finish()
}

/// Incremental reverse index over reachable bullets for `#tag`, `@mention`, and `[[` completion.
#[derive(Debug, Default)]
pub struct FindIndex {
    initialized: bool,
    tree_id: u64,
    structure_rev: u64,
    content_rev: u64,
    per_node: NodeIdMap<NodeFindEntry>,
    tags: HashMap<Arc<str>, usize>,
    mentions: HashMap<Arc<str>, usize>,
    labels: HashMap<u64, usize>,
    scratch: String,
    rebuilds: u64,
    incremental_syncs: u64,
}

#[inline]
fn intern_inc(map: &mut HashMap<Arc<str>, usize>, raw: &str, delta: usize) -> Arc<str> {
    if let Some((existing, count)) = map.get_key_value(raw) {
        let arc = Arc::clone(existing);
        let new_count = *count + delta;
        *map.get_mut(raw).unwrap() = new_count;
        arc
    } else {
        let arc: Arc<str> = Arc::from(raw);
        map.insert(Arc::clone(&arc), delta);
        arc
    }
}

#[inline]
fn dec_count(map: &mut HashMap<Arc<str>, usize>, key: &str, delta: usize) {
    if let Some(count) = map.get_mut(key) {
        if *count <= delta {
            map.remove(key);
        } else {
            *count -= delta;
        }
    }
}

impl FindIndex {
    pub fn new() -> Self {
        Self::default()
    }

    /// Synchronize the index with `tree`, replaying only changed records when possible.
    pub fn sync(&mut self, tree: &Tree) {
        if self.initialized && self.tree_id == tree.instance_id() {
            if self.content_rev == tree.content_rev() && self.structure_rev == tree.structure_rev() {
                return;
            }
            if let Some(ids) = tree.recent_records_since(self.content_rev) {
                // Each changed record comes once, at its latest change.
                for id in ids {
                    self.sync_node(tree, id);
                    self.incremental_syncs += 1;
                }
                self.structure_rev = tree.structure_rev();
                self.content_rev = tree.content_rev();
                return;
            }
        }
        self.rebuild(tree);
    }

    fn rebuild(&mut self, tree: &Tree) {
        self.per_node.clear();
        self.tags.clear();
        self.mentions.clear();
        self.labels.clear();
        let cap = tree.len();
        if self.per_node.capacity() < cap {
            self.per_node.reserve(cap - self.per_node.capacity());
        }
        for node in tree.nodes() {
            if let Some(entry) = self.insert_node_entry(node) {
                self.per_node.insert(node.id, entry);
            }
        }
        self.initialized = true;
        self.tree_id = tree.instance_id();
        self.structure_rev = tree.structure_rev();
        self.content_rev = tree.content_rev();
        self.rebuilds += 1;
    }

    fn sync_node(&mut self, tree: &Tree, id: NodeId) {
        if id == ROOT {
            return;
        }
        if let Some(old) = self.per_node.remove(&id) {
            self.remove_node_entry(&old);
        }
        if let Some(node) = tree.get(id) {
            if let Some(entry) = self.insert_node_entry(node) {
                self.per_node.insert(id, entry);
            }
        }
    }

    fn remove_node_entry(&mut self, entry: &NodeFindEntry) {
        for (tok, count) in entry.tokens.iter() {
            let map = if tok.starts_with('@') { &mut self.mentions } else { &mut self.tags };
            dec_count(map, tok, *count as usize);
        }
        if let Some(label) = entry.label {
            if let Some(count) = self.labels.get_mut(&label) {
                *count -= 1;
                if *count == 0 {
                    self.labels.remove(&label);
                }
            }
        }
    }

    fn insert_node_entry(&mut self, node: &Node) -> Option<NodeFindEntry> {
        let mut local_tokens: Vec<(Arc<str>, u32)> = Vec::new();
        let bytes = node.text.as_bytes();
        if contains_any_byte2(bytes, b'#', b'@') {
            for run in markup::parse(&node.text) {
                let is_mention = match run.kind {
                    markup::Kind::Tag => false,
                    markup::Kind::Mention => true,
                    _ => continue,
                };
                let raw = &node.text[run.range];
                if let Some((_, count)) = local_tokens.iter_mut().find(|(t, _)| t.as_ref() == raw) {
                    *count += 1;
                    let map = if is_mention { &mut self.mentions } else { &mut self.tags };
                    *map.get_mut(raw).unwrap() += 1;
                } else {
                    let map = if is_mention { &mut self.mentions } else { &mut self.tags };
                    let arc = intern_inc(map, raw, 1);
                    local_tokens.push((arc, 1));
                }
            }
        }

        let label = if node.mirror == ROOT && !node.text.is_empty() {
            let plain = markup::plain_text_cow(&node.text);
            let trimmed = plain.trim();
            if trimmed.is_empty() {
                None
            } else {
                let key = if trimmed.is_ascii() && !trimmed.bytes().any(|b| b.is_ascii_uppercase()) {
                    label_key(trimmed)
                } else {
                    fold_into(trimmed, &mut self.scratch);
                    label_key(&self.scratch)
                };
                *self.labels.entry(key).or_default() += 1;
                Some(key)
            }
        } else {
            None
        };

        if local_tokens.is_empty() && label.is_none() {
            None
        } else {
            Some(NodeFindEntry { tokens: local_tokens.into_boxed_slice(), label })
        }
    }

    /// Complete `#tag` or `@mention` tokens starting with `query` (case-insensitive),
    /// ordered by frequency descending then token ascending, excluding exact-length matches.
    pub fn complete_tags(&mut self, tree: &Tree, sigil: char, query: &str, limit: usize) -> Vec<(String, usize)> {
        if limit == 0 || (sigil != '#' && sigil != '@') {
            return Vec::new();
        }
        self.sync(tree);
        let map = if sigil == '@' { &self.mentions } else { &self.tags };
        if map.is_empty() {
            return Vec::new();
        }
        let matcher = TextMatcher::new(query);
        let sigil_len = sigil.len_utf8();
        let min_len = matcher.as_str().len() + sigil_len;
        let mut hits: Vec<(&str, usize)> = map
            .iter()
            .filter_map(|(tag, &count)| {
                (count > 0 && tag.len() > min_len && matcher.starts_with_in(&tag[sigil_len..], &mut self.scratch, &mut false))
                    .then_some((tag.as_ref(), count))
            })
            .collect();
        hits.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
        hits.truncate(limit);
        hits.into_iter().map(|(tag, count)| (tag.to_string(), count)).collect()
    }

    /// Whether any reachable non-mirror bullet's plain-text label equals `query.trim()`
    /// (case-insensitive).
    pub fn has_page_label(&mut self, tree: &Tree, query: &str) -> bool {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return false;
        }
        self.sync(tree);
        if trimmed.is_ascii() && !trimmed.bytes().any(|b| b.is_ascii_uppercase()) {
            return self.labels.contains_key(&label_key(trimmed));
        }
        fold_into(trimmed, &mut self.scratch);
        self.labels.contains_key(&label_key(&self.scratch))
    }
}

/// Minimum reachable node count before [`QuickFind`] builds and caches a flat sorted corpus.
pub(super) const FLAT_CORPUS_THRESHOLD: usize = 2048;

/// Bullets changed since the corpus was built that its overlay holds before it is built again.
/// Lookups go through `overlay_slots`, so this only bounds the overlay's own scan.
const MAX_OVERLAY_IDS: usize = 4096;
const MAX_CACHED_CORPORA: usize = 2;

const TEXT_LEN_MASK: u32 = 0x3FFF_FFFF;
const FLAG_HAS_NON_ASCII: u32 = 1 << 30;
const FLAG_HAS_MARKUP_OR_EDGE_WS: u32 = 1 << 31;

/// Counting-sort bucket range for `base_score` (covers ~99.9% of unstarred bullets in O(N)).
const BUCKET_MIN: i32 = -1024;
const BUCKET_MAX: i32 = 4096;
const BUCKET_COUNT: usize = (BUCKET_MAX - BUCKET_MIN) as usize;

/// Bit 0: inline markup trigger byte (`plain_text_cow`); Bit 1: non-ASCII byte (>= 0x80).
const BYTE_FLAGS: [u8; 256] = {
    let mut t = [0u8; 256];
    let mut i = 0usize;
    while i < 256 {
        let b = i as u8;
        let mut f = 0u8;
        if matches!(b, b'\\' | b'`' | b'[' | b'*' | b'_' | b'~' | b'=' | b'{') {
            f |= 1;
        }
        if b >= 0x80 {
            f |= 2;
        }
        t[i] = f;
        i += 1;
    }
    t
};

/// Compact 32-byte search entry for one reachable non-mirror, non-empty bullet.
///
/// The top 2 bits of `text_len_flags` encode `FLAG_HAS_MARKUP_OR_EDGE_WS` (bit 31) and
/// `FLAG_HAS_NON_ASCII` (bit 30), leaving 30 bits for byte length (up to 1 GiB per bullet).
#[derive(Clone, Copy)]
pub(super) struct QuickEntry {
    pub(super) base_score: i32,
    pub(super) prefix: [u8; 4],
    text_start: u32,
    text_len_flags: u32,
    pub(super) id: NodeId,
}

impl QuickEntry {
    #[inline]
    fn new(base_score: i32, text: &str, text_start: u32, id: NodeId) -> Self {
        let bytes = text.as_bytes();
        let mut acc = 0u8;
        for &b in bytes {
            acc |= BYTE_FLAGS[b as usize];
        }
        let mut flags = (bytes.len() as u32) & TEXT_LEN_MASK;
        if (acc & 2) != 0 {
            flags |= FLAG_HAS_NON_ASCII;
        }
        let has_markup = (acc & 1) != 0;
        let has_edge_ws = if has_markup {
            true
        } else {
            let first = bytes[0];
            let last = bytes[bytes.len() - 1];
            let first_ws =
                if first < 0x80 { matches!(first, b'\t'..=b'\r' | b' ') } else { text.chars().next().is_some_and(char::is_whitespace) };
            first_ws
                || if last < 0x80 {
                    matches!(last, b'\t'..=b'\r' | b' ')
                } else {
                    text.chars().next_back().is_some_and(char::is_whitespace)
                }
        };
        if has_edge_ws {
            flags |= FLAG_HAS_MARKUP_OR_EDGE_WS;
        }
        Self { base_score, prefix: make_prefix(bytes), text_start, text_len_flags: flags, id }
    }

    #[inline]
    pub(super) fn text_len(&self) -> usize {
        (self.text_len_flags & TEXT_LEN_MASK) as usize
    }

    #[inline]
    pub(super) fn has_non_ascii(&self) -> bool {
        (self.text_len_flags & FLAG_HAS_NON_ASCII) != 0
    }

    #[inline]
    pub(super) fn has_markup_or_edge_ws(&self) -> bool {
        (self.text_len_flags & FLAG_HAS_MARKUP_OR_EDGE_WS) != 0
    }

    #[inline]
    pub(super) fn text<'a>(&self, arena: &'a str) -> &'a str {
        let start = self.text_start as usize;
        &arena[start..start + self.text_len()]
    }
}

#[inline]
fn make_prefix(bytes: &[u8]) -> [u8; 4] {
    let mut p = [0u8; 4];
    let k = bytes.len().min(4);
    p[..k].copy_from_slice(&bytes[..k]);
    p
}

#[inline]
pub(super) fn compute_base_score(node: &Node, depth: i64) -> i64 {
    let mut score = node.text.len() as i64 + depth * 8 - (node.modified / 3_600_000) % 1000;
    if !node.star.is_empty() {
        score -= 1_000_000;
    }
    score
}

pub(super) struct BaseQuickCorpus {
    tree_id: u64,
    pub(super) entries: Vec<QuickEntry>,
    pub(super) text_arena: String,
}

/// Cached flat sorted corpus for [`QuickFind`], with a delta overlay surviving both content
/// and local structural edits via [`Tree::recent_records_with_subtree_flag_since`].
#[derive(Clone)]
pub(super) struct QuickCorpus {
    pub(super) base: Arc<BaseQuickCorpus>,
    content_rev: u64,
    pub(super) overridden_ids: NodeIdSet,
    pub(super) overlay_entries: Vec<QuickEntry>,
    pub(super) overlay_arena: String,
    /// Where each overlay entry's id sits in `overlay_entries`.
    overlay_slots: NodeIdMap<usize>,
    /// Bytes of `overlay_arena` live entries still point at.
    overlay_live: usize,
}

impl QuickCorpus {
    pub(super) fn build(tree: &Tree) -> Option<Self> {
        // Pass 1: DFS reachable non-mirror non-empty nodes, collecting `(base_score, &Node)`
        // and summing exact `total_bytes` so `text_arena` never reallocates.
        let mut raw: Vec<(i32, &Node)> = Vec::with_capacity(tree.len());
        let mut total_bytes: usize = 0;
        let mut stack: Vec<(&[NodeId], usize)> = Vec::with_capacity(64);
        stack.push((tree.children(ROOT), 0));
        while let Some((kids, idx)) = stack.last_mut() {
            if *idx >= kids.len() {
                stack.pop();
                continue;
            }
            let id = kids[*idx];
            *idx += 1;
            let depth = (stack.len() - 1) as i64;
            let n = tree.node(id);
            if n.mirror == ROOT && !n.text.is_empty() {
                let len = n.text.len();
                if len > TEXT_LEN_MASK as usize {
                    return None;
                }
                let next_total = total_bytes.checked_add(len)?;
                if next_total > u32::MAX as usize {
                    return None;
                }
                let Ok(base_score) = i32::try_from(compute_base_score(n, depth)) else {
                    return None;
                };
                total_bytes = next_total;
                raw.push((base_score, n));
            }
            let child_kids = tree.children(id);
            if !child_kids.is_empty() {
                stack.push((child_kids, 0));
            }
        }

        if raw.is_empty() {
            let base = Arc::new(BaseQuickCorpus { tree_id: tree.instance_id(), entries: Vec::new(), text_arena: String::new() });
            return Some(Self {
                base,
                content_rev: tree.content_rev(),
                overridden_ids: NodeIdSet::default(),
                overlay_entries: Vec::new(),
                overlay_arena: String::new(),
                overlay_slots: NodeIdMap::default(),
                overlay_live: 0,
            });
        }

        // Pass 2: O(N) counting sort over `[BUCKET_MIN, BUCKET_MAX)` plus small outlier sorts.
        let mut low_outliers: Vec<(i32, &Node)> = Vec::new();
        let mut high_outliers: Vec<(i32, &Node)> = Vec::new();
        let mut counts = vec![0u32; BUCKET_COUNT];
        for &(score, node) in &raw {
            if score < BUCKET_MIN {
                low_outliers.push((score, node));
            } else if score >= BUCKET_MAX {
                high_outliers.push((score, node));
            } else {
                counts[(score - BUCKET_MIN) as usize] += 1;
            }
        }
        low_outliers.sort_unstable_by_key(|&(s, _)| s);
        high_outliers.sort_unstable_by_key(|&(s, _)| s);

        let mut offsets = vec![0usize; BUCKET_COUNT];
        let mut cursor = low_outliers.len();
        for (i, &c) in counts.iter().enumerate() {
            offsets[i] = cursor;
            cursor += c as usize;
        }

        let mut ordered = vec![raw[0]; raw.len()];
        ordered[..low_outliers.len()].copy_from_slice(&low_outliers);
        for &(score, node) in &raw {
            if (BUCKET_MIN..BUCKET_MAX).contains(&score) {
                let b = (score - BUCKET_MIN) as usize;
                let dst = offsets[b];
                ordered[dst] = (score, node);
                offsets[b] = dst + 1;
            }
        }
        ordered[cursor..].copy_from_slice(&high_outliers);

        // Pass 3: Pack `text_arena` sequentially in ascending `base_score` scan order with 0 reallocs.
        let mut text_arena = String::with_capacity(total_bytes);
        let mut entries = Vec::with_capacity(ordered.len());
        for (base_score, n) in ordered {
            let start = text_arena.len() as u32;
            text_arena.push_str(&n.text);
            entries.push(QuickEntry::new(base_score, &n.text, start, n.id));
        }

        let base = Arc::new(BaseQuickCorpus { tree_id: tree.instance_id(), entries, text_arena });
        Some(Self {
            base,
            content_rev: tree.content_rev(),
            overridden_ids: NodeIdSet::default(),
            overlay_entries: Vec::new(),
            overlay_arena: String::new(),
            overlay_slots: NodeIdMap::default(),
            overlay_live: 0,
        })
    }

    fn patch_one(&mut self, tree: &Tree, id: NodeId, seen: &mut NodeIdSet) -> Option<bool> {
        if id == ROOT || !seen.insert(id) {
            return Some(true);
        }
        self.overridden_ids.insert(id);
        if self.overridden_ids.len() > MAX_OVERLAY_IDS {
            return Some(false);
        }
        if let Some(pos) = self.overlay_slots.remove(&id) {
            let old = self.overlay_entries.swap_remove(pos);
            self.overlay_live -= old.text_len();
            if let Some(moved) = self.overlay_entries.get(pos) {
                self.overlay_slots.insert(moved.id, pos);
            }
        }
        if let Some(n) = tree.get(id) {
            if n.mirror == ROOT && !n.text.is_empty() {
                let len = n.text.len();
                if len > TEXT_LEN_MASK as usize {
                    return None;
                }
                let depth = node_depth(tree, id) as i64;
                let Ok(base_score) = i32::try_from(compute_base_score(n, depth)) else {
                    return None;
                };
                if self.overlay_arena.len() > 256 * 1024 && self.overlay_arena.len() > 2 * self.overlay_live {
                    self.compact_overlay_arena();
                }
                let start = self.overlay_arena.len();
                if start.checked_add(len).is_none_or(|end| end > u32::MAX as usize) {
                    return None;
                }
                self.overlay_arena.push_str(&n.text);
                self.overlay_live += len;
                self.overlay_slots.insert(id, self.overlay_entries.len());
                self.overlay_entries.push(QuickEntry::new(base_score, &n.text, start as u32, id));
            }
        }
        Some(true)
    }

    fn apply_patch(&mut self, tree: &Tree, changed: &[(NodeId, bool)]) -> Option<bool> {
        let mut seen = NodeIdSet::with_capacity_and_hasher(changed.len(), Default::default());
        for &(id, reparented_subtree) in changed {
            if !self.patch_one(tree, id, &mut seen)? {
                return Some(false);
            }
            if reparented_subtree && tree.contains(id) {
                let mut stack: Vec<NodeId> = tree.children(id).to_vec();
                while let Some(desc) = stack.pop() {
                    if !self.patch_one(tree, desc, &mut seen)? {
                        return Some(false);
                    }
                    let kids = tree.children(desc);
                    if !kids.is_empty() {
                        stack.extend_from_slice(kids);
                    }
                }
            }
        }
        self.content_rev = tree.content_rev();
        Some(true)
    }

    fn compact_overlay_arena(&mut self) {
        let mut fresh = String::with_capacity(self.overlay_entries.iter().map(|e| e.text_len()).sum());
        for e in &mut self.overlay_entries {
            let start = fresh.len() as u32;
            fresh.push_str(e.text(&self.overlay_arena));
            e.text_start = start;
        }
        self.overlay_arena = fresh;
    }

    /// Exact plain-text label check across all reachable non-mirror bullets using `QuickEntry`
    /// length, prefix, and markup/ASCII flags to reject >99.9% of entries without touching `text_arena`.
    pub(super) fn has_plain_label(&self, exact: &TextMatcher, scratch: &mut String) -> bool {
        for e in &self.overlay_entries {
            if exact.matches_plain_label(e.text(&self.overlay_arena), scratch) {
                return true;
            }
        }
        let needle = exact.as_str().as_bytes();
        let needle_len = needle.len();
        let exact_len = exact.exact_plain_len();
        let need_non_ascii = exact.requires_non_ascii();
        let has_overridden = !self.overridden_ids.is_empty();
        let arena = &self.base.text_arena;
        let nb0 = needle.first().copied().unwrap_or(0);
        let nb0_ascii = nb0 < 0x80;
        let nb0_mask = if nb0.is_ascii_lowercase() { 0x20 } else { 0 };

        for e in &self.base.entries {
            if need_non_ascii && !e.has_non_ascii() {
                continue;
            }
            let len = e.text_len();
            if !e.has_markup_or_edge_ws() {
                if let Some(want_len) = exact_len {
                    if len != want_len {
                        continue;
                    }
                } else if len.saturating_mul(3) < needle_len || len > needle_len.saturating_mul(4) {
                    continue;
                }
                if !exact.may_start_with_prefix(e.prefix, len) {
                    continue;
                }
                if (!has_overridden || !self.overridden_ids.contains(&e.id)) && exact.equals_in(e.text(arena), scratch) {
                    return true;
                }
            } else {
                if let Some(want_len) = exact_len {
                    if len < want_len {
                        continue;
                    }
                }
                if needle_len > 0 {
                    let b0 = e.prefix[0];
                    if b0 < 0x80
                        && (BYTE_FLAGS[b0 as usize] & 1) == 0
                        && !matches!(b0, b'\t'..=b'\r' | b' ')
                        && (!nb0_ascii || (b0 | nb0_mask) != nb0)
                    {
                        continue;
                    }
                }
                if (!has_overridden || !self.overridden_ids.contains(&e.id)) && exact.matches_plain_label(e.text(arena), scratch) {
                    return true;
                }
            }
        }
        false
    }
}

#[inline]
fn node_depth(tree: &Tree, mut id: NodeId) -> usize {
    let mut depth = 0;
    loop {
        let p = tree.parent(id);
        if p == ROOT {
            return depth;
        }
        depth += 1;
        id = p;
    }
}

static QUICK_CORPUS_CACHE: Mutex<Vec<Arc<QuickCorpus>>> = Mutex::new(Vec::new());

/// Fetch, incrementally patch, or build the cached flat corpus for `tree`.
pub(super) fn get_quick_corpus(tree: &Tree) -> Option<Arc<QuickCorpus>> {
    let tree_id = tree.instance_id();
    let content_rev = tree.content_rev();

    let patch_base: Option<(QuickCorpus, Vec<(NodeId, bool)>)> = {
        let mut cache = QUICK_CORPUS_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = cache.iter().position(|c| c.base.tree_id == tree_id) {
            if cache[pos].content_rev == content_rev {
                let hit = cache.remove(pos);
                cache.push(Arc::clone(&hit));
                return Some(hit);
            }
            if let Some(changed) = tree.recent_records_with_subtree_flag_since(cache[pos].content_rev) {
                let ids: Vec<(NodeId, bool)> = changed.collect();
                Some(((*cache[pos]).clone(), ids))
            } else {
                None
            }
        } else {
            None
        }
    };

    if let Some((mut patched, changed)) = patch_base {
        if patched.apply_patch(tree, &changed)? {
            let arc = Arc::new(patched);
            store_quick_corpus(Arc::clone(&arc));
            return Some(arc);
        }
    }

    let built = Arc::new(QuickCorpus::build(tree)?);
    store_quick_corpus(Arc::clone(&built));
    Some(built)
}

fn store_quick_corpus(corpus: Arc<QuickCorpus>) {
    let mut cache = QUICK_CORPUS_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let tree_id = corpus.base.tree_id;
    if let Some(pos) = cache.iter().position(|c| c.base.tree_id == tree_id) {
        if cache[pos].content_rev >= corpus.content_rev {
            return;
        }
        cache.remove(pos);
    }
    if cache.len() >= MAX_CACHED_CORPORA {
        cache.remove(0);
    }
    cache.push(corpus);
}

#[cfg(test)]
mod tests {
    use crate::Workspace;
    use flowie_core::{Tree, ROOT};

    #[test]
    fn incremental_index_updates_in_o1_on_edits_and_ignores_folds() {
        let mut tree = Tree::new();
        let a = tree.create_at(ROOT, 0, "Read **Rust** book #reading #rust @alice");
        let b = tree.create_at(ROOT, 1, "Write code #rust #rust @bob");
        let c = tree.create_at(b, 0, "Subtask #reading");
        let _mirror = tree.create_mirror(a, ROOT, 2).unwrap();
        let mut ws = Workspace::new(tree);

        let stats = |ws: &Workspace| {
            let idx = ws.find_index.lock().unwrap();
            (idx.rebuilds, idx.incremental_syncs)
        };

        // Lazy before first query.
        assert_eq!(stats(&ws), (0, 0));

        // Initial build indexes tags, mentions, and plain-text page labels.
        assert_eq!(ws.complete_tags('#', "", 8), [("#rust".into(), 3), ("#reading".into(), 2)]);
        assert_eq!(ws.complete_tags('#', "ru", 8), [("#rust".into(), 3)]);
        assert!(ws.complete_tags('#', "rust", 8).is_empty(), "exact-length tag is excluded");
        assert_eq!(ws.complete_tags('@', "", 8), [("@alice".into(), 1), ("@bob".into(), 1)]);
        assert!(ws.has_page_label("  read rust book #reading #rust @alice "));
        assert!(!ws.has_page_label("nonexistent"));
        assert_eq!(stats(&ws), (1, 0));

        // Collapse / expand must not trigger any rebuild or incremental sync.
        ws.tree.set_collapsed(b, true);
        ws.tree.expand_to_level(ROOT, 1);
        assert_eq!(ws.complete_tags('#', "", 8).len(), 2);
        assert_eq!(stats(&ws), (1, 0));

        // Single-node typing updates in O(1) without rebuilding.
        ws.tree.set_text(a, "**ÉTÉ** #urgent @charlie");
        assert!(ws.has_page_label("été #urgent @charlie"));
        assert!(!ws.has_page_label("read rust book #reading #rust @alice"));
        assert_eq!(ws.complete_tags('#', "", 8), [("#rust".into(), 2), ("#reading".into(), 1), ("#urgent".into(), 1)]);
        assert_eq!(ws.complete_tags('@', "", 8), [("@bob".into(), 1), ("@charlie".into(), 1)]);
        assert_eq!(stats(&ws), (1, 1));

        // Creating a bullet with markup label updates incrementally too.
        let d = ws.tree.create_at(ROOT, 3, "  **Été**  ");
        assert!(ws.has_page_label("été"));
        assert_eq!(stats(&ws), (1, 2));
        ws.tree.remove(d);
        assert!(!ws.has_page_label("été"));
        assert_eq!(stats(&ws), (1, 3));

        // Trashing `b` removes both `b` and its child `c` incrementally; untrashing restores them.
        ws.tree.trash(b);
        assert_eq!(ws.complete_tags('#', "", 8), [("#urgent".into(), 1)]);
        assert_eq!(ws.complete_tags('@', "", 8), [("@charlie".into(), 1)]);
        assert_eq!(stats(&ws).0, 1);

        ws.tree.untrash(b);
        assert_eq!(ws.complete_tags('#', "", 8), [("#rust".into(), 2), ("#reading".into(), 1), ("#urgent".into(), 1)]);

        // Replacing `ws.tree` with a new Tree instance invalidates via `instance_id`.
        let mut fresh = Tree::new();
        fresh.create_at(ROOT, 0, "Fresh Page #fresh");
        ws.tree = fresh;
        assert!(ws.has_page_label("fresh page #fresh"));
        assert!(!ws.has_page_label("été"));
        assert_eq!(ws.complete_tags('#', "", 8), [("#fresh".into(), 1)]);
        let _ = c;
    }
}
