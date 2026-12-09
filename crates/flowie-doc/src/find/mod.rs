//! Finding bullets: the palette's quick find (go to, move to, link to), search with the filter
//! syntax (`flowie_core::search`), incremental completion indices (`FindIndex`), and the Markdown
//! link to a bullet. The desktop and the native apps (flowie-ffi) both call these.

mod index;

use std::collections::BinaryHeap;
use std::sync::Arc;

use flowie_core::search::{OutlineCursor, Query, SearchScratch, TextMatcher};
use flowie_core::{markup, NodeId, NodeIdSet, Tree, ROOT};

pub use index::FindIndex;

use index::{compute_base_score, get_quick_corpus, QuickCorpus, FLAT_CORPUS_THRESHOLD};

/// Bullets whose text has every word of `query` (any case), best first: starred ones, then
/// ones starting with the first word, then short, shallow and recently changed ones. Mirrors,
/// empty bullets, and `exclude` with everything under them are left out. An empty query
/// matches every bullet with text. At most `limit`.
pub fn quick_find(tree: &Tree, query: &str, limit: usize, exclude: &[NodeId]) -> Vec<NodeId> {
    let mut scan = QuickFind::new(tree, query, limit, exclude, false);
    scan.advance(tree, usize::MAX);
    scan.finish().0
}

const _: fn() = || {
    fn send<T: Send + 'static>() {}
    send::<QuickFind>();
};

enum ScanState {
    Init,
    Direct { cursor: OutlineCursor, excluded_depth: Option<usize> },
    Corpus { corpus: Arc<QuickCorpus>, overlay_done: bool, idx: usize },
    Done,
}

#[inline]
fn is_excluded_ancestor(tree: &Tree, mut id: NodeId, exclude: &NodeIdSet) -> bool {
    while id != ROOT {
        if exclude.contains(&id) {
            return true;
        }
        id = tree.parent(id);
    }
    false
}

/// A resumable palette query. The heap retains only the requested number of results. The
/// optional exact label check shares the traversal but includes excluded destinations, since
/// an existing page anywhere in the outline suppresses “New Page”.
pub struct QuickFind {
    state: ScanState,
    words: Vec<TextMatcher>,
    limit: usize,
    best: BinaryHeap<(i64, NodeId)>,
    exclude: NodeIdSet,
    has_exclude: bool,
    exclude_root: bool,
    exact: Option<TextMatcher>,
    label_exists: bool,
    scratch: String,
}

impl QuickFind {
    pub fn new(tree: &Tree, query: &str, limit: usize, exclude: &[NodeId], check_label: bool) -> Self {
        let exclude_set: NodeIdSet = exclude.iter().map(|id| tree.resolve(*id)).collect();
        let has_exclude = !exclude_set.is_empty();
        let exclude_root = has_exclude && exclude_set.contains(&ROOT);
        let exact = (check_label && !query.trim().is_empty()).then(|| TextMatcher::new(query.trim()));
        Self {
            state: ScanState::Init,
            words: query.split_whitespace().map(TextMatcher::new).collect(),
            limit,
            best: BinaryHeap::with_capacity(limit.min(64)),
            exclude: exclude_set,
            has_exclude,
            exclude_root,
            exact,
            label_exists: false,
            scratch: String::new(),
        }
    }

    #[cfg(test)]
    fn new_direct(tree: &Tree, query: &str, limit: usize, exclude: &[NodeId], check_label: bool) -> Self {
        let mut qf = Self::new(tree, query, limit, exclude, check_label);
        qf.state = ScanState::Direct { cursor: OutlineCursor::below(ROOT), excluded_depth: None };
        qf
    }

    #[cfg(test)]
    fn new_with_corpus(tree: &Tree, query: &str, limit: usize, exclude: &[NodeId], check_label: bool) -> Self {
        let mut qf = Self::new(tree, query, limit, exclude, check_label);
        if let Some(corpus) = get_quick_corpus(tree) {
            qf.state = ScanState::Corpus { corpus, overlay_done: false, idx: 0 };
        }
        qf
    }

    /// Pick how to scan: the outline's cached flat corpus (prepared or patched here) on a
    /// large outline, otherwise the outline itself. [`advance`](Self::advance) does this first.
    pub fn prepare(&mut self, tree: &Tree) {
        if matches!(self.state, ScanState::Init) {
            self.state = if tree.len() >= FLAT_CORPUS_THRESHOLD {
                match get_quick_corpus(tree) {
                    Some(corpus) => ScanState::Corpus { corpus, overlay_done: false, idx: 0 },
                    None => ScanState::Direct { cursor: OutlineCursor::below(ROOT), excluded_depth: None },
                }
            } else {
                ScanState::Direct { cursor: OutlineCursor::below(ROOT), excluded_depth: None }
            };
        }
    }

