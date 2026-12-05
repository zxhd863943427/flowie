//! The outline's height map, for the scrollbar.
//!
//! GPUI's list only knows the heights of the rows it has drawn, so a scrollbar built on
//! its total jumps as rows scroll into view and a drag can't land where it points. This
//! keeps a height for every list item instead, the way editors keep a height map
//! (CodeMirror's `HeightMap`), and maps the scrollbar to it:
//!
//! - **Predicted** heights for rows not drawn yet: computed from strictly width-independent
//!   [`NodeLayout`] entries (`Empty`, `SingleLine`, `UniformCjk`, and `Multi` holding L1
//!   [`WidthSummary`] + L2 `inverse_lines` jump tables in a compactable [`LayoutSlab`])
//!   populated in the background and persisted to `<db>.layout.cache` v3.
//! - **Measured** heights replace predictions as rows are drawn (stored sparsely only for
//!   drawn rows), until text, note, kind, depth or column width changes.
//! - A **RowTree** B-Tree sums heights and tracks live/display positions in O(log n), so
//!   local edits update heights without rebuilding 250k+ rows.
//!
//! The scrollbar reads its position from here and, when dragged, scrolls the list to the
//! item and offset this map gives, so where the thumb points is where it lands. While a
//! drag is on, new measurements wait, so the map holds still under the pointer.

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};
use std::path::PathBuf;
use std::rc::Rc;

use flowie_core::{
    markup,
    tree::{NodeHasher, NodeMap},
    BlockKind, NodeId, Tree, ROOT,
};
use flowie_doc::Workspace;
use gpui::{px, Context, FontId, ListOffset, ListState, Pixels, TextSystem, Window};

pub use super::height_wrap::wrap_lines;
use super::height_wrap::{self, is_cjk, NodeLayout, SlabRef, TextWrap, WidthSummaryBuilder, NONE_NOTE};
use super::layout_cache::{self, SidecarRecord, SidecarWrap};
use super::row_tree::{RowEntry, RowTree};
use super::{row_metrics, Outline, HEAD, INDENT, PAD_X};
use crate::ui::anim::Channel;

/// Prefix sums over item heights (kept for unit-test reference parity).
#[cfg(test)]
#[derive(Default)]
pub(crate) struct Fenwick {
    tree: Vec<f64>,
    values: Vec<f64>,
}

#[cfg(test)]
impl Fenwick {
    pub fn new(values: Vec<f64>) -> Fenwick {
        let mut tree = values.clone();
        for i in 0..tree.len() {
            let j = i | (i + 1);
            if j < tree.len() {
                tree[j] += tree[i];
            }
        }
        Fenwick { tree, values }
    }

    pub fn len(&self) -> usize {
        self.values.len()
    }

    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    pub fn get(&self, i: usize) -> f64 {
        self.values.get(i).copied().unwrap_or(0.)
    }

    pub fn set(&mut self, i: usize, value: f64) {
        let Some(old) = self.values.get_mut(i) else { return };
        let delta = value - *old;
        *old = value;
        let mut j = i;
        while j < self.tree.len() {
            self.tree[j] += delta;
            j |= j + 1;
        }
    }

    /// The sum of the first `i` values: where item `i` starts.
    pub fn prefix(&self, i: usize) -> f64 {
        let mut sum = 0.;
        let mut j = i.min(self.tree.len());
        while j > 0 {
            sum += self.tree[j - 1];
            j &= j - 1;
        }
        sum
    }

    pub fn total(&self) -> f64 {
        self.prefix(self.len())
    }

    /// The item at offset `y` and how far into it `y` is. Past the end: the last item.
    pub fn find(&self, y: f64) -> (usize, f64) {
        if self.is_empty() {
            return (0, 0.);
        }
        let (mut i, mut rest) = (0usize, y.max(0.));
        let mut step = self.len().next_power_of_two();
        while step > 0 {
            let next = i + step;
            if next <= self.len() && self.tree[next - 1] <= rest {
                i = next;
                rest -= self.tree[next - 1];
            }
            step /= 2;
        }
        if i >= self.len() {
            (self.len() - 1, self.get(self.len() - 1))
        } else {
            (i, rest)
        }
    }
}

/// Item heights in list order backed by `RowTree`, with measurements held back during a drag.
#[derive(Default)]
pub struct HeightMap {
    header: f64,
    footer: f64,
    has_edges: bool,
    rows: Rc<RefCell<RowTree>>,
    frozen: bool,
    pending: Vec<(usize, f64)>,
}

impl HeightMap {
    /// Backtrack just far enough to put the target at its requested viewport coordinate.
    fn anchor_before(&self, mut ix: usize, top: Pixels) -> ListOffset {
        let mut remaining = f64::from(f32::from(top));
        while ix > 0 && remaining > 0. {
            ix -= 1;
            remaining -= self.get(ix);
        }
        ListOffset { item_ix: ix, offset_in_item: px((-remaining).max(0.) as f32) }
    }

    pub fn with_rows(rows: Rc<RefCell<RowTree>>) -> Self {
        Self { header: 0.0, footer: 0.0, has_edges: false, rows, frozen: false, pending: Vec::new() }
    }

    pub fn set_rows(&mut self, rows: Rc<RefCell<RowTree>>) {
        self.rows = rows;
        self.pending.clear();
    }

    pub fn set_edges(&mut self, header: f64, footer: f64) {
        self.header = header;
        self.footer = footer;
        self.has_edges = true;
        self.pending.clear();
    }

    pub fn len(&self) -> usize {
        let n = self.rows.borrow().len();
        if !self.has_edges && n == 0 {
            0
        } else {
            n + 2
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn get(&self, i: usize) -> f64 {
        let rows = self.rows.borrow();
        let n = rows.len();
        if !self.has_edges && n == 0 {
            return 0.0;
        }
        if i == 0 {
            self.header
        } else if i <= n {
            rows.height_at(i - 1)
        } else if i == n + 1 {
            self.footer
        } else {
            0.0
        }
    }

    pub fn prefix(&self, i: usize) -> f64 {
        let rows = self.rows.borrow();
        let n = rows.len();
        if (!self.has_edges && n == 0) || i == 0 {
            return 0.0;
        }
        if i == 1 {
            return self.header;
        }
        if i <= n + 1 {
            self.header + rows.prefix_height(i - 1)
        } else {
            self.header + rows.total_height() + self.footer
        }
    }

    pub fn total(&self) -> f64 {
        let rows = self.rows.borrow();
        if !self.has_edges && rows.is_empty() {
            0.0
        } else {
            self.header + rows.total_height() + self.footer
        }
    }

    pub fn find(&self, y: f64) -> (usize, f64) {
        let rows = self.rows.borrow();
        let n = rows.len();
        if !self.has_edges && n == 0 {
            return (0, 0.0);
        }
        let mut rest = y.max(0.0);
        if self.header <= rest {
            rest -= self.header;
        } else {
            return (0, rest);
        }
        let rows_total = rows.total_height();
        if rest < rows_total {
            let (rix, into) = rows.find_height(rest);
            return (1 + rix, into);
        }
        rest -= rows_total;
        if rest >= self.footer {
            (n + 1, self.footer)
        } else {
            (n + 1, rest)
        }
    }

    #[cfg(test)]
    fn reset(&mut self, values: Vec<f64>) {
        self.pending.clear();
        if values.len() < 2 {
            self.header = 0.0;
            self.footer = 0.0;
            self.has_edges = false;
            *self.rows.borrow_mut() = RowTree::new();
            return;
        }
        self.header = values[0];
        self.footer = *values.last().unwrap();
        self.has_edges = true;
        let entries: Vec<RowEntry> = values[1..values.len() - 1]
            .iter()
            .map(|&h| {
                RowEntry::new(flowie_core::DisplayRow { row: flowie_core::Row { id: NodeId::random(), depth: 0 }, leaving: false }, h)
            })
            .collect();
        *self.rows.borrow_mut() = RowTree::from_entries(entries);
    }

    fn apply_set(&mut self, i: usize, value: f64) {
        let mut rows = self.rows.borrow_mut();
        let n = rows.len();
        if !self.has_edges && n == 0 {
            return;
        }
        if i == 0 {
            if (self.header - value).abs() >= 0.5 {
                self.header = value;
            }
        } else if i <= n {
            rows.set_height(i - 1, value);
        } else if i == n + 1 && (self.footer - value).abs() >= 0.5 {
            self.footer = value;
        }
    }

    fn set(&mut self, i: usize, value: f64) {
        if (self.get(i) - value).abs() < 0.5 {
            return;
        }
        if self.frozen {
            self.pending.push((i, value));
        } else {
            self.apply_set(i, value);
        }
    }

    fn freeze(&mut self, on: bool) {
        self.frozen = on;
        if !on {
            for (i, value) in std::mem::take(&mut self.pending) {
                self.apply_set(i, value);
            }
        }
    }
}

/// The 6 fixed font styles used to predict row heights.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FontStyle {
    Normal = 0,
    H1 = 1,
    H2 = 2,
    H3 = 3,
    Code = 4,
    Note = 5,
}

const STYLE_COUNT: usize = 6;

impl FontStyle {
    #[inline]
    pub const fn for_kind(kind: BlockKind) -> Self {
        match kind {
            BlockKind::H1 => Self::H1,
            BlockKind::H2 => Self::H2,
            BlockKind::H3 => Self::H3,
            BlockKind::Code => Self::Code,
            _ => Self::Normal,
        }
    }

    #[inline]
    pub const fn size(self) -> f32 {
        match self {
            Self::Normal => 15.0,
            Self::H1 => 22.0,
            Self::H2 => 18.5,
            Self::H3 => 16.5,
            Self::Code | Self::Note => 13.0,
        }
    }

    #[inline]
    pub const fn bold(self) -> bool {
        matches!(self, Self::H1 | Self::H2 | Self::H3)
    }

    #[inline]
    pub const fn mono(self) -> bool {
        matches!(self, Self::Code)
    }
}

#[derive(Default, Clone, Copy)]
struct FastCharHasher(u64);

impl Hasher for FastCharHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = (self.0 ^ b as u64).wrapping_mul(0x517cc1b727220a95);
        }
    }
    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.0 = (i as u64).wrapping_mul(0x517cc1b727220a95);
    }
}

