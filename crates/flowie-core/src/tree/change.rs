//! Journaled changes, one field at a time.
//!
//! An edit is recorded as patches: a record created, a record removed, or one field set from
//! one value to another. Undo applies a field patch only while the field still holds the value
//! the patch set, so undoing never overwrites what something else changed since (another
//! device, through sync), and it leaves the other fields of the node alone. The same patches
//! tell what changed for saving and for refreshing the view.

use super::{BlockKind, Node, NodeId};
use crate::hlc::Reg;

/// The fields a patch can set. Position is one field (parent and rank together), so a move
/// is undone whole or not at all. Stars aren't here: they are not part of undo.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Field {
    Position,
    Text,
    Note,
    Completed,
    Collapsed,
    Kind,
    Mirror,
    Image,
    Deleted,
    Modified,
}

impl Field {
    /// The synced register this field is part of (none for collapsed state and edit time).
    pub fn reg(self) -> Option<Reg> {
        match self {
            Field::Position => Some(Reg::Position),
            Field::Text => Some(Reg::Text),
            Field::Note => Some(Reg::Note),
            Field::Completed => Some(Reg::Completed),
            Field::Kind => Some(Reg::Kind),
            Field::Mirror => Some(Reg::Mirror),
            Field::Image => Some(Reg::Image),
            Field::Deleted => Some(Reg::Deleted),
            Field::Collapsed | Field::Modified => None,
        }
    }

    /// Whether `before` and `after` hold the same value in this field: what comparing their
    /// [`Value::of`]s says, without copying the text.
    pub fn same(self, before: &Node, after: &Node) -> bool {
        match self {
            Field::Position => before.parent == after.parent && before.rank == after.rank,
            Field::Text => before.text == after.text,
            Field::Note => before.note == after.note,
            Field::Completed => before.completed == after.completed,
            Field::Collapsed => before.collapsed == after.collapsed,
            Field::Kind => before.kind == after.kind,
            Field::Mirror => before.mirror == after.mirror,
            Field::Image => before.image == after.image,
            Field::Deleted => before.deleted_at == after.deleted_at,
            Field::Modified => before.modified == after.modified,
        }
    }

    pub const ALL: [Field; 10] = [
        Field::Position,
        Field::Text,
        Field::Note,
        Field::Completed,
        Field::Collapsed,
        Field::Kind,
        Field::Mirror,
        Field::Image,
        Field::Deleted,
        Field::Modified,
    ];
}

/// A field's value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value {
    Position { parent: NodeId, rank: String },
    Text(String),
    Note(String),
    Completed(bool),
    Collapsed(bool),
    Kind(BlockKind),
    Mirror(NodeId),
    Image(String),
    Deleted(Option<i64>),
    Modified(i64),
}

impl Value {
    /// `node`'s value for `field`.
    pub fn of(node: &Node, field: Field) -> Value {
        match field {
            Field::Position => Value::Position { parent: node.parent, rank: node.rank.clone() },
            Field::Text => Value::Text(node.text.clone()),
            Field::Note => Value::Note(node.note.clone()),
            Field::Completed => Value::Completed(node.completed),
            Field::Collapsed => Value::Collapsed(node.collapsed),
            Field::Kind => Value::Kind(node.kind),
            Field::Mirror => Value::Mirror(node.mirror),
            Field::Image => Value::Image(node.image.clone()),
            Field::Deleted => Value::Deleted(node.deleted_at),
            Field::Modified => Value::Modified(node.modified),
        }
    }

    pub fn field(&self) -> Field {
        match self {
            Value::Position { .. } => Field::Position,
            Value::Text(_) => Field::Text,
            Value::Note(_) => Field::Note,
            Value::Completed(_) => Field::Completed,
            Value::Collapsed(_) => Field::Collapsed,
            Value::Kind(_) => Field::Kind,
            Value::Mirror(_) => Field::Mirror,
            Value::Image(_) => Field::Image,
            Value::Deleted(_) => Field::Deleted,
            Value::Modified(_) => Field::Modified,
        }
    }

