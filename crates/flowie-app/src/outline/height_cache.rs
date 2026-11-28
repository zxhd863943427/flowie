//! A per-database SQLite index of text measurements, reusable at any column width.

use std::borrow::Cow;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use flowie_core::{markup, BlockKind, Node, NodeId, Tree};
use gpui::{px, FontId, Task, TextSystem};
use rusqlite::{params, types::ValueRef, Connection, OpenFlags};
use sha2::{Digest, Sha256};

use super::heights::{is_cjk, MIN_TEXT_WIDTH};
use super::row_metrics;

pub(super) const BATCH: usize = 512;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct HeightLayout {
    pub column: u32,
    pub font: [u8; 16],
}

/// Stable across restarts and independent of indentation and column width.
pub(super) fn fingerprint(text: &str, note: &str, image: &str, kind: BlockKind) -> [u8; 16] {
    let mut hash = Sha256::new();
    for field in [text, note, image] {
        hash.update((field.len() as u64).to_le_bytes());
        hash.update(field.as_bytes());
    }
    hash.update([kind.to_u8()]);
    hash.finalize()[..16].try_into().unwrap()
}

pub(super) struct DiskLayoutCache {
    pub path: PathBuf,
    pub job: Option<Task<()>>,
    /// Signature of the fonts last scheduled for full validation this session.
    pub font: Option<[u8; 16]>,
}

#[derive(Clone, Copy)]
pub(super) struct PreparedRow<'a> {
    pub body: &'a [u8],
    pub note: &'a [u8],
}

impl DiskLayoutCache {
    pub fn beside(db: &Path) -> Self {
        let mut path = db.as_os_str().to_owned();
        // Version the derived format independently of the document database.
        path.push(".layout-v3.sqlite");
        Self { path: path.into(), job: None, font: None }
    }
}

#[derive(Clone, Copy)]
struct Entry {
    start: usize,
    note: usize,
    end: usize,
    kind: BlockKind,
    revision: u64,
    summary: WidthSummary,
    has_note: bool,
}

/// Packed width-independent layouts for the whole workspace. The only
/// per-node allocation is an entry in the index. The slices borrow this arena.
#[derive(Default)]
pub(super) struct MemoryLayouts {
    bytes: Vec<u8>,
    entries: HashMap<NodeId, usize>,
    slots: Vec<Option<Entry>>,
    free: Vec<usize>,
    ordered_revision: Option<u64>,
    ordered_len: usize,
    unused: usize,
}

impl MemoryLayouts {
    pub fn load(path: &Path, font: [u8; 16], tree: &Tree) -> rusqlite::Result<(Self, bool)> {
        let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        conn.busy_timeout(std::time::Duration::ZERO)?;
        let mut stmt = conn.prepare("SELECT id, fingerprint, body, note FROM node_layout WHERE font = ? ORDER BY id")?;
        let mut rows = stmt.query([font])?;
        let mut layouts = Self::default();
        layouts.entries.reserve(tree.record_count());
        layouts.slots.reserve(tree.record_count());
        let mut rows_read = 0;
        while let Some(row) = rows.next()? {
            rows_read += 1;
            let id = row.get(0)?;
            let Some(node) = tree.record(id) else { continue };
            if let (ValueRef::Blob(key), ValueRef::Blob(body), ValueRef::Blob(note)) = (row.get_ref(1)?, row.get_ref(2)?, row.get_ref(3)?) {
                if key == fingerprint(&node.text, &node.note, &node.image, node.kind) {
                    layouts.set(id, node.kind, tree.layout_revision(id), !node.note.is_empty(), PreparedRow { body, note });
                }
            }
        }
        let complete = rows_read == layouts.entries.len() && rows_read == tree.record_count();
        let marked = complete
            && conn
                .query_row("SELECT 1 FROM complete_layout WHERE font = ? AND rows = ?", params![font, rows_read as i64], |_| Ok(()))
                .is_ok();
        Ok((layouts, marked))
    }