type CharMap = HashMap<char, f32, BuildHasherDefault<FastCharHasher>>;

#[derive(Clone)]
struct StyleMetrics {
    ascii: [f32; 128],
    ascii_ready: bool,
    /// Direct-mapped L1 cache of `(ch as u32, advance)` for non-ASCII glyphs (0 = empty).
    fast_non_ascii: [(u32, f32); 256],
    extra: CharMap,
}

impl Default for StyleMetrics {
    fn default() -> Self {
        Self { ascii: [0.0; 128], ascii_ready: false, fast_non_ascii: [(0, 0.0); 256], extra: CharMap::default() }
    }
}

/// Pre-resolved glyph advance cache across all 6 text styles.
#[derive(Default, Clone)]
pub struct FontMetrics {
    styles: [StyleMetrics; STYLE_COUNT],
    cached_sig: Option<(u32, u64)>,
}

impl FontMetrics {
    #[inline]
    fn ensure_ascii(&mut self, style: FontStyle, advancer: &mut impl FnMut(FontStyle, char) -> f32) {
        let st = &mut self.styles[style as usize];
        if !st.ascii_ready {
            for b in 0u8..128 {
                st.ascii[b as usize] = advancer(style, b as char);
            }
            st.ascii_ready = true;
        }
    }

    #[inline]
    pub fn advance(&mut self, style: FontStyle, ch: char, advancer: &mut impl FnMut(FontStyle, char) -> f32) -> f32 {
        let code = ch as u32;
        if code < 128 {
            self.ensure_ascii(style, advancer);
            return self.styles[style as usize].ascii[code as usize];
        }
        let slot = (code as usize) & 255;
        let st = &mut self.styles[style as usize];
        let cached = st.fast_non_ascii[slot];
        if cached.0 == code {
            return cached.1;
        }
        let w = if let Some(&w) = st.extra.get(&ch) {
            w
        } else {
            let w = advancer(style, ch);
            st.extra.insert(ch, w);
            w
        };
        st.fast_non_ascii[slot] = (code, w);
        w
    }

    /// Signature of sample glyph advances across all 6 styles and display scale for sidecar validation.
    pub fn font_sig(&mut self, scale_bits: u32, advancer: &mut impl FnMut(FontStyle, char) -> f32) -> u64 {
        if let Some((cached_scale, sig)) = self.cached_sig {
            if cached_scale == scale_bits {
                return sig;
            }
        }
        const SAMPLES: [char; 10] = [' ', 'a', 'e', 'i', 'm', 'w', '0', '一', '中', '。'];
        let mut h = NodeHasher::default();
        h.write(std::env::consts::OS.as_bytes());
        h.write_u32(scale_bits);
        for style in [FontStyle::Normal, FontStyle::H1, FontStyle::H2, FontStyle::H3, FontStyle::Code, FontStyle::Note] {
            for ch in SAMPLES {
                h.write_u32(self.advance(style, ch, advancer).to_bits());
            }
        }
        let sig = h.finish();
        self.cached_sig = Some((scale_bits, sig));
        sig
    }
}

#[derive(Default)]
struct LayoutSlab {
    inverse_bytes: Vec<u8>,
    notes: Vec<TextWrap>,
    unused_bytes: usize,
}

impl LayoutSlab {
    fn clear(&mut self) {
        self.inverse_bytes.clear();
        self.notes.clear();
        self.unused_bytes = 0;
    }

    fn alloc_inverse(&mut self, bytes: &[u8]) -> Option<SlabRef> {
        if bytes.is_empty() || bytes.len() > u16::MAX as usize {
            return None;
        }
        let start = u32::try_from(self.inverse_bytes.len()).ok()?;
        let len = bytes.len() as u16;
        self.inverse_bytes.extend_from_slice(bytes);
        Some(SlabRef { start, len })
    }

    #[inline]
    fn inverse_slice(&self, r: SlabRef) -> &[u8] {
        let s = r.start as usize;
        let e = s + r.len as usize;
        &self.inverse_bytes[s..e]
    }

    #[inline]
    fn release_text_wrap(&mut self, w: TextWrap) {
        if let TextWrap::Multi { inverse, .. } = w {
            self.unused_bytes += inverse.len as usize;
        }
    }

    fn set_note_wrap(&mut self, old_ix: u32, nw: Option<TextWrap>) -> u32 {
        if old_ix != NONE_NOTE {
            let nix = old_ix as usize;
            if nix < self.notes.len() {
                let prev = self.notes[nix];
                self.notes[nix] = nw.unwrap_or(TextWrap::Empty);
                self.release_text_wrap(prev);
                return if nw.is_some() { old_ix } else { NONE_NOTE };
            }
        }
        if let Some(new_w) = nw {
            let nix = self.notes.len() as u32;
            self.notes.push(new_w);
            nix
        } else {
            NONE_NOTE
        }
    }

    fn maybe_compact(&mut self, rt: &mut RowTree) {
        if self.unused_bytes > 4 * 1024 * 1024 && self.unused_bytes * 2 > self.inverse_bytes.len() {
            self.compact(rt);
        }
    }

    fn compact(&mut self, rt: &mut RowTree) {
        let mut new_bytes = Vec::with_capacity(self.inverse_bytes.len().saturating_sub(self.unused_bytes));
        let old = &self.inverse_bytes;
        let notes = &mut self.notes;
        let copy_wrap = |w: &mut TextWrap, new_bytes: &mut Vec<u8>| {
            if let TextWrap::Multi { inverse, .. } = w {
                if inverse.len > 0 {
                    let s = inverse.start as usize;
                    let e = s + inverse.len as usize;
                    let start = new_bytes.len() as u32;
                    new_bytes.extend_from_slice(&old[s..e]);
                    inverse.start = start;
                }
            }
        };
        rt.for_each_all_entries_mut(|e| {
            if let Some(ref mut layout) = e.layout {
                copy_wrap(&mut layout.text, &mut new_bytes);
                if layout.note_ix != NONE_NOTE {
                    if let Some(nw) = notes.get_mut(layout.note_ix as usize) {
                        copy_wrap(nw, &mut new_bytes);
                    }
                }
            }
        });
        self.inverse_bytes = new_bytes;
        self.unused_bytes = 0;
    }
}

const BG_BATCH: usize = 512;