    /// Write this value into `node`.
    pub fn apply(&self, node: &mut Node) {
        match self.clone() {
            Value::Position { parent, rank } => {
                node.parent = parent;
                node.rank = rank;
            }
            Value::Text(v) => node.text = v,
            Value::Note(v) => node.note = v,
            Value::Completed(v) => node.completed = v,
            Value::Collapsed(v) => node.collapsed = v,
            Value::Kind(v) => node.kind = v,
            Value::Mirror(v) => node.mirror = v,
            Value::Image(v) => node.image = v,
            Value::Deleted(v) => node.deleted_at = v,
            Value::Modified(v) => node.modified = v,
        }
    }

    /// The parent, for a position.
    pub fn parent(&self) -> Option<NodeId> {
        match self {
            Value::Position { parent, .. } => Some(*parent),
            _ => None,
        }
    }
}

/// The synced registers that differ between two states of a record (its star included,
/// which undo leaves out).
pub fn changed_regs(before: &Node, after: &Node) -> Vec<Reg> {
    let mut regs: Vec<Reg> = Field::ALL.into_iter().filter(|f| !f.same(before, after)).filter_map(Field::reg).collect();
    if before.star != after.star {
        regs.push(Reg::Star);
    }
    regs
}

/// One field going from `before` to `after` (always the same field).
#[derive(Debug, Clone, PartialEq)]
pub struct Patch {
    pub before: Value,
    pub after: Value,
}

/// What happened to a record. Undo steps keep these, so they stay small: a creation
/// keeps no copy of the record (undoing it takes the record as it is then, which is what
/// redo brings back), and the larger cases are boxed.
#[derive(Debug, Clone, PartialEq)]
pub enum Edit {
    /// The record was created under `parent`.
    Create { parent: NodeId },
    /// The record was removed for good, as it was then.
    Remove(Box<Node>),
    /// Collapsed flag changed in place without allocating a `Patch`.
    Fold { before: bool, after: bool },
    /// One field changed.
    Set(Box<Patch>),
}

impl Edit {
    pub fn set(before: Value, after: Value) -> Edit {
        match (&before, &after) {
            (Value::Collapsed(b), Value::Collapsed(a)) => Edit::Fold { before: *b, after: *a },
            _ => Edit::Set(Box::new(Patch { before, after })),
        }
    }
}

/// One journaled change to one record.
#[derive(Debug, Clone, PartialEq)]
pub struct Change {
    pub id: NodeId,
    pub edit: Edit,
}

impl Change {
    /// The patches that turn `before` into `after` (the same record), one per changed field.
    pub fn diff(before: &Node, after: &Node) -> Vec<Change> {
        Field::ALL
            .into_iter()
            .filter(|field| !field.same(before, after))
            .map(|field| Change { id: after.id, edit: Edit::set(Value::of(before, field), Value::of(after, field)) })
            .collect()
    }

    /// The field this sets, if it sets one.
    pub fn field(&self) -> Option<Field> {
        match &self.edit {
            Edit::Fold { .. } => Some(Field::Collapsed),
            Edit::Set(patch) => Some(patch.after.field()),
            _ => None,
        }
    }

    /// Parents this change puts the record under or takes it from.
    pub fn parents(&self) -> Vec<NodeId> {
        match &self.edit {
            Edit::Create { parent } => vec![*parent],
            Edit::Remove(n) => vec![n.parent],
            Edit::Fold { .. } => Vec::new(),
            Edit::Set(patch) => [patch.before.parent(), patch.after.parent()].into_iter().flatten().collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ROOT;

    #[test]
    fn same_agrees_with_comparing_values_for_every_field() {
        let base = Node::new(NodeId::random(), ROOT, crate::rank::between(None, None));
        let changes: [fn(&mut Node); 10] = [
            |n| n.rank = "zz".into(),
            |n| n.text = "text".into(),
            |n| n.note = "note".into(),
            |n| n.completed = true,
            |n| n.collapsed = true,
            |n| n.kind = BlockKind::H1,
            |n| n.mirror = NodeId::random(),
            |n| n.image = "a.png".into(),
            |n| n.deleted_at = Some(1),
            |n| n.modified = 42,
        ];
        for change in changes {
            let mut after = base.clone();
            change(&mut after);
            for field in Field::ALL {
                assert_eq!(field.same(&base, &after), Value::of(&base, field) == Value::of(&after, field), "{field:?}");
            }
            assert_eq!(Change::diff(&base, &after).len(), 1);
        }
        assert!(Change::diff(&base, &base).is_empty() && changed_regs(&base, &base).is_empty());
    }
}
