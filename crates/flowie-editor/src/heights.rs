//! Row-height bookkeeping for the virtualized outline list: re-exports [`Fenwick`], [`HeightMap`],
//! [`ScrollTarget`], and [`wrap_lines`] from [`scrollmap`], and defines Flowie's [`RowKey`] cache
//! key. Pure numbers, no UI types, so the arithmetic is tested without GPUI.

use std::hash::{Hash, Hasher};

use flowie_core::BlockKind;
pub use scrollmap::{wrap_lines, Fenwick, HeightMap, ScrollTarget};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RowKey {
    content: u64,
    image_box: Option<(u32, u32)>,
    kind: BlockKind,
    pub depth: u16,
    column: u32,
    extra: u64,
}

/// Hashes row content eight bytes at a time: a row key is built for every row while a large
/// page's heights are refined, and SipHash over whole paragraphs dominated that. A collision
/// only reuses another row's height estimate until the row is drawn and measured.
#[derive(Default)]
struct ContentHasher(u64);

impl ContentHasher {
    #[inline]
    fn add(&mut self, word: u64) {
        self.0 = (self.0.rotate_left(5) ^ word).wrapping_mul(0x51_7c_c1_b7_27_22_0a_95);
    }
}

impl Hasher for ContentHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        let (words, rest) = bytes.as_chunks::<8>();
        for word in words {
            self.add(u64::from_le_bytes(*word));
        }
        let mut tail = [0u8; 8];
        tail[..rest.len()].copy_from_slice(rest);
        self.add(u64::from_le_bytes(tail) ^ ((rest.len() as u64) << 59));
    }

    fn write_u8(&mut self, n: u8) {
        self.add(u64::from(n));
    }

    fn write_usize(&mut self, n: usize) {
        self.add(n as u64);
    }
}

impl RowKey {
    pub fn new(text: &str, note: &str, image: &str, image_box: Option<(f32, f32)>, kind: BlockKind, depth: u16, column: f32) -> Self {
        let mut h = ContentHasher::default();
        text.hash(&mut h);
        note.hash(&mut h);
        image.hash(&mut h);
        Self {
            content: h.finish(),
            image_box: image_box.map(|(w, h)| (w.to_bits(), h.to_bits())),
            kind,
            depth,
            column: column.to_bits(),
            extra: 0,
        }
    }

    pub fn with_extra(mut self, extra: u64) -> Self {
        self.extra = extra;
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn row_key_invalidates_on_same_length_text_newline_note_and_image_changes() {
        let base = RowKey::new("iiii", "aaaa", "", None, BlockKind::Bullet, 0, 600.);
        assert_eq!(base, RowKey::new("iiii", "aaaa", "", None, BlockKind::Bullet, 0, 600.));
        assert_ne!(base, RowKey::new("mmmm", "aaaa", "", None, BlockKind::Bullet, 0, 600.));
        let one_line = RowKey::new("ab cd", "", "", None, BlockKind::Bullet, 0, 600.);
        assert_ne!(one_line, RowKey::new("ab\ncd", "", "", None, BlockKind::Bullet, 0, 600.));
        assert_ne!(base, RowKey::new("iiii", "a\nbb", "", None, BlockKind::Bullet, 0, 600.));
        let with_img = RowKey::new("iiii", "aaaa", "img1", Some((560., 216.)), BlockKind::Image, 0, 600.);
        let loaded_img = RowKey::new("iiii", "aaaa", "img1", Some((200., 100.)), BlockKind::Image, 0, 600.);
        let swapped_img = RowKey::new("iiii", "aaaa", "img2", Some((200., 100.)), BlockKind::Image, 0, 600.);
        assert_ne!(with_img, loaded_img);
        assert_ne!(loaded_img, swapped_img);
        assert_ne!(base, RowKey::new("iiii", "aaaa", "", None, BlockKind::Code, 0, 600.));
        assert_ne!(base, RowKey::new("iiii", "aaaa", "", None, BlockKind::Bullet, 1, 600.));
        assert_ne!(base, RowKey::new("iiii", "aaaa", "", None, BlockKind::Bullet, 0, 640.));
        assert_ne!(base, base.with_extra(42));
    }
}
