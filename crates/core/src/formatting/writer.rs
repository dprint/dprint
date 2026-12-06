use super::Arena;
use super::StringContainer;
use super::WriteItem;
#[cfg(feature = "tracing")]
use super::collections::GraphNode;
use super::print_items::WriterInfo;

#[derive(Clone)]
pub struct WriterState<'a> {
  current_line_column: u32,
  current_line_number: u32,
  last_line_indent_level: u8,
  indent_level: u8,
  /// The indents past the maximum indent level, which don't add more indentation.
  ///
  /// A `u16` so it fits in the padding beside the `u8` fields. This state is copied
  /// whenever the printer saves where it is, and a `u32` made formatting about 3%
  /// slower by growing it.
  overflowed_indent_count: u16,
  /// The columns of spaces after the indentation that the line started with.
  last_line_align_columns: u32,
  /// The columns of spaces written after the indentation.
  align_columns: u32,
  /// The alignments to restore when the sections that align finish.
  previous_aligns: Option<&'a PreviousAlign<'a>>,
  expect_newline_next: bool,
  indent_queue_count: u8,
  /// Whether there's a space from `space_if_not_trailing` that isn't in the output yet.
  ///
  /// It's added to the output once something else is written on the line and dropped when
  /// a new line is written, so the output is only ever appended to, or truncated when going
  /// back to a state.
  pending_space: bool,
  ignore_indent_count: u8,
  /// The indentation to restore when the sections that reset the indentation finish.
  previous_reset_indents: Option<&'a PreviousResetIndent<'a>>,
  /// The length of the output when the state was taken. Going back to the state
  /// truncates the output to this length.
  output_len: usize,
  /// The hash of the output when the state was taken, for checking that the output
  /// before it didn't change when going back to the state.
  #[cfg(debug_assertions)]
  output_hash: u64,
  #[cfg(feature = "tracing")]
  items: Option<&'a GraphNode<'a, WriteItem<'a>>>,
  /// Whether the sections that are conditionally indented were indented.
  conditional_indents: ConditionalIndents<'a>,
}

// these are linked lists so that cloning the writer state for a save point is cheap

/// The alignment from before a section that aligns.
struct PreviousAlign<'a> {
  align_columns: u32,
  previous: Option<&'a PreviousAlign<'a>>,
}

/// The indentation from before a section that resets the indentation.
struct PreviousResetIndent<'a> {
  indent_level: u8,
  overflowed_indent_count: u16,
  indent_queue_count: u8,
  align_columns: u32,
  previous_aligns: Option<&'a PreviousAlign<'a>>,
  previous: Option<&'a PreviousResetIndent<'a>>,
}

/// A stack of whether each section that's conditionally indented was indented, kept
/// in bits that are moved into the arena when there are more than 64.
#[derive(Clone, Copy, Default)]
struct ConditionalIndents<'a> {
  bits: u64,
  len: u8,
  spilled: Option<&'a SpilledConditionalIndents<'a>>,
}

/// The bits of the conditional indents from before the latest 64.
struct SpilledConditionalIndents<'a> {
  bits: u64,
  previous: Option<&'a SpilledConditionalIndents<'a>>,
}

impl WriterState<'_> {
  #[inline]
  pub fn output_len(&self) -> usize {
    self.output_len
  }

  pub fn writer_info(&self, indent_width: u8) -> WriterInfo {
    WriterInfo {
      line_number: self.current_line_number,
      column_number: self.column_number(indent_width),
      indent_level: self.indent_level,
      line_start_indent_level: self.last_line_indent_level,
      line_start_align_columns: self.last_line_align_columns,
      indent_width,
      expect_newline_next: self.expect_newline_next,
    }
  }

  #[inline]
  pub fn column_number(&self, indent_width: u8) -> u32 {
    if self.current_line_column == 0 {
      (indent_width as u32) * (self.indent_level as u32) + self.align_columns
    } else {
      self.current_line_column
    }
  }

  /// Gets the indent level after adding to it, which stops increasing at the maximum
  /// so that very deeply nested code doesn't overflow it.
  fn add_indent_levels(&mut self, count: u32) -> u8 {
    let total = self.indent_level as u32 + count;
    let new_level = total.min(u8::MAX as u32);
    // nothing is nested over 65,000 levels deep before the stack overflows
    self.overflowed_indent_count = self.overflowed_indent_count.saturating_add((total - new_level) as u16);
    new_level as u8
  }
}