#[inline]
fn hash_str_fast(h: &mut u64, s: &str) {
    let bytes = s.as_bytes();
    *h = (*h ^ bytes.len() as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    let (chunks, rem) = bytes.as_chunks::<8>();
    for chunk in chunks {
        let v = u64::from_le_bytes(*chunk);
        *h = (*h ^ v).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    }
    for &b in rem {
        *h = (*h ^ b as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    }
}

fn fast_content_hash(text: &str, note: &str) -> u64 {
    let mut h = 0x517cc1b727220a95u64;
    hash_str_fast(&mut h, text);
    hash_str_fast(&mut h, note);
    h
}

#[inline]
fn uniform_cjk_lines(chars: u32, char_w: f32, width: f32) -> usize {
    if chars <= 1 || char_w <= 0.0 {
        return 1;
    }
    let w = width.max(0.0);
    let mut per_line = ((w / char_w).floor() as usize).max(1);
    if (per_line as f32) * char_w > w && per_line > 1 {
        per_line -= 1;
    } else if ((per_line + 1) as f32) * char_w <= w {
        per_line += 1;
    }
    (chars as usize).div_ceil(per_line)
}

/// Fast single-pass width-independent summary builder (`l2_ready = false` until background L2 completes).
fn build_wrap_fast(
    plain: &str,
    style: FontStyle,
    metrics: &mut FontMetrics,
    advancer: &mut impl FnMut(FontStyle, char) -> f32,
) -> TextWrap {
    if plain.is_empty() {
        return TextWrap::Empty;
    }
    metrics.ensure_ascii(style, advancer);
    let mut total_w = 0.0f32;
    let mut newlines = 0u16;
    let mut summary = WidthSummaryBuilder::new();
    let mut uniform_cjk = true;
    let mut cjk_chars = 0u32;
    let mut cjk_w = -1.0f32;

    if plain.is_ascii() {
        uniform_cjk = false;
        let ascii = &metrics.styles[style as usize].ascii;
        for &b in plain.as_bytes() {
            if b == b'\n' {
                summary.push_break();
                newlines = newlines.saturating_add(1);
                continue;
            }
            let w = ascii[b as usize];
            total_w += w;
            if (b as char).is_ascii_whitespace() {
                summary.push_space(w);
            } else {
                summary.push_word_char(w);
            }
        }
    } else {
        for ch in plain.chars() {
            if ch == '\n' {
                summary.push_break();
                uniform_cjk = false;
                newlines = newlines.saturating_add(1);
                continue;
            }
            let w = metrics.advance(style, ch, advancer);
            total_w += w;
            if ch.is_whitespace() {
                summary.push_space(w);
                uniform_cjk = false;
            } else if is_cjk(ch) {
                summary.push_cjk(w);
                if uniform_cjk {
                    if cjk_chars == 0 {
                        if w > 0.0 && (w * 4.0).fract() == 0.0 {
                            cjk_w = w;
                        } else {
                            uniform_cjk = false;
                        }
                    } else if w != cjk_w {
                        uniform_cjk = false;
                    }
                    cjk_chars += 1;
                }
            } else {
                summary.push_word_char(w);
                uniform_cjk = false;
            }
        }
    }

    if uniform_cjk && cjk_chars > 0 {
        return TextWrap::UniformCjk { chars: cjk_chars, char_w: cjk_w };
    }
    if newlines == 0 && total_w <= 60.0 {
        return TextWrap::SingleLine { total_w };
    }
    TextWrap::Multi { total_w, newlines, summary: summary.finish(), inverse: SlabRef::default(), l2_ready: false }
}

/// Full single-pass width-independent L1 + L2 (`60..=3600`) builder (used off-thread and for small edits).
fn build_wrap_full(
    plain: &str,
    style: FontStyle,
    metrics: &mut FontMetrics,
    measured_buf: &mut height_wrap::MeasuredBuf,
    advancer: &mut impl FnMut(FontStyle, char) -> f32,
) -> (TextWrap, Option<Vec<u8>>) {
    if plain.is_empty() {
        return (TextWrap::Empty, None);
    }
    metrics.ensure_ascii(style, advancer);
    let a = measured_buf.analyze(plain, |ch| metrics.advance(style, ch, advancer));
    if let Some((chars, char_w)) = a.uniform_cjk {
        return (TextWrap::UniformCjk { chars, char_w }, None);
    }
    if a.newlines == 0 && a.total_w <= 60.0 {
        return (TextWrap::SingleLine { total_w: a.total_w }, None);
    }
    let hi_w = (a.total_w.ceil() as u32 + 1).clamp(60, 3600) as u16;
    let inv = measured_buf.build_inverse_from_populated(60, hi_w, 0);
    let inv_opt = (!inv.is_empty() && inv.len() <= u16::MAX as usize).then_some(inv);
    (TextWrap::Multi { total_w: a.total_w, newlines: a.newlines, summary: a.summary, inverse: SlabRef::default(), l2_ready: true }, inv_opt)
}

#[inline]
fn eval_text_wrap_readonly(w: TextWrap, width: f32, slab: &LayoutSlab) -> Option<usize> {
    let width = width.max(0.0);
    match w {
        TextWrap::Empty => Some(1),
        TextWrap::SingleLine { total_w } => (total_w + 1e-3 <= width).then_some(1),
        TextWrap::UniformCjk { chars, char_w } => Some(uniform_cjk_lines(chars, char_w, width)),
        TextWrap::Multi { total_w, newlines, summary, inverse, .. } => {
            if total_w + 1e-3 <= width {
                return Some(newlines as usize + 1);
            }
            if let Some(exact) = summary.lines(width) {
                return Some(exact);
            }
            if inverse.len > 0 {
                return height_wrap::inverse_lines(slab.inverse_slice(inverse), width);
            }
            None
        }
    }
}

#[inline]
fn wrap_is_l2_ready(w: TextWrap) -> bool {
    !matches!(w, TextWrap::Multi { l2_ready: false, .. })
}

#[inline]
fn node_layout_is_complete(layout: NodeLayout, slab: &LayoutSlab) -> bool {
    wrap_is_l2_ready(layout.text)
        && (layout.note_ix == NONE_NOTE || slab.notes.get(layout.note_ix as usize).is_some_and(|nw| wrap_is_l2_ready(*nw)))
}

fn build_node_layout_fast_in(
    prev: Option<NodeLayout>,
    content_rev: u64,
    kind: BlockKind,
    src: &flowie_core::Node,
    metrics: &mut FontMetrics,
    slab: &mut LayoutSlab,
    advancer: &mut impl FnMut(FontStyle, char) -> f32,
) -> NodeLayout {
    let code = kind == BlockKind::Code;
    let style = FontStyle::for_kind(kind);
    let text = {
        let plain = if code { Cow::Borrowed(src.text.as_str()) } else { markup::plain_text_cow(&src.text) };
        build_wrap_fast(&plain, style, metrics, advancer)
    };
    let old_note_ix = if let Some(old) = prev {
        slab.release_text_wrap(old.text);
        old.note_ix
    } else {
        NONE_NOTE
    };
    let nw_opt = if src.note.is_empty() {
        None
    } else {
        let plain_note = markup::plain_text_cow(&src.note);
        Some(build_wrap_fast(&plain_note, FontStyle::Note, metrics, advancer))
    };
    let note_ix = slab.set_note_wrap(old_note_ix, nw_opt);
    NodeLayout { content_rev, kind, text, note_ix }
}

fn eval_or_wrap(
    w: TextWrap,
    raw: &str,
    st: FontStyle,
    width: f32,
    slab: &LayoutSlab,
    metrics: &mut FontMetrics,
    advancer: &mut impl FnMut(FontStyle, char) -> f32,
) -> usize {
    if let Some(l) = eval_text_wrap_readonly(w, width, slab) {
        return l;
    }
    let plain = if st == FontStyle::Code { Cow::Borrowed(raw) } else { markup::plain_text_cow(raw) };
    wrap_lines(&plain, width, |ch| metrics.advance(st, ch, advancer))
}

/// Minimum text column width assumed under extreme nesting or very narrow windows so
/// prediction keeps wrapping tightly instead of collapsing to one line.
pub const MIN_TEXT_WIDTH: f32 = 16.;

/// Available text column width for a row at `depth` and `kind` inside `column`.
pub fn row_text_width(column: f32, depth: u16, kind: BlockKind) -> f32 {
    // Row padding, indent, bullet (18) and the gap after it (6), then the block's own padding.
    let extra = match kind {
        BlockKind::Quote => 12.,
        BlockKind::Code => 16.,
        _ => 0.,
    };
    (column - 2. * PAD_X - depth as f32 * INDENT - 24. - extra).max(MIN_TEXT_WIDTH)
}

/// Key for measured row heights stored sparsely for actually-drawn items.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct MeasuredKey {
    content_rev: u64,
    image_box: Option<(u32, u32)>,
    kind: BlockKind,
    depth: u16,
    column: u32,
}

impl MeasuredKey {
    fn new(content_rev: u64, image_box: Option<(f32, f32)>, kind: BlockKind, depth: u16, column: f32) -> Self {
        Self { content_rev, image_box: image_box.map(|(w, h)| (w.to_bits(), h.to_bits())), kind, depth, column: column.to_bits() }
    }
}

struct MeasuredRow {
    key: MeasuredKey,
    height: f64,
}

/// The outline's height map and width-independent node layout caches.
#[derive(Default)]
pub struct Heights {
    map: Rc<RefCell<HeightMap>>,
    /// Rebuild the height tree at the next frame (rows or column changed).
    dirty: bool,
    /// Rows whose height needs an incremental O(log N) update (avoids full rebuild).
    pub dirty_ids: Vec<NodeId>,
    /// Measured row heights for rows actually drawn on screen.
    measured: NodeMap<MeasuredRow>,
    /// Shared slab holding L2 inverse tables and notes referenced inline by `RowTree` leaves.
    slab: LayoutSlab,
    /// Pre-resolved font advances across all 6 styles.
    metrics: FontMetrics,
    /// Cached resolved font ids and signature for `(base_font, scale_bits)`.
    cached_font: Option<(gpui::Font, u32, [FontId; 3], u64)>,
    /// Reusable scratch buffer for L2 `inverse_lines` table generation.
    measured_buf: height_wrap::MeasuredBuf,
    /// Optional database path for loading/saving `<db>.layout.cache`.
    db_path: Option<PathBuf>,
    sidecar_loaded: bool,
    sidecar_saved: bool,
    unsaved_layout_edits: usize,
    /// Active background L1+L2 precomputation job and font state.
    bg_job: Option<gpui::Task<()>>,
    bg_font_sig: Option<u64>,
    bg_complete: bool,
    scale_bits: u32,
    /// The zoom root (and no-match header state) `edges` were measured for.
    zoom: Option<(NodeId, bool)>,
    /// Measured header and footer heights for `zoom`.
    edges: (Option<f64>, Option<f64>),
    /// The text column's width the cached heights are for.
    column: f32,
}

impl Heights {
    pub fn with_row_tree(row_tree: Rc<RefCell<RowTree>>) -> Self {
        Self { map: Rc::new(RefCell::new(HeightMap::with_rows(row_tree))), ..Self::default() }
    }

    pub fn set_row_tree(&mut self, row_tree: Rc<RefCell<RowTree>>) {
        self.map.borrow_mut().set_rows(row_tree);
    }

    pub fn set_db_path(&mut self, db_path: Option<PathBuf>) {
        self.db_path = db_path;
        self.sidecar_loaded = false;
        self.sidecar_saved = false;
    }

    pub(super) fn end_drag(&mut self) {
        let mut map = self.map.borrow_mut();
        if map.frozen {
            map.freeze(false);
        }
    }

    pub fn invalidate(&mut self) {
        self.end_drag();
        self.dirty = true;
    }

    pub(super) fn anchor_for_zoom(&self, ix: usize, view: Pixels, placement: &super::navigation::ZoomPlacement) -> Option<ListOffset> {
        let map = self.map.borrow();
        if self.dirty || ix >= map.len() {
            return None;
        }
        let top = placement.desired_top(view, px(map.get(ix) as f32));
        Some(map.anchor_before(ix, top))
    }

    pub fn mark_dirty(&mut self, id: NodeId) {
        if self.dirty {
            return;
        }
        if self.dirty_ids.len() >= 2048 {
            self.dirty = true;
            self.dirty_ids.clear();
            return;
        }
        if !self.dirty_ids.contains(&id) {
            self.dirty_ids.push(id);
        }
    }

    pub fn extend_dirty_unique(&mut self, ids: impl IntoIterator<Item = NodeId>) {
        if self.dirty {
            return;
        }
        self.dirty_ids.extend(ids);
        if self.dirty_ids.len() > 2048 {
            self.dirty = true;
            self.dirty_ids.clear();
        }
    }

    pub fn invalidate_header(&mut self) {
        self.edges.0 = None;
    }

    pub fn mark_header_footer(&mut self, zoom: NodeId, empty_hint: bool) {
        let header = self.header_height(zoom, empty_hint);
        let footer = self.edges.1.unwrap_or(40.);
        self.map.borrow_mut().set_edges(header, footer);
    }

    pub fn column(&self) -> f32 {
        self.column
    }

    /// Synchronize zoom edges and clear dirty flags when inline height prediction populated all rows.
    pub fn sync_zoom_clean(&mut self, zoom: NodeId, empty_hint: bool) {
        if self.zoom != Some((zoom, empty_hint)) {
            self.zoom = Some((zoom, empty_hint));
            self.edges = (None, None);
            self.measured.clear();
        }
        let header = self.header_height(zoom, empty_hint);
        let footer = self.edges.1.unwrap_or(40.);
        self.map.borrow_mut().set_edges(header, footer);
        self.dirty = false;
        self.dirty_ids.clear();
    }

    /// Drop cached header/footer measurements whenever the zoom root (or no-match header) changes.
    fn sync_zoom(&mut self, zoom: NodeId, empty_hint: bool) -> bool {
        if self.zoom == Some((zoom, empty_hint)) {
            return false;
        }
        self.zoom = Some((zoom, empty_hint));
        self.edges = (None, None);
        self.measured.clear();
        self.dirty = true;
        true
    }

    /// Header height for `zoom`: measured for this zoom root, or its default estimate.
    fn header_height(&self, zoom: NodeId, empty_hint: bool) -> f64 {
        let measured = if self.zoom == Some((zoom, empty_hint)) { self.edges.0 } else { None };
        measured.unwrap_or(if zoom == ROOT && !empty_hint { 0. } else { 64. })
    }

    /// Drop cached sparse entries for deleted nodes and stale virtual rows when oversized.
    fn prune(&mut self, tree: &Tree, row_tree: &mut RowTree) {
        let m_limit = row_tree.len().min(2048).saturating_add(512);
        if self.measured.len() > m_limit {
            self.measured.retain(|id, _| if id.is_virtual() { row_tree.contains_live(*id) } else { tree.contains(*id) });
        }
        self.slab.maybe_compact(row_tree);
    }

    pub(super) fn map_ref(&self) -> std::cell::Ref<'_, HeightMap> {
        self.map.borrow()
    }

    /// Cached measured height for `id` if it was drawn at `depth` (and column matches).
    pub fn cached_height(&self, id: NodeId, depth: u16) -> Option<f32> {
        let col_bits = self.column.to_bits();
        self.measured.get(&id).filter(|c| c.key.depth == depth && c.key.column == col_bits).map(|c| c.height as f32)
    }

    /// Current scroll offset in pixels from this height map, when it is up to date for `zoom`.
    pub(super) fn scroll_top(&self, list: &ListState, zoom: NodeId) -> Option<f32> {
        if self.dirty || self.zoom.is_none_or(|(z, _)| z != zoom) {
            return None;
        }
        let map = self.map.borrow();
        if map.is_empty() {
            return None;
        }
        let top = list.logical_scroll_top();
        Some((map.prefix(top.item_ix) as f32 + f32::from(top.offset_in_item)).max(0.))
    }

    /// What the scrollbar shows and moves: the list, placed by this map.
    pub fn scroll_model(&self, list: &ListState) -> Rc<dyn crate::ui::scrollbar::ScrollModel> {
        Rc::new(MappedScroll { list: list.clone(), map: self.map.clone() })
    }

    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    pub fn total_height(&self) -> f64 {
        self.map.borrow().total()
    }

    pub fn prefix_height(&self, ix: usize) -> f64 {
        self.map.borrow().prefix(ix)
    }

    pub fn find_offset(&self, y: f64) -> (usize, f64) {
        self.map.borrow().find(y)
    }

    pub fn map_len(&self) -> usize {
        self.map.borrow().len()
    }

    #[inline]
    fn row_height_finish(kind: BlockKind, lines: usize, note_lines: usize, image_box: Option<(f32, f32)>) -> f64 {
        let (_font_size, line_h, top_pad) = row_metrics(kind);
        let image = image_box.map_or(0., |(_, h)| h + 6.);
        let mut h = top_pad + 3. + lines as f32 * line_h + image;
        if kind == BlockKind::Code {
            h += 8.;
        }
        if note_lines > 0 {
            h += note_lines as f32 * 20.;
        }
        f64::from(h)
    }

    #[inline]
    fn eval_layout_lines_ref(layout: NodeLayout, width: f32, slab: &LayoutSlab) -> Option<(usize, usize)> {
        let lines = eval_text_wrap_readonly(layout.text, width, slab)?;
        let note_lines =
            if layout.note_ix == NONE_NOTE { 0 } else { eval_text_wrap_readonly(slab.notes[layout.note_ix as usize], width, slab)? };
        Some((lines, note_lines))
    }

    /// Predict a single `RowEntry` height in read-only mode using its inline `NodeLayout`.
    pub fn predict_entry_cached(&self, entry: RowEntry, image_box: Option<(f32, f32)>) -> Option<f64> {
        if entry.d.leaving {
            return Some(0.0);
        }
        if self.column <= 0.0 || entry.has_image && image_box.is_none() {
            return None;
        }
        let layout = entry.layout?;
        let width = row_text_width(self.column, entry.d.row.depth, entry.kind);
        let (lines, note_lines) = Self::eval_layout_lines_ref(layout, width, &self.slab)?;
        Some(Self::row_height_finish(entry.kind, lines, note_lines, image_box))
    }

    /// Recompute active `RowTree` heights sequentially using inline `NodeLayout` (0 Tree/HashMap lookups).
    /// Returns `Some(misses)` with up to 256 cold/image rows if the rest were clean, or `None` if a full pass is needed.
    pub fn recompute_active_readonly(&mut self, rt: &mut RowTree, zoom: NodeId, empty_hint: bool) -> Option<Vec<NodeId>> {
        if self.column <= 0.0 {
            return None;
        }
        if self.zoom != Some((zoom, empty_hint)) {
            self.zoom = Some((zoom, empty_hint));
            self.edges = (None, None);
            self.measured.clear();
        }
        let col = self.column;
        let slab = &self.slab;
        let mut misses: Option<Vec<NodeId>> = Some(Vec::new());
        rt.recompute_active_heights(|_ix, rel_depth, entry| {
            if entry.d.leaving {
                return 0.0;
            }
            if !entry.has_image {
                if let Some(layout) = entry.layout {
                    let width = row_text_width(col, rel_depth, entry.kind);
                    if let Some((lines, note_lines)) = Self::eval_layout_lines_ref(layout, width, slab) {
                        return Self::row_height_finish(entry.kind, lines, note_lines, None);
                    }
                }
            }
            if let Some(ref mut list) = misses {
                list.push(entry.d.row.id);
                if list.len() > 256 {
                    misses = None;
                }
            }
            26.0
        });
        misses
    }

    /// Sequentially recompute active view heights, falling back to `Tree` / `wrap_lines` for cold/image rows.
    fn recompute_rows_heights(
        &mut self,
        tree: &Tree,
        rt: &mut RowTree,
        image_box_for: &dyn Fn(NodeId) -> Option<(f32, f32)>,
        advancer: &mut impl FnMut(FontStyle, char) -> f32,
        cold_misses: &mut usize,
    ) {
        let col = self.column;
        let col_bits = col.to_bits();
        let has_measured = !self.measured.is_empty();
        let slab = &mut self.slab;
        let metrics = &mut self.metrics;
        let measured = &self.measured;
        rt.recompute_active_heights(|_ix, rel_depth, entry| {
            if entry.d.leaving {
                return 0.0;
            }
            if !entry.has_image && !has_measured {
                if let Some(layout) = entry.layout {
                    let width = row_text_width(col, rel_depth, entry.kind);
                    if let Some((lines, note_lines)) = Self::eval_layout_lines_ref(layout, width, slab) {
                        return Self::row_height_finish(entry.kind, lines, note_lines, None);
                    }
                }
            }
            let Some((kind, src_rev, src)) = tree.row_layout_info(entry.d.row.id) else {
                return 0.0;
            };
            let image_box = if entry.has_image || kind == BlockKind::Image { image_box_for(entry.d.row.id) } else { None };
            if has_measured {
                if let Some(m) = measured.get(&entry.d.row.id) {
                    let mk = MeasuredKey {
                        content_rev: src_rev,
                        image_box: image_box.map(|(w, h)| (w.to_bits(), h.to_bits())),
                        kind,
                        depth: rel_depth,
                        column: col_bits,
                    };
                    if m.key == mk {
                        return m.height;
                    }
                }
            }
            let width = row_text_width(col, rel_depth, kind);
            let mut layout = entry.layout.filter(|l| l.content_rev == src_rev && l.kind == kind);
            if layout.is_none() {
                *cold_misses += 1;
                let prev = entry.layout.take();
                let built = build_node_layout_fast_in(prev, src_rev, kind, src, metrics, slab, advancer);
                entry.layout = Some(built);
                entry.kind = kind;
                entry.has_image = image_box.is_some();
                layout = Some(built);
            }
            let layout = layout.unwrap();
            if let Some((lines, note_lines)) = Self::eval_layout_lines_ref(layout, width, slab) {
                return Self::row_height_finish(kind, lines, note_lines, image_box);
            }
            let style = FontStyle::for_kind(kind);
            let lines = eval_or_wrap(layout.text, &src.text, style, width, slab, metrics, advancer);
            let note_lines = if layout.note_ix == NONE_NOTE {
                0
            } else {
                eval_or_wrap(slab.notes[layout.note_ix as usize], &src.note, FontStyle::Note, width, slab, metrics, advancer)
            };
            Self::row_height_finish(kind, lines, note_lines, image_box)
        });
    }

    fn install_built_layout_into_rt(
        &mut self,
        rt: &mut RowTree,
        id: NodeId,
        content_rev: u64,
        kind: BlockKind,
        text_wrap: TextWrap,
        text_inv: Option<&[u8]>,
        note: Option<(TextWrap, Option<&[u8]>)>,
    ) {
        let mut text = text_wrap;
        if let (TextWrap::Multi { ref mut inverse, .. }, Some(bytes)) = (&mut text, text_inv) {
            if let Some(sref) = self.slab.alloc_inverse(bytes) {
                *inverse = sref;
            }
        }
        let mut old_note_ix = NONE_NOTE;
        if let Some(old) = rt.get_node_layout(id) {
            self.slab.release_text_wrap(old.text);
            old_note_ix = old.note_ix;
        }
        let new_note_wrap = note.map(|(mut nw, ninv)| {
            if let (TextWrap::Multi { ref mut inverse, .. }, Some(bytes)) = (&mut nw, ninv) {
                if let Some(sref) = self.slab.alloc_inverse(bytes) {
                    *inverse = sref;
                }
            }
            nw
        });
        let note_ix = self.slab.set_note_wrap(old_note_ix, new_note_wrap);
        let built = NodeLayout { content_rev, kind, text, note_ix };
        rt.update_node_meta(id, |e| {
            e.kind = kind;
            e.layout = Some(built);
        });
    }

    /// Incremental single-row height refresh (O(1) fast L1 + single-width `wrap_lines` fallback).
    /// Avoids synchronous L2 inverse table rebuilds on keystrokes.
    fn refresh_dirty_row(
        &mut self,
        id: NodeId,
        tree: &Tree,
        rt: &mut RowTree,
        image_box_for: &dyn Fn(NodeId) -> Option<(f32, f32)>,
        advancer: &mut impl FnMut(FontStyle, char) -> f32,
    ) {
        let Some((kind, src_rev, src)) = tree.row_layout_info(id) else { return };
        let existing = rt.get_node_layout(id).filter(|l| l.content_rev == src_rev && l.kind == kind);
        let layout = if let Some(l) = existing {
            l
        } else {
            let prev = rt.get_node_layout(id);
            let built = build_node_layout_fast_in(prev, src_rev, kind, src, &mut self.metrics, &mut self.slab, advancer);
            rt.update_node_meta(id, |e| {
                e.kind = kind;
                e.layout = Some(built);
            });
            for m in tree.mirrors_of(id) {
                rt.update_node_meta(m, |e| e.layout = None);
            }
            built
        };

        let Some(ix) = rt.display_index(id) else { return };
        let Some(d) = rt.display_at(ix) else { return };
        let image_box = image_box_for(id);
        let width = row_text_width(self.column, d.row.depth, kind);
        let (lines, note_lines) = if let Some((l, nl)) = Self::eval_layout_lines_ref(layout, width, &self.slab) {
            (l, nl)
        } else {
            let style = FontStyle::for_kind(kind);
            let l = eval_or_wrap(layout.text, &src.text, style, width, &self.slab, &mut self.metrics, advancer);
            let nl = if layout.note_ix == NONE_NOTE {
                0
            } else {
                eval_or_wrap(
                    self.slab.notes[layout.note_ix as usize],
                    &src.note,
                    FontStyle::Note,
                    width,
                    &self.slab,
                    &mut self.metrics,
                    advancer,
                )
            };
            (l, nl)
        };
        let h = Self::row_height_finish(kind, lines, note_lines, image_box);
        rt.set_height(ix, h);
    }

    /// Synchronously compute full L1+L2 layouts across every node in `tree` (for benchmarks and tests).
    pub fn precompute_all_headless(
        &mut self,
        tree: &Tree,
        row_tree: &Rc<RefCell<RowTree>>,
        mut advance_fn: impl FnMut(char, f32, bool, bool) -> f32,
    ) {
        let mut advancer = |style: FontStyle, ch: char| advance_fn(ch, style.size(), style.bold(), style.mono());
        let mut rt = row_tree.borrow_mut();
        rt.ensure_global(tree);
        let ids: Vec<NodeId> = tree.nodes().map(|n| n.id).collect();
        for id in ids {
            let src = tree.node(id);
            let rev = tree.content_rev(id);
            if rt.get_node_layout(id).is_some_and(|l| l.content_rev == rev && l.kind == src.kind && node_layout_is_complete(l, &self.slab))
            {
                continue;
            }
            let code = src.kind == BlockKind::Code;
            let style = FontStyle::for_kind(src.kind);
            let (text_wrap, text_inv) = {
                let plain = if code { Cow::Borrowed(src.text.as_str()) } else { markup::plain_text_cow(&src.text) };
                build_wrap_full(&plain, style, &mut self.metrics, &mut self.measured_buf, &mut advancer)
            };
            let note = if src.note.is_empty() {
                None
            } else {
                let plain_note = markup::plain_text_cow(&src.note);
                Some(build_wrap_full(&plain_note, FontStyle::Note, &mut self.metrics, &mut self.measured_buf, &mut advancer))
            };
            self.install_built_layout_into_rt(
                &mut rt,
                id,
                rev,
                src.kind,
                text_wrap,
                text_inv.as_deref(),
                note.as_ref().map(|(nw, ni)| (*nw, ni.as_deref())),
            );
        }
        self.slab.compact(&mut rt);
        self.bg_complete = true;
    }

    fn maybe_load_sidecar(&mut self, tree: &Tree, rt: &mut RowTree, advancer: &mut impl FnMut(FontStyle, char) -> f32) {
        if self.sidecar_loaded {
            return;
        }
        self.sidecar_loaded = true;
        let Some(db_path) = self.db_path.as_ref() else { return };
        let sidecar = layout_cache::sidecar_path(db_path);
        let sig = self.metrics.font_sig(self.scale_bits, advancer);
        let Some(records) = layout_cache::load(&sidecar, sig) else { return };
        rt.ensure_global(tree);
        let mut complete_count = 0usize;
        for rec in records {
            let Some(node) = tree.get(rec.id) else { continue };
            if node.kind != rec.kind {
                continue;
            }
            if fast_content_hash(&node.text, &node.note) != rec.content_hash {
                continue;
            }
            let rev = tree.content_rev(rec.id);
            let text = self.import_sidecar_wrap(rec.text);
            let note_ix = match self.import_sidecar_wrap(rec.note) {
                TextWrap::Empty => NONE_NOTE,
                nw => self.slab.set_note_wrap(NONE_NOTE, Some(nw)),
            };
            let layout = NodeLayout { content_rev: rev, kind: rec.kind, text, note_ix };
            if node_layout_is_complete(layout, &self.slab) {
                complete_count += 1;
            }
            rt.update_node_meta(rec.id, |e| e.layout = Some(layout));
        }
        if complete_count == tree.len() && !tree.has_layout_dirty() {
            self.bg_complete = true;
        }
    }

    fn import_sidecar_wrap(&mut self, w: SidecarWrap) -> TextWrap {
        match w {
            SidecarWrap::Empty => TextWrap::Empty,
            SidecarWrap::SingleLine { total_w } => TextWrap::SingleLine { total_w },
            SidecarWrap::UniformCjk { chars, char_w } => TextWrap::UniformCjk { chars, char_w },
            SidecarWrap::Multi { total_w, newlines, summary, inverse } => {
                if let Some(sref) = self.slab.alloc_inverse(&inverse) {
                    TextWrap::Multi { total_w, newlines, summary, inverse: sref, l2_ready: true }
                } else {
                    TextWrap::Multi { total_w, newlines, summary, inverse: SlabRef::default(), l2_ready: !inverse.is_empty() }
                }
            }
        }
    }

    fn export_sidecar_wrap(w: TextWrap, slab: &LayoutSlab) -> SidecarWrap {
        match w {
            TextWrap::Empty => SidecarWrap::Empty,
            TextWrap::SingleLine { total_w } => SidecarWrap::SingleLine { total_w },
            TextWrap::UniformCjk { chars, char_w } => SidecarWrap::UniformCjk { chars, char_w },
            TextWrap::Multi { total_w, newlines, summary, inverse, .. } => SidecarWrap::Multi {
                total_w,
                newlines,
                summary,
                inverse: if inverse.len > 0 { slab.inverse_slice(inverse).to_vec() } else { Vec::new() },
            },
        }
    }

    fn collect_sidecar_records(&self, tree: &Tree, rt: &mut RowTree) -> Vec<SidecarRecord> {
        let mut records = Vec::with_capacity(tree.len());
        let mut seen = flowie_core::tree::NodeSet::default();
        seen.reserve(tree.len());
        let slab = &self.slab;
        rt.for_each_all_entries_mut(|e| {
            if e.d.leaving || !seen.insert(e.d.row.id) {
                return;
            }
            let Some(layout) = e.layout else { return };
            let Some(node) = tree.get(e.d.row.id) else { return };
            if layout.content_rev != tree.content_rev(e.d.row.id) || layout.kind != node.kind {
                return;
            }
            let text = Self::export_sidecar_wrap(layout.text, slab);
            let note = if layout.note_ix == NONE_NOTE {
                SidecarWrap::Empty
            } else {
                Self::export_sidecar_wrap(slab.notes[layout.note_ix as usize], slab)
            };
            records.push(SidecarRecord {
                id: e.d.row.id,
                content_hash: fast_content_hash(&node.text, &node.note),
                kind: node.kind,
                text,
                note,
            });
        });
        records
    }

    /// Synchronously persist `<db>.layout.cache` (primarily for benchmarks and tests).
    pub fn save_sidecar_sync(
        &mut self,
        tree: &Tree,
        row_tree: &Rc<RefCell<RowTree>>,
        mut advance_fn: impl FnMut(char, f32, bool, bool) -> f32,
    ) {
        let Some(db_path) = self.db_path.clone() else { return };
        let mut advancer = |style: FontStyle, ch: char| advance_fn(ch, style.size(), style.bold(), style.mono());
        let sig = self.metrics.font_sig(self.scale_bits, &mut advancer);
        let mut rt = row_tree.borrow_mut();
        let records = self.collect_sidecar_records(tree, &mut rt);
        let _ = layout_cache::save_sync(&layout_cache::sidecar_path(&db_path), sig, &records);
        self.sidecar_saved = true;
        self.unsaved_layout_edits = 0;
    }

    fn maybe_save_sidecar_bg(
        &mut self,
        tree: &Tree,
        rt: &mut RowTree,
        cold_misses: usize,
        advancer: &mut impl FnMut(FontStyle, char) -> f32,
    ) {
        if self.sidecar_saved || cold_misses < 500 {
            return;
        }
        let Some(db_path) = self.db_path.as_ref() else { return };
        self.sidecar_saved = true;
        self.unsaved_layout_edits = 0;
        let path = layout_cache::sidecar_path(db_path);
        let sig = self.metrics.font_sig(self.scale_bits, advancer);
        let records = self.collect_sidecar_records(tree, rt);
        layout_cache::save_background(path, sig, records);
    }

    pub fn update_headless(
        &mut self,
        tree: &Tree,
        row_tree: &Rc<RefCell<RowTree>>,
        zoom: NodeId,
        empty_hint: bool,
        column: f32,
        image_box_for: impl Fn(NodeId) -> Option<(f32, f32)>,
        mut advance_fn: impl FnMut(char, f32, bool, bool) -> f32,
    ) -> bool {
        self.set_row_tree(row_tree.clone());
        self.sync_zoom(zoom, empty_hint);
        if (column - self.column).abs() >= 1. {
            self.column = column;
            self.measured.clear();
            self.edges = (None, None);
            self.dirty = true;
        }
        let mut advancer = |style: FontStyle, ch: char| advance_fn(ch, style.size(), style.bold(), style.mono());
        if self.dirty {
            self.dirty = false;
            self.dirty_ids.clear();
            let mut rt = row_tree.borrow_mut();
            self.maybe_load_sidecar(tree, &mut rt, &mut advancer);
            self.prune(tree, &mut rt);
            let mut misses = 0usize;
            self.recompute_rows_heights(tree, &mut rt, &image_box_for, &mut advancer, &mut misses);
            let header = self.header_height(zoom, empty_hint);
            let footer = self.edges.1.unwrap_or(40.);
            drop(rt);
            self.map.borrow_mut().set_edges(header, footer);
            let mut rt = row_tree.borrow_mut();
            self.maybe_save_sidecar_bg(tree, &mut rt, misses, &mut advancer);
            return true;
        }
        if !self.dirty_ids.is_empty() {
            let ids = std::mem::take(&mut self.dirty_ids);
            let mut rt = row_tree.borrow_mut();
            for id in ids {
                self.refresh_dirty_row(id, tree, &mut rt, &image_box_for, &mut advancer);
            }
        }
        false
    }
}

