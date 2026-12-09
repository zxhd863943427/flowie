//! The numbers numbered-list bullets show: one more than the run of numbered siblings right
//! before them (completed ones left out while they are hidden).

use flowie_core::{BlockKind, NodeId, NodeIdMap, Tree};

/// Numbers bullets, remembering what it counted for one revision of one outline, so a page
/// of rows counts each run of numbered siblings once rather than once for every row in it.
#[derive(Debug, Default)]
pub struct Numbering {
    key: Option<(u64, u64, bool)>,
    known: NodeIdMap<u32>,
}

impl Numbering {
    /// The number `id` shows if it is a numbered bullet.
    pub fn number(&mut self, tree: &Tree, id: NodeId, hide_completed: bool) -> u32 {
        let key = (tree.instance_id(), tree.revision(), hide_completed);
        if self.key != Some(key) {
            self.key = Some(key);
            self.known.clear();
        }
        let real = tree.resolve(id);
        if let Some(&n) = self.known.get(&real) {
            return n;
        }
        let sibs = tree.children(tree.parent(real));
        let ix = tree.index_in_parent(real);
        let mut n = 1u32;
        for &prev in sibs[..ix.min(sibs.len())].iter().rev() {
            if hide_completed && tree.content(prev).completed {
                continue;
            }
            if tree.kind(prev) != BlockKind::Numbered {
                break;
            }
            if let Some(&before) = self.known.get(&prev) {
                n += before;
                break;
            }
            n += 1;
        }
        self.known.insert(real, n);
        n
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flowie_core::ROOT;

    fn count(tree: &Tree, id: NodeId, hide_completed: bool) -> u32 {
        let real = tree.resolve(id);
        let sibs = tree.children(tree.parent(real));
        let ix = sibs.iter().position(|&x| x == real).unwrap();
        1 + sibs[..ix]
            .iter()
            .rev()
            .filter(|&&p| !(hide_completed && tree.content(p).completed))
            .take_while(|&&p| tree.kind(p) == BlockKind::Numbered)
            .count() as u32
    }

    #[test]
    fn numbers_match_counting_back_through_edits_and_hidden_rows() {
        let mut t = Tree::new();
        let mut ids = Vec::new();
        for i in 0..60 {
            let id = t.create_at(ROOT, i, &format!("item {i}"));
            if i % 17 != 5 {
                t.set_kind(id, BlockKind::Numbered);
            }
            if i % 7 == 3 {
                t.set_completed(id, true);
            }
            ids.push(id);
        }
        let mirror = t.create_mirror(ids[10], ROOT, 60).unwrap();
        t.set_kind(ids[59], BlockKind::Numbered);
        let mut numbering = Numbering::default();
        let check = |t: &Tree, numbering: &mut Numbering| {
            for hide in [false, true] {
                // Top-down, as a page draws them, then bottom-up with nothing remembered.
                for &id in t.children(ROOT).iter().chain(t.children(ROOT).iter().rev()) {
                    assert_eq!(numbering.number(t, id, hide), count(t, id, hide), "{id} hide={hide}");
                }
            }
        };
        check(&t, &mut numbering);
        t.set_kind(ids[30], BlockKind::Bullet);
        check(&t, &mut numbering);
        t.move_to(ids[2], ROOT, 40);
        check(&t, &mut numbering);
        assert_eq!(numbering.number(&t, mirror, false), count(&t, mirror, false));
    }
}