/// Where the writer was on the line at the end of a print, which another print continues from
/// when text is printed in parts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PrintPosition {
  /// The line number counted from the start of the first part.
  pub line_number: u32,
  /// The column on the line, which is zero when nothing was written on it yet.
  pub line_column: u32,
  pub line_start_indent_level: u8,
  pub line_start_align_columns: u32,
  pub expect_new_line: bool,
  pub pending_space: bool,
}

impl PrintPosition {
  /// The start of the first line at the indentation level.
  pub fn line_start(indent_level: u8) -> Self {
    Self {
      line_start_indent_level: indent_level,
      ..Default::default()
    }
  }
}

pub struct WriterOptions {
  pub indent_width: u8,
  pub use_tabs: bool,
  pub new_line_text: &'static str,
  pub output_capacity: usize,
  #[cfg(feature = "tracing")]
  pub enable_tracing: bool,
}

pub struct Writer<'a> {
  arena: &'a Arena,
  state: WriterState<'a>,
  /// The text written so far, which is truncated when going back to an earlier state.
  output: String,
  indent_width: u8,
  use_tabs: bool,
  new_line_text: &'static str,
  #[cfg(debug_assertions)]
  output_hashes: OutputHashes,
  #[cfg(feature = "tracing")]
  nodes: Option<Vec<&'a GraphNode<'a, WriteItem<'a>>>>,
}

impl<'a> Writer<'a> {
  pub fn new(arena: &'a Arena, options: WriterOptions) -> Writer<'a> {
    Writer {
      arena,
      output: String::with_capacity(options.output_capacity),
      indent_width: options.indent_width,
      use_tabs: options.use_tabs,
      new_line_text: options.new_line_text,
      #[cfg(debug_assertions)]
      output_hashes: OutputHashes::new(),
      state: WriterState {
        current_line_column: 0,
        current_line_number: 0,
        last_line_indent_level: 0,
        indent_level: 0,
        overflowed_indent_count: 0,
        last_line_align_columns: 0,
        align_columns: 0,
        previous_aligns: None,
        expect_newline_next: false,
        indent_queue_count: 0,
        pending_space: false,
        ignore_indent_count: 0,
        previous_reset_indents: None,
        output_len: 0,
        #[cfg(debug_assertions)]
        output_hash: 0,
        #[cfg(feature = "tracing")]
        items: None,
        conditional_indents: ConditionalIndents::default(),
      },
      #[cfg(feature = "tracing")]
      nodes: if options.enable_tracing { Some(Vec::new()) } else { None },
    }
  }

  pub fn writer_info(&self) -> WriterInfo {
    self.state.writer_info(self.indent_width)
  }

  /// Continues writing after the output at the position, indented at the indentation level.
  pub fn continue_from(&mut self, output: String, indent_level: u8, position: &PrintPosition) {
    debug_assert!(self.output.is_empty());
    self.output = output;
    // the printer can't go back to before the output, so it isn't hashed
    #[cfg(debug_assertions)]
    {
      self.output_hashes = OutputHashes::starting_at(self.output.len());
    }
    self.state.indent_level = indent_level;
    self.state.current_line_number = position.line_number;
    self.state.current_line_column = position.line_column;
    self.state.last_line_indent_level = position.line_start_indent_level;
    self.state.last_line_align_columns = position.line_start_align_columns;
    self.state.expect_newline_next = position.expect_new_line;
    self.state.pending_space = position.pending_space;
  }

  /// Gets where the writer is on the line, for continuing from it in another print.
  pub fn position(&self) -> PrintPosition {
    PrintPosition {
      line_number: self.state.current_line_number,
      line_column: self.state.current_line_column,
      line_start_indent_level: self.state.last_line_indent_level,
      line_start_align_columns: self.state.last_line_align_columns,
      expect_new_line: self.state.expect_newline_next,
      pending_space: self.state.pending_space,
    }
  }

  /// Writes text that was printed at the start of a line at the current indentation, which
  /// ended at the position.
  pub fn write_printed(&mut self, text: &str, end: &PrintPosition) {
    debug_assert!(self.state.current_line_column == 0 && !self.state.pending_space);
    self.output.push_str(text);
    #[cfg(debug_assertions)]
    self.output_hashes.push(text.as_bytes());
    let start_line_number = self.state.current_line_number;
    self.state.current_line_number = start_line_number + end.line_number;
    self.state.current_line_column = end.line_column;
    self.state.last_line_indent_level = end.line_start_indent_level;
    self.state.last_line_align_columns = end.line_start_align_columns;
    self.state.expect_newline_next = end.expect_new_line;
    self.state.pending_space = end.pending_space;
  }

  /// Whether the writer is at the start of a line with nothing written on it, at the indentation
  /// level and without anything that changes how the line is indented.
  pub fn is_line_start_at_indent(&self, indent_level: u8) -> bool {
    let state = &self.state;
    state.current_line_column == 0
      && !state.pending_space
      && !state.expect_newline_next
      && state.indent_level == indent_level
      && state.indent_queue_count == 0
      && state.align_columns == 0
      && state.ignore_indent_count == 0
  }

  /// Takes the text that was written so far, which leaves a pending space out.
  pub fn take_output(&mut self) -> String {
    std::mem::take(&mut self.output)
  }

  pub fn state(&self) -> WriterState<'a> {
    let mut state = self.state.clone();
    state.output_len = self.output.len();
    #[cfg(debug_assertions)]
    {
      state.output_hash = self.output_hashes.current_hash();
    }
    state
  }

