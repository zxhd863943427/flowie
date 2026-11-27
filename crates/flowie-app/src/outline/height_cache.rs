//! A per-database SQLite index of text measurements, reusable at any column width.

use std::borrow::Cow;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use flowie_core::{markup, BlockKind, Node, NodeId};
use gpui::{px, FontId, Task, TextSystem};
use rusqlite::{params, params_from_iter, types::ValueRef, Connection, OpenFlags, OptionalExtension, Rows};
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
    reader: Option<Connection>,
}

pub(super) struct PreparedRow<'a> {
    pub key: &'a [u8],
    pub body: &'a [u8],
    pub note: &'a [u8],
}

impl DiskLayoutCache {
    pub fn beside(db: &Path) -> Self {
        let mut path = db.as_os_str().to_owned();
        // Version the derived format independently of the document database.
        path.push(".layout-v3.sqlite");
        Self { path: path.into(), job: None, font: None, reader: None }
    }

    /// One indexed read for each batch of rows missing a width-specific height.
    pub fn connect_reader(&mut self) {
        if self.reader.is_none() {
            self.reader = Connection::open_with_flags(&self.path, OpenFlags::SQLITE_OPEN_READ_ONLY).ok();
            if let Some(reader) = &self.reader {
                let _ = reader.busy_timeout(std::time::Duration::ZERO);
            }
        }
    }

    pub fn rows_ready(&self, font: [u8; 16]) -> Option<usize> {
        let rows: i64 = self.reader.as_ref()?.query_row("SELECT rows FROM complete_layout WHERE font = ?", [font], |r| r.get(0)).ok()?;
        usize::try_from(rows).ok()
    }

    /// Visit measurements in node-ID order. For a page covering much of the cache,
    /// one ordered scan avoids thousands of random lookups and BLOB copies.
    pub fn visit_sorted(
        &self,
        ids: &[NodeId],
        font: [u8; 16],
        total: usize,
        mut visit: impl FnMut(NodeId, PreparedRow<'_>),
    ) -> rusqlite::Result<()> {
        let Some(reader) = &self.reader else { return Ok(()) };
        let (Some(first), Some(last)) = (ids.first(), ids.last()) else { return Ok(()) };
        if ids.len() >= 4096 && ids.len() >= total / 4 {
            let mut stmt = reader
                .prepare_cached("SELECT id, fingerprint, body, note FROM node_layout WHERE id BETWEEN ? AND ? AND font = ? ORDER BY id")?;
            return visit_rows(stmt.query(params![first, last, font])?, &mut visit);
        }

        static QUERY: std::sync::OnceLock<String> = std::sync::OnceLock::new();
        let query = QUERY.get_or_init(|| {
            let placeholders = std::iter::repeat_n("?", BATCH).collect::<Vec<_>>().join(",");
            format!("SELECT id, fingerprint, body, note FROM node_layout WHERE font = ? AND id IN ({placeholders}) ORDER BY id")
        });
        let mut stmt = reader.prepare_cached(query)?;
        for ids in ids.chunks(BATCH) {
            let ids = ids.iter().map(Some).chain(std::iter::repeat(None)).take(BATCH);
            let bindings = std::iter::once(&font as &dyn rusqlite::ToSql).chain(ids.map(|id| match id {
                Some(id) => id as &dyn rusqlite::ToSql,
                None => &rusqlite::types::Null as &dyn rusqlite::ToSql,
            }));
            visit_rows(stmt.query(params_from_iter(bindings))?, &mut visit)?;
        }
        Ok(())
    }
}

fn visit_rows(mut rows: Rows<'_>, visit: &mut impl FnMut(NodeId, PreparedRow<'_>)) -> rusqlite::Result<()> {
    while let Some(row) = rows.next()? {
        if let (ValueRef::Blob(key), ValueRef::Blob(body), ValueRef::Blob(note)) = (row.get_ref(1)?, row.get_ref(2)?, row.get_ref(3)?) {
            visit(row.get(0)?, PreparedRow { key, body, note });
        }
    }
    Ok(())
}

/// Measurements of a single stored node. Mirrors can reuse the source's
/// measurements when their display kind agrees. Image dimensions already live in blobs.
pub(super) struct LayoutInput {
    id: NodeId,
    kind: BlockKind,
    text: String,
    note: String,
    image: String,
}

