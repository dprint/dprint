#[derive(Clone)]
pub struct GraphNode<'a, T> {
  pub item: T,
  pub previous: Option<&'a GraphNode<'a, T>>,
  #[cfg(feature = "tracing")]
  pub graph_node_id: u32,
}

impl<'a, T> GraphNode<'a, T> {
  pub fn new(item: T, previous: Option<&'a GraphNode<'a, T>>) -> GraphNode<'a, T> {
    GraphNode {
      item,
      previous,
      #[cfg(feature = "tracing")]
      graph_node_id: super::super::thread_state::next_graph_node_id(),
    }
  }
}

impl<'a, T: Copy> GraphNode<'a, T> {
  /// Copies the items into a slice in the bump allocator, ordered from first to last.
  ///
  /// The length must equal the number of nodes in the list.
  pub fn to_slice_in(&'a self, len: usize, bump: &'a bumpalo::Bump) -> &'a [T] {
    let items = bump.alloc_slice_fill_copy(len, self.item);
    let mut curr = Some(self);
    // nodes are linked from last to first, so fill the slice from the end
    for slot in items.iter_mut().rev() {
      let node = curr.expect("the length should equal the number of nodes");
      *slot = node.item;
      curr = node.previous;
    }
    debug_assert!(curr.is_none());
    items
  }
}