    /// Whether the rest of a [`prepare`](Self::prepare)d scan reads only its corpus, not the
    /// tree, so [`advance_detached`](Self::advance_detached) can run it on another thread.
    pub fn is_detached(&self) -> bool {
        matches!(self.state, ScanState::Corpus { .. } | ScanState::Done) && !self.has_exclude
    }

    /// [`advance`](Self::advance) for a scan that [`is_detached`](Self::is_detached).
    pub fn advance_detached(&mut self, budget: usize) -> bool {
        assert!(self.is_detached(), "a quick find that reads the tree needs it");
        self.advance_in(None, budget)
    }

    /// Process at most `budget` nodes. Restart if the tree changes between batches.
    pub fn advance(&mut self, tree: &Tree, budget: usize) -> bool {
        self.prepare(tree);
        self.advance_in(Some(tree), budget)
    }

    fn advance_in(&mut self, tree: Option<&Tree>, budget: usize) -> bool {
        let excluded = |exclude: &NodeIdSet, id| tree.is_some_and(|t| is_excluded_ancestor(t, id, exclude));
        if matches!(self.state, ScanState::Done) {
            return true;
        }
        if (self.exclude_root || self.limit == 0) && (self.exact.is_none() || self.label_exists) {
            self.state = ScanState::Done;
            return true;
        }
        let done = match &mut self.state {
            ScanState::Direct { cursor, excluded_depth } => {
                let tree = tree.expect("an outline walk reads the tree");
                let mut finished = false;
                for _ in 0..budget {
                    let Some((id, depth)) = cursor.next(tree) else {
                        finished = true;
                        break;
                    };
                    if self.has_exclude {
                        if excluded_depth.is_some_and(|d| depth <= d) {
                            *excluded_depth = None;
                        }
                        if excluded_depth.is_none() && (self.exclude_root || self.exclude.contains(&id)) {
                            *excluded_depth = Some(depth);
                        }
                        if excluded_depth.is_some() && (self.exact.is_none() || self.label_exists) {
                            cursor.skip_children();
                            continue;
                        }
                    }
                    let n = tree.node(id);
                    if n.mirror != ROOT || n.text.is_empty() {
                        continue;
                    }
                    if !self.label_exists {
                        if let Some(exact) = &self.exact {
                            if exact.matches_plain_label(&n.text, &mut self.scratch) {
                                self.label_exists = true;
                                if self.exclude_root || self.limit == 0 {
                                    finished = true;
                                    break;
                                }
                            }
                        }
                    }
                    if excluded_depth.is_some() || self.limit == 0 {
                        continue;
                    }
                    let mut folded = false;
                    if !self.words.iter().all(|w| w.contains_in(&n.text, &mut self.scratch, &mut folded)) {
                        continue;
                    }
                    let mut score = compute_base_score(n, depth as i64);
                    if self.words.first().is_some_and(|w| w.starts_with_in(&n.text, &mut self.scratch, &mut folded)) {
                        score -= 10_000;
                    }
                    let candidate = (score, id);
                    if self.best.len() < self.limit {
                        self.best.push(candidate);
                    } else if let Some(mut worst) = self.best.peek_mut() {
                        if candidate < *worst {
                            *worst = candidate;
                        }
                    }
                }
                finished
            }
            ScanState::Corpus { corpus, overlay_done, idx } => {
                if !*overlay_done {
                    if !self.label_exists {
                        if let Some(exact) = &self.exact {
                            if corpus.has_plain_label(exact, &mut self.scratch) {
                                self.label_exists = true;
                            }
                        }
                    }
                    if self.exclude_root || self.limit == 0 {
                        self.state = ScanState::Done;
                        return true;
                    }
                    let any_non_ascii_word = self.words.iter().any(TextMatcher::requires_non_ascii);
                    for e in &corpus.overlay_entries {
                        if any_non_ascii_word && !e.has_non_ascii() {
                            continue;
                        }
                        let text = e.text(&corpus.overlay_arena);
                        let base_score = e.base_score as i64;
                        let mut folded = false;
                        if !self.words.iter().all(|w| w.contains_in(text, &mut self.scratch, &mut folded)) {
                            continue;
                        }
                        let starts = self.words.first().is_some_and(|w| {
                            w.may_start_with_prefix(e.prefix, e.text_len()) && w.starts_with_in(text, &mut self.scratch, &mut folded)
                        });
                        let score = if starts { base_score - 10_000 } else { base_score };
                        let candidate = (score, e.id);
                        if self.best.len() == self.limit && candidate >= *self.best.peek().unwrap() {
                            continue;
                        }
                        if self.has_exclude && excluded(&self.exclude, e.id) {
                            continue;
                        }
                        if self.best.len() < self.limit {
                            self.best.push(candidate);
                        } else if let Some(mut worst) = self.best.peek_mut() {
                            if candidate < *worst {
                                *worst = candidate;
                            }
                        }
                    }
                    *overlay_done = true;
                }

                let entries = &corpus.base.entries;
                let arena = &corpus.base.text_arena;
                let has_overridden = !corpus.overridden_ids.is_empty();
                let any_non_ascii_word = self.words.iter().any(TextMatcher::requires_non_ascii);
                let max_bonus: i64 = if self.words.is_empty() { 0 } else { 10_000 };
                let end = (*idx).saturating_add(budget).min(entries.len());
                let mut finished = false;

                for e in &entries[*idx..end] {
                    let base_score = e.base_score as i64;
                    let need_starts_with = if self.best.len() == self.limit {
                        let worst = *self.best.peek().unwrap();
                        if base_score - max_bonus > worst.0 {
                            finished = true;
                            break;
                        }
                        base_score > worst.0
                    } else {
                        false
                    };
                    if has_overridden && corpus.overridden_ids.contains(&e.id) {
                        continue;
                    }
                    if any_non_ascii_word && !e.has_non_ascii() {
                        continue;
                    }
                    if need_starts_with {
                        let w0 = &self.words[0];
                        if !w0.may_start_with_prefix(e.prefix, e.text_len()) {
                            continue;
                        }
                        let text = e.text(arena);
                        let mut folded = false;
                        if !w0.starts_with_in(text, &mut self.scratch, &mut folded) {
                            continue;
                        }
                        if self.words.len() > 1 && !self.words[1..].iter().all(|w| w.contains_in(text, &mut self.scratch, &mut folded)) {
                            continue;
                        }
                        if self.has_exclude && excluded(&self.exclude, e.id) {
                            continue;
                        }
                        let candidate = (base_score - 10_000, e.id);
                        if let Some(mut worst) = self.best.peek_mut() {
                            if candidate < *worst {
                                *worst = candidate;
                            }
                        }
                    } else if self.words.is_empty() {
                        if self.has_exclude && excluded(&self.exclude, e.id) {
                            continue;
                        }
                        let candidate = (base_score, e.id);
                        if self.best.len() < self.limit {
                            self.best.push(candidate);
                        } else if let Some(mut worst) = self.best.peek_mut() {
                            if candidate < *worst {
                                *worst = candidate;
                            }
                        }
                    } else {
                        let text = e.text(arena);
                        let mut folded = false;
                        if !self.words.iter().all(|w| w.contains_in(text, &mut self.scratch, &mut folded)) {
                            continue;
                        }
                        let w0 = &self.words[0];
                        let starts =
                            w0.may_start_with_prefix(e.prefix, e.text_len()) && w0.starts_with_in(text, &mut self.scratch, &mut folded);
                        let score = if starts { base_score - 10_000 } else { base_score };
                        let candidate = (score, e.id);
                        if self.best.len() == self.limit && candidate >= *self.best.peek().unwrap() {
                            continue;
                        }
                        if self.has_exclude && excluded(&self.exclude, e.id) {
                            continue;
                        }
                        if self.best.len() < self.limit {
                            self.best.push(candidate);
                        } else if let Some(mut worst) = self.best.peek_mut() {
                            if candidate < *worst {
                                *worst = candidate;
                            }
                        }
                    }
                }
                *idx = end;
                finished || *idx >= entries.len()
            }
            ScanState::Init | ScanState::Done => true,
        };

        if done {
            self.state = ScanState::Done;
        }
        done
    }