impl From<&Node> for LayoutInput {
    fn from(node: &Node) -> Self {
        Self { id: node.id, kind: node.kind, text: node.text.clone(), note: node.note.clone(), image: node.image.clone() }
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
    glyphs: Glyphs,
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
        Ok(Self { conn, font, glyphs: HashMap::new() })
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

    pub fn write(&mut self, rows: Vec<(NodeId, Option<LayoutInput>)>, fonts: [FontId; 3], system: &TextSystem) -> rusqlite::Result<()> {
        let tx = self.conn.transaction()?;
        {
            let mut get = tx.prepare_cached("SELECT fingerprint FROM node_layout WHERE id = ? AND font = ?")?;
            let mut set = tx.prepare_cached("INSERT OR REPLACE INTO node_layout VALUES (?, ?, ?, ?, ?)")?;
            let mut delete = tx.prepare_cached("DELETE FROM node_layout WHERE id = ?")?;
            for (id, row) in rows {
                let Some(row) = row else {
                    delete.execute([id])?;
                    continue;
                };
                let key = fingerprint(&row.text, &row.note, &row.image, row.kind);
                let old: Option<Vec<u8>> = get.query_row(params![row.id, self.font], |r| r.get(0)).optional()?;
                if old.as_deref() == Some(key.as_slice()) {
                    continue;
                }
                let body = if row.kind == BlockKind::Code { row.text } else { markup::plain_text(&row.text) };
                let note = markup::plain_text(&row.note);
                let body_font = body_font(row.kind, fonts);
                let body_size = row_metrics(row.kind).0;
                let body = prepare(&body, |ch| glyph_advance(&mut self.glyphs, system, body_font, body_size, ch));
                let note = prepare(&note, |ch| glyph_advance(&mut self.glyphs, system, fonts[0], 13., ch));
                set.execute(params![row.id, self.font, key, body, note])?;
            }
        }
        tx.commit()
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
                for _ in 0..count {
                    if x > 0. && x + advance > width {
                        lines += 1;
                        x = 0.;
                    }
                    x += advance;
                }
                continue;
            }
            op if op > 0x7f => return None,
            _ => {}
        }
        let word = take_width(&mut bytes)?;
        let mut oversized = None;
        if word > MIN_TEXT_WIDTH {
            let len = take_offset(&mut bytes)?;
            if len > 0 {
                let start = previous_end.checked_add(take_offset(&mut bytes)?)?;
                previous_end = start.checked_add(len)?;
                if word > width {
                    if let Some(make_plain) = plain_text.take() {
                        plain = Some(make_plain());
                    }
                    oversized = Some(plain.as_deref()?.get(start..previous_end)?);
                }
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
    fn sqlite_reads_nodes_by_identity_and_fonts_independent_of_page() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("outline.sqlite");
        let mut cache = DiskLayoutCache::beside(&db);
        let font = [3; 16];
        let mut writer = LayoutWriter::open(&cache.path, font).unwrap();
        let a = NodeId::random();
        let b = NodeId::random();
        let key = fingerprint("text", "note", "", BlockKind::Bullet);
        for id in [a, b] {
            writer.conn.execute("INSERT INTO node_layout VALUES (?, ?, ?, ?, ?)", params![id, font, key, [0u8; 4], [0u8; 4]]).unwrap();
        }
        cache.connect_reader();
        assert_eq!(cache.rows_ready(font), None);
        writer.mark_complete(2).unwrap();
        assert_eq!(cache.rows_ready(font), Some(2));
        assert_eq!(cache.rows_ready([4; 16]), None);
        let mut ids = [a, b];
        ids.sort_unstable();
        let read = || {
            let mut rows = HashMap::new();
            cache
                .visit_sorted(&ids, font, 2, |id, row| {
                    rows.insert(id, row.key.to_vec());
                })
                .unwrap();
            rows
        };
        assert_eq!(read().len(), 2);
        assert_eq!(read()[&b], key);
        assert_ne!(fingerprint("test", "note", "", BlockKind::Bullet), key);
        writer.prune(&[b]).unwrap();
        let rows = read();
        assert_eq!(rows.len(), 1);
        assert!(rows.contains_key(&b));
        assert!(!db.exists());
    }
}