  /// Goes back to a state taken earlier, removing the text written after it.
  ///
  /// The text before the state must not have changed since the state was taken,
  /// which is checked in debug builds.
  pub fn set_state(&mut self, state: WriterState<'a>) {
    #[cfg(debug_assertions)]
    self.output_hashes.truncate(state.output_len, state.output_hash);
    self.output.truncate(state.output_len);
    self.state = state;
  }

  pub fn start_indent(&mut self) {
    let new_level = self.state.add_indent_levels(1);
    self.set_indent_level(new_level);
  }

  pub fn finish_indent(&mut self) {
    if self.state.indent_queue_count > 0 {
      self.state.indent_queue_count -= 1;
    } else if self.state.overflowed_indent_count > 0 {
      self.state.overflowed_indent_count -= 1;
    } else {
      if self.state.indent_level == 0 {
        panic!("For some reason finish_indent was called without a corresponding start_indent.");
      }

      self.set_indent_level(self.state.indent_level - 1);
    }
  }

  fn set_indent_level(&mut self, new_level: u8) {
    self.state.indent_level = new_level;

    // If it's on the first column, update the indent level
    // that the line started on.
    if self.state.current_line_column == 0 {
      self.state.last_line_indent_level = new_level;
    }
  }

  /// Starts a section that's indented when `is_indented` is true.
  pub fn start_conditional_indent(&mut self, is_indented: bool) {
    let indents = &mut self.state.conditional_indents;
    if indents.len == 64 {
      indents.spilled = Some(self.arena.bump().alloc(SpilledConditionalIndents {
        bits: indents.bits,
        previous: indents.spilled,
      }));
      indents.bits = 0;
      indents.len = 0;
    }
    indents.bits |= (is_indented as u64) << indents.len;
    indents.len += 1;

    if is_indented {
      self.start_indent();
    }
  }

  /// Finishes the most recent section that's conditionally indented.
  pub fn finish_conditional_indent(&mut self) {
    let indents = &mut self.state.conditional_indents;
    if indents.len == 0 {
      let Some(spilled) = indents.spilled else {
        panic!("For some reason finish_conditional_indent was called without a corresponding start_conditional_indent.");
      };
      indents.bits = spilled.bits;
      indents.len = 64;
      indents.spilled = spilled.previous;
    }
    indents.len -= 1;
    let bit = 1u64 << indents.len;
    let is_indented = indents.bits & bit != 0;
    indents.bits &= !bit;

    if is_indented {
      self.finish_indent();
    }
  }

  pub fn start_ignoring_indent(&mut self) {
    self.state.ignore_indent_count += 1;
  }

  pub fn finish_ignoring_indent(&mut self) {
    self.state.ignore_indent_count -= 1;
  }

  pub fn start_resetting_indent(&mut self) {
    let previous_reset_indent = self.arena.bump().alloc(PreviousResetIndent {
      indent_level: self.state.indent_level,
      overflowed_indent_count: self.state.overflowed_indent_count,
      indent_queue_count: self.state.indent_queue_count,
      align_columns: self.state.align_columns,
      previous_aligns: self.state.previous_aligns,
      previous: self.state.previous_reset_indents,
    });
    self.state.previous_reset_indents = Some(previous_reset_indent);
    // the queued indents are for the indentation outside, so they're applied after the section
    self.state.indent_queue_count = 0;
    self.state.previous_aligns = None;
    self.state.overflowed_indent_count = 0;
    self.set_indent_level(0);
    self.set_align_columns(0);
  }

