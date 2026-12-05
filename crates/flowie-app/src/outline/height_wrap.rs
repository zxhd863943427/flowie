//! Greedy word wrapping, O(1) L1 sandwich bounds (`WidthSummary`),
//! and O(log ΔL) L2 inverse jump tables (`build_inverse` / `inverse_lines`).

const MIN_WIDTH: u16 = 60;
const MAX_WIDTH: u16 = 3600;
const GRID: u64 = 4096;
const EXACT_LIMIT: u64 = 1 << 24;
const HEADER_BYTES: usize = 6;

const FLAG_VALID: u8 = 1 << 0;
const FLAG_SINGLE_RUN: u8 = 1 << 1;
const FLAG_EXACT: u8 = 1 << 2;

pub const NONE_NOTE: u32 = u32::MAX;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SlabRef {
    pub start: u32,
    pub len: u16,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TextWrap {
    Empty,
    SingleLine { total_w: f32 },
    UniformCjk { chars: u32, char_w: f32 },
    Multi { total_w: f32, newlines: u16, summary: WidthSummary, inverse: SlabRef, l2_ready: bool },
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct NodeLayout {
    pub content_rev: u64,
    pub kind: flowie_core::BlockKind,
    pub text: TextWrap,
    pub note_ix: u32,
}

/// Characters a line may break before or after (CJK ideographs, kana, hangul, fullwidth forms).
#[inline]
pub(super) fn is_cjk(ch: char) -> bool {
    matches!(ch as u32, 0x2E80..=0x9FFF | 0xAC00..=0xD7AF | 0xF900..=0xFAFF | 0xFF00..=0xFFEF | 0x20000..=0x2FFFF)
}

enum Unit<'a> {
    Word(f32, &'a [f32]),
    Space(f32),
    Break,
}

fn visit(text: &str, mut advance: impl FnMut(char) -> f32, mut emit: impl FnMut(Unit<'_>)) {
    let mut glyphs = Vec::new();
    let mut width = 0.;
    let mut flush = |glyphs: &mut Vec<f32>, width: &mut f32, next: Option<Unit<'_>>| {
        if !glyphs.is_empty() {
            emit(Unit::Word(*width, glyphs));
            glyphs.clear();
            *width = 0.;
        }
        if let Some(next) = next {
            emit(next);
        }
    };
    for ch in text.chars() {
        if ch == '\n' {
            flush(&mut glyphs, &mut width, Some(Unit::Break));
        } else {
            let w = advance(ch);
            if ch.is_whitespace() {
                flush(&mut glyphs, &mut width, Some(Unit::Space(w)));
            } else if is_cjk(ch) {
                flush(&mut glyphs, &mut width, Some(Unit::Word(w, &[w])));
            } else {
                glyphs.push(w);
                width += w;
            }
        }
    }
    flush(&mut glyphs, &mut width, None);
}

struct Wrap {
    width: f32,
    used: f32,
    lines: usize,
}

impl Wrap {
    fn new(width: f32) -> Self {
        Self { width: width.max(0.), used: 0., lines: 1 }
    }

    fn next_line(&mut self) {
        self.lines += 1;
        self.used = 0.;
    }

    fn push(&mut self, unit: Unit<'_>) {
        match unit {
            Unit::Break => self.next_line(),
            // Trailing whitespace can hang past the right edge.
            Unit::Space(width) => self.used += width,
            Unit::Word(width, glyphs) => {
                if self.used > 0. && self.used + width > self.width {
                    self.next_line();
                }
                if width > self.width {
                    for &w in glyphs {
                        if w > 0. && self.used > 0. && self.used + w > self.width {
                            self.next_line();
                        }
                        self.used += w;
                    }
                } else {
                    self.used += width;
                }
            }
        }
    }

    fn push_bounded(&mut self, unit: Unit<'_>, w_hi: &mut f32) {
        match unit {
            Unit::Break => self.next_line(),
            Unit::Space(width) => self.used += width,
            Unit::Word(width, glyphs) => {
                if self.used > 0. {
                    let sum = self.used + width;
                    if sum > self.width {
                        *w_hi = w_hi.min(sum);
                        self.next_line();
                    }
                }
                if width > self.width {
                    *w_hi = w_hi.min(width);
                    for &w in glyphs {
                        if w > 0. && self.used > 0. {
                            let sum = self.used + w;
                            if sum > self.width {
                                *w_hi = w_hi.min(sum);
                                self.next_line();
                            }
                        }
                        self.used += w;
                    }
                } else {
                    self.used += width;
                }
            }
        }
    }
}

/// How many lines `text` takes in `width` with glyphs as wide as `advance` says, broken
/// greedily at spaces (and between CJK characters); a word longer than a line is broken
/// between characters. Never less than one line.
pub fn wrap_lines(text: &str, width: f32, advance: impl FnMut(char) -> f32) -> usize {
    let mut wrap = Wrap::new(width);
    visit(text, advance, |unit| wrap.push(unit));
    wrap.lines
}

/// Compact L1 summary for O(1) arithmetic line-count bounds on `1/4096 px` grid.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WidthSummary {
    pub total_lo: u32,
    pub total_hi: u32,
    pub max_word: u32,
    pub max_spaces: u32,
    pub margin: u16,
    pub flags: u8,
}

impl WidthSummary {
    pub const INVALID: Self = Self { total_lo: 0, total_hi: 0, max_word: 0, max_spaces: 0, margin: 0, flags: 0 };

    #[inline]
    pub const fn is_valid(self) -> bool {
        (self.flags & FLAG_VALID) != 0
    }

    #[inline]
    pub const fn is_exact(self) -> bool {
        (self.flags & FLAG_EXACT) != 0
    }

    #[inline]
    pub const fn is_single_run(self) -> bool {
        (self.flags & FLAG_SINGLE_RUN) != 0
    }

    /// Returns `Some(exact_lines)` in O(1) whenever the lower and upper sandwich bounds coincide.
    #[inline]
    pub fn lines(self, width: f32) -> Option<usize> {
        if !self.is_valid() || !width.is_finite() || width < 0.0 {
            return None;
        }
        let scaled = width as f64 * GRID as f64;
        if scaled > EXACT_LIMIT as f64 {
            return None;
        }
        let w_lo = scaled.floor() as u64;
        let w_hi = scaled.ceil() as u64;
        let margin = u64::from(self.margin);
        let max_word = u64::from(self.max_word);
        let max_spaces = u64::from(self.max_spaces);
        if w_hi + max_spaces + max_word + margin > EXACT_LIMIT {
            return None;
        }
        let total_lo = u64::from(self.total_lo);
        let total_hi = u64::from(self.total_hi);
        if total_hi + margin <= w_lo {
            return Some(1);
        }
        if self.is_single_run() && self.is_exact() && max_word > 0 && w_lo == w_hi {
            let per_line = w_lo / max_word;
            if per_line == 0 {
                return None;
            }
            return Some((total_lo / max_word).div_ceil(per_line) as usize);
        }
        if w_lo <= max_word + margin {
            return None;
        }
        // Spaces can hang past the margin. Each closed line exceeds w_lo - max_word - margin.
        let least = total_lo.saturating_sub(margin).div_ceil(w_hi + max_spaces + margin);
        let most = (total_hi + margin).div_ceil(w_lo - max_word - margin);
        (least == most && least >= 1).then_some(least as usize)
    }
}

/// Incremental builder fed during single-pass `wrap_streaming`.
pub(super) struct WidthSummaryBuilder {
    valid: bool,
    exact: bool,
    total_lo: u64,
    total_hi: u64,
    max_word: u64,
    cur_word_hi: u64,
    max_spaces: u64,
    cur_spaces_hi: u64,
    first_cjk_run: Option<u64>,
    single_run: bool,
    chars: u32,
}

impl Default for WidthSummaryBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl WidthSummaryBuilder {
    pub(super) fn new() -> Self {
        Self {
            valid: true,
            exact: true,
            total_lo: 0,
            total_hi: 0,
            max_word: 0,
            cur_word_hi: 0,
            max_spaces: 0,
            cur_spaces_hi: 0,
            first_cjk_run: None,
            single_run: true,
            chars: 0,
        }
    }

    #[inline]
    pub(super) fn push_break(&mut self) {
        self.valid = false;
    }

    #[inline]
    fn add_glyph(&mut self, w: f32) -> Option<(u64, u64)> {
        if !self.valid || !w.is_finite() || w < 0.0 {
            self.valid = false;
            return None;
        }
        let scaled = f64::from(w) * GRID as f64;
        if scaled > EXACT_LIMIT as f64 {
            self.valid = false;
            return None;
        }
        let lo = scaled.floor() as u64;
        let hi = scaled.ceil() as u64;
        if (w * GRID as f32).fract() != 0.0 {
            self.exact = false;
        }
        self.chars = self.chars.saturating_add(1);
        self.total_lo = self.total_lo.saturating_add(lo);
        self.total_hi = self.total_hi.saturating_add(hi);
        if self.total_hi > EXACT_LIMIT {
            self.valid = false;
            return None;
        }
        Some((lo, hi))
    }

    #[inline]
    pub(super) fn push_space(&mut self, w: f32) {
        self.single_run = false;
        self.flush_word();
        if let Some((_, hi)) = self.add_glyph(w) {
            self.cur_spaces_hi = self.cur_spaces_hi.saturating_add(hi);
            self.max_spaces = self.max_spaces.max(self.cur_spaces_hi);
        }
    }

    #[inline]
    pub(super) fn push_cjk(&mut self, w: f32) {
        self.flush_word();
        self.cur_spaces_hi = 0;
        if let Some((lo, hi)) = self.add_glyph(w) {
            self.max_word = self.max_word.max(hi);
            if lo == hi {
                match self.first_cjk_run {
                    None => self.first_cjk_run = Some(hi),
                    Some(prev) if prev != hi => self.single_run = false,
                    Some(_) => {}
                }
            } else {
                self.single_run = false;
            }
        }
    }

    #[inline]
    pub(super) fn push_word_char(&mut self, w: f32) {
        self.single_run = false;
        self.cur_spaces_hi = 0;
        if let Some((_, hi)) = self.add_glyph(w) {
            self.cur_word_hi = self.cur_word_hi.saturating_add(hi);
        }
    }

    #[inline]
    pub(super) fn flush_word(&mut self) {
        if self.cur_word_hi > 0 {
            self.max_word = self.max_word.max(self.cur_word_hi);
            self.cur_word_hi = 0;
        }
    }

    pub(super) fn finish(mut self) -> WidthSummary {
        self.flush_word();
        if !self.valid {
            return WidthSummary::INVALID;
        }
        let is_single_run = self.single_run && self.first_cjk_run.is_some();
        let margin = if self.exact { 0 } else { (self.chars / 4).saturating_add(4).min(u16::MAX as u32) as u16 };
        let Ok(total_lo) = u32::try_from(self.total_lo) else { return WidthSummary::INVALID };
        let Ok(total_hi) = u32::try_from(self.total_hi) else { return WidthSummary::INVALID };
        let Ok(max_word) = u32::try_from(self.max_word) else { return WidthSummary::INVALID };
        let Ok(max_spaces) = u32::try_from(self.max_spaces) else { return WidthSummary::INVALID };
        let mut flags = FLAG_VALID;
        if is_single_run {
            flags |= FLAG_SINGLE_RUN;
        }
        if self.exact {
            flags |= FLAG_EXACT;
        }
        WidthSummary { total_lo, total_hi, max_word, max_spaces, margin, flags }
    }
}

enum Atom {
    Word(f32, std::ops::Range<usize>),
    Space(f32),
    Break,
}

pub(super) struct AnalyzedText {
    pub total_w: f32,
    pub newlines: u16,
    pub summary: WidthSummary,
    pub uniform_cjk: Option<(u32, f32)>,
}

/// Reusable scratch buffer for single-pass width analysis and exact `w_hi.ceil()` L2 table construction.
#[derive(Default)]
pub(super) struct MeasuredBuf {
    atoms: Vec<Atom>,
    glyphs: Vec<f32>,
    word_scratch: Vec<f32>,
    segs: Vec<(u16, u16, u16)>,
}

impl MeasuredBuf {
    /// Populate `atoms`/`glyphs` while simultaneously computing `WidthSummary`, `total_w`, `newlines`,
    /// and `uniform_cjk` in a single pass with zero per-call heap allocations.
    pub(super) fn analyze(&mut self, text: &str, mut advance: impl FnMut(char) -> f32) -> AnalyzedText {
        self.atoms.clear();
        self.glyphs.clear();
        self.word_scratch.clear();
        let mut word_w = 0.0f32;
        let mut total_w = 0.0f32;
        let mut newlines = 0u16;
        let mut summary = WidthSummaryBuilder::new();
        let mut uniform_cjk = !text.is_empty();
        let mut cjk_chars = 0u32;
        let mut cjk_w = -1.0f32;

        let flush_word = |atoms: &mut Vec<Atom>, glyphs: &mut Vec<f32>, scratch: &mut Vec<f32>, ww: &mut f32| {
            if !scratch.is_empty() {
                let start = glyphs.len();
                glyphs.extend_from_slice(scratch);
                atoms.push(Atom::Word(*ww, start..glyphs.len()));
                scratch.clear();
                *ww = 0.0;
            }
        };
        for ch in text.chars() {
            if ch == '\n' {
                summary.push_break();
                uniform_cjk = false;
                newlines = newlines.saturating_add(1);
                flush_word(&mut self.atoms, &mut self.glyphs, &mut self.word_scratch, &mut word_w);
                self.atoms.push(Atom::Break);
                continue;
            }
            let w = advance(ch);
            total_w += w;
            if ch.is_whitespace() {
                summary.push_space(w);
                uniform_cjk = false;
                flush_word(&mut self.atoms, &mut self.glyphs, &mut self.word_scratch, &mut word_w);
                self.atoms.push(Atom::Space(w));
            } else if is_cjk(ch) {
                summary.push_cjk(w);
                flush_word(&mut self.atoms, &mut self.glyphs, &mut self.word_scratch, &mut word_w);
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
                let start = self.glyphs.len();
                self.glyphs.push(w);
                self.atoms.push(Atom::Word(w, start..start + 1));
            } else {
                summary.push_word_char(w);
                uniform_cjk = false;
                self.word_scratch.push(w);
                word_w += w;
            }
        }
        flush_word(&mut self.atoms, &mut self.glyphs, &mut self.word_scratch, &mut word_w);
        AnalyzedText {
            total_w,
            newlines,
            summary: summary.finish(),
            uniform_cjk: (uniform_cjk && cjk_chars > 0).then_some((cjk_chars, cjk_w)),
        }
    }

    #[inline]
    fn lines_with_bounds(&self, width: f32) -> (usize, f32) {
        let mut wrap = Wrap::new(width);
        let mut w_hi = f32::INFINITY;
        for atom in &self.atoms {
            let unit = match atom {
                Atom::Word(w, range) => Unit::Word(*w, &self.glyphs[range.clone()]),
                Atom::Space(w) => Unit::Space(*w),
                Atom::Break => Unit::Break,
            };
            wrap.push_bounded(unit, &mut w_hi);
        }
        (wrap.lines, w_hi)
    }

    /// Linear fallback for non-monotonic or rare tie cases.
    fn build_inverse_linear(&mut self, lo: u16, hi: u16, max_steps: usize) -> Vec<u8> {
        self.segs.clear();
        let mut w = lo;
        let mut steps = 0usize;
        let mut monotonic = true;
        let mut prev_lines: Option<u16> = None;
        while w <= hi {
            steps += 1;
            if max_steps > 0 && steps > max_steps {
                return Vec::new();
            }
            let (lines_usize, w_hi) = self.lines_with_bounds(f32::from(w));
            let Ok(lines) = u16::try_from(lines_usize) else {
                return Vec::new();
            };
            if prev_lines.is_some_and(|p| lines > p) {
                monotonic = false;
            }
            prev_lines = Some(lines);
            let next_u32 = if !w_hi.is_finite() || w_hi > f32::from(hi) {
                u32::from(hi) + 1
            } else {
                (w_hi.ceil() as u32).max(u32::from(w) + 1).min(u32::from(hi) + 1)
            };
            self.segs.push((w, (next_u32 - 1) as u16, lines));
            if next_u32 > u32::from(hi) {
                break;
            }
            w = next_u32 as u16;
        }
        if self.segs.is_empty() {
            return Vec::new();
        }
        if monotonic {
            let mut prev = self.segs[0].2;
            let mut words = vec![lo, hi, prev];
            for &(start, _end, lines) in &self.segs[1..] {
                words.extend(std::iter::repeat_n(start, usize::from(prev - lines)));
                prev = lines;
            }
            words.into_iter().flat_map(u16::to_le_bytes).collect()
        } else if max_steps > 0 {
            Vec::new()
        } else {
            let mut words = Vec::with_capacity(3 + usize::from(hi - lo) + 1);
            words.extend_from_slice(&[lo, hi, 0]);
            for &(start, end, lines) in &self.segs {
                words.extend(std::iter::repeat_n(lines, usize::from(end - start) + 1));
            }
            words.into_iter().flat_map(u16::to_le_bytes).collect()
        }
    }

    /// Build an encoded L2 `inverse_lines` table covering integer widths `[lo_w..=hi_w]`
    /// from the already-populated `atoms`/`glyphs` via divide-and-conquer search over monotonic
    /// line-count transitions, falling back to linear scan if non-monotonicity occurs.
    pub(super) fn build_inverse_from_populated(&mut self, lo_w: u16, hi_w: u16, max_steps: usize) -> Vec<u8> {
        let lo = lo_w.max(MIN_WIDTH);
        let hi = hi_w.min(MAX_WIDTH);
        if lo > hi {
            return Vec::new();
        }
        let (l_lo_u, w_hi_lo) = self.lines_with_bounds(f32::from(lo));
        let (l_hi_u, _) = self.lines_with_bounds(f32::from(hi));
        let (Ok(l_lo), Ok(l_hi)) = (u16::try_from(l_lo_u), u16::try_from(l_hi_u)) else {
            return Vec::new();
        };
        if l_lo < l_hi {
            return self.build_inverse_linear(lo, hi, max_steps);
        }
        let mut words = Vec::with_capacity(3 + usize::from(l_lo - l_hi));
        words.extend_from_slice(&[lo, hi, l_lo]);
        if l_lo == l_hi {
            return words.into_iter().flat_map(u16::to_le_bytes).collect();
        }
        let a0 = if !w_hi_lo.is_finite() || w_hi_lo > f32::from(hi) {
            hi
        } else {
            ((w_hi_lo.ceil() as u32).saturating_sub(1)).clamp(u32::from(lo), u32::from(hi)) as u16
        };
        if a0 == hi {
            return self.build_inverse_linear(lo, hi, max_steps);
        }

        let mut steps = 2usize;
        let mut stack = vec![(a0, l_lo, hi, l_hi)];
        while let Some((a, l_a, b, l_b)) = stack.pop() {
            if b == a + 1 {
                words.extend(std::iter::repeat_n(b, usize::from(l_a - l_b)));
                continue;
            }
            steps += 1;
            if max_steps > 0 && steps > max_steps {
                return Vec::new();
            }
            let mid = a + (b - a) / 2;
            let (l_mid_u, w_hi_mid) = self.lines_with_bounds(f32::from(mid));
            let Ok(l_mid) = u16::try_from(l_mid_u) else {
                return Vec::new();
            };
            if l_mid > l_a || l_mid < l_b {
                return self.build_inverse_linear(lo, hi, max_steps);
            }
            let mid_end = if !w_hi_mid.is_finite() || w_hi_mid > f32::from(b) {
                b
            } else {
                ((w_hi_mid.ceil() as u32).saturating_sub(1)).clamp(u32::from(mid), u32::from(b)) as u16
            };
            if l_mid > l_b {
                if mid_end >= b {
                    return self.build_inverse_linear(lo, hi, max_steps);
                }
                stack.push((mid_end, l_mid, b, l_b));
            }
            if l_a > l_mid {
                stack.push((a, l_a, mid, l_mid));
            }
        }
        words.into_iter().flat_map(u16::to_le_bytes).collect()
    }

    #[cfg(test)]
    pub(super) fn build_inverse_range(
        &mut self,
        text: &str,
        lo_w: u16,
        hi_w: u16,
        max_steps: usize,
        advance: impl FnMut(char) -> f32,
    ) -> Vec<u8> {
        self.analyze(text, advance);
        self.build_inverse_from_populated(lo_w, hi_w, max_steps)
    }
}

/// An empty BLOB means the calculation ran, but could not encode the result.
#[cfg(test)]
fn build_inverse(text: &str, advance: impl FnMut(char) -> f32) -> Vec<u8> {
    MeasuredBuf::default().build_inverse_range(text, MIN_WIDTH, MAX_WIDTH, 0, advance)
}

fn get(bytes: &[u8], index: usize) -> u16 {
    u16::from_le_bytes([bytes[2 * index], bytes[2 * index + 1]])
}

pub(super) fn inverse_lines(bytes: &[u8], width: f32) -> Option<usize> {
    if bytes.len() < HEADER_BYTES
        || !bytes.len().is_multiple_of(2)
        || !(f32::from(MIN_WIDTH)..=f32::from(MAX_WIDTH)).contains(&width)
        || width.fract() != 0.
    {
        return None;
    }
    let w = width as u16;
    let lo = get(bytes, 0);
    let hi = get(bytes, 1);
    if !(lo..=hi).contains(&w) {
        return None;
    }
    let initial = usize::from(get(bytes, 2));
    if initial == 0 {
        let offset = HEADER_BYTES + 2 * usize::from(w - lo);
        let n = u16::from_le_bytes(bytes.get(offset..offset + 2)?.try_into().ok()?);
        return (n != 0).then_some(n as usize);
    }
    let mut start = 3;
    let mut end = bytes.len() / 2;
    while start < end {
        let mid = start + (end - start) / 2;
        if get(bytes, mid) <= w {
            start = mid + 1;
        } else {
            end = mid;
        }
    }
    initial.checked_sub(start - 3).filter(|&n| n != 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_summary(text: &str, mut adv: impl FnMut(char) -> f32) -> WidthSummary {
        let mut b = WidthSummaryBuilder::new();
        for ch in text.chars() {
            if ch == '\n' {
                b.push_break();
                break;
            }
            let w = adv(ch);
            if ch.is_whitespace() {
                b.push_space(w);
            } else if is_cjk(ch) {
                b.push_cjk(w);
            } else {
                b.push_word_char(w);
            }
        }
        b.finish()
    }

    #[test]
    fn inverse_matches_greedy_wrap_across_integer_widths() {
        let glyph = |ch: char| match ch {
            ' ' => 4.125,
            'x' => 37.25,
            '\u{0301}' => 0.,
            ch if is_cjk(ch) => 16.5,
            _ => 7.1015625,
        };
        for text in [
            "".to_owned(),
            "    ".to_owned(),
            "  leading   space 中文  ".repeat(7),
            "test\n\n中文\tcode".repeat(3),
            "中文".repeat(137),
            "four score and seven years ago ".repeat(24),
            "xxxxxxxxxxxxxxxxa\u{0301} 中文 xxxx".repeat(5),
        ] {
            let table = build_inverse(&text, glyph);
            for width in MIN_WIDTH..=MAX_WIDTH {
                let width = f32::from(width);
                assert_eq!(inverse_lines(&table, width), Some(wrap_lines(&text, width, glyph)), "at {width} in {text:?}");
            }
            for width in [16., 59., 60.5, 3601., f32::NAN] {
                assert_eq!(inverse_lines(&table, width), None);
            }
        }
    }

    #[test]
    fn non_dyadic_jump_step_inverse_matches_greedy_wrap() {
        fn non_dyadic(ch: char) -> f32 {
            match ch {
                ' ' => 15.0 * 0.27,
                'i' | 'l' => 15.0 * 0.28,
                'm' | 'w' => 15.0 * 0.78,
                '\u{0301}' => 0.0,
                ch if is_cjk(ch) => 15.3,
                _ => 15.0 * 0.50,
            }
        }
        let mut buf = MeasuredBuf::default();
        for text in [
            "  leading   space 中文  ".repeat(7),
            "test\n\n中文\tcode".repeat(3),
            "The quick brown fox jumps over the lazy dog again and again until wrapping occurs cleanly.".to_owned(),
            "xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx 中文 xxxx".repeat(4),
        ] {
            let full = buf.build_inverse_range(&text, MIN_WIDTH, MAX_WIDTH, 0, non_dyadic);
            for w in MIN_WIDTH..=MAX_WIDTH {
                let wf = f32::from(w);
                assert_eq!(inverse_lines(&full, wf), Some(wrap_lines(&text, wf, non_dyadic)), "full at {w}");
            }
            let band = buf.build_inverse_range(&text, 240, 1600, 24, non_dyadic);
            if !band.is_empty() {
                for w in 240u16..=1600 {
                    let wf = f32::from(w);
                    assert_eq!(inverse_lines(&band, wf), Some(wrap_lines(&text, wf, non_dyadic)), "band at {w}");
                }
            }
        }
    }

    #[test]
    fn width_summary_matches_wrap_lines_for_exact_and_non_dyadic_fonts() {
        fn exact_font(ch: char) -> f32 {
            match ch {
                ' ' => 4.0,
                'x' => 11.25,
                '\u{0301}' => 0.0,
                ch if is_cjk(ch) => 15.0,
                _ => 7.5,
            }
        }
        fn non_dyadic_font(ch: char) -> f32 {
            match ch {
                ' ' => 4.1,
                'x' => 11.7,
                '\u{0301}' => 0.0,
                ch if is_cjk(ch) => 15.3,
                _ => 7.7,
            }
        }
        let mixed_multi = "Alpha beta 中文混排 gamma delta epsilon 中文字段 zeta eta theta ".repeat(4);
        let samples = [
            "".to_owned(),
            "    ".to_owned(),
            "short".to_owned(),
            mixed_multi.clone(),
            "中文".repeat(80),
            "word ".repeat(30),
            "xxxxxxxxxxxxxxxxa\u{0301} 中文 xxxx".repeat(5),
            "line1\nline2".to_owned(),
        ];

        let mut l1_multi_hits_exact = 0usize;
        for (font_name, adv) in [("exact", exact_font as fn(char) -> f32), ("non_dyadic", non_dyadic_font as fn(char) -> f32)] {
            for text in &samples {
                let summary = build_summary(text, adv);
                for w in (16..=1200).step_by(3) {
                    let wf = w as f32;
                    if let Some(got) = summary.lines(wf) {
                        let expected = wrap_lines(text, wf, adv);
                        assert_eq!(got, expected, "{font_name} width={wf} summary={summary:?} text={text:?}");
                        if font_name == "exact" && text == &mixed_multi && got > 1 {
                            l1_multi_hits_exact += 1;
                        }
                    }
                }
                for wf in [0.0f32, 35.5, 199.7, 500.25] {
                    if let Some(got) = summary.lines(wf) {
                        assert_eq!(got, wrap_lines(text, wf, adv), "{font_name} frac width={wf}");
                    }
                }
            }
        }
        assert!(l1_multi_hits_exact > 0, "expected L1 WidthSummary to answer multi-line mixed paragraphs in O(1)");
    }
}