    pub fn cached(&self, id: NodeId, revision: u64) -> Option<CachedRow<'_>> {
        self.at(*self.entries.get(&id)?, revision)
    }

    pub fn at(&self, slot: usize, revision: u64) -> Option<CachedRow<'_>> {
        let entry = self.slots.get(slot)?.as_ref()?;
        (entry.revision == revision).then(|| CachedRow {
            kind: entry.kind,
            has_note: entry.has_note,
            summary: entry.summary,
            data: PreparedRow { body: &self.bytes[entry.start..entry.note], note: &self.bytes[entry.note..entry.end] },
        })
    }

    pub fn get(&self, id: NodeId, kind: BlockKind, revision: u64) -> Option<PreparedRow<'_>> {
        self.cached(id, revision).filter(|row| row.kind == kind).map(|row| row.data)
    }

    pub fn set(&mut self, id: NodeId, kind: BlockKind, revision: u64, has_note: bool, row: PreparedRow<'_>) {
        let slot = *self.entries.entry(id).or_insert_with(|| {
            self.free.pop().unwrap_or_else(|| {
                self.slots.push(None);
                self.slots.len() - 1
            })
        });
        let old = self.slots[slot];
        let size = row.body.len() + row.note.len();
        let reuse = old.filter(|entry| size <= entry.end - entry.start);
        let start = reuse.map_or(self.bytes.len(), |entry| entry.start);
        let note = start + row.body.len();
        let end = note + row.note.len();
        if end > self.bytes.len() {
            self.bytes.resize(end, 0);
        }
        self.bytes[start..note].copy_from_slice(row.body);
        self.bytes[note..end].copy_from_slice(row.note);
        if let Some(old) = old {
            self.unused += old.end - old.start - if reuse.is_some() { size } else { 0 };
        }
        self.slots[slot] = Some(Entry { start, note, end, kind, revision, has_note, summary: WidthSummary::read(row.body) });
    }

    pub fn remove(&mut self, id: NodeId) {
        if let Some(&slot) = self.entries.get(&id) {
            if let Some(old) = self.slots[slot].take() {
                self.unused += old.end - old.start;
            }
            if slot >= self.ordered_len {
                self.entries.remove(&id);
                self.free.push(slot);
            }
        }
    }

    /// Reserve one slot per ordinary row, including nodes still being prepared.
    pub fn order(&mut self, revision: u64, rows: &[flowie_core::Row]) {
        if self.ordered_revision == Some(revision) {
            return;
        }
        let mut slots = vec![None; rows.len()];
        for (i, row) in rows.iter().enumerate() {
            if let Some(old) = self.entries.insert(row.id, i) {
                slots[i] = self.slots[old].take();
            }
        }
        // Hidden records still belong to the workspace. Old holes can be dropped.
        let old = &mut self.slots;
        self.entries.retain(|id, slot| {
            if rows.get(*slot).is_some_and(|row| row.id == *id) {
                return true;
            }
            if let Some(entry) = old[*slot].take() {
                *slot = slots.len();
                slots.push(Some(entry));
                true
            } else {
                false
            }
        });
        self.slots = slots;
        self.free.clear();
        self.ordered_len = rows.len();
        self.ordered_revision = Some(revision);
        self.pack();
    }

    pub fn compact(&mut self) {
        if self.unused >= 1024 * 1024 && self.unused >= self.bytes.len() / 2 {
            self.pack();
        }
    }

    fn pack(&mut self) {
        let mut data = Vec::with_capacity(self.bytes.len() - self.unused);
        for entry in self.slots.iter_mut().flatten() {
            let start = data.len();
            data.extend_from_slice(&self.bytes[entry.start..entry.end]);
            entry.note = start + (entry.note - entry.start);
            entry.start = start;
            entry.end = data.len();
        }
        self.bytes = data;
        self.unused = 0;
    }
}

#[derive(Clone, Copy)]
pub(super) struct CachedRow<'a> {
    pub kind: BlockKind,
    pub has_note: bool,
    pub data: PreparedRow<'a>,
    pub summary: WidthSummary,
}