    pub fn finish(self) -> (Vec<NodeId>, bool) {
        (self.best.into_sorted_vec().into_iter().map(|(_, id)| id).collect(), self.label_exists)
    }
}

/// Every bullet `query` matches (mirrors left out), the most recently changed first.
pub fn search(tree: &Tree, query: &Query) -> Vec<NodeId> {
    let now = flowie_core::tree::now_millis();
    let mut scratch = SearchScratch::default();
    let mut hits: Vec<NodeId> =
        tree.nodes().filter(|n| n.mirror == ROOT && query.matches_with(n, now, &mut scratch)).map(|n| n.id).collect();
    hits.sort_by_key(|id| std::cmp::Reverse(tree.node(*id).modified));
    hits
}

/// A Markdown link to bullet `id` (a mirror's source): `[its text](flowie:ID)`, using a
/// concise plain concept label derived by `markup::default_link_label`; `untitled` when it has none.
pub fn link(tree: &Tree, id: NodeId, untitled: &str) -> String {
    let src = tree.source(id);
    let text = markup::plain_text(&tree.node(src).text);
    let label = if text.trim().is_empty() { untitled.to_string() } else { markup::default_link_label(&text) };
    let label = if label.is_empty() { untitled.to_string() } else { label };
    format!("[{label}](flowie:{src})")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quick_find_ranks_and_leaves_out() {
        let mut t = Tree::new();
        let a = t.create_at(ROOT, 0, "Groceries list");
        let b = t.create_at(a, 0, "groceries for the party");
        let c = t.create_at(ROOT, 1, "Party");
        t.create_at(ROOT, 2, "");
        t.star_at(c, 0);
        assert_eq!(quick_find(&t, "groceries", 10, &[]), [a, b], "starts with the word, then shallower");
        assert_eq!(quick_find(&t, "party", 10, &[]), [c, b], "starred first");
        assert_eq!(quick_find(&t, "groceries", 10, &[a]), Vec::<NodeId>::new(), "not into itself or under it");
        assert_eq!(quick_find(&t, "", 10, &[]).len(), 3, "an empty query: every bullet with text");
        assert_eq!(quick_find(&t, "", 1, &[]), [c]);
    }

    #[test]
    fn quick_find_batches_preserve_score_ties_and_check_excluded_plain_labels() {
        let mut t = Tree::new();
        let excluded = t.create_at(ROOT, 0, "skip");
        let nested = t.create_at(excluded, 0, "also skip");
        t.create_at(nested, 0, "**Été**");
        t.create_at(excluded, 1, "Été outside nested exclusion");
        let mut ranked = Vec::new();
        for i in 0..60 {
            let id = t.create_at(ROOT, i + 1, "Été en ville");
            ranked.push(((t.node(id).modified / 3_600_000 % 1000).wrapping_neg(), id));
        }
        ranked.sort_unstable();
        let expected: Vec<_> = ranked.iter().take(40).map(|&(_, id)| id).collect();
        for budget in [1, 7, 200] {
            let mut scan = QuickFind::new(&t, "  ÉTÉ  ", 40, &[excluded, nested], true);
            while !scan.advance(&t, budget) {}
            assert_eq!(scan.finish(), (expected.clone(), true));
        }
        let mut root_excluded = QuickFind::new(&t, "  ÉTÉ  ", 40, &[ROOT], true);
        while !root_excluded.advance(&t, 5) {}
        assert_eq!(root_excluded.finish(), (Vec::new(), true), "excluding ROOT still checks plain labels");
        assert!(quick_find(&t, "", 40, &[ROOT]).is_empty());
        assert!(quick_find(&t, "", 0, &[]).is_empty());
    }

    #[test]
    fn search_uses_the_filter_syntax() {
        let mut t = Tree::new();
        let a = t.create_at(ROOT, 0, "buy milk #errand");
        let b = t.create_at(ROOT, 1, "call mum #errand");
        t.create_at(ROOT, 2, "milk is in #fridge");
        t.set_completed(b, true);
        assert_eq!(search(&t, &Query::parse("#errand is:open")), [a]);
        let mut both = search(&t, &Query::parse("#errand"));
        both.sort();
        let mut want = vec![a, b];
        want.sort();
        assert_eq!(both, want);
        assert!(search(&t, &Query::parse("-milk -mum")).is_empty());
    }

    #[test]
    fn links_name_the_source() {
        let mut t = Tree::new();
        let a = t.create_at(ROOT, 0, "**Plan** [draft]");
        let empty = t.create_at(ROOT, 1, "");
        assert_eq!(link(&t, a, "Untitled"), format!("[Plan draft](flowie:{a})"));
        assert_eq!(link(&t, empty, "Untitled"), format!("[Untitled](flowie:{empty})"));
        let m = t.create_mirror(a, ROOT, 2).unwrap();
        assert_eq!(link(&t, m, "Untitled"), format!("[Plan draft](flowie:{a})"));
    }

    #[test]
    fn quick_find_corpus_matches_direct_across_pruning_unicode_and_incremental_edits() {
        let mut t = Tree::new();
        let excluded_root = t.create_at(ROOT, 0, "Excluded whale branch");
        let excluded_leaf = t.create_at(excluded_root, 0, "  **Été**  ");
        t.create_at(excluded_root, 1, "whale inside excluded");

        let starred = t.create_at(ROOT, 1, "Starred whale note");
        t.star_at(starred, 0);
        let edited = t.create_at(ROOT, 2, "Editable whale target");
        let emptied = t.create_at(ROOT, 3, "SoonEmptyLabel");
        let was_empty = t.create_at(ROOT, 4, "");
        let _mirror = t.create_mirror(starred, ROOT, 5).unwrap();
        t.create_at(ROOT, 6, "İstanbul city guide");
        t.create_at(ROOT, 7, "\u{212A}elvin scale");
        t.create_at(ROOT, 8, "ΟΔΥΣΣΕΥΣ");
        t.create_at(ROOT, 9, "[LongLinkLabel](https://example.com/very/long/url/that/strips/away/completely)");

        // Exceed FLAT_CORPUS_THRESHOLD (2048) with a mix of short titles, medium bullets,
        // CJK items, and very long paragraphs (> 10_500 bytes) to exercise both
        // `need_starts_with` and exact branch-and-bound early stop.
        let container = t.create_at(ROOT, 10, "Wikipedia");
        let filler_200 = "x".repeat(220);
        let filler_11k = "y".repeat(11_000);
        for i in 0..2_200 {
            let text = match i % 20 {
                0 => format!("Whale article {i}"),
                1 => format!("About whale ocean {i} {filler_200}"),
                2 => format!("另外维基百科条目 {i}"),
                3 => format!("条目说明包含另外 {i} {filler_200}"),
                4 if i < 200 => format!("Whale mega {i} {filler_11k}"),
                5 if i < 200 => format!("Mega body whale {i} {filler_11k}"),
                6 => format!("Été en ville {i}"),
                _ => format!("Ordinary bullet {i} {filler_200}"),
            };
            t.create_at(container, i, &text);
        }

        let assert_agrees = |tree: &Tree, query: &str, limit: usize, exclude: &[NodeId], check_label: bool| {
            let mut direct = QuickFind::new_direct(tree, query, limit, exclude, check_label);
            direct.advance(tree, usize::MAX);
            let want = direct.finish();

            for budget in [1, 7, 250, usize::MAX] {
                let mut corpus = QuickFind::new_with_corpus(tree, query, limit, exclude, check_label);
                while !corpus.advance(tree, budget) {}
                assert_eq!(corpus.finish(), want, "corpus mismatch for q={query:?} limit={limit} budget={budget}");
            }
            let mut detached = QuickFind::new(tree, query, limit, exclude, check_label);
            detached.prepare(tree);
            assert_eq!(detached.is_detached(), exclude.is_empty(), "q={query:?} exclude={exclude:?}");
            if detached.is_detached() {
                while !detached.advance_detached(7) {}
                assert_eq!(detached.finish(), want, "detached mismatch for q={query:?} limit={limit}");
            }
            if !check_label {
                assert_eq!(quick_find(tree, query, limit, exclude), want.0, "quick_find mismatch for q={query:?}");
            }
        };

        for q in [
            "",
            "wh",
            "whale",
            "whale ocean",
            "另",
            "另外",
            "另外 条目",
            "été",
            "istanbul",
            "kelvin",
            "οδυσσευς",
            "longlinklabel",
            "SoonEmptyLabel",
            "nonexistent-xyz",
        ] {
            assert_agrees(&t, q, 40, &[], true);
            assert_agrees(&t, q, 40, &[excluded_root], true);
            assert_agrees(&t, q, 9, &[], false);
        }
        assert_agrees(&t, "été", 40, &[ROOT], true);
        assert_agrees(&t, "été", 0, &[], true);
        assert_agrees(&t, "", 1, &[], false);
        assert_agrees(&t, "", 0, &[], false);

        // Incremental content edits (delta overlay path: structure_rev stays constant).
        t.set_text(edited, "Whale renamed uniquely");
        t.star_at(edited, 0);
        t.unstar(starred);
        t.set_text(emptied, "");
        t.set_text(was_empty, "NewlyPopulatedLabel");
        t.set_text(excluded_leaf, "RenamedExcluded");

        for q in ["whale", "renamed", "SoonEmptyLabel", "NewlyPopulatedLabel", "été", "RenamedExcluded", ""] {
            assert_agrees(&t, q, 40, &[], true);
            assert_agrees(&t, q, 40, &[excluded_root], true);
        }

        // Structural edits (`create_after`, `trash`, `untrash`, `indent`, `move_to`) survive
        // incrementally on the same `BaseQuickCorpus` without triggering a full rebuild!
        let base_before = Arc::as_ptr(&get_quick_corpus(&t).unwrap().base);
        let added = t.create_after(was_empty, "BrandNewStructuralWhale");
        let after_create = get_quick_corpus(&t).unwrap();
        assert_eq!(Arc::as_ptr(&after_create.base), base_before, "create_after must reuse BaseQuickCorpus");
        assert_agrees(&t, "BrandNewStructuralWhale", 10, &[], true);

        let child_of_added = t.create_at(added, 0, "ChildUnderMovedWhale");
        let after_child = get_quick_corpus(&t).unwrap();
        assert_eq!(Arc::as_ptr(&after_child.base), base_before, "create_at must reuse BaseQuickCorpus");
        assert_agrees(&t, "ChildUnderMovedWhale", 10, &[], true);

        // Reparenting a non-leaf node updates both the parent and its child's depth/base_score.
        assert!(t.indent(added));
        let after_indent = get_quick_corpus(&t).unwrap();
        assert_eq!(Arc::as_ptr(&after_indent.base), base_before, "small subtree indent must reuse BaseQuickCorpus");
        assert_agrees(&t, "ChildUnderMovedWhale", 10, &[], true);
        assert_agrees(&t, "BrandNewStructuralWhale", 10, &[], true);

        assert!(t.move_to(added, ROOT, 0));
        let after_move = get_quick_corpus(&t).unwrap();
        assert_eq!(Arc::as_ptr(&after_move.base), base_before, "small subtree move_to must reuse BaseQuickCorpus");
        assert_agrees(&t, "ChildUnderMovedWhale", 10, &[], true);

        t.trash(added);
        let after_trash = get_quick_corpus(&t).unwrap();
        assert_eq!(Arc::as_ptr(&after_trash.base), base_before, "small subtree trash must reuse BaseQuickCorpus");
        assert_agrees(&t, "BrandNewStructuralWhale", 10, &[], true);
        assert_agrees(&t, "ChildUnderMovedWhale", 10, &[], true);

        t.untrash(added);
        assert_agrees(&t, "BrandNewStructuralWhale", 10, &[], true);
        assert_agrees(&t, "ChildUnderMovedWhale", 10, &[], true);

        // Equal `base_score` tie-breaking across `id` must match direct scan exactly.
        let tie_parent = t.create_at(ROOT, 0, "TieGroup");
        for _ in 0..80 {
            t.create_at(tie_parent, 0, "ExactTieWhale");
        }
        assert_agrees(&t, "ExactTieWhale", 15, &[], true);
        assert_agrees(&t, "ExactTieWhale", 40, &[], false);

        // Hundreds of bullets edited across several palette uses, and a subtree of more than
        // 64 bullets moved, still patch the same base.
        let base_before = Arc::as_ptr(&get_quick_corpus(&t).unwrap().base);
        let filler: Vec<NodeId> = t.children(container).to_vec();
        for (round, chunk) in filler[..600].chunks(100).enumerate() {
            for (i, &id) in chunk.iter().enumerate() {
                t.set_text(id, &format!("Overlay whale {round} {i}"));
            }
            let corpus = get_quick_corpus(&t).unwrap();
            assert_eq!(Arc::as_ptr(&corpus.base), base_before, "round {round} must patch the base");
        }
        assert!(t.move_to(tie_parent, container, 0));
        assert_eq!(Arc::as_ptr(&get_quick_corpus(&t).unwrap().base), base_before, "a wide move must patch the base");
        for q in ["overlay whale", "overlay whale 3", "ExactTieWhale", "whale", "Ordinary bullet 7"] {
            assert_agrees(&t, q, 40, &[], true);
        }
        let _ = child_of_added;
    }
}
