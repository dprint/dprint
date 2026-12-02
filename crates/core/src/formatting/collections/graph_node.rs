#[derive(Clone)]
pub struct GraphNode<'a, T> {
  pub item: T,
  pub previous: Option<&'a GraphNode<'a, T>>,
  pub graph_node_id: u32,
}

impl<'a, T> GraphNode<'a, T> {
  pub fn new(item: T, previous: Option<&'a GraphNode<'a, T>>) -> GraphNode<'a, T> {
    GraphNode {
      item,
      previous,
      graph_node_id: super::super::thread_state::next_graph_node_id(),
    }
  }
}