/// Bounds for greedy wrapping on an exact 1/4096 px grid. MAX marks unsupported streams.
#[derive(Clone, Copy)]
pub(super) struct WidthSummary {
    total: u32,
    word: u32,
    spaces: u32,
    single_run: bool,
}

impl WidthSummary {
    const SCALE: f32 = 4096.;
    const INVALID: Self = Self { total: u32::MAX, word: 0, spaces: 0, single_run: false };

    fn units(px: f32) -> Option<u32> {
        let scaled = px * Self::SCALE;
        (scaled >= 0. && scaled <= (1 << 24) as f32 && scaled.fract() == 0.).then_some(scaled as u32)
    }

    fn read(bytes: &[u8]) -> Self {
        Self::parse(bytes).unwrap_or(Self::INVALID)
    }

    fn parse(mut bytes: &[u8]) -> Option<Self> {
        let mut out = Self { total: 0, word: 0, spaces: 0, single_run: false };
        if bytes.is_empty() {
            return Some(out);
        }
        let space = take_width(&mut bytes)?;
        let mut trailing = 0u32;
        let mut first = true;
        let mut previous_end = 0usize;
        while let Some(&op) = bytes.first() {
            let (width, count) = match op {
                SPACE => {
                    bytes = &bytes[1..];
                    (space, 1)
                }
                OTHER_SPACE => {
                    bytes = &bytes[1..];
                    (take_width(&mut bytes)?, 1)
                }
                SAME_WIDTH_RUN => {
                    bytes = &bytes[1..];
                    let width = take_width(&mut bytes)?;
                    let count = take_offset(&mut bytes)?;
                    if !(2..=MAX_RUN).contains(&count) {
                        return None;
                    }
                    out.single_run = first && bytes.is_empty();
                    (width, count as u32)
                }
                0..=0x7f => {
                    let width = take_width(&mut bytes)?;
                    word_range(width, &mut bytes, &mut previous_end)?;
                    (width, 1)
                }
                _ => return None,
            };
            let units = Self::units(width)?;
            out.total = out.total.checked_add(units.checked_mul(count)?)?;
            if matches!(op, SPACE | OTHER_SPACE) {
                trailing += units;
                out.spaces = out.spaces.max(trailing);
            } else {
                trailing = 0;
                out.word = out.word.max(units);
            }
            first = false;
        }
        Some(out)
    }

    pub fn lines(self, width: f32) -> Option<usize> {
        let w = Self::units(width)?;
        if self.total == u32::MAX || self.word > w || u64::from(w) + u64::from(self.spaces) + u64::from(self.word) > 1 << 24 {
            return None;
        }
        if self.total <= w {
            return Some(1);
        }
        if self.single_run && self.word > 0 {
            return Some((self.total / self.word).div_ceil(w / self.word) as usize);
        }
        if w <= self.word {
            return None;
        }
        // Spaces can hang past the margin. Each closed line exceeds w - word.
        let least = self.total.div_ceil(w + self.spaces);
        let most = self.total.div_ceil(w - self.word);
        (least == most).then_some(least as usize)
    }
}

fn word_range(word: f32, bytes: &mut &[u8], previous_end: &mut usize) -> Option<Option<std::ops::Range<usize>>> {
    if word > MIN_TEXT_WIDTH {
        let len = take_offset(bytes)?;
        if len != 0 {
            let start = previous_end.checked_add(take_offset(bytes)?)?;
            *previous_end = start.checked_add(len)?;
            return Some(Some(start..*previous_end));
        }
    }
    Some(None)
}

/// Measurements of a single stored node. Mirrors can reuse the source's
/// measurements when their display kind agrees. Image dimensions already live in blobs.
pub(super) struct LayoutInput {
    kind: BlockKind,
    text: String,
    note: String,
    image: String,
}

impl From<&Node> for LayoutInput {
    fn from(node: &Node) -> Self {
        Self { kind: node.kind, text: node.text.clone(), note: node.note.clone(), image: node.image.clone() }
    }
}