struct MappedScroll {
    list: ListState,
    map: Rc<RefCell<HeightMap>>,
}

impl crate::ui::scrollbar::ScrollModel for MappedScroll {
    fn top(&self) -> Pixels {
        let top = self.list.logical_scroll_top();
        px((self.map.borrow().prefix(top.item_ix) as f32 + f32::from(top.offset_in_item)).max(0.))
    }

    fn max(&self) -> Pixels {
        let view = f32::from(self.list.viewport_bounds().size.height);
        px((self.map.borrow().total() as f32 - view).max(0.))
    }

    fn set_top(&self, top: Pixels) {
        let max = self.max();
        if top >= max - px(0.5) {
            // The end, laid out back from the last item however tall it turns out.
            self.list.scroll_to_end();
            return;
        }
        let (item_ix, into) = self.map.borrow().find(f64::from(f32::from(top.max(Pixels::ZERO))));
        self.list.scroll_to(ListOffset { item_ix, offset_in_item: px(into as f32) });
    }

    fn drag(&self, on: bool) {
        self.map.borrow_mut().freeze(on);
    }
}

pub(super) fn ws_image_box(ws: &Workspace, id: NodeId) -> Option<(f32, f32)> {
    let n = ws.tree.node(ws.tree.source(id));
    if n.image.is_empty() || ws.tree.node(id).kind != BlockKind::Image || ws.image_dir.is_none() {
        return None;
    }
    Some(Outline::image_box(ws.blobs.get(&n.image)))
}

