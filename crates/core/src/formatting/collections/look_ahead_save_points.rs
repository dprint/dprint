use crate::formatting::Arena;
use crate::formatting::SavePoint;

/// What a condition looked ahead at before it was resolved.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub enum LookAheadKey {
  Condition(u32),
  LineNumber(u32),
  ColumnNumber(u32),
  IsStartOfLine(u32),
  IndentLevel(u32),
  LineStartColumnNumber(u32),
  LineStartIndentLevel(u32),
}

/// The save points to go back to once something a condition looked ahead at is resolved.
///
/// This is an immutable list allocated in the arena, so a save point can keep
/// the current list by copying a pointer. There are usually only a few entries.
#[derive(Default, Clone, Copy)]
pub struct LookAheadSavePoints<'a>(Option<&'a LookAheadSavePointsNode<'a>>);

pub struct LookAheadSavePointsNode<'a> {
  key: LookAheadKey,
  save_point: &'a SavePoint<'a>,
  next: Option<&'a LookAheadSavePointsNode<'a>>,
  /// A bit for each key in this node and the ones after it, so most lookups of a key
  /// that isn't in the list don't need to go through it.
  key_bits: u64,
}

impl<'a> LookAheadSavePoints<'a> {
  pub fn is_empty(&self) -> bool {
    self.0.is_none()
  }

  pub fn contains(&self, key: LookAheadKey) -> bool {
    self.0.is_some_and(|node| node.key_bits & key.bit() != 0) && self.iter().any(|node| node.key == key)
  }

  /// Adds the save point for a key that isn't in the list.
  pub fn insert(&mut self, key: LookAheadKey, save_point: &'a SavePoint<'a>, arena: &'a Arena) {
    debug_assert!(!self.contains(key));
    let key_bits = key.bit() | self.0.map(|node| node.key_bits).unwrap_or(0);
    self.0 = Some(arena.alloc_look_ahead_save_points_node(LookAheadSavePointsNode {
      key,
      save_point,
      next: self.0,
      key_bits,
    }));
  }

  /// Removes the key, returning its save point.
  pub fn remove(&mut self, key: LookAheadKey, arena: &'a Arena) -> Option<&'a SavePoint<'a>> {
    let node = self.0?;
    if node.key_bits & key.bit() == 0 {
      return None;
    }
    let (list, save_point) = without_key(node, key, arena)?;
    self.0 = list;
    return Some(save_point);

    /// Gets the list without the key, copying the nodes before it.
    fn without_key<'a>(
      node: &'a LookAheadSavePointsNode<'a>,
      key: LookAheadKey,
      arena: &'a Arena,
    ) -> Option<(Option<&'a LookAheadSavePointsNode<'a>>, &'a SavePoint<'a>)> {
      if node.key == key {
        return Some((node.next, node.save_point));
      }
      let (next, save_point) = without_key(node.next?, key, arena)?;
      let node = arena.alloc_look_ahead_save_points_node(LookAheadSavePointsNode {
        key: node.key,
        save_point: node.save_point,
        next,
        key_bits: node.key.bit() | next.map(|next| next.key_bits).unwrap_or(0),
      });
      Some((Some(node), save_point))
    }
  }

  #[cfg(debug_assertions)]
  pub fn save_points(&self) -> impl Iterator<Item = &'a SavePoint<'a>> {
    self.iter().map(|node| node.save_point)
  }

  fn iter(&self) -> impl Iterator<Item = &'a LookAheadSavePointsNode<'a>> {
    std::iter::successors(self.0, |node| node.next)
  }
}

impl LookAheadKey {
  /// Gets the key's bit in a node's `key_bits`.
  fn bit(self) -> u64 {
    let (kind, id) = match self {
      LookAheadKey::Condition(id) => (0, id),
      LookAheadKey::LineNumber(id) => (1, id),
      LookAheadKey::ColumnNumber(id) => (2, id),
      LookAheadKey::IsStartOfLine(id) => (3, id),
      LookAheadKey::IndentLevel(id) => (4, id),
      LookAheadKey::LineStartColumnNumber(id) => (5, id),
      LookAheadKey::LineStartIndentLevel(id) => (6, id),
    };
    1 << (id.wrapping_mul(7).wrapping_add(kind) % 64)
  }
}

#[cfg(test)]
mod test {
  use super::*;
  use crate::formatting::collections::NodeStack;
  use crate::formatting::writer::Writer;
  use crate::formatting::writer::WriterOptions;

  #[test]
  fn finds_and_removes_keys_with_the_same_bit() {
    let arena = Arena::new();
    let writer = Writer::new(
      &arena,
      WriterOptions {
        indent_width: 2,
        use_tabs: false,
        new_line_text: "\n",
        output_capacity: 0,
        #[cfg(feature = "tracing")]
        enable_tracing: false,
      },
    );
    let save_point = |depth: u16| {
      arena.alloc_save_point(SavePoint {
        #[cfg(debug_assertions)]
        name: "test",
        new_line_group_depth: depth,
        force_no_newlines_depth: 0,
        writer_state: writer.state(),
        possible_new_line_save_point: None,
        node: None,
        look_ahead_save_points: Default::default(),
        next_node_stack: NodeStack::default(),
      })
    };
    // these two keys have the same bit
    let (a, b) = (LookAheadKey::Condition(0), LookAheadKey::LineNumber(9));
    assert_eq!(a.bit(), b.bit());
    let c = LookAheadKey::ColumnNumber(1);
    let mut list = LookAheadSavePoints::default();
    list.insert(a, save_point(1), &arena);
    list.insert(c, save_point(2), &arena);
    assert!(list.contains(a));
    assert!(!list.contains(b));
    assert!(list.remove(b, &arena).is_none());
    list.insert(b, save_point(3), &arena);

    // removing the oldest key copies the newer nodes, which must keep the other keys' bits
    assert_eq!(list.remove(a, &arena).unwrap().new_line_group_depth, 1);
    assert!(!list.contains(a));
    assert!(list.contains(b));
    assert!(list.contains(c));
    assert_eq!(list.remove(c, &arena).unwrap().new_line_group_depth, 2);
    assert_eq!(list.remove(b, &arena).unwrap().new_line_group_depth, 3);
    assert!(list.remove(b, &arena).is_none());
    assert!(list.0.is_none());
  }
}