pub(super) type Glyphs = HashMap<(char, u32, FontId), f32>;

pub(super) fn glyph_advance(glyphs: &mut Glyphs, system: &TextSystem, font: FontId, size: f32, ch: char) -> f32 {
    *glyphs
        .entry((ch, size.to_bits(), font))
        .or_insert_with(|| system.advance(font, px(size), ch).map_or(size * 0.5, |advance| f32::from(advance.width)))
}

pub(super) fn body_font(kind: BlockKind, [regular, heading, code]: [FontId; 3]) -> FontId {
    match kind {
        BlockKind::Code => code,
        BlockKind::H1 | BlockKind::H2 | BlockKind::H3 => heading,
        _ => regular,
    }
}

pub(super) struct LayoutWriter {
    conn: Connection,
    font: [u8; 16],
}

impl LayoutWriter {
    pub fn open(path: &Path, font: [u8; 16]) -> rusqlite::Result<Self> {
        let conn = Connection::open(path)?;
        conn.execute_batch(
            // Room for text measurements in the B-tree's leaf pages.
            "PRAGMA page_size=16384;
             PRAGMA journal_mode=WAL;
             PRAGMA synchronous=NORMAL;
             CREATE TABLE IF NOT EXISTS node_layout (
                 id BLOB PRIMARY KEY, font BLOB NOT NULL, fingerprint BLOB NOT NULL, body BLOB NOT NULL, note BLOB NOT NULL
             ) WITHOUT ROWID;
             CREATE TABLE IF NOT EXISTS complete_layout (font BLOB PRIMARY KEY, rows INTEGER NOT NULL) WITHOUT ROWID;",
        )?;
        conn.execute("DELETE FROM complete_layout WHERE font != ?", [font])?;
        Ok(Self { conn, font })
    }

    pub fn mark_complete(&self, rows: usize) -> rusqlite::Result<()> {
        let update = "INSERT INTO complete_layout VALUES (?, ?)
                      ON CONFLICT(font) DO UPDATE SET rows = excluded.rows WHERE rows != excluded.rows";
        self.conn.execute(update, params![self.font, rows as i64])?;
        Ok(())
    }

    pub fn prune(&mut self, sorted_nodes: &[NodeId]) -> rusqlite::Result<()> {
        let tx = self.conn.transaction()?;
        {
            let mut stmt = tx.prepare("SELECT id FROM node_layout")?;
            let stale = stmt
                .query_map([], |r| r.get::<_, NodeId>(0))?
                .filter_map(|id| match id {
                    Ok(id) if sorted_nodes.binary_search(&id).is_ok() => None,
                    result => Some(result),
                })
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let mut delete = tx.prepare("DELETE FROM node_layout WHERE id = ?")?;
            for id in stale {
                delete.execute([id])?;
            }
        }
        tx.commit()
    }

    pub fn write(&mut self, rows: &[(NodeId, Option<LayoutUpdate>)]) -> rusqlite::Result<()> {
        let tx = self.conn.transaction()?;
        {
            let mut set = tx.prepare_cached("INSERT OR REPLACE INTO node_layout VALUES (?, ?, ?, ?, ?)")?;
            let mut delete = tx.prepare_cached("DELETE FROM node_layout WHERE id = ?")?;
            for (id, row) in rows {
                if let Some(row) = row {
                    set.execute(params![id, self.font, row.key, row.body, row.note])?;
                } else {
                    delete.execute([id])?;
                }
            }
        }
        tx.commit()
    }
}

pub(super) struct LayoutUpdate {
    key: [u8; 16],
    pub kind: BlockKind,
    pub revision: u64,
    body: Vec<u8>,
    note: Vec<u8>,
}