struct BgBuiltLayout {
    id: NodeId,
    content_rev: u64,
    kind: BlockKind,
    text: TextWrap,
    text_inv: Option<Vec<u8>>,
    note: Option<(TextWrap, Option<Vec<u8>>)>,
}

fn resolve_style_fonts(base_font: &gpui::Font, system: &TextSystem) -> [FontId; 3] {
    let mut bold = base_font.clone();
    bold.weight = gpui::FontWeight::BOLD;
    let mut mono = base_font.clone();
    mono.family = crate::app::platform::MONO_FONT.into();
    [system.resolve_font(base_font), system.resolve_font(&bold), system.resolve_font(&mono)]
}

#[inline]
fn font_id_for_style(style: FontStyle, ids: [FontId; 3]) -> FontId {
    match style {
        FontStyle::Code => ids[2],
        FontStyle::H1 | FontStyle::H2 | FontStyle::H3 => ids[1],
        FontStyle::Normal | FontStyle::Note => ids[0],
    }
}

fn resolve_fonts_cached(heights: &mut Heights, base_font: &gpui::Font, scale_bits: u32, system: &TextSystem) -> ([FontId; 3], u64) {
    if let Some((ref cached_font, cached_scale, fids, sig)) = heights.cached_font {
        if cached_scale == scale_bits && *cached_font == *base_font {
            return (fids, sig);
        }
    }
    let fids = resolve_style_fonts(base_font, system);
    let sig = {
        let mut adv = |style: FontStyle, ch: char| -> f32 {
            let fid = font_id_for_style(style, fids);
            let size = style.size();
            system.advance(fid, px(size), ch).map_or(size * 0.5, |a| f32::from(a.width))
        };
        heights.metrics.font_sig(scale_bits, &mut adv)
    };
    heights.cached_font = Some((base_font.clone(), scale_bits, fids, sig));
    (fids, sig)
}

