//! Discardable binary sidecar cache (`<db>.layout.cache`) for width-independent
//! node layout metrics (`NodeLayout` / `TextWrap`). Never alters `flowie.sqlite`.

use std::fs;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use flowie_core::{BlockKind, NodeId};

use super::height_wrap::WidthSummary;

const MAGIC: &[u8; 4] = b"FLAY";
const VERSION: u32 = 3;

#[derive(Clone, Debug, PartialEq)]
pub enum SidecarWrap {
    Empty,
    SingleLine { total_w: f32 },
    UniformCjk { chars: u32, char_w: f32 },
    Multi { total_w: f32, newlines: u16, summary: WidthSummary, inverse: Vec<u8> },
}

#[derive(Clone, Debug, PartialEq)]
pub struct SidecarRecord {
    pub id: NodeId,
    pub content_hash: u64,
    pub kind: BlockKind,
    pub text: SidecarWrap,
    pub note: SidecarWrap,
}

/// Path of the discardable layout sidecar beside `db_path`.
pub fn sidecar_path(db_path: &Path) -> PathBuf {
    let mut os = db_path.as_os_str().to_owned();
    os.push(".layout.cache");
    PathBuf::from(os)
}

fn write_summary<W: Write>(w: &mut W, s: WidthSummary) -> std::io::Result<()> {
    w.write_all(&s.total_lo.to_le_bytes())?;
    w.write_all(&s.total_hi.to_le_bytes())?;
    w.write_all(&s.max_word.to_le_bytes())?;
    w.write_all(&s.max_spaces.to_le_bytes())?;
    w.write_all(&s.margin.to_le_bytes())?;
    w.write_all(&[s.flags])?;
    Ok(())
}

fn read_summary(c: &mut Cursor<'_>) -> Option<WidthSummary> {
    Some(WidthSummary {
        total_lo: c.u32()?,
        total_hi: c.u32()?,
        max_word: c.u32()?,
        max_spaces: c.u32()?,
        margin: c.u16()?,
        flags: c.u8()?,
    })
}

fn write_wrap<W: Write>(w: &mut W, wrap: &SidecarWrap) -> std::io::Result<()> {
    match wrap {
        SidecarWrap::Empty => {
            w.write_all(&[0])?;
        }
        SidecarWrap::SingleLine { total_w } => {
            w.write_all(&[1])?;
            w.write_all(&total_w.to_le_bytes())?;
        }
        SidecarWrap::UniformCjk { chars, char_w } => {
            w.write_all(&[2])?;
            w.write_all(&chars.to_le_bytes())?;
            w.write_all(&char_w.to_le_bytes())?;
        }
        SidecarWrap::Multi { total_w, newlines, summary, inverse } => {
            w.write_all(&[3])?;
            w.write_all(&total_w.to_le_bytes())?;
            w.write_all(&newlines.to_le_bytes())?;
            write_summary(w, *summary)?;
            let len = u16::try_from(inverse.len()).unwrap_or(0);
            w.write_all(&len.to_le_bytes())?;
            w.write_all(&inverse[..len as usize])?;
        }
    }
    Ok(())
}

struct Cursor<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let end = self.pos.checked_add(n)?;
        if end > self.bytes.len() {
            return None;
        }
        let s = &self.bytes[self.pos..end];
        self.pos = end;
        Some(s)
    }

    fn u8(&mut self) -> Option<u8> {
        Some(self.take(1)?[0])
    }

    fn u16(&mut self) -> Option<u16> {
        Some(u16::from_le_bytes(self.take(2)?.try_into().ok()?))
    }

    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }

    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }

    fn f32(&mut self) -> Option<f32> {
        Some(f32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }
}

fn read_wrap(c: &mut Cursor<'_>) -> Option<SidecarWrap> {
    match c.u8()? {
        0 => Some(SidecarWrap::Empty),
        1 => Some(SidecarWrap::SingleLine { total_w: c.f32()? }),
        2 => Some(SidecarWrap::UniformCjk { chars: c.u32()?, char_w: c.f32()? }),
        3 => {
            let total_w = c.f32()?;
            let newlines = c.u16()?;
            let summary = read_summary(c)?;
            let len = c.u16()? as usize;
            let inverse = c.take(len)?.to_vec();
            Some(SidecarWrap::Multi { total_w, newlines, summary, inverse })
        }
        _ => None,
    }
}