impl LayoutUpdate {
    pub fn build(row: LayoutInput, revision: u64, fonts: [FontId; 3], system: &TextSystem, glyphs: &mut Glyphs) -> Self {
        let key = fingerprint(&row.text, &row.note, &row.image, row.kind);
        let body = if row.kind == BlockKind::Code { row.text } else { markup::plain_text(&row.text) };
        let note = markup::plain_text(&row.note);
        let font = body_font(row.kind, fonts);
        let size = row_metrics(row.kind).0;
        let body = prepare(&body, |ch| glyph_advance(glyphs, system, font, size, ch));
        let note = prepare(&note, |ch| glyph_advance(glyphs, system, fonts[0], 13., ch));
        Self { key, kind: row.kind, revision, body, note }
    }

    pub fn row(&self) -> PreparedRow<'_> {
        PreparedRow { body: &self.body, note: &self.note }
    }
}

const SPACE: u8 = 0x80;
const HARD_BREAK: u8 = 0x81;
const OTHER_SPACE: u8 = 0x82;
const SAME_WIDTH_RUN: u8 = 0x83;
const MAX_RUN: usize = u16::MAX as usize;

fn put_offset(bytes: &mut Vec<u8>, mut count: usize) {
    while count > 0x7f {
        bytes.push((count as u8 & 0x7f) | 0x80);
        count >>= 7;
    }
    bytes.push(count as u8);
}

fn take_offset(bytes: &mut &[u8]) -> Option<usize> {
    let mut value = 0usize;
    for shift in (0..usize::BITS).step_by(7) {
        let (byte, rest) = bytes.split_first()?;
        *bytes = rest;
        let part = usize::from(byte & 0x7f);
        if part > usize::MAX >> shift {
            return None;
        }
        value |= part << shift;
        if byte & 0x80 == 0 {
            return Some(value);
        }
    }
    None
}

fn flush_glyphs(out: &mut Vec<u8>, run: &mut Option<(f32, usize)>) {
    let Some((width, count)) = run.take() else { return };
    if count == 1 {
        out.extend(width.to_be_bytes());
        if width > MIN_TEXT_WIDTH {
            out.push(0); // A single glyph needs no byte range for splitting.
        }
    } else {
        out.push(SAME_WIDTH_RUN);
        out.extend(width.to_be_bytes());
        put_offset(out, count);
    }
}

/// Exact word advances and compact break markers. Long words retain byte
/// ranges in the plain text so the cache never duplicates the words themselves.
pub(super) fn prepare(text: &str, mut advance: impl FnMut(char) -> f32) -> Vec<u8> {
    let mut out = Vec::new();
    if text.is_empty() {
        return out;
    }
    out.extend(advance(' ').to_be_bytes());
    let mut previous_end = 0;
    let mut word = |out: &mut Vec<u8>, width: f32, start: usize, end: usize| {
        out.extend(width.to_be_bytes());
        if width > MIN_TEXT_WIDTH {
            let len = end - start;
            put_offset(out, len);
            if len > 0 {
                put_offset(out, start - previous_end);
                previous_end = end;
            }
        }
    };

    let mut start = 0;
    let mut width = 0.;
    let mut glyphs: Option<(f32, usize)> = None;
    for (ix, ch) in text.char_indices() {
        let cjk = is_cjk(ch);
        if ch.is_whitespace() || cjk {
            if start < ix {
                word(&mut out, width, start, ix);
                width = 0.;
            }
            if cjk {
                let width = advance(ch);
                match &mut glyphs {
                    Some((prev, count)) if prev.to_bits() == width.to_bits() && *count < MAX_RUN => *count += 1,
                    _ => {
                        flush_glyphs(&mut out, &mut glyphs);
                        glyphs = Some((width, 1));
                    }
                }
            } else {
                flush_glyphs(&mut out, &mut glyphs);
                match ch {
                    '\n' => out.push(HARD_BREAK),
                    ' ' => out.push(SPACE),
                    _ => {
                        out.push(OTHER_SPACE);
                        out.extend(advance(ch).to_be_bytes());
                    }
                }
            }
            start = ix + ch.len_utf8();
        } else {
            if start == ix {
                flush_glyphs(&mut out, &mut glyphs);
            }
            width += advance(ch);
        }
    }
    flush_glyphs(&mut out, &mut glyphs);
    if start < text.len() {
        word(&mut out, width, start, text.len());
    }
    out
}