  pub fn finish_resetting_indent(&mut self) {
    let Some(previous_reset_indent) = self.state.previous_reset_indents else {
      panic!("For some reason finish_resetting_indent was called without a corresponding start_resetting_indent.");
    };
    if self.state.indent_level != 0 || self.state.overflowed_indent_count != 0 || self.state.indent_queue_count != 0 || self.state.previous_aligns.is_some() {
      panic!("For some reason finish_resetting_indent was called without finishing the indents or aligns started after start_resetting_indent.");
    }
    self.state.previous_reset_indents = previous_reset_indent.previous;
    self.state.indent_queue_count = previous_reset_indent.indent_queue_count;
    self.state.overflowed_indent_count = previous_reset_indent.overflowed_indent_count;
    self.state.previous_aligns = previous_reset_indent.previous_aligns;
    self.set_indent_level(previous_reset_indent.indent_level);
    self.set_align_columns(previous_reset_indent.align_columns);
  }

  pub fn start_align(&mut self, columns: u8) {
    let previous_align = self.arena.bump().alloc(PreviousAlign {
      align_columns: self.state.align_columns,
      previous: self.state.previous_aligns,
    });
    self.state.previous_aligns = Some(previous_align);
    self.set_align_columns(self.state.align_columns + columns as u32);
  }

  pub fn finish_align(&mut self) {
    let Some(previous_align) = self.state.previous_aligns else {
      panic!("For some reason finish_align was called without a corresponding start_align.");
    };
    self.state.previous_aligns = previous_align.previous;
    self.set_align_columns(previous_align.align_columns);
  }

  fn set_align_columns(&mut self, columns: u32) {
    self.state.align_columns = columns;

    // if it's on the first column, update the alignment
    // that the line started with
    if self.state.current_line_column == 0 {
      self.state.last_line_align_columns = columns;
    }
  }

  pub fn mark_expect_new_line(&mut self) {
    self.state.expect_newline_next = true;
  }

  pub fn space_if_not_trailing(&mut self) {
    if !self.state.expect_newline_next {
      self.handle_first_column();
      self.state.current_line_column += 1;
      // the space is written once something else is written after it on the line
      self.state.pending_space = true;
      self.apply_indent_queue();
    }
  }

  pub fn queue_indent(&mut self) {
    self.state.indent_queue_count += 1;
  }

  #[cfg(debug_assertions)]
  #[inline]
  pub fn indentation_level(&self) -> u8 {
    self.state.indent_level
  }

  #[inline]
  pub fn indent_width(&self) -> u8 {
    self.indent_width
  }

  #[cfg(debug_assertions)]
  pub fn ignore_indent_count(&self) -> u8 {
    self.state.ignore_indent_count
  }

  #[cfg(debug_assertions)]
  pub fn is_resetting_indent(&self) -> bool {
    self.state.previous_reset_indents.is_some()
  }

  #[cfg(debug_assertions)]
  pub fn is_aligning(&self) -> bool {
    self.state.previous_aligns.is_some()
  }

  #[cfg(debug_assertions)]
  pub fn is_conditionally_indenting(&self) -> bool {
    self.state.conditional_indents.len > 0 || self.state.conditional_indents.spilled.is_some()
  }

  #[inline]
  pub fn is_start_of_line_indented(&self) -> bool {
    self.state.last_line_indent_level > self.state.indent_level
  }

  #[inline]
  pub fn column_number(&self) -> u32 {
    self.state.column_number(self.indent_width)
  }

  #[inline]
  pub fn output_len(&self) -> usize {
    self.output.len()
  }

  #[inline]
  pub fn expects_new_line(&self) -> bool {
    self.state.expect_newline_next
  }

  #[inline]
  pub fn indent_queue_count(&self) -> u8 {
    self.state.indent_queue_count
  }

  #[inline]
  pub fn line_number(&self) -> u32 {
    self.state.current_line_number
  }

  #[inline]
  pub fn is_start_of_line(&self) -> bool {
    self.state.expect_newline_next || self.column_number() == self.line_start_column_number()
  }

  #[inline]
  pub fn indent_level(&self) -> u8 {
    self.state.indent_level
  }

  #[inline]
  pub fn line_start_column_number(&self) -> u32 {
    (self.state.last_line_indent_level as u32) * (self.indent_width as u32) + self.state.last_line_align_columns
  }