impl Outline {
    /// Bring the height map up to date: rebuild or incrementally update it, then
    /// take the heights of the items drawn in the last frame. Call before drawing the list.
    pub(super) fn update_heights(&mut self, window: &Window) {
        let list_w = f32::from(self.list.viewport_bounds().size.width);
        if list_w <= 0. {
            if window.viewport_size().width > Pixels::ZERO {
                window.request_animation_frame();
            }
            return;
        }
        let scale_bits = window.scale_factor().to_bits();
        self.heights.scale_bits = scale_bits;
        let column = self.config.content_width.max_px().map_or(list_w, |max| list_w.min(max)).round().max(1.);
        let empty_hint = self.search_task.is_none() && self.row_tree.borrow().is_live_empty() && !self.query.is_empty();
        let mut stale_bounds = self.heights.sync_zoom(self.zoom, empty_hint);
        if (column - self.heights.column).abs() >= 1. {
            self.heights.column = column;
            self.heights.measured.clear();
            self.heights.edges = (None, None);
            self.heights.dirty = true;
            stale_bounds = true;
        }

        if self.heights.dirty || !self.heights.dirty_ids.is_empty() {
            let base_font = window.text_style().font();
            let system = window.text_system();
            let (font_ids, _) = resolve_fonts_cached(&mut self.heights, &base_font, scale_bits, system);
            let mut advancer = |style: FontStyle, ch: char| -> f32 {
                let fid = font_id_for_style(style, font_ids);
                let size = style.size();
                system.advance(fid, px(size), ch).map_or(size * 0.5, |advance| f32::from(advance.width))
            };

            if self.heights.dirty {
                self.heights.dirty = false;
                self.heights.dirty_ids.clear();
                let row_tree = self.row_tree.clone();
                let mut rt = row_tree.borrow_mut();
                self.heights.maybe_load_sidecar(&self.ws.tree, &mut rt, &mut advancer);
                self.heights.prune(&self.ws.tree, &mut rt);
                let ws = &self.ws;
                let heights = &mut self.heights;
                let mut misses = 0usize;
                heights.recompute_rows_heights(&ws.tree, &mut rt, &|id| ws_image_box(ws, id), &mut advancer, &mut misses);
                drop(rt);
                let header = self.heights.header_height(self.zoom, empty_hint);
                let footer = self.heights.edges.1.unwrap_or(40.);
                self.heights.map.borrow_mut().set_edges(header, footer);
                let mut rt = row_tree.borrow_mut();
                self.heights.maybe_save_sidecar_bg(&self.ws.tree, &mut rt, misses, &mut advancer);
            } else if !self.heights.dirty_ids.is_empty() {
                let ids = std::mem::take(&mut self.heights.dirty_ids);
                let row_tree = self.row_tree.clone();
                let mut rt = row_tree.borrow_mut();
                let ws = &self.ws;
                let heights = &mut self.heights;
                for id in ids {
                    heights.refresh_dirty_row(id, &ws.tree, &mut rt, &|nid| ws_image_box(ws, nid), &mut advancer);
                }
            }
        }
        if !stale_bounds {
            self.measure_drawn_items();
        } else {
            window.request_animation_frame();
        }
    }