fn take_width(bytes: &mut &[u8]) -> Option<f32> {
    let (head, rest) = bytes.split_at_checked(4)?;
    *bytes = rest;
    let value = f32::from_be_bytes(head.try_into().ok()?);
    value.is_finite().then_some(value)
}

fn place_run(lines: &mut usize, x: &mut f32, width: f32, advance: f32, count: usize) {
    // Every addition made by the original loop is exact in this range for
    // integral inputs. Preserve floating-point rounding with the loop otherwise.
    const EXACT_LIMIT: f32 = 8_388_608.;
    if advance > 0.
        && advance <= width
        && width <= EXACT_LIMIT
        && *x >= 0.
        && *x <= EXACT_LIMIT
        && width.fract() == 0.
        && advance.fract() == 0.
        && x.fract() == 0.
    {
        let width = width as usize;
        let advance = advance as usize;
        let first = (width.saturating_sub(*x as usize) / advance).min(count);
        let remaining = count - first;
        if remaining == 0 {
            *x += (first * advance) as f32;
        } else {
            let per_line = width / advance;
            *lines += remaining.div_ceil(per_line);
            *x = (((remaining - 1) % per_line + 1) * advance) as f32;
        }
        return;
    }
    for _ in 0..count {
        if *x > 0. && *x + advance > width {
            *lines += 1;
            *x = 0.;
        }
        *x += advance;
    }
}