  #[inline]
  pub fn line_start_indent_level(&self) -> u8 {
    self.state.last_line_indent_level
  }

  pub fn new_line(&mut self) {
    // the pending space would be trailing, so it's never written
    self.state.pending_space = false;

    self.state.current_line_column = 0;
    self.state.current_line_number += 1;
    self.state.last_line_indent_level = self.state.indent_level;
    self.state.last_line_align_columns = self.state.align_columns;
    self.state.expect_newline_next = false;
    self.push_item(WriteItem::NewLine);
  }

  pub fn single_indent(&mut self) {
    self.handle_first_column();
    self.state.current_line_column += self.indent_width as u32;
    self.push_item(WriteItem::Indent(1));
  }

  pub fn tab(&mut self) {
    self.handle_first_column();
    self.state.current_line_column += self.indent_width as u32;
    self.push_item(WriteItem::Tab);
  }

  pub fn write(&mut self, text: &'a StringContainer<'a>) {
    self.handle_first_column();
    self.state.current_line_column += text.char_count;
    self.push_item(WriteItem::String(text));
  }

  fn handle_first_column(&mut self) {
    if self.state.expect_newline_next {
      self.new_line();
    }

    if self.state.pending_space {
      self.state.pending_space = false;
      self.write_item(WriteItem::Space);
    }

    // add the indentation if necessary
    if self.state.current_line_column == 0 && (self.state.indent_level > 0 || self.state.align_columns > 0) && self.state.ignore_indent_count == 0 {
      // update the indentation again since on the first column
      self.state.last_line_indent_level = self.state.indent_level;
      self.state.last_line_align_columns = self.state.align_columns;

      // set the current line column
      self.state.current_line_column = self.state.indent_level as u32 * self.indent_width as u32 + self.state.align_columns;

      // finally, push the indentation, which is the indent level followed by the alignment
      let align_columns = self.state.align_columns;
      if self.state.indent_level > 0 {
        // this might update the indent_level based on the queued indentation, so do this last
        self.push_item(WriteItem::Indent(self.state.indent_level));
      }
      if align_columns > 0 {
        self.push_item(WriteItem::Align(align_columns));
      }
    }
  }

  fn push_item(&mut self, item: WriteItem<'a>) {
    self.write_item(item);
    self.apply_indent_queue();
  }

  /// Writes the text of the item to the output.
  #[inline]
  fn write_item(&mut self, item: WriteItem<'a>) {
    #[cfg(debug_assertions)]
    let start_len = self.output.len();
    item.push_text(&mut self.output, self.indent_width, self.use_tabs, self.new_line_text);
    #[cfg(debug_assertions)]
    self.output_hashes.push(&self.output.as_bytes()[start_len..]);

    #[cfg(feature = "tracing")]
    {
      let previous = self.state.items.take();
      let graph_node = self.arena.alloc_write_item_graph_node(GraphNode::new(item, previous));
      self.state.items = Some(graph_node);
      if let Some(nodes) = self.nodes.as_mut() {
        nodes.push(graph_node);
      }
    }
  }

  fn apply_indent_queue(&mut self) {
    if self.state.indent_queue_count > 0 {
      let indent_count = self.state.indent_queue_count;
      self.state.indent_queue_count = 0;
      self.state.indent_level = self.state.add_indent_levels(indent_count as u32);
    }
  }

  /// Gets the text that was written.
  pub fn into_output(mut self) -> String {
    if self.state.pending_space {
      self.output.push(' ');
    }
    self.output
  }

  #[cfg(feature = "tracing")]
  pub fn current_node_id(&self) -> Option<u32> {
    self.state.items.as_ref().map(|node| node.graph_node_id)
  }

  #[cfg(feature = "tracing")]
  pub fn nodes(self) -> Vec<&'a GraphNode<'a, WriteItem<'a>>> {
    self.nodes.expect("Should have set enable_tracing to true.")
  }

  #[cfg(debug_assertions)]
  #[allow(dead_code)]
  pub fn to_string_for_debugging(&self) -> String {
    let mut text = self.output.clone();
    if self.state.pending_space {
      text.push(' ');
    }
    text
  }
}

/// The hashes of the output after each write, for checking that going back to a writer
/// state only removes the text written after the state was taken.
#[cfg(debug_assertions)]
struct OutputHashes {
  /// The length of the output after each write that changed it along with the hash of
  /// the output up to that length, starting with the empty output.
  entries: Vec<(usize, u64)>,
}