    /// Populate full width-independent L1+L2 layouts off the UI thread in bounded batches.
    pub(super) fn schedule_layout_cache(&mut self, window: &Window, cx: &Context<Self>) {
        let scale_bits = window.scale_factor().to_bits();
        self.heights.scale_bits = scale_bits;
        let base_font = window.text_style().font();
        let system = cx.text_system().clone();
        let (font_ids, sig) = resolve_fonts_cached(&mut self.heights, &base_font, scale_bits, &system);
        if let Some(prev) = self.heights.bg_font_sig {
            if prev != sig {
                self.heights.bg_job = None;
                self.heights.bg_font_sig = Some(sig);
                self.heights.bg_complete = false;
                self.heights.measured.clear();
                self.heights.slab.clear();
                self.heights.metrics = FontMetrics::default();
                self.heights.sidecar_loaded = false;
                self.heights.sidecar_saved = false;
                self.heights.unsaved_layout_edits = 0;
                let mut adv = |style: FontStyle, ch: char| -> f32 {
                    let fid = font_id_for_style(style, font_ids);
                    let size = style.size();
                    system.advance(fid, px(size), ch).map_or(size * 0.5, |a| f32::from(a.width))
                };
                let mut rt = self.row_tree.borrow_mut();
                rt.clear_layouts();
                self.heights.maybe_load_sidecar(&self.ws.tree, &mut rt, &mut adv);
            }
        } else {
            self.heights.bg_font_sig = Some(sig);
        }
        if self.heights.bg_job.is_some() || (self.heights.bg_complete && !self.ws.tree.has_layout_dirty()) {
            return;
        }
        let executor = cx.background_executor().clone();
        let delay_ms = if self.heights.bg_complete { 1500 } else { 80 };
        self.heights.bg_job = Some(cx.spawn(async move |this, cx| {
            executor.timer(std::time::Duration::from_millis(delay_ms)).await;
            let mut bg_metrics = FontMetrics::default();
            let mut bg_buf = height_wrap::MeasuredBuf::default();
            let mut queue: Vec<NodeId> = Vec::new();
            let mut cursor = 0usize;
            let mut updated_count = 0usize;
            let mut full_scan = false;

            let Ok(ok) = this.update(cx, |outline, _| {
                if outline.heights.bg_font_sig != Some(sig) {
                    return false;
                }
                bg_metrics = outline.heights.metrics.clone();
                if !outline.heights.bg_complete {
                    full_scan = true;
                    queue = outline.ws.tree.nodes().map(|n| n.id).collect();
                } else {
                    queue = outline.ws.tree.take_layout_dirty();
                }
                true
            }) else {
                return;
            };
            if !ok {
                return;
            }

            loop {
                let mut batch: Vec<(NodeId, u64, BlockKind, String, String)> = Vec::with_capacity(BG_BATCH);
                let Ok(keep_going) = this.update(cx, |outline, _| {
                    if outline.heights.bg_font_sig != Some(sig) {
                        return false;
                    }
                    let rt = outline.row_tree.borrow();
                    while batch.len() < BG_BATCH {
                        if cursor >= queue.len() {
                            drop(rt);
                            if outline.ws.tree.has_layout_dirty() {
                                queue = outline.ws.tree.take_layout_dirty();
                                cursor = 0;
                                break;
                            }
                            return true;
                        }
                        let id = queue[cursor];
                        cursor += 1;
                        let Some(node) = outline.ws.tree.get(id) else { continue };
                        let rev = outline.ws.tree.content_rev(id);
                        let ready = rt.get_node_layout(id).is_some_and(|l| {
                            l.content_rev == rev && l.kind == node.kind && node_layout_is_complete(l, &outline.heights.slab)
                        });
                        if !ready {
                            batch.push((id, rev, node.kind, node.text.clone(), node.note.clone()));
                        }
                    }
                    true
                }) else {
                    return;
                };
                if !keep_going {
                    return;
                }
                if batch.is_empty() && cursor >= queue.len() && !this.update(cx, |o, _| o.ws.tree.has_layout_dirty()).unwrap_or(false) {
                    break;
                }
                if batch.is_empty() {
                    continue;
                }

                let sys = system.clone();
                let (next_metrics, next_buf, built) = executor
                    .spawn(async move {
                        let mut adv = |style: FontStyle, ch: char| -> f32 {
                            let fid = font_id_for_style(style, font_ids);
                            let size = style.size();
                            sys.advance(fid, px(size), ch).map_or(size * 0.5, |a| f32::from(a.width))
                        };
                        let mut out = Vec::with_capacity(batch.len());
                        for (id, rev, kind, text, note) in batch {
                            let code = kind == BlockKind::Code;
                            let style = FontStyle::for_kind(kind);
                            let (text_wrap, text_inv) = {
                                let plain = if code { Cow::Borrowed(text.as_str()) } else { markup::plain_text_cow(&text) };
                                build_wrap_full(&plain, style, &mut bg_metrics, &mut bg_buf, &mut adv)
                            };
                            let note_built = if note.is_empty() {
                                None
                            } else {
                                let plain_note = markup::plain_text_cow(&note);
                                Some(build_wrap_full(&plain_note, FontStyle::Note, &mut bg_metrics, &mut bg_buf, &mut adv))
                            };
                            out.push(BgBuiltLayout { id, content_rev: rev, kind, text: text_wrap, text_inv, note: note_built });
                        }
                        (bg_metrics, bg_buf, out)
                    })
                    .await;
                bg_metrics = next_metrics;
                bg_buf = next_buf;
                updated_count += built.len();

                let Ok(alive) = this.update(cx, |outline, _| {
                    if outline.heights.bg_font_sig != Some(sig) {
                        return false;
                    }
                    let mut rt = outline.row_tree.borrow_mut();
                    for item in built {
                        let Some(node) = outline.ws.tree.get(item.id) else { continue };
                        if outline.ws.tree.content_rev(item.id) != item.content_rev || node.kind != item.kind {
                            continue;
                        }
                        outline.heights.install_built_layout_into_rt(
                            &mut rt,
                            item.id,
                            item.content_rev,
                            item.kind,
                            item.text,
                            item.text_inv.as_deref(),
                            item.note.as_ref().map(|(nw, ni)| (*nw, ni.as_deref())),
                        );
                        for m in outline.ws.tree.mirrors_of(item.id) {
                            rt.update_node_meta(m, |e| e.layout = None);
                        }
                    }
                    outline.heights.slab.maybe_compact(&mut rt);
                    true
                }) else {
                    return;
                };
                if !alive {
                    return;
                }
                crate::ui::yield_to_ui().await;
            }

            let _ = this.update(cx, |outline, _| {
                if outline.heights.bg_font_sig == Some(sig) {
                    let was_complete = outline.heights.bg_complete;
                    if full_scan {
                        outline.heights.bg_complete = true;
                    }
                    outline.heights.bg_job = None;
                    outline.heights.unsaved_layout_edits += updated_count;
                    // Never block the main UI thread re-serializing 250k+ rows after small typing bursts.
                    if (full_scan && !was_complete && updated_count > 0) || outline.heights.unsaved_layout_edits >= 500 {
                        if let Some(db_path) = outline.heights.db_path.clone() {
                            let path = layout_cache::sidecar_path(&db_path);
                            let mut rt = outline.row_tree.borrow_mut();
                            let records = outline.heights.collect_sidecar_records(&outline.ws.tree, &mut rt);
                            outline.heights.sidecar_saved = true;
                            outline.heights.unsaved_layout_edits = 0;
                            layout_cache::save_background(path, sig, records);
                        }
                    }
                }
            });
        }));
    }

