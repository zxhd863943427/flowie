//! Keep the flattened rows, list positions, and row animations in sync.

use flowie_core::{merge_leaving, DisplayRow, NodeId, Row, ROOT};
use gpui::{px, ListAlignment, ListState, Pixels};

use super::{Outline, Target, HEAD};

/// Above this many rows appearing or disappearing at once, they do without the
/// grow and shrink animation.
const MAX_ANIMATED_ROWS: usize = 150;

/// Above this many new rows at once, the list is reset rather than spliced (see
/// `Outline::row_height_hint`).
const BULK_ROWS: usize = 200;

/// Amortize a workspace-wide index only for large navigable outlines.
const PREORDER_THRESHOLD: usize = 4096;

/// Maximum rows sampled when estimating GPUI's uniform fallback height.
const HINT_SAMPLE: usize = 64;
use crate::ui::anim::{self, Channel};

/// Evenly spaced indices across `0..len`, capped at `max_samples`.
fn sample_indices(len: usize, max_samples: usize) -> impl Iterator<Item = usize> {
    let step = len.div_ceil(max_samples.max(1)).max(1);
    (0..len).step_by(step)
}

pub(super) fn outline_list() -> ListState {
    ListState::new(0, ListAlignment::Top, px(600.))
}

/// Visible preorder shared by ordinary zoom views of the same document revision.
pub(super) struct Preorder {
    revision: u64,
    rows: Vec<Row>,
    mirrors: Vec<usize>,
    segments: std::collections::HashMap<NodeId, std::ops::Range<usize>>,
    positions: std::collections::HashMap<NodeId, usize>,
}

impl Preorder {
    fn new(tree: &flowie_core::Tree) -> Self {
        let mut rows = Vec::with_capacity(tree.len());
        let mut mirrors = Vec::new();
        let mut segments = std::collections::HashMap::new();
        let mut pending = vec![ROOT];
        while let Some(root) = pending.pop() {
            let start = rows.len();
            let mut levels = vec![tree.children(root).iter()];
            while !levels.is_empty() {
                let depth = levels.len() - 1;
                let Some(&id) = levels[depth].next() else {
                    levels.pop();
                    continue;
                };
                let node = tree.node(id);
                if node.mirror != ROOT {
                    mirrors.push(rows.len());
                }
                rows.push(Row { id, depth: depth as u16 });
                let children = tree.children(id);
                if !children.is_empty() {
                    if node.collapsed {
                        pending.push(id);
                    } else {
                        levels.push(children.iter());
                    }
                }
            }
            segments.insert(root, start..rows.len());
        }
        let positions = rows.iter().enumerate().map(|(i, row)| (row.id, i)).collect();
        Self { revision: tree.outline_revision(), rows, mirrors, segments, positions }
    }

    pub(super) fn rows_at_revision(&self, revision: u64) -> Option<&[Row]> {
        (self.revision == revision).then_some(&self.rows)
    }

    fn page(&self, root: NodeId) -> Option<(usize, Vec<Row>)> {
        let (range, base) = if let Some(range) = self.segments.get(&root) {
            (range.clone(), 0)
        } else {
            let index = *self.positions.get(&root)?;
            let depth = self.rows[index].depth;
            let start = index + 1;
            let len = self.rows[start..].iter().take_while(|row| row.depth > depth).count();
            (start..start + len, u32::from(depth) + 1)
        };
        let first = self.mirrors.partition_point(|&i| i < range.start);
        if self.mirrors.get(first).is_some_and(|&i| i < range.end) {
            return None;
        }
        let mut rows = self.rows[range.clone()].to_vec();
        if base != 0 {
            for row in &mut rows {
                row.depth = (u32::from(row.depth) - base) as u16;
            }
        }
        Some((range.start, rows))
    }
}