#[cfg(debug_assertions)]
impl OutputHashes {
  fn new() -> Self {
    Self::starting_at(0)
  }

  fn starting_at(len: usize) -> Self {
    Self { entries: vec![(len, 0)] }
  }

  fn current_hash(&self) -> u64 {
    self.entries.last().unwrap().1
  }

  fn push(&mut self, bytes: &[u8]) {
    if bytes.is_empty() {
      return;
    }
    let (len, mut hash) = *self.entries.last().unwrap();
    for byte in bytes {
      hash = (hash.rotate_left(5) ^ *byte as u64).wrapping_mul(0x51_7c_c1_b7_27_22_0a_95);
    }
    self.entries.push((len + bytes.len(), hash));
  }

  /// Removes the hashes after the length, panicking when the output up to the length isn't what it was.
  fn truncate(&mut self, len: usize, hash: u64) {
    let current_len = self.entries.last().unwrap().0;
    if len > current_len {
      panic!("Debug panic! Went back to a writer state with a longer output ({len} bytes) than the current output ({current_len} bytes).");
    }
    // the length is at the end of a write unless a write after the state changed the text before it
    match self.entries.binary_search_by_key(&len, |(len, _)| *len) {
      Ok(index) if self.entries[index].1 == hash => self.entries.truncate(index + 1),
      _ => panic!("Debug panic! Went back to a writer state where the output before the state changed after the state was taken."),
    }
  }
}

#[cfg(test)]
mod test {
  use crate::formatting::Arena;

  use super::*;

  // todo: some basic unit tests just to make sure I'm not way off

  #[test]
  fn write_singleword_writes() {
    let arena = Arena::new();
    let mut writer = create_writer(&arena);
    write_text(&mut writer, "test", &arena);
    assert_writer_equal(writer, "test");
  }

  #[test]
  fn write_multiple_lines_writes() {
    let arena = Arena::new();
    let mut writer = create_writer(&arena);
    write_text(&mut writer, "1", &arena);
    writer.new_line();
    write_text(&mut writer, "2", &arena);
    assert_writer_equal(writer, "1\n2");
  }

  #[test]
  fn write_indented_writes() {
    let arena = Arena::new();
    let mut writer = create_writer(&arena);
    write_text(&mut writer, "1", &arena);
    writer.new_line();
    writer.start_indent();
    write_text(&mut writer, "2", &arena);
    writer.finish_indent();
    writer.new_line();
    write_text(&mut writer, "3", &arena);
    assert_writer_equal(writer, "1\n  2\n3");
  }

  #[test]
  fn write_indented_past_max_indent_level() {
    let arena = Arena::new();
    let mut writer = create_writer(&arena);
    for _ in 0..300 {
      writer.start_indent();
    }
    writer.queue_indent();
    write_text(&mut writer, "1", &arena);
    writer.new_line();
    write_text(&mut writer, "2", &arena);
    // finishes the queued indent and then the ones past the max
    for _ in 0..46 {
      writer.finish_indent();
    }
    writer.new_line();
    write_text(&mut writer, "3", &arena);
    writer.finish_indent();
    writer.new_line();
    write_text(&mut writer, "4", &arena);
    for _ in 0..254 {
      writer.finish_indent();
    }
    writer.new_line();
    write_text(&mut writer, "5", &arena);
    let max_indent = " ".repeat(255 * 2);
    let indent = " ".repeat(254 * 2);
    assert_writer_equal(writer, &format!("{max_indent}1\n{max_indent}2\n{max_indent}3\n{indent}4\n5"));
  }

  #[test]
  fn write_reset_indent_writes() {
    let arena = Arena::new();
    let mut writer = create_writer(&arena);
    writer.start_indent();
    writer.start_indent();
    write_text(&mut writer, "1", &arena);
    writer.start_resetting_indent();
    writer.new_line();
    write_text(&mut writer, "2", &arena);
    writer.start_indent();
    writer.new_line();
    write_text(&mut writer, "3", &arena);
    // nested
    writer.start_resetting_indent();
    writer.new_line();
    write_text(&mut writer, "4", &arena);
    writer.finish_resetting_indent();
    writer.new_line();
    write_text(&mut writer, "5", &arena);
    writer.finish_indent();
    writer.finish_resetting_indent();
    writer.new_line();
    write_text(&mut writer, "6", &arena);
    writer.finish_indent();
    writer.finish_indent();
    assert_writer_equal(writer, "    1\n2\n  3\n4\n  5\n    6");
  }