    /// Record the heights the list drew its items at, from the top of the viewport down.
    fn measure_drawn_items(&mut self) {
        let row_len = self.row_tree.borrow().len();
        let count = row_len + HEAD + 1;
        let mut ix = self.list.logical_scroll_top().item_ix;
        while ix < count {
            let Some(bounds) = self.list.bounds_for_item(ix) else { break };
            let h = f64::from(f32::from(bounds.size.height));
            if ix == 0 {
                self.heights.edges.0 = Some(h);
            } else if ix == count - 1 {
                self.heights.edges.1 = Some(h);
            } else if let Some(d) = self.row_tree.borrow().display_at(ix - HEAD) {
                // A row growing in or shrinking out isn't at its height yet.
                let moving = d.leaving || self.anims.t(d.row.id, Channel::Enter).is_some_and(|t| t < 1.);
                if moving {
                    ix += 1;
                    continue;
                }
                if let Some(node) = self.ws.tree.get(d.row.id) {
                    let src_rev = self.ws.tree.content_rev(self.ws.tree.source(d.row.id));
                    let image_box = ws_image_box(&self.ws, d.row.id);
                    let key = MeasuredKey::new(src_rev, image_box, node.kind, d.row.depth, self.heights.column);
                    let need_store =
                        self.heights.measured.get(&d.row.id).is_none_or(|prev| prev.key != key || (prev.height - h).abs() >= 0.5);
                    if need_store {
                        self.heights.measured.insert(d.row.id, MeasuredRow { key, height: h });
                    }
                }
            }
            self.heights.map.borrow_mut().set(ix, h);
            ix += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::outline::height_wrap::WidthSummary;
    use flowie_core::DisplayRow;

    #[test]
    fn fenwick_sums_finds_and_updates() {
        let mut f = Fenwick::new(vec![10., 20., 30., 40.]);
        assert_eq!((f.prefix(0), f.prefix(2), f.total()), (0., 30., 100.));
        assert_eq!(f.find(0.), (0, 0.));
        assert_eq!(f.find(35.), (2, 5.));
        assert_eq!(f.find(99.), (3, 39.));
        assert_eq!(f.find(500.), (3, 40.));
        f.set(1, 5.);
        assert_eq!((f.prefix(2), f.total()), (15., 85.));
        assert_eq!(f.find(16.), (2, 1.));
        let values: Vec<f64> = (0..1000).map(|i| (i % 7) as f64 * 3. + 1.).collect();
        let f = Fenwick::new(values.clone());
        for i in [0, 1, 17, 500, 999, 1000] {
            assert_eq!(f.prefix(i), values[..i].iter().sum::<f64>());
        }
        let (i, into) = f.find(values[..321].iter().sum::<f64>() + 0.5);
        assert_eq!((i, into), (321, 0.5));
    }

    #[test]
    fn wrapping_breaks_at_spaces_cjk_and_long_words() {
        let one = |_| 1.;
        assert_eq!(wrap_lines("", 10., one), 1);
        assert_eq!(wrap_lines("aaaa bbbb", 9., one), 1);
        assert_eq!(wrap_lines("aaaa bbbb", 8., one), 2);
        assert_eq!(wrap_lines("aaaa ", 4., one), 1);
        assert_eq!(wrap_lines("aaaaaaaaaa", 4., one), 3);
        assert_eq!(wrap_lines("一二三四五六七", 3., one), 3);
        assert_eq!(wrap_lines("a\nb", 10., one), 2);
    }

    #[test]
    fn frozen_map_holds_still_until_released() {
        let mut m = HeightMap::default();
        m.reset(vec![10., 10., 10.]);
        m.freeze(true);
        m.set(1, 50.);
        assert_eq!(m.total(), 30.);
        m.freeze(false);
        assert_eq!(m.total(), 70.);
    }

    #[test]
    fn height_map_matches_fenwick_with_zero_height_leaving_rows() {
        let values = vec![0.0, 26.0, 0.0, 0.0, 52.0, 26.0, 40.0];
        let mut hm = HeightMap::default();
        hm.reset(values.clone());
        let f = Fenwick::new(values);
        assert!((hm.total() - f.total()).abs() < 1e-6);
        for i in 0..=f.len() {
            assert!((hm.prefix(i) - f.prefix(i)).abs() < 1e-6, "prefix({i})");
        }
        for y in [0.0, 0.5, 25.9, 26.0, 26.5, 78.0, 120.0, 500.0] {
            let (ha, hb) = hm.find(y);
            let (fa, fb) = f.find(y);
            assert_eq!(ha, fa, "find({y}) ix");
            assert!((hb - fb).abs() < 1e-6, "find({y}) off");
        }
    }

    #[test]
    fn text_wrap_cache_matches_wrap_lines_across_widths() {
        let adv = |ch: char| -> f32 {
            if is_cjk(ch) {
                15.0
            } else if ch == 'i' || ch == 'l' {
                4.2
            } else if ch == 'm' || ch == 'w' {
                11.7
            } else if ch == ' ' {
                4.0
            } else if ch == '\u{0301}' {
                0.0
            } else {
                8.0
            }
        };
        let mut metrics = FontMetrics::default();
        let mut measured_buf = height_wrap::MeasuredBuf::default();
        let mut slab = LayoutSlab::default();
        let mut font_adv = |_s: FontStyle, ch: char| adv(ch);

        let s_empty = "";
        let s_cjk = "一二三四五六七八九十十一十二十三十四";
        let s_hello = "hello world";
        let s_short = "short_single_line_text";
        let s_fox = "The quick brown fox jumps over the lazy dog again and again until wrapping occurs cleanly.";
        let s_mix = "Supercalifragilisticexpialidocious longest_word_here 中文混合 English spacing test";
        let s_lines = "line1\nline2\nthird longer line that definitely wraps across narrower columns\n";
        let s_comb = "a\u{0301}b trailing   ";
        let samples = [s_empty, s_cjk, s_hello, s_short, s_fox, s_mix, s_lines, s_comb];
        let widths = [16.0, 20.0, 35.5, 60.0, 120.0, 180.0, 240.0, 340.0, 500.0, 720.0, 920.0];

        for text in samples {
            let fast = build_wrap_fast(text, FontStyle::Normal, &mut metrics, &mut font_adv);
            let (mut full, inv_opt) = build_wrap_full(text, FontStyle::Normal, &mut metrics, &mut measured_buf, &mut font_adv);
            if let (TextWrap::Multi { ref mut inverse, .. }, Some(inv)) = (&mut full, inv_opt) {
                *inverse = slab.alloc_inverse(&inv).unwrap();
            }
            for &w in widths.iter().rev().chain(widths.iter()) {
                let expected = wrap_lines(text, w, adv);
                if let Some(got_fast) = eval_text_wrap_readonly(fast, w, &slab) {
                    assert_eq!(got_fast, expected, "fast width={w} text={text:?}");
                }
                if let Some(got_full) = eval_text_wrap_readonly(full, w, &slab) {
                    assert_eq!(got_full, expected, "full width={w} text={text:?}");
                }
            }
        }
    }

    #[test]
    fn layout_slab_compaction_preserves_all_inverse_tables() {
        let mut slab = LayoutSlab::default();
        let mut entries = Vec::new();
        let mut buf = height_wrap::MeasuredBuf::default();

        let t0 = "Alpha beta gamma delta epsilon zeta eta theta iota kappa lambda mu ".repeat(3);
        let t1 = "中文混排 English paragraph that wraps across desktop widths cleanly ".repeat(3);
        let texts = [t0.as_str(), t1.as_str()];
        for (i, &t) in texts.iter().enumerate() {
            let mut metrics = FontMetrics::default();
            let mut adv = |_: FontStyle, ch: char| {
                if is_cjk(ch) {
                    15.0
                } else if ch == ' ' {
                    4.0
                } else {
                    8.0
                }
            };
            let (mut w, inv) = build_wrap_full(t, FontStyle::Normal, &mut metrics, &mut buf, &mut adv);
            let (mut nw, ninv) = build_wrap_full(t, FontStyle::Note, &mut metrics, &mut buf, &mut adv);
            if let (TextWrap::Multi { ref mut inverse, .. }, Some(bytes)) = (&mut w, inv) {
                *inverse = slab.alloc_inverse(&bytes).unwrap();
            }
            if let (TextWrap::Multi { ref mut inverse, .. }, Some(bytes)) = (&mut nw, ninv) {
                *inverse = slab.alloc_inverse(&bytes).unwrap();
            }
            let note_ix = slab.set_note_wrap(NONE_NOTE, Some(nw));
            let nl = NodeLayout { content_rev: (i + 1) as u64, kind: BlockKind::Bullet, text: w, note_ix };
            entries.push(RowEntry::with_meta(
                DisplayRow { row: flowie_core::Row { id: NodeId::random(), depth: 0 }, leaving: false },
                BlockKind::Bullet,
                false,
                false,
                Some(nl),
                0.0,
            ));
        }
        let mut rt = RowTree::from_entries(entries);

        let stale_ref = slab.alloc_inverse(&vec![1u8; 2048]).unwrap();
        slab.release_text_wrap(TextWrap::Multi {
            total_w: 100.0,
            newlines: 0,
            summary: WidthSummary::INVALID,
            inverse: stale_ref,
            l2_ready: true,
        });
        assert_eq!(slab.unused_bytes, 2048);

        let mut before_lines = Vec::new();
        rt.for_each_display(|_, e| before_lines.push(eval_text_wrap_readonly(e.layout.unwrap().text, 240.0, &slab).unwrap()));
        slab.compact(&mut rt);
        assert_eq!(slab.unused_bytes, 0);
        let mut after_lines = Vec::new();
        rt.for_each_display(|_, e| after_lines.push(eval_text_wrap_readonly(e.layout.unwrap().text, 240.0, &slab).unwrap()));
        assert_eq!(before_lines, after_lines);
    }

    #[test]
    fn height_map_anchor_before_places_target_at_desired_top() {
        let mut hm = HeightMap::default();
        // header=20, rows=[30, 40, 50, 60], footer=40
        hm.reset(vec![20., 30., 40., 50., 60., 40.]);
        // Item 3 is row index 2 (height 50); prefix before it is 20+30+40=90.
        // Desired top = 40 -> backtrack past item 2 (height 40, remaining=0) -> item_ix=2, offset=0.
        let a1 = hm.anchor_before(3, px(40.));
        assert_eq!((a1.item_ix, f32::from(a1.offset_in_item)), (2, 0.));
        // Desired top = 55 -> backtrack item 2 (rem=15) then item 1 (30, rem=-15) -> item_ix=1, offset=15.
        let a2 = hm.anchor_before(3, px(55.));
        assert_eq!((a2.item_ix, f32::from(a2.offset_in_item)), (1, 15.));
        // Clamped past top -> item_ix=0, offset=0.
        let a3 = hm.anchor_before(3, px(500.));
        assert_eq!((a3.item_ix, f32::from(a3.offset_in_item)), (0, 0.));
    }

    #[test]
    fn zoom_change_invalidates_cached_header_height() {
        let mut h = Heights::default();
        let page_a = NodeId::random();
        let page_b = NodeId::random();

        assert!(h.sync_zoom(page_a, false));
        assert_eq!(h.header_height(page_a, false), 64.);
        h.edges = (Some(88.), Some(260.));
        assert_eq!(h.header_height(page_a, false), 88.);
        assert!(!h.sync_zoom(page_a, false));
        assert_eq!(h.header_height(page_a, false), 88.);

        assert!(h.sync_zoom(ROOT, false));
        assert_eq!(h.edges, (None, None));
        assert!(h.dirty);
        assert_eq!(h.header_height(ROOT, false), 0.);

        h.edges.0 = Some(0.);
        assert!(h.sync_zoom(page_b, false));
        assert_eq!(h.edges, (None, None));
        assert_eq!(h.header_height(page_b, false), 64.);

        h.sync_zoom(ROOT, false);
        h.edges.0 = Some(0.);
        assert!(h.sync_zoom(ROOT, true));
        assert_eq!(h.edges, (None, None));
    }

    #[test]
    fn prune_drops_deleted_and_stale_virtual_rows() {
        let mut tree = Tree::new();
        let live_a = tree.create_at(ROOT, 0, "a");
        let live_b = tree.create_at(ROOT, 1, "b");
        let deleted = tree.create_at(ROOT, 2, "gone");
        tree.delete(deleted);

        let v_live = flowie_core::tree::virtual_id(live_a, live_b);
        let v_stale = flowie_core::tree::virtual_id(live_b, live_a);
        let mut row_tree = RowTree::from_entries(vec![
            RowEntry::new(DisplayRow { row: flowie_core::Row { id: live_a, depth: 0 }, leaving: false }, 30.),
            RowEntry::new(DisplayRow { row: flowie_core::Row { id: live_b, depth: 0 }, leaving: false }, 30.),
            RowEntry::new(DisplayRow { row: flowie_core::Row { id: v_live, depth: 1 }, leaving: false }, 30.),
        ]);

        let mut h = Heights::default();
        let dummy = || MeasuredRow { key: MeasuredKey::new(1, None, BlockKind::Bullet, 0, 600.), height: 30. };
        for id in [live_a, live_b, deleted, v_live, v_stale] {
            h.measured.insert(id, dummy());
        }
        for _ in 0..600 {
            h.measured.insert(NodeId::random(), dummy());
        }

        h.prune(&tree, &mut row_tree);

        assert!(h.measured.contains_key(&live_a));
        assert!(h.measured.contains_key(&live_b));
        assert!(h.measured.contains_key(&v_live));
        assert!(!h.measured.contains_key(&deleted));
        assert!(!h.measured.contains_key(&v_stale));
        assert_eq!(h.measured.len(), 3);
    }

    #[test]
    fn narrow_width_wrapping_wraps_tightly() {
        let one = |_| 1.;
        assert_eq!(wrap_lines("", 0., one), 1);
        assert_eq!(wrap_lines("abcd", 0.5, one), 4);
        assert_eq!(wrap_lines("abcd", 0., one), 4);
        assert_eq!(wrap_lines("abcd", -20., one), 4);
        assert_eq!(wrap_lines("a\nb\nc", -10., one), 3);
        assert_eq!(wrap_lines("一二三", 0.5, one), 3);
        assert_eq!(wrap_lines("a\u{0301}b", 0., |c| if c == '\u{0301}' { 0. } else { 1. }), 2);

        let deep_w = row_text_width(300., 30, BlockKind::Bullet);
        assert!(deep_w >= MIN_TEXT_WIDTH);
        assert!(row_text_width(100., 0, BlockKind::Code) >= MIN_TEXT_WIDTH);
        assert!(wrap_lines("deeply nested paragraph text", deep_w, |_| 8.) > 1);
    }

    #[test]
    fn dirty_ids_updates_single_row_height_and_content_rev_invalidates() {
        let mut tree = Tree::new();
        let a = tree.create_at(ROOT, 0, "short");
        let b = tree.create_at(ROOT, 1, "stay");
        let rt = Rc::new(RefCell::new(RowTree::from_entries(vec![
            RowEntry::new(DisplayRow { row: flowie_core::Row { id: a, depth: 0 }, leaving: false }, 0.0),
            RowEntry::new(DisplayRow { row: flowie_core::Row { id: b, depth: 0 }, leaving: false }, 0.0),
        ])));
        let mut h = Heights::with_row_tree(rt.clone());
        let adv = |_: char, size: f32, _: bool, _: bool| size * 0.5;
        assert!(h.update_headless(&tree, &rt, ROOT, false, 300.0, |_| None, adv));
        let h_before = rt.borrow().height_at(0);

        tree.set_text(a, &"word ".repeat(60));
        h.mark_dirty(a);
        assert!(!h.update_headless(&tree, &rt, ROOT, false, 300.0, |_| None, adv));
        let h_after = rt.borrow().height_at(0);
        assert!(h_after > h_before + 40.0);
        // Typing dirty path must keep Multi L2 deferred (`l2_ready == false`) rather than building L2 synchronously on UI thread.
        let layout = rt.borrow().get_node_layout(a).expect("fast layout stored inline");
        assert!(matches!(layout.text, TextWrap::Multi { l2_ready: false, .. }));
    }
}