pub(super) fn wrapped_lines<'a>(
    mut bytes: &[u8],
    width: f32,
    plain_text: impl FnOnce() -> Cow<'a, str>,
    mut advance: impl FnMut(char) -> f32,
) -> Option<usize> {
    if bytes.is_empty() {
        return Some(1);
    }
    let space = take_width(&mut bytes)?;
    let (mut lines, mut x) = (1, 0.);
    let mut previous_end = 0usize;
    let mut plain_text = Some(plain_text);
    let mut plain = None;
    while let Some(&op) = bytes.first() {
        match op {
            HARD_BREAK => {
                bytes = &bytes[1..];
                lines += 1;
                x = 0.;
                continue;
            }
            SPACE => {
                bytes = &bytes[1..];
                x += space;
                continue;
            }
            OTHER_SPACE => {
                bytes = &bytes[1..];
                x += take_width(&mut bytes)?;
                continue;
            }
            SAME_WIDTH_RUN => {
                bytes = &bytes[1..];
                let advance = take_width(&mut bytes)?;
                let count = take_offset(&mut bytes)?;
                if advance < 0. || !(2..=MAX_RUN).contains(&count) {
                    return None;
                }
                place_run(&mut lines, &mut x, width, advance, count);
                continue;
            }
            op if op > 0x7f => return None,
            _ => {}
        }
        let word = take_width(&mut bytes)?;
        let mut oversized = None;
        if let Some(range) = word_range(word, &mut bytes, &mut previous_end)? {
            if word > width {
                if let Some(make_plain) = plain_text.take() {
                    plain = Some(make_plain());
                }
                oversized = Some(plain.as_deref()?.get(range)?);
            }
        }
        if x > 0. && x + word > width {
            lines += 1;
            x = 0.;
        }
        if let Some(text) = oversized {
            for ch in text.chars() {
                let w = advance(ch);
                if w > 0. && x > 0. && x + w > width {
                    lines += 1;
                    x = 0.;
                }
                x += w;
            }
        } else {
            x += word;
        }
    }
    Some(lines)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::outline::heights::wrap_lines;

    #[test]
    fn prepared_words_wrap_at_different_widths() {
        let advance = |ch| match ch {
            '\u{0301}' => 0.,
            'm' | '中' => 20.,
            ' ' => 4.,
            _ => 7.,
        };
        for text in ["", " mmm w iii ", "中a\u{0301}中 a\n\tword", "中中中文\r\n\nlongword", "a\u{0301}"] {
            let bytes = prepare(text, advance);
            for width in [MIN_TEXT_WIDTH, 20., 32., 64., 200., 1200.] {
                assert_eq!(
                    wrapped_lines(&bytes, width, || Cow::Borrowed(text), advance),
                    Some(wrap_lines(text, width, advance)),
                    "{text:?} at {width}"
                );
            }
        }
        assert!(wrapped_lines(&[0, 0, 0], 20., || Cow::Borrowed(""), advance).is_none());
    }

    #[test]
    fn compact_ranges_omit_the_text_and_only_load_it_for_overflow() {
        let text = "width independently cached words";
        let bytes = prepare(text, |_| 10.);
        assert!(!bytes.windows(b"independently".len()).any(|part| part == b"independently"));
        assert_eq!(wrapped_lines(&bytes, 400., || panic!("words fit"), |_| 10.), Some(1));
        assert_eq!(wrapped_lines(&bytes, 43., || Cow::Borrowed(text), |_| 10.), Some(wrap_lines(text, 43., |_| 10.)));
    }

    #[test]
    fn same_width_glyph_runs_keep_each_break_and_split_at_the_count_limit() {
        let text = "中語".repeat(50);
        let bytes = prepare(&text, |_| 15.);
        assert_eq!(bytes.len(), 4 + 1 + 4 + 1);
        assert_eq!(bytes[4], SAME_WIDTH_RUN);
        for width in [16., 29., 30., 1499., 1500.] {
            assert_eq!(wrapped_lines(&bytes, width, || panic!("every glyph fits"), |_| 15.), Some(wrap_lines(&text, width, |_| 15.)));
        }

        let mixed = "oversized 中中語語\n中中 oversized\t語語";
        let advance = |ch| if ch == '中' { 15.3 } else { 20. };
        let bytes = prepare(mixed, advance);
        for width in [16., 31., 64., 300.] {
            assert_eq!(wrapped_lines(&bytes, width, || Cow::Borrowed(mixed), advance), Some(wrap_lines(mixed, width, advance)));
        }

        let long = "中".repeat(MAX_RUN + 2);
        let bytes = prepare(&long, |_| 15.);
        assert_eq!(wrapped_lines(&bytes, 16., || panic!("every glyph fits"), |_| 15.), Some(MAX_RUN + 2));
        assert!(wrapped_lines(&[0, 0, 0, 0, SAME_WIDTH_RUN, 0, 0, 0, 0, 1], 16., || panic!(), |_| 15.).is_none());
    }

    #[test]
    fn run_arithmetic_matches_sequential_placement_from_partial_lines() {
        for width in [16., 27., 30., 31., 83., 83.5, 1200.] {
            for advance in [0., 1., 4.1, 15., 20., 83.] {
                for x in [0., 4., 4.25, 16., 79., 94., 2048.] {
                    for count in [2, 3, 12, 127, 257] {
                        let (mut old_lines, mut old_x) = (1, x);
                        for _ in 0..count {
                            if old_x > 0. && old_x + advance > width {
                                old_lines += 1;
                                old_x = 0.;
                            }
                            old_x += advance;
                        }
                        let (mut lines, mut end) = (1, x);
                        place_run(&mut lines, &mut end, width, advance, count);
                        assert_eq!((lines, end), (old_lines, old_x), "{width}, {advance}, {x}, {count}");
                    }
                }
            }
        }
    }

    #[test]
    fn summary_agrees_with_wrapping_including_hanging_spaces() {
        let samples = ["", "    ", "  abc   abc  ", "中中中中中中", "abc 中文 X中", "a\nb", "abc\t文  ", "XXXXXX longword"];
        for advance in [3.25, 7.1, 15., 16.5, 0.] {
            for text in samples {
                let glyph = |ch| if ch == ' ' { 4.125 } else { advance };
                let bytes = prepare(text, glyph);
                let summary = WidthSummary::read(&bytes);
                for quarter in 64..=1600 {
                    let width = quarter as f32 / 4.;
                    if let Some(lines) = summary.lines(width) {
                        assert_eq!(wrapped_lines(&bytes, width, || Cow::Borrowed(text), glyph), Some(lines));
                    }
                }
            }
        }
        let pure = WidthSummary::read(&prepare("中中中中", |_| 16.5));
        assert_eq!(pure.lines(33.), Some(2));
        assert_eq!(WidthSummary::read(&prepare("中\n中", |_| 10.)).lines(200.), None);
    }

    #[test]
    fn ordered_slots_survive_edits_removal_and_repacking() {
        use flowie_core::Row;
        let (a, b, c) = (NodeId(1), NodeId(2), NodeId(3));
        let mut layouts = MemoryLayouts::default();
        let row = |id| Row { id, depth: 0 };
        let payload = |body| PreparedRow { body, note: &[] };
        layouts.set(a, BlockKind::Bullet, 0, false, payload(b"a"));
        layouts.set(b, BlockKind::Paragraph, 2, true, payload(b"bbb"));
        layouts.order(1, &[row(b), row(c)]);
        assert_eq!(layouts.at(0, 2).unwrap().data.body, b"bbb");
        assert!(layouts.at(0, 3).is_none());
        assert!(layouts.at(1, 0).is_none());
        layouts.set(c, BlockKind::H3, 1, false, payload(b"c"));
        layouts.set(b, BlockKind::Code, 3, false, payload(b"longer"));
        layouts.remove(c);
        layouts.order(2, &[row(a), row(b)]);
        assert_eq!(layouts.at(0, 0).unwrap().data.body, b"a");
        assert_eq!(layouts.at(1, 3).unwrap().kind, BlockKind::Code);
        assert!(layouts.cached(c, 1).is_none());
        assert_eq!(layouts.bytes, b"alonger");
    }

    #[test]
    fn whole_cache_load_validates_content_and_tracks_layout_generations() {
        use flowie_core::ROOT;
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("outline.sqlite");
        let cache = DiskLayoutCache::beside(&db);
        let font = [3; 16];
        let mut writer = LayoutWriter::open(&cache.path, font).unwrap();
        let mut tree = Tree::new();
        let a = tree.create_at(ROOT, 0, "text");
        let b = tree.create_at(a, 0, "text");
        let stale = tree.create_at(ROOT, 1, "test");
        let key = fingerprint("text", "", "", BlockKind::Bullet);
        for id in [a, b, stale] {
            writer.conn.execute("INSERT INTO node_layout VALUES (?, ?, ?, ?, ?)", params![id, font, key, [0u8; 4], [0u8; 4]]).unwrap();
        }
        writer.mark_complete(3).unwrap();
        let (mut data, complete) = MemoryLayouts::load(&cache.path, font, &tree).unwrap();
        assert!(!complete);
        assert_eq!(data.entries.len(), 2);
        assert_eq!(MemoryLayouts::load(&cache.path, [4; 16], &tree).unwrap().0.entries.len(), 0);
        assert!(data.get(b, BlockKind::Bullet, 0).is_some());
        assert!(data.get(b, BlockKind::H1, 0).is_none());
        tree.track_layout_changes();
        tree.set_text(b, "next");
        let revision = tree.layout_revision(b);
        assert!(data.get(b, BlockKind::Bullet, revision).is_none());
        data.set(b, BlockKind::Bullet, revision, false, PreparedRow { body: &[2; 2], note: &[3; 8] });
        assert_eq!(data.get(b, BlockKind::Bullet, revision).unwrap().note, &[3; 8]);
        data.set(b, BlockKind::Bullet, revision, false, PreparedRow { body: &[4; 1], note: &[] });
        assert_eq!(data.get(b, BlockKind::Bullet, revision).unwrap().body, &[4]);
        data.remove(a);
        assert!(data.get(a, BlockKind::Bullet, 0).is_none());
        writer.prune(&[b]).unwrap();
        assert_eq!(writer.conn.query_row("SELECT count(*) FROM node_layout", [], |r| r.get::<_, i64>(0)).unwrap(), 1);
        assert!(!db.exists());
    }
}