  #[test]
  fn write_queued_indent_after_reset_indent() {
    let arena = Arena::new();
    let mut writer = create_writer(&arena);
    writer.queue_indent();
    writer.start_resetting_indent();
    writer.start_indent();
    write_text(&mut writer, "1", &arena);
    writer.new_line();
    write_text(&mut writer, "2", &arena);
    writer.finish_indent();
    writer.finish_resetting_indent();
    // the queued indent applies after the next item written outside the section
    write_text(&mut writer, "3", &arena);
    writer.new_line();
    write_text(&mut writer, "4", &arena);
    writer.finish_indent();
    assert_writer_equal(writer, "  1\n  23\n  4");
  }

  #[test]
  fn write_align_writes() {
    let arena = Arena::new();
    let mut writer = create_writer(&arena);
    write_text(&mut writer, "1", &arena);
    writer.start_align(3);
    writer.new_line();
    write_text(&mut writer, "2", &arena);
    assert_eq!(writer.column_number(), 4);
    assert_eq!(writer.line_start_column_number(), 3);
    writer.start_indent();
    writer.start_align(1);
    writer.new_line();
    // the indentation goes before the alignment
    write_text(&mut writer, "3", &arena);
    writer.start_resetting_indent();
    writer.new_line();
    write_text(&mut writer, "4", &arena);
    writer.finish_resetting_indent();
    writer.finish_align();
    writer.new_line();
    write_text(&mut writer, "5", &arena);
    writer.finish_indent();
    writer.finish_align();
    writer.new_line();
    write_text(&mut writer, "6", &arena);
    assert_writer_equal(writer, "1\n   2\n      3\n4\n     5\n6");
  }

  #[test]
  fn write_align_with_tabs_writes() {
    let arena = Arena::new();
    let mut writer = create_writer_with_options(&arena, true, "\n");
    writer.start_indent();
    writer.start_align(3);
    write_text(&mut writer, "1", &arena);
    writer.finish_align();
    writer.finish_indent();
    assert_writer_equal(writer, "\t   1");
  }

  #[test]
  fn write_new_line_text_writes() {
    let arena = Arena::new();
    let mut writer = create_writer_with_options(&arena, false, "\r\n");
    write_text(&mut writer, "1", &arena);
    writer.new_line();
    write_text(&mut writer, "2", &arena);
    assert_writer_equal(writer, "1\r\n2");
  }

  #[test]
  #[should_panic(expected = "without a corresponding start_align")]
  fn finish_align_panics_across_reset_indent() {
    let arena = Arena::new();
    let mut writer = create_writer(&arena);
    writer.start_align(2);
    writer.start_resetting_indent();
    writer.finish_align();
  }

  #[test]
  #[should_panic(expected = "without finishing the indents")]
  fn finish_reset_indent_panics_with_unfinished_indent() {
    let arena = Arena::new();
    let mut writer = create_writer(&arena);
    writer.start_resetting_indent();
    writer.start_indent();
    writer.finish_resetting_indent();
  }

  #[test]
  fn write_conditional_indent_writes() {
    let arena = Arena::new();
    let mut writer = create_writer(&arena);
    // more than 64 nested so the bits are moved into the arena
    let pattern = |i: usize| i.is_multiple_of(3);
    for i in 0..150 {
      writer.start_conditional_indent(pattern(i));
    }
    write_text(&mut writer, "1", &arena);
    let state = writer.state();
    for i in (70..150).rev() {
      writer.finish_conditional_indent();
      assert_eq!(writer.indent_level() as usize, (0..i).filter(|i| pattern(*i)).count());
    }
    // going back to the state restores the conditional indents
    writer.set_state(state);
    for _ in 0..150 {
      writer.finish_conditional_indent();
    }
    assert_eq!(writer.indent_level(), 0);
    assert!(!writer.is_conditionally_indenting());
  }

  #[test]
  #[should_panic(expected = "without a corresponding start_conditional_indent")]
  fn finish_conditional_indent_panics_without_start() {
    let arena = Arena::new();
    let mut writer = create_writer(&arena);
    writer.start_conditional_indent(true);
    writer.finish_conditional_indent();
    writer.finish_conditional_indent();
  }

  #[test]
  fn write_singleindent_writes() {
    let arena = Arena::new();
    let mut writer = create_writer(&arena);
    writer.single_indent();
    write_text(&mut writer, "t", &arena);
    assert_writer_equal(writer, "  t");
  }