/// Write `records` atomically to `path`. Any I/O errors are returned to the caller (background saver ignores them).
pub fn save_sync(path: &Path, font_sig: u64, records: &[SidecarRecord]) -> std::io::Result<()> {
    let mut tmp_os = path.as_os_str().to_owned();
    tmp_os.push(".tmp");
    let tmp_path = PathBuf::from(tmp_os);

    {
        let file = fs::File::create(&tmp_path)?;
        let mut w = BufWriter::with_capacity(64 * 1024, file);
        w.write_all(MAGIC)?;
        w.write_all(&VERSION.to_le_bytes())?;
        w.write_all(&font_sig.to_le_bytes())?;
        let count = u32::try_from(records.len()).unwrap_or(u32::MAX);
        w.write_all(&count.to_le_bytes())?;
        for rec in records.iter().take(count as usize) {
            w.write_all(&rec.id.to_bytes())?;
            w.write_all(&rec.content_hash.to_le_bytes())?;
            w.write_all(&[rec.kind.to_u8()])?;
            write_wrap(&mut w, &rec.text)?;
            write_wrap(&mut w, &rec.note)?;
        }
        w.flush()?;
    }

    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(path);
        fs::rename(&tmp_path, path).map_err(|_| {
            let _ = fs::remove_file(&tmp_path);
            err
        })?;
    }
    Ok(())
}

/// Spawn a background thread to persist `records` cleanly without stalling the UI frame.
pub fn save_background(path: PathBuf, font_sig: u64, records: Vec<SidecarRecord>) {
    let _ = std::thread::Builder::new().name("flowie-layout-cache".into()).spawn(move || {
        let _ = save_sync(&path, font_sig, &records);
    });
}

/// Load cached records from `path`, returning `None` if missing, corrupt, or `font_sig` mismatches.
pub fn load(path: &Path, expected_font_sig: u64) -> Option<Vec<SidecarRecord>> {
    let bytes = fs::read(path).ok()?;
    let mut c = Cursor { bytes: &bytes, pos: 0 };
    if c.take(4)? != MAGIC {
        return None;
    }
    if c.u32()? != VERSION {
        return None;
    }
    if c.u64()? != expected_font_sig {
        return None;
    }
    let count = c.u32()? as usize;
    // Sanity bound against corrupt headers claiming absurd counts.
    if count.saturating_mul(27) > c.bytes.len().saturating_sub(c.pos) {
        return None;
    }
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        let id = NodeId::from_bytes(c.take(16)?)?;
        let content_hash = c.u64()?;
        let kind = BlockKind::from_u8(c.u8()?);
        let text = read_wrap(&mut c)?;
        let note = read_wrap(&mut c)?;
        out.push(SidecarRecord { id, content_hash, kind, text, note });
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sidecar_round_trip_and_invalidation() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("flowie.sqlite");
        let path = sidecar_path(&db);
        let sig = 0x1234_5678_9ABC_DEF0;
        let records = vec![
            SidecarRecord {
                id: NodeId::random(),
                content_hash: 111,
                kind: BlockKind::Bullet,
                text: SidecarWrap::UniformCjk { chars: 42, char_w: 15.0 },
                note: SidecarWrap::Empty,
            },
            SidecarRecord {
                id: NodeId::random(),
                content_hash: 222,
                kind: BlockKind::H1,
                text: SidecarWrap::SingleLine { total_w: 198.5 },
                note: SidecarWrap::Multi { total_w: 600.0, newlines: 0, summary: WidthSummary::INVALID, inverse: Vec::new() },
            },
            SidecarRecord {
                id: NodeId::random(),
                content_hash: 333,
                kind: BlockKind::Code,
                text: SidecarWrap::Multi {
                    total_w: 900.0,
                    newlines: 2,
                    summary: WidthSummary { total_lo: 4096, total_hi: 4096, max_word: 512, max_spaces: 256, margin: 0, flags: 5 },
                    inverse: vec![60, 0, 16, 14, 15],
                },
                note: SidecarWrap::Empty,
            },
        ];

        save_sync(&path, sig, &records).unwrap();
        assert_eq!(load(&path, sig).as_ref(), Some(&records));
        assert_eq!(load(&path, sig ^ 1), None, "font signature mismatch must discard cache");

        // Truncated / corrupted files must return None cleanly.
        let mut raw = fs::read(&path).unwrap();
        raw.truncate(raw.len() / 2);
        fs::write(&path, raw).unwrap();
        assert_eq!(load(&path, sig), None);

        fs::write(&path, b"NOT_FLAY_DATA").unwrap();
        assert_eq!(load(&path, sig), None);
    }
}