impl Outline {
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
        // Never draw a page that no longer exists (deleted while zoomed into it).
        if self.zoom != ROOT && !self.ws.tree.contains(self.zoom) {
            self.zoom = ROOT;
            reset_list = true;
        }
        let start = std::env::var_os("FLOWIE_LAYOUT_TIMING").map(|_| std::time::Instant::now());
        let opts = self.view_options();
        self.highlight_terms = opts.query.as_ref().map(|q| q.highlight_terms()).unwrap_or_default();
        let tree = &self.ws.tree;
        if self.preorder.as_ref().is_some_and(|index| index.revision != tree.outline_revision()) {
            self.preorder = None;
        }
        let ordinary = !opts.hide_completed
            && opts.query.as_ref().is_none_or(|q| q.is_empty())
            && !self.zoom.is_virtual()
            && (self.zoom == ROOT || tree.node(self.zoom).mirror == ROOT);
        // Build only after encountering a wide outline or navigating away from a large view.
        if ordinary
            && self.preorder.is_none()
            && (tree.children(self.zoom).len() >= PREORDER_THRESHOLD || (reset_list && self.rows.len() >= PREORDER_THRESHOLD))
        {
            self.preorder = Some(Preorder::new(tree));
        }
        self.preorder_start = None;
        let new_rows = if let Some((start, rows)) = self.preorder.as_ref().filter(|_| ordinary).and_then(|index| index.page(self.zoom)) {
            self.preorder_start = Some(start);
            rows
        } else {
            let (rows, virtuals) = flowie_core::flatten_mapped(tree, self.zoom, &opts);
            self.ws.tree.add_virtuals(virtuals);
            rows
        };
        // Rows growing in or shrinking out are each drawn every frame until done, so
        // folding a big subtree (or expand all) would animate thousands at once and
        // stutter: past a screenful or so, rows come and go at once instead.
        let animate = animate && new_rows.len().abs_diff(self.rows.len()) <= MAX_ANIMATED_ROWS;
        let old_display = std::mem::take(&mut self.display);
        let new_display: Vec<DisplayRow> = if animate {
            let old: Vec<Row> = old_display
                .iter()
                .filter(|d| !d.leaving || !self.anims.is_leaving_done(d.row.id))
                .filter(|d| self.ws.tree.contains(d.row.id) || self.ghosts.contains_key(&self.ws.tree.resolve(d.row.id)) || d.leaving)
                .map(|d| d.row)
                .collect();
            let old_ids: std::collections::HashSet<NodeId> = old_display.iter().filter(|d| !d.leaving).map(|d| d.row.id).collect();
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
            // Leaving rows of deleted nodes render from their snapshot.
            merged
                .into_iter()
                .filter(|d| !d.leaving || self.ws.tree.contains(d.row.id) || self.ghosts.contains_key(&self.ws.tree.resolve(d.row.id)))
                .collect()
        } else {
            new_rows.iter().map(|&row| DisplayRow { row, leaving: false }).collect()
        };
        self.row_pos.clear();
        if self.preorder_start.is_none() {
            self.row_pos.extend(new_rows.iter().enumerate().map(|(ix, r)| (r.id, ix)));
        }
        self.rows = new_rows;
        let rows_ready = start.map(|s| s.elapsed());
        self.set_display(&old_display, new_display, reset_list);
        if let (Some(start), Some(rows)) = (start, rows_ready) {
            eprintln!("outline rows={} flatten/index={rows:?} list={:?}", self.rows.len(), start.elapsed() - rows);
        }
    }

    /// Install a new display list: index it, then splice or reset the list view.
    fn set_display(&mut self, old: &[DisplayRow], new: Vec<DisplayRow>, reset_list: bool) {
        self.display_pos.clear();
        if new.len() != self.rows.len() {
            // Without leaving rows the live index already gives display positions.
            self.display_pos.reserve(new.len());
            for (ix, d) in new.iter().enumerate() {
                // A live row wins over a leaving copy of the same id.
                self.display_pos
                    .entry(d.row.id)
                    .and_modify(|v| {
                        if !d.leaving {
                            *v = ix
                        }
                    })
                    .or_insert(ix);
            }
        }
        if reset_list {
            self.list.reset_with_uniform_height(new.len() + HEAD + 1, self.row_height_hint(&new));
        } else {
            self.splice_list(old, &new);
        }
        self.display = new;
        self.heights.invalidate();
    }

    /// Tell the list which items changed, preserving scroll position.
    fn splice_list(&self, old: &[DisplayRow], new: &[DisplayRow]) {
        let scroll_top = self.list.logical_scroll_top();
        // `top` is the display row at the top; None while the page header is.
        let top = scroll_top.item_ix.checked_sub(HEAD);
        let anchor = top.and_then(|ix| old.get(ix)).map(|d| d.row.id);
        let prefix = old.iter().zip(new).take_while(|(a, b)| a == b).count();
        let suffix = old[prefix..].iter().rev().zip(new[prefix..].iter().rev()).take_while(|(a, b)| a == b).count();
        let old_end = old.len() - suffix;
        let new_count = new.len() - suffix - prefix;
        // Besides the rows, the list has the page header first and the
        // click-to-add footer last.
        if self.list.item_count() != old.len() + HEAD + 1 {
            self.list.reset_with_uniform_height(new.len() + HEAD + 1, self.row_height_hint(new));
            return;
        }
        if old_end == prefix && new_count == 0 {
            return; // nothing changed
        }
        if new_count > BULK_ROWS {
            // Many new rows (expand all, a large paste): start over with a height
            // estimate for every row, so the scrollbar is about right from the start.
            self.list.reset_with_uniform_height(new.len() + HEAD + 1, self.row_height_hint(new));
        } else {
            self.list.splice(prefix + HEAD..old_end + HEAD, new_count);
        }
        // With the header at the top, the rows below it can change freely.
        let Some(top) = top else { return };
        // Keep the row that was at the top where it was, by identity.
        if let Some(ix) = anchor.and_then(|id| self.display_position(id)) {
            self.list.scroll_to(gpui::ListOffset { item_ix: ix + HEAD, offset_in_item: scroll_top.offset_in_item });
        } else if !old.is_empty() && top == old.len() {
            self.list.scroll_to(gpui::ListOffset { item_ix: new.len() + HEAD, offset_in_item: scroll_top.offset_in_item });
        } else if let Some(row) = old.get(top) {
            let ancestor = old[..top].iter().rev().filter(|d| d.row.depth < row.row.depth).find_map(|d| self.display_position(d.row.id));
            let neighbor = || old[top..].iter().chain(old[..top].iter().rev()).find_map(|d| self.display_position(d.row.id));
            let item_ix = ancestor.or_else(neighbor).map_or(0, |ix| ix + HEAD);
            self.list.scroll_to(gpui::ListOffset { item_ix, offset_in_item: px(0.) });
        }
    }

    /// Uniform fallback height for GPUI's `ListState` before items are measured
    /// (so wheel scrolling and `scroll_to` have a sensible scale before the real
    /// `HeightMap` takes over). Reuses cached heights when available and samples
    /// at most `HINT_SAMPLE` rows so bulk refreshes stay O(1).
    pub fn row_height_hint(&self, rows: &[DisplayRow]) -> gpui::Pixels {
        if rows.is_empty() {
            return px(super::LINE_H + 6.0);
        }
        let tree = &self.ws.tree;
        // The text column's width: the list's (or a typical window's before the
        // first layout), at most the content width setting.
        let list_w = f32::from(self.list.viewport_bounds().size.width);
        let list_w = if list_w > 0. { list_w } else { 900. };
        let column = self.config.content_width.max_px().map_or(list_w, |max| list_w.min(max));
        let (mut total, mut count) = (0.0f32, 0usize);
        for ix in sample_indices(rows.len(), HINT_SAMPLE) {
            let d = rows[ix];
            if d.leaving {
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
        if self.display.len() != self.rows.len() && self.display.iter().any(|d| d.leaving && self.anims.is_leaving_done(d.row.id)) {
            let old = std::mem::take(&mut self.display);
            let ids: Vec<NodeId> = old.iter().filter(|d| d.leaving && self.anims.is_leaving_done(d.row.id)).map(|d| d.row.id).collect();
            let new: Vec<DisplayRow> = old.iter().copied().filter(|d| !(d.leaving && self.anims.is_leaving_done(d.row.id))).collect();
            for id in ids {
                self.anims.clear_leave(id);
                let real = self.ws.tree.resolve(id);
                if !self.ws.tree.contains(real) {
                    self.ghosts.remove(&real);
                }
            }
            self.set_display(&old, new, false);
        }
        self.anims.gc();
        if !self.ghosts.is_empty() && self.display.len() == self.rows.len() {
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
            || self.display.len() != self.rows.len()
            || self.wheel.running()
            || self.follow_edit > 0
    }

    pub fn row_index(&self, id: NodeId) -> Option<usize> {
        if let Some(start) = self.preorder_start {
            let index = self.preorder.as_ref()?.positions.get(&id)?.checked_sub(start)?;
            return (index < self.rows.len()).then_some(index);
        }
        self.row_pos.get(&id).copied()
    }

    pub fn display_index(&self, id: NodeId) -> Option<usize> {
        self.display_position(id).filter(|&ix| !self.display[ix].leaving)
    }

    fn display_position(&self, id: NodeId) -> Option<usize> {
        if self.display_pos.is_empty() {
            self.row_index(id)
        } else {
            self.display_pos.get(&id).copied()
        }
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
        if self.list.viewport_bounds().size.height <= Pixels::ZERO {
            return;
        }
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
    use super::*;

    #[test]
    fn preorder_pages_match_nested_folds_and_local_row_positions() {
        let mut tree = flowie_core::Tree::new();
        let a = tree.create_at(ROOT, 0, "a");
        let b = tree.create_at(a, 0, "b");
        let c = tree.create_at(b, 0, "c");
        let d = tree.create_at(c, 0, "d");
        let sibling = tree.create_at(ROOT, 1, "sibling");
        tree.set_collapsed(a, true);
        tree.set_collapsed(c, true);
        let index = Preorder::new(&tree);
        tree.set_text(c, "edited");
        assert_eq!(index.revision, tree.outline_revision());
        for root in [ROOT, a, b, c, d, sibling] {
            let (start, rows) = index.page(root).unwrap();
            assert_eq!(rows, flowie_core::flatten(&tree, root, &Default::default()));
            for (i, row) in rows.iter().enumerate() {
                assert_eq!(index.positions[&row.id] - start, i);
            }
        }
        tree.set_collapsed(c, false);
        assert_ne!(index.revision, tree.outline_revision());
    }

    #[test]
    fn mirror_falls_back_only_in_views_that_display_it() {
        let mut tree = flowie_core::Tree::new();
        let a = tree.create_at(ROOT, 0, "a");
        let b = tree.create_at(ROOT, 1, "b");
        tree.create_at(b, 0, "child");
        tree.create_mirror(b, a, 0).unwrap();
        tree.set_collapsed(a, true);
        let index = Preorder::new(&tree);
        assert!(index.page(a).is_none());
        for root in [ROOT, b] {
            assert_eq!(index.page(root).unwrap().1, flowie_core::flatten(&tree, root, &Default::default()));
        }
    }

    #[test]
    #[ignore = "local database benchmark"]
    fn profile_preorder() {
        let path = std::env::var("FLOWIE_BENCH_DB").unwrap();
        let c = rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let (nodes, _) = flowie_core::store::load(&c).unwrap();
        let tree = flowie_core::Tree::from_nodes(nodes);
        let root = tree.records().max_by_key(|n| tree.children(n.id).len()).unwrap().id;
        let start = std::time::Instant::now();
        let index = Preorder::new(&tree);
        println!("build {:?}", start.elapsed());
        for _ in 0..5 {
            let start = std::time::Instant::now();
            let old = flowie_core::flatten(&tree, root, &Default::default());
            let positions: std::collections::HashMap<_, _> = old.iter().enumerate().map(|(i, r)| (r.id, i)).collect();
            std::hint::black_box(&positions);
            let t = start.elapsed();
            let start = std::time::Instant::now();
            let (_, new) = index.page(root).unwrap();
            println!("{} old {:?}, new {:?}", new.len(), t, start.elapsed());
            assert_eq!(new, old);
        }
    }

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
}