  #[test]
  fn markexpectnewline_writesnewline() {
    let arena = Arena::new();
    let mut writer = create_writer(&arena);
    write_text(&mut writer, "1", &arena);
    writer.mark_expect_new_line();
    write_text(&mut writer, "2", &arena);
    assert_writer_equal(writer, "1\n2");
  }

  #[test]
  fn space_if_not_trailing_not_written_before_new_line() {
    let arena = Arena::new();
    let mut writer = create_writer(&arena);
    writer.start_indent();
    write_text(&mut writer, "1", &arena);
    writer.space_if_not_trailing();
    writer.new_line();
    write_text(&mut writer, "2", &arena);
    writer.space_if_not_trailing();
    writer.space_if_not_trailing();
    writer.new_line();
    write_text(&mut writer, "3", &arena);
    writer.finish_indent();
    assert_writer_equal(writer, "  1\n  2 \n  3");
  }

  #[test]
  fn space_if_not_trailing_at_end_is_written() {
    let arena = Arena::new();
    let mut writer = create_writer(&arena);
    write_text(&mut writer, "1", &arena);
    writer.space_if_not_trailing();
    assert_writer_equal(writer, "1 ");
  }

  #[test]
  fn set_state_removes_text_written_after() {
    let arena = Arena::new();
    let mut writer = create_writer(&arena);
    write_text(&mut writer, "1", &arena);
    let state = writer.state();
    writer.new_line();
    write_text(&mut writer, "2", &arena);
    writer.set_state(state);
    writer.space_if_not_trailing();
    write_text(&mut writer, "3", &arena);
    assert_writer_equal(writer, "1 3");
  }

  #[test]
  fn set_state_after_space_not_written_before_new_line() {
    let arena = Arena::new();
    let mut writer = create_writer(&arena);
    write_text(&mut writer, "1", &arena);
    writer.space_if_not_trailing();
    let state = writer.state();
    writer.new_line();
    write_text(&mut writer, "2", &arena);
    // going back keeps the space that the new line didn't write
    writer.set_state(state);
    write_text(&mut writer, "3", &arena);
    assert_writer_equal(writer, "1 3");
  }

  #[test]
  fn set_state_multiple_times() {
    let arena = Arena::new();
    let mut writer = create_writer(&arena);
    write_text(&mut writer, "1", &arena);
    let first_state = writer.state();
    write_text(&mut writer, "2", &arena);
    let second_state = writer.state();
    write_text(&mut writer, "3", &arena);
    writer.set_state(second_state.clone());
    write_text(&mut writer, "4", &arena);
    writer.set_state(second_state);
    writer.set_state(first_state);
    write_text(&mut writer, "5", &arena);
    assert_writer_equal(writer, "15");
  }

  #[cfg(debug_assertions)]
  #[test]
  #[should_panic(expected = "longer output")]
  fn set_state_panics_when_output_is_shorter() {
    let arena = Arena::new();
    let mut writer = create_writer(&arena);
    let first_state = writer.state();
    write_text(&mut writer, "1", &arena);
    let second_state = writer.state();
    writer.set_state(first_state);
    writer.set_state(second_state);
  }

  #[cfg(debug_assertions)]
  #[test]
  #[should_panic(expected = "output before the state changed")]
  fn set_state_panics_when_output_before_changed() {
    let arena = Arena::new();
    let mut writer = create_writer(&arena);
    let first_state = writer.state();
    write_text(&mut writer, "1", &arena);
    let second_state = writer.state();
    writer.set_state(first_state);
    write_text(&mut writer, "23", &arena);
    writer.set_state(second_state);
  }

  fn assert_writer_equal(writer: Writer, text: &str) {
    assert_eq!(writer.into_output(), text);
  }

  fn write_text<'a>(writer: &mut Writer<'a>, text: &'static str, arena: &'a Arena) {
    let string_container = arena.alloc_string_container(text);
    writer.write(string_container);
  }

  fn create_writer(arena: &Arena) -> Writer<'_> {
    create_writer_with_options(arena, false, "\n")
  }

  fn create_writer_with_options<'a>(arena: &'a Arena, use_tabs: bool, new_line_text: &'static str) -> Writer<'a> {
    Writer::new(
      arena,
      WriterOptions {
        indent_width: 2,
        use_tabs,
        new_line_text,
        output_capacity: 0,
        #[cfg(feature = "tracing")]
        enable_tracing: false,
      },
    )
  }
}
