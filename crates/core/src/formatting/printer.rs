use std::hash::BuildHasherDefault;

type BumpHashMap<'a, K, V> = hashbrown::HashMap<K, V, BuildHasherDefault<rustc_hash::FxHasher>, &'a bumpalo::Bump>;

use super::Arena;
use super::PrintPartError;
#[cfg(feature = "tracing")]
use super::WriteItem;
use super::collections::*;
use super::infinite_reevaluation_protection::InfiniteReevaluationProtector;
use super::print_items::*;
use super::thread_state;
use super::writer::*;

pub struct SavePoint<'a> {
  #[cfg(debug_assertions)]
  /// Name for debugging purposes.
  pub name: &'static str,
  pub new_line_group_depth: u16,
  pub force_no_newlines_depth: u8,
  pub writer_state: WriterState<'a>,
  pub possible_new_line_save_point: Option<&'a SavePoint<'a>>,
  pub node: Option<PrintItemPath<'a>>,
  pub look_ahead_save_points: LookAheadSavePoints<'a>,
  pub next_node_stack: NodeStack<'a>,
}

#[cfg(feature = "tracing")]
pub struct PrintTracingResult<'a> {
  pub traces: Vec<Trace>,
  pub writer_nodes: Vec<&'a GraphNode<'a, WriteItem<'a>>>,
}

/// Options for printing.
pub struct PrinterOptions {
  /// The width the printer will attempt to keep the line under.
  pub max_width: u32,
  /// The number of columns to count when indenting or using a tab.
  pub indent_width: u8,
  /// Whether to use tabs for indenting.
  pub use_tabs: bool,
  /// The newline character to use when doing a new line.
  pub new_line_text: &'static str,
  /// The number of bytes to reserve for the output text up front.
  pub output_capacity: usize,
  #[cfg(feature = "tracing")]
  pub enable_tracing: bool,
}

pub struct Printer<'a> {
  arena: &'a Arena,
  possible_new_line_save_point: PossibleNewLineSavePoint<'a>,
  new_line_group_depth: u16,
  force_no_newlines_depth: u8,
  current_node: Option<PrintItemPath<'a>>,
  writer: Writer<'a>,
  /// What the stored conditions resolved to, by their index among the stored conditions.
  resolved_conditions: VecU32U8Map<'a>,
  // Use these "VecU32Map" for resolved infos because it has much faster
  // lookups than a hash map and generally infos seem to be resolved
  // about 90% of the time, so the extra memory usage is probably not
  // a big deal.
  resolved_line_number_anchors: VecU32U32Map<'a>,
  resolved_line_numbers: VecU32U32Map<'a>,
  resolved_column_numbers: VecU32U32Map<'a>,
  resolved_is_start_of_lines: VecU32BoolMap<'a>,
  resolved_indent_levels: VecU32U8Map<'a>,
  resolved_line_start_column_numbers: VecU32U32Map<'a>,
  resolved_line_start_indent_levels: VecU32U8Map<'a>,
  look_ahead_save_points: LookAheadSavePoints<'a>,
  infinite_reevaluation_protector: InfiniteReevaluationProtector<'a>,
  next_node_stack: NodeStack<'a>,
  /// The save points of the stored conditions that can be re-evaluated, by their index among the stored conditions.
  stored_condition_save_points: bumpalo::collections::Vec<'a, Option<(&'a Condition<'a>, &'a SavePoint<'a>)>>,
  max_width: u32,
  skip_moving_next: bool,
  resolving_save_point: Option<&'a SavePoint<'a>>,
  /// Whether the condition being resolved doesn't go back once what it gets that isn't
  /// resolved yet is resolved, because it's re-evaluated after that instead.
  is_not_looking_ahead: bool,
  /// Whether the condition being resolved looked ahead at something that isn't resolved yet.
  did_look_ahead: bool,
  /// What each condition that looked ahead was resolved to when it was printed.
  looked_ahead_values: BumpHashMap<'a, u32, Option<bool>>,
  /// What more than one condition looked ahead at, where only the first one is gone back to.
  shared_look_ahead_keys: hashbrown::HashSet<LookAheadKey, BuildHasherDefault<rustc_hash::FxHasher>, &'a bumpalo::Bump>,
  /// The indentation level the print started at, which is above zero when printing a part.
  start_indent_level: u8,
  /// The line that text printed elsewhere ended on, where writing more text might not print
  /// the same as printing it along with that text (ex. it would go back to a possible new line in it).
  printed_elsewhere_line: Option<u32>,
  /// The length of the output before the last printed text that was written.
  printed_text_start: Option<usize>,
  /// Why the print might not print the same as when printing the parts at once.
  part_error: Option<&'static str>,
  /// Whether printing a part of text printed in parts.
  is_part: bool,
  #[cfg(feature = "tracing")]
  traces: Option<Vec<Trace>>,
  /// Why the printer went back to an earlier point while printing the current node.
  #[cfg(feature = "tracing")]
  jump: Option<TraceJump>,
  #[cfg(feature = "tracing")]
  start_time: std::time::Instant,
}

impl<'a> Printer<'a> {
  pub fn new(arena: &'a Arena, start_node: Option<PrintItemPath<'a>>, options: PrinterOptions) -> Printer<'a> {
    Printer {
      arena,
      possible_new_line_save_point: PossibleNewLineSavePoint::None,
      new_line_group_depth: 0,
      force_no_newlines_depth: 0,
      current_node: start_node,
      writer: Writer::new(
        arena,
        WriterOptions {
          indent_width: options.indent_width,
          use_tabs: options.use_tabs,
          new_line_text: options.new_line_text,
          output_capacity: options.output_capacity,
          #[cfg(feature = "tracing")]
          enable_tracing: options.enable_tracing,
        },
      ),
      resolved_conditions: VecU32U8Map::with_capacity_in(thread_state::next_stored_condition_id(), arena.bump()),
      resolved_line_number_anchors: VecU32U32Map::with_capacity_in(thread_state::next_line_number_anchor_id(), arena.bump()),
      resolved_line_numbers: VecU32U32Map::with_capacity_in(thread_state::next_line_number_id(), arena.bump()),
      resolved_column_numbers: VecU32U32Map::with_capacity_in(thread_state::next_column_number_id(), arena.bump()),
      resolved_is_start_of_lines: VecU32BoolMap::with_capacity_in(thread_state::next_is_start_of_line_id(), arena.bump()),
      resolved_indent_levels: VecU32U8Map::with_capacity_in(thread_state::next_indent_level_id(), arena.bump()),
      resolved_line_start_column_numbers: VecU32U32Map::with_capacity_in(thread_state::next_line_start_column_number_id(), arena.bump()),
      resolved_line_start_indent_levels: VecU32U8Map::with_capacity_in(thread_state::next_line_start_indent_level_id(), arena.bump()),
      look_ahead_save_points: LookAheadSavePoints::default(),
      infinite_reevaluation_protector: InfiniteReevaluationProtector::with_capacity_in(thread_state::next_condition_reevaluation_id(), arena.bump()),
      stored_condition_save_points: bumpalo::collections::Vec::from_iter_in(
        std::iter::repeat_n(None, thread_state::next_stored_condition_id() as usize),
        arena.bump(),
      ),
      next_node_stack: NodeStack::default(),
      max_width: options.max_width,
      skip_moving_next: false,
      resolving_save_point: None,
      is_not_looking_ahead: false,
      did_look_ahead: false,
      looked_ahead_values: BumpHashMap::with_hasher_in(Default::default(), arena.bump()),
      shared_look_ahead_keys: hashbrown::HashSet::with_hasher_in(Default::default(), arena.bump()),
      start_indent_level: 0,
      printed_elsewhere_line: None,
      printed_text_start: None,
      part_error: None,
      is_part: false,
      #[cfg(feature = "tracing")]
      traces: if options.enable_tracing { Some(Vec::new()) } else { None },
      #[cfg(feature = "tracing")]
      jump: None,
      #[cfg(feature = "tracing")]
      start_time: std::time::Instant::now(),
    }
  }

  /// Prints the print items to text according to the options.
  pub fn print(mut self) -> String {
    self.inner_print();
    if let Some(error) = self.part_error {
      panic!("Printed text couldn't be printed: {error}. Print it with PrintedText::print to handle this.");
    }
    self.writer.into_output()
  }

  /// Prints the print items after the text, continuing from the position at the indentation level.
  pub fn print_part(mut self, text: &mut String, indent_level: u8, position: &mut PrintPosition) -> Result<(), PrintPartError> {
    self.writer.continue_from(std::mem::take(text), indent_level, position);
    self.start_indent_level = indent_level;
    self.is_part = true;
    if position.line_column > 0 {
      self.printed_elsewhere_line = Some(position.line_number);
    }
    self.inner_print();
    *text = self.writer.take_output();
    *position = self.writer.position();
    if let Some(error) = self.part_error {
      Err(PrintPartError(error))
    } else if !self.look_ahead_save_points.is_empty() {
      Err(PrintPartError("a condition looked ahead at something that isn't in the part"))
    } else if self.writer.indent_queue_count() > 0 {
      Err(PrintPartError("an indent was queued at the end of the part"))
    } else {
      Ok(())
    }
  }

  /// Prints the print items according to the options, returning the traces and the writer nodes.
  #[cfg(feature = "tracing")]
  pub fn print_for_tracing(mut self) -> PrintTracingResult<'a> {
    self.inner_print();

    PrintTracingResult {
      traces: self.traces.expect("Should have set enable_tracing to true when creating the printer."),
      writer_nodes: self.writer.nodes(),
    }
  }

  fn inner_print(&mut self) {
    while let Some(current_node) = &self.current_node {
      let current_node = unsafe { &*current_node.get_node() }; // ok because values won't be mutated while printing
      self.handle_print_node(current_node);

      #[cfg(feature = "tracing")]
      self.create_trace(current_node);

      // println!("{}", self.writer.to_string_for_debugging());

      if self.skip_moving_next {
        self.skip_moving_next = false;
      } else if let Some(current_node) = self.current_node {
        self.current_node = current_node.get_next();
      }

      while self.current_node.is_none() && !self.next_node_stack.is_empty() {
        self.current_node = self.next_node_stack.pop();
      }
    }

    // a part can look ahead at something in another part, which is an error instead
    #[cfg(debug_assertions)]
    if !self.is_part && self.part_error.is_none() {
      self.verify_no_look_ahead_save_points();
    }
    #[cfg(debug_assertions)]
    if self.part_error.is_none() {
      self.ensure_counts_zero();
    }
  }

  #[cfg(feature = "tracing")]
  fn create_trace(&mut self, current_node: &PrintNode) {
    if let Some(traces) = self.traces.as_mut() {
      traces.push(Trace {
        nanos: (std::time::Instant::now() - self.start_time).as_nanos(),
        print_node_id: current_node.print_node_id,
        writer_node_id: self.writer.current_node_id(),
        jump: self.jump.take(),
      });
    }
  }

  /// Records why the printer is going back to an earlier point when tracing.
  #[cfg(feature = "tracing")]
  fn trace_jump(&mut self, get_jump: impl FnOnce(&Self) -> TraceJump) {
    if self.traces.is_some() {
      self.jump = Some(get_jump(self));
    }
  }

  #[cfg(feature = "tracing")]
  fn get_trace_info_jump(&self, info: &Info) -> TraceInfoJump {
    let value = match info {
      Info::LineNumber(info) => self.resolved_line_numbers.get(info.unique_id()).map(TraceInfoValue::Number),
      Info::ColumnNumber(info) => self.resolved_column_numbers.get(info.unique_id()).map(TraceInfoValue::Number),
      Info::IsStartOfLine(info) => self.resolved_is_start_of_lines.get(info.unique_id()).map(TraceInfoValue::Bool),
      Info::IndentLevel(info) => self
        .resolved_indent_levels
        .get(info.unique_id())
        .map(|value| TraceInfoValue::Number(value as u32)),
      Info::LineStartColumnNumber(info) => self.resolved_line_start_column_numbers.get(info.unique_id()).map(TraceInfoValue::Number),
      Info::LineStartIndentLevel(info) => self
        .resolved_line_start_indent_levels
        .get(info.unique_id())
        .map(|value| TraceInfoValue::Number(value as u32)),
    };
    TraceInfoJump {
      info: TraceInfo::from(info),
      value: value.expect("the info was resolved before going back to the save point"),
    }
  }

  #[inline]
  pub fn get_writer_info(&self) -> WriterInfo {
    self.writer.writer_info()
  }

  pub fn resolved_line_number(&mut self, line_number: LineNumber) -> Option<u32> {
    let value = self.resolved_line_numbers.get(line_number.unique_id());
    if value.is_none() {
      self.add_look_ahead_save_point(LookAheadKey::LineNumber(line_number.unique_id()), line_number.name());
    }
    value
  }

  pub fn resolved_column_number(&mut self, column_number: ColumnNumber) -> Option<u32> {
    let value = self.resolved_column_numbers.get(column_number.unique_id());
    if value.is_none() {
      self.add_look_ahead_save_point(LookAheadKey::ColumnNumber(column_number.unique_id()), column_number.name());
    }
    value
  }

  pub fn resolved_is_start_of_line(&mut self, is_start_of_line: IsStartOfLine) -> Option<bool> {
    let value = self.resolved_is_start_of_lines.get(is_start_of_line.unique_id());
    if value.is_none() {
      self.add_look_ahead_save_point(LookAheadKey::IsStartOfLine(is_start_of_line.unique_id()), is_start_of_line.name());
    }
    value
  }

  pub fn resolved_indent_level(&mut self, indent_level: IndentLevel) -> Option<u8> {
    let value = self.resolved_indent_levels.get(indent_level.unique_id());
    if value.is_none() {
      self.add_look_ahead_save_point(LookAheadKey::IndentLevel(indent_level.unique_id()), indent_level.name());
    }
    value
  }

  pub fn resolved_line_start_column_number(&mut self, line_start_column_number: LineStartColumnNumber) -> Option<u32> {
    let value = self.resolved_line_start_column_numbers.get(line_start_column_number.unique_id());
    if value.is_none() {
      self.add_look_ahead_save_point(
        LookAheadKey::LineStartColumnNumber(line_start_column_number.unique_id()),
        line_start_column_number.name(),
      );
    }
    value
  }

  pub fn resolved_line_start_indent_level(&mut self, line_start_indent_level: LineStartIndentLevel) -> Option<u8> {
    let value = self.resolved_line_start_indent_levels.get(line_start_indent_level.unique_id());
    if value.is_none() {
      self.add_look_ahead_save_point(
        LookAheadKey::LineStartIndentLevel(line_start_indent_level.unique_id()),
        line_start_indent_level.name(),
      );
    }
    value
  }

  pub fn clear_info(&mut self, info: Info) {
    match info {
      Info::LineNumber(info) => self.resolved_line_numbers.remove(info.unique_id()),
      Info::ColumnNumber(info) => self.resolved_column_numbers.remove(info.unique_id()),
      Info::IsStartOfLine(info) => self.resolved_is_start_of_lines.remove(info.unique_id()),
      Info::IndentLevel(info) => self.resolved_indent_levels.remove(info.unique_id()),
      Info::LineStartColumnNumber(info) => self.resolved_line_start_column_numbers.remove(info.unique_id()),
      Info::LineStartIndentLevel(info) => self.resolved_line_start_indent_levels.remove(info.unique_id()),
    }
  }

  pub fn max_width(&self) -> u32 {
    self.max_width
  }

  /// Gets the line number when it's resolved, without looking ahead to it when it isn't.
  pub fn peek_line_number(&self, line_number: LineNumber) -> Option<u32> {
    self.resolved_line_numbers.get(line_number.unique_id())
  }

  /// Sets the line number to a value that was worked out before.
  pub fn set_line_number(&mut self, line_number: LineNumber, value: u32) {
    self.resolved_line_numbers.insert(line_number.unique_id(), value);
  }

  /// Moves an already resolved line number by `delta` lines.
  ///
  /// This keeps a resolution usable when whatever it refers to has shifted up or down the page
  /// without otherwise changing, leaving it correct relative to everything around it.
  pub fn shift_line_number(&mut self, info: LineNumber, delta: isize) {
    let id = info.unique_id();
    if let Some(value) = self.resolved_line_numbers.get(id) {
      self.resolved_line_numbers.insert(id, (value as isize + delta) as u32);
    }
  }

  pub fn resolved_condition(&mut self, condition_reference: &ConditionReference) -> Option<bool> {
    let Some(value) = self.resolved_conditions.get(stored_condition_index(condition_reference.id)) else {
      self.add_look_ahead_save_point(LookAheadKey::Condition(condition_reference.id), condition_reference.name());
      return None;
    };
    decode_resolved_condition(value)
  }

  /// Sets whether to go back to the condition being resolved once what it gets that isn't
  /// resolved yet is resolved, and returns what it was.
  pub fn replace_is_not_looking_ahead(&mut self, value: bool) -> bool {
    std::mem::replace(&mut self.is_not_looking_ahead, value)
  }

  /// Remembers to go back to the condition being resolved once what it looked ahead at is resolved.
  fn add_look_ahead_save_point(&mut self, key: LookAheadKey, name: &'static str) {
    if self.is_not_looking_ahead {
      return;
    }
    if !self.look_ahead_save_points.contains(key) {
      let save_point = self.get_save_point_for_restoring_condition(name);
      self.look_ahead_save_points.insert(key, save_point, self.arena);
      self.did_look_ahead = true;
    } else if self.resolving_save_point.is_none() {
      self.shared_look_ahead_keys.insert(key);
    }
  }

  pub fn is_forcing_no_newlines(&self) -> bool {
    self.force_no_newlines_depth > 0
  }

  #[inline]
  fn handle_print_node(&mut self, print_node: &PrintNode<'a>) {
    // the kinds are told apart with a few branches on groups of them instead of one match,
    // which compiles to a jump table that's often mispredicted since the kind of each item
    // depends on the one before it in ways that a single indirect jump doesn't learn well.
    let item = &print_node.item;
    if matches!(
      item,
      PrintItem::String(_) | PrintItem::Condition(_) | PrintItem::Signal(_) | PrintItem::RcPath(_)
    ) {
      if matches!(item, PrintItem::String(_) | PrintItem::Condition(_)) {
        if let PrintItem::String(text) = item {
          self.handle_string(text)
        } else if let PrintItem::Condition(condition) = item {
          self.handle_condition(condition, &print_node.next)
        }
      } else if let PrintItem::Signal(signal) = item {
        self.handle_signal(signal)
      } else if let PrintItem::RcPath(rc_path) = item {
        self.handle_rc_path(rc_path, &print_node.next)
      }
    } else if let PrintItem::Info(info) = item {
      self.handle_targeted_info(info)
    } else {
      self.handle_rare_print_item(item)
    }
  }

  fn handle_rare_print_item(&mut self, item: &PrintItem<'a>) {
    match item {
      PrintItem::Anchor(anchor) => self.handle_anchor(anchor),
      PrintItem::ConditionReevaluation(reevaluation) => self.handle_condition_reevaluation(reevaluation),
      PrintItem::Action(action) => action.run(&mut ConditionResolverContext::new(self, self.get_writer_info())),
      PrintItem::PrintedText(printed) => self.handle_printed_text(printed),
      // handled in handle_print_node
      PrintItem::String(_) | PrintItem::Condition(_) | PrintItem::Signal(_) | PrintItem::RcPath(_) | PrintItem::Info(_) => unreachable!(),
    }
  }

  fn handle_printed_text(&mut self, printed: &PrintedTextItem<'a>) {
    if !self.writer.is_line_start_at_indent(printed.indent_level) {
      self.fail_part("printed text wasn't at the start of a line at the indentation level it was printed at");
    } else if self.force_no_newlines_depth > 0 {
      self.fail_part("printed text was where new lines aren't allowed");
    } else if self.possible_new_line_save_point.is_some() || !self.look_ahead_save_points.is_empty() {
      self.fail_part("printed text was after something that might change once it's printed");
    } else {
      // going back to the end of empty text isn't going back to before it
      if !printed.text.is_empty() {
        self.printed_text_start = Some(self.writer.output_len());
      }
      self.writer.write_printed(printed.text, &printed.end);
      if printed.end.line_column > 0 {
        self.printed_elsewhere_line = Some(self.writer.line_number());
      }
    }
  }

  /// Stops printing because the text printed in parts might not print the same as at once.
  #[cold]
  fn fail_part(&mut self, error: &'static str) {
    if self.part_error.is_none() {
      self.part_error = Some(error);
    }
    self.current_node = None;
    self.next_node_stack = NodeStack::default();
  }

  /// Whether something written now goes on the line that text printed elsewhere ended on.
  #[inline]
  fn is_writing_after_printed_elsewhere(&self) -> bool {
    self.printed_elsewhere_line == Some(self.writer.line_number()) && !self.writer.expects_new_line()
  }

  fn write_new_line(&mut self) {
    self.writer.new_line();
    self.possible_new_line_save_point = PossibleNewLineSavePoint::None;
  }

  fn create_save_point(&mut self, name: &'static str, next_node: Option<PrintItemPath<'a>>) -> &'a SavePoint<'a> {
    // the save point needs a reference to the possible new line save point that stays the same
    let possible_new_line_save_point = self.possible_new_line_save_point.alloc(self.arena);
    let save_point = self.new_save_point(name, next_node, possible_new_line_save_point);
    self.arena.alloc_save_point(save_point)
  }

  fn new_save_point(
    &self,
    _name: &'static str,
    next_node: Option<PrintItemPath<'a>>,
    possible_new_line_save_point: Option<&'a SavePoint<'a>>,
  ) -> SavePoint<'a> {
    SavePoint {
      #[cfg(debug_assertions)]
      name: _name,
      possible_new_line_save_point,
      new_line_group_depth: self.new_line_group_depth,
      force_no_newlines_depth: self.force_no_newlines_depth,
      node: next_node,
      writer_state: self.writer.state(),
      look_ahead_save_points: self.look_ahead_save_points,
      next_node_stack: self.next_node_stack.clone(),
    }
  }

  #[inline]
  fn get_save_point_for_restoring_condition(&mut self, name: &'static str) -> &'a SavePoint<'a> {
    if let Some(save_point) = &self.resolving_save_point {
      save_point
    } else {
      self.create_save_point(name, self.current_node)
    }
  }

  fn mark_possible_new_line_if_able(&mut self) {
    if let Some(new_line_save_point) = self.possible_new_line_save_point.get()
      && self.new_line_group_depth > new_line_save_point.new_line_group_depth
    {
      return;
    }

    let next_node = self.current_node.as_ref().unwrap().get_next();
    // Going back to a possible new line save point always clears the possible new line save
    // point, so it doesn't need to reference the one it replaces. That allows keeping it in
    // the printer until another save point references it, since it's often replaced first.
    let save_point = self.new_save_point("newline", next_node, None);
    self.possible_new_line_save_point = PossibleNewLineSavePoint::Inline(save_point);
  }

  #[inline]
  fn is_above_max_width(&self, offset: u32) -> bool {
    self.writer.column_number() + offset > self.max_width
  }

  fn update_state_to_save_point(&mut self, save_point: &SavePoint<'a>, is_for_new_line: bool) {
    if let Some(printed_text_start) = self.printed_text_start
      && save_point.writer_state.output_len() <= printed_text_start
    {
      self.fail_part("the printer went back to before printed text");
      return;
    }
    self.writer.set_state(save_point.writer_state.clone());
    self.possible_new_line_save_point = match save_point.possible_new_line_save_point {
      Some(save_point) if !is_for_new_line => PossibleNewLineSavePoint::Allocated(save_point),
      _ => PossibleNewLineSavePoint::None,
    };
    self.current_node = save_point.node;
    self.new_line_group_depth = save_point.new_line_group_depth;
    self.force_no_newlines_depth = save_point.force_no_newlines_depth;
    self.look_ahead_save_points = save_point.look_ahead_save_points;
    self.next_node_stack = save_point.next_node_stack.clone();

    if is_for_new_line {
      self.write_new_line();
    }

    self.skip_moving_next = true;
  }

  #[inline]
  fn handle_signal(&mut self, signal: &Signal) {
    match signal {
      Signal::NewLine => {
        if self.allow_new_lines() {
          self.write_new_line()
        }
      }
      Signal::Tab => self.writer.tab(),
      Signal::ExpectNewLine => {
        // just always allow this for now since it's most likely a comment...
        self.writer.mark_expect_new_line();
        self.possible_new_line_save_point = PossibleNewLineSavePoint::None;
      }
      Signal::PossibleNewLine => {
        if self.allow_new_lines() {
          self.mark_possible_new_line_if_able()
        }
      }
      Signal::SpaceOrNewLine => {
        if self.allow_new_lines() {
          if self.is_above_max_width(1) {
            if self.printed_elsewhere_line.is_some() && self.is_writing_after_printed_elsewhere() {
              return self.fail_part("a part went over the line width on the line the text before it ended on");
            }
            let optional_save_state = self.possible_new_line_save_point.take();
            match optional_save_state.get() {
              Some(save_state) if save_state.new_line_group_depth < self.new_line_group_depth => {
                #[cfg(feature = "tracing")]
                self.trace_jump(|_| TraceJump::NewLine);
                self.update_state_to_save_point(save_state, true);
              }
              _ => self.write_new_line(),
            }
          } else {
            self.mark_possible_new_line_if_able();
            self.writer.space_if_not_trailing();
          }
        } else {
          self.writer.space_if_not_trailing();
        }
      }
      Signal::QueueStartIndent => self.writer.queue_indent(),
      Signal::StartIndent => self.writer.start_indent(),
      Signal::FinishIndent => self.writer.finish_indent(),
      Signal::StartNewLineGroup => self.new_line_group_depth += 1,
      Signal::FinishNewLineGroup => self.new_line_group_depth -= 1,
      Signal::SingleIndent => self.writer.single_indent(),
      Signal::StartIgnoringIndent => self.writer.start_ignoring_indent(),
      Signal::FinishIgnoringIndent => self.writer.finish_ignoring_indent(),
      Signal::StartResettingIndent => self.writer.start_resetting_indent(),
      Signal::FinishResettingIndent => self.writer.finish_resetting_indent(),
      Signal::StartAlign(columns) => self.writer.start_align(*columns),
      Signal::FinishAlign => self.writer.finish_align(),
      Signal::StartForceNoNewLines => self.force_no_newlines_depth += 1,
      Signal::FinishForceNoNewLines => self.force_no_newlines_depth -= 1,
      Signal::SpaceIfNotTrailing => self.writer.space_if_not_trailing(),
      Signal::PossibleNewLineIfAboveWidth(width) => {
        if self.writer.column_number() > self.writer.line_start_column_number() + (*width as u32) && self.allow_new_lines() {
          self.mark_possible_new_line_if_able()
        }
      }
      Signal::PossibleNewLineIfNotStartOfLine => {
        if !self.writer.is_start_of_line() && self.allow_new_lines() {
          self.mark_possible_new_line_if_able()
        }
      }
      Signal::StartIndentIfStartOfLine => self.writer.start_conditional_indent(self.writer.is_start_of_line()),
      Signal::StartIndentIfStartOfLineIndented => self.writer.start_conditional_indent(self.writer.is_start_of_line_indented()),
      Signal::StartIndentIfStartOfLineOrStartOfLineIndented => self
        .writer
        .start_conditional_indent(self.writer.is_start_of_line_indented() || self.writer.is_start_of_line()),
      Signal::FinishConditionalIndent => self.writer.finish_conditional_indent(),
    }
  }

  #[inline]
  fn handle_anchor(&mut self, anchor: &Anchor) {
    match anchor {
      Anchor::LineNumber(anchor) => {
        let id = anchor.unique_id();
        let current_line_number = self.writer.line_number();
        if let Some(past_line_number) = self.resolved_line_number_anchors.get(id) {
          let difference = (current_line_number as isize) - (past_line_number as isize);
          if difference != 0 {
            let line_number_id = anchor.line_number_id();
            if let Some(value) = self.resolved_line_numbers.get(line_number_id) {
              let new_value = ((value as isize) + difference) as u32;
              self.resolved_line_numbers.insert(line_number_id, new_value);
            }
          }
        }
        self.resolved_line_number_anchors.insert(id, current_line_number);
      }
    }
  }

  #[inline]
  fn handle_targeted_info(&mut self, info: &Info) {
    let save_point = match info {
      Info::LineNumber(line_number) => {
        let line_number_id = line_number.unique_id();
        self.resolved_line_numbers.insert(line_number_id, self.writer.line_number());
        self.look_ahead_save_points.remove(LookAheadKey::LineNumber(line_number_id), self.arena)
      }
      Info::ColumnNumber(column_number) => {
        let column_number_id = column_number.unique_id();
        self.resolved_column_numbers.insert(column_number_id, self.writer.column_number());
        self.look_ahead_save_points.remove(LookAheadKey::ColumnNumber(column_number_id), self.arena)
      }
      Info::IsStartOfLine(is_start_of_line) => {
        let is_start_of_line_id = is_start_of_line.unique_id();
        self.resolved_is_start_of_lines.insert(is_start_of_line_id, self.writer.is_start_of_line());
        self.look_ahead_save_points.remove(LookAheadKey::IsStartOfLine(is_start_of_line_id), self.arena)
      }
      Info::IndentLevel(indent_level) => {
        let indent_level_id = indent_level.unique_id();
        self.resolved_indent_levels.insert(indent_level_id, self.writer.indent_level());
        self.look_ahead_save_points.remove(LookAheadKey::IndentLevel(indent_level_id), self.arena)
      }
      Info::LineStartColumnNumber(line_start_column_number) => {
        let line_start_column_number_id = line_start_column_number.unique_id();
        self
          .resolved_line_start_column_numbers
          .insert(line_start_column_number_id, self.writer.line_start_column_number());
        self
          .look_ahead_save_points
          .remove(LookAheadKey::LineStartColumnNumber(line_start_column_number_id), self.arena)
      }
      Info::LineStartIndentLevel(line_start_indent_level) => {
        let line_start_indent_level_id = line_start_indent_level.unique_id();
        self
          .resolved_line_start_indent_levels
          .insert(line_start_indent_level_id, self.writer.line_start_indent_level());
        self
          .look_ahead_save_points
          .remove(LookAheadKey::LineStartIndentLevel(line_start_indent_level_id), self.arena)
      }
    };
    if let Some(save_point) = save_point
      && !self.is_going_back_unneeded(look_ahead_key(info), save_point)
    {
      #[cfg(feature = "tracing")]
      self.trace_jump(|printer| TraceJump::Info(printer.get_trace_info_jump(info)));
      self.update_state_to_save_point(save_point, false);
    }
  }

  /// Gets if the condition that looked ahead at what was just resolved prints the same as when it
  /// was printed, in which case going back would only print the same thing again.
  fn is_going_back_unneeded(&mut self, key: LookAheadKey, save_point: &'a SavePoint<'a>) -> bool {
    if self.shared_look_ahead_keys.contains(&key) {
      // another condition looked ahead at it too, which is only printed again by going back
      return false;
    }
    let Some(path) = save_point.node else {
      return false;
    };
    // ok because values won't be mutated while printing
    let condition = match (unsafe { &*path.get_node() }).item {
      PrintItem::Condition(condition) => condition,
      PrintItem::Action(action) => {
        // an action doesn't print anything, so it only needs to run again with what was resolved
        self.resolving_save_point.replace(save_point);
        action.run(&mut ConditionResolverContext::new(
          self,
          save_point.writer_state.writer_info(self.writer.indent_width()),
        ));
        self.resolving_save_point.take();
        return true;
      }
      _ => return false,
    };
    let condition_id = condition.unique_id();
    let Some(printed_value) = self.looked_ahead_values.get(&condition_id).copied() else {
      return false;
    };
    // what it looks ahead at that still isn't resolved goes back to it once it is
    self.resolving_save_point.replace(save_point);
    let mut context = ConditionResolverContext::new(self, save_point.writer_state.writer_info(self.writer.indent_width()));
    let value = condition.resolve(&mut context);
    self.resolving_save_point.take();
    let is_same_path = value.unwrap_or(false) == printed_value.unwrap_or(false);
    let is_same = if condition.is_stored {
      // the conditions using its value got what it was, unless one before it looked ahead at it,
      // which is only gone back to once it's printed again with its value
      value == printed_value
        || is_same_path && condition.is_unknown_same_as_false && !self.look_ahead_save_points.contains(LookAheadKey::Condition(condition_id))
    } else {
      is_same_path
    };
    if is_same {
      if condition.is_stored {
        self
          .resolved_conditions
          .insert(stored_condition_index(condition_id), encode_resolved_condition(value));
      }
      self.looked_ahead_values.insert(condition_id, value);
    }
    is_same
  }

  #[inline]
  fn handle_condition_reevaluation(&mut self, condition_reevaluation: &ConditionReevaluation) {
    let condition_id = condition_reevaluation.condition_id;
    let stored_index = stored_condition_index(condition_id);
    if let Some((condition, save_point)) = self.stored_condition_save_points[stored_index as usize]
      && let Some(past_condition_value) = self.resolved_conditions.get(stored_index).and_then(decode_resolved_condition)
    {
      self.resolving_save_point.replace(save_point);
      let mut context = ConditionResolverContext::new(self, save_point.writer_state.writer_info(self.writer.indent_width()));
      let latest_condition_value = condition.resolve(&mut context);
      self.resolving_save_point.take();

      // Do not re-evaluate the condition if it's flipped back and forth a decent number of times.
      // If it hits the max number of times it can flip then an error will be logged.
      let should_reevaluate = self.infinite_reevaluation_protector.should_reevaluate(
        condition_reevaluation.condition_reevaluation_id,
        condition.name(),
        latest_condition_value,
        past_condition_value,
      );
      if should_reevaluate {
        if let Some(latest_condition_value) = latest_condition_value {
          if latest_condition_value != past_condition_value {
            #[cfg(feature = "tracing")]
            self.trace_jump(|_| {
              TraceJump::ConditionReevaluation(TraceConditionJump {
                condition_id,
                name: condition.name().to_string(),
                value: Some(latest_condition_value),
              })
            });
            self.update_state_to_save_point(save_point, false);
          }
        } else {
          self.resolved_conditions.remove(stored_index);
        }
      }
    }
  }

  #[inline]
  fn handle_condition(&mut self, condition: &'a Condition<'a>, next_node: &Option<PrintItemPath<'a>>) {
    let condition_id = condition.unique_id();

    if condition.store_save_point {
      let save_point = self.get_save_point_for_restoring_condition(condition.name());
      self.stored_condition_save_points[stored_condition_index(condition_id) as usize] = Some((condition, save_point));
    }

    self.did_look_ahead = false;
    let condition_value = condition.resolve(&mut ConditionResolverContext::new(self, self.get_writer_info()));
    if self.did_look_ahead {
      self.looked_ahead_values.insert(condition_id, condition_value);
    }
    if condition.is_stored {
      self
        .resolved_conditions
        .insert(stored_condition_index(condition_id), encode_resolved_condition(condition_value));
    }

    // only stored conditions can be looked ahead at, since that's done through a reference
    if condition.is_stored
      && condition_value.is_some()
      && let Some(save_point) = self.look_ahead_save_points.remove(LookAheadKey::Condition(condition_id), self.arena)
    {
      #[cfg(feature = "tracing")]
      self.trace_jump(|_| {
        TraceJump::Condition(TraceConditionJump {
          condition_id,
          name: condition.name().to_string(),
          value: condition_value,
        })
      });
      self.update_state_to_save_point(save_point, false);
      return;
    }

    if condition_value.is_some() && condition_value.unwrap() {
      if let Some(true_path) = condition.true_path {
        self.current_node = Some(true_path);
        if let Some(path) = next_node {
          self.next_node_stack.push(path, self.arena);
        }
        self.skip_moving_next = true;
      }
    } else if let Some(false_path) = condition.false_path {
      self.current_node = Some(false_path);
      if let Some(path) = next_node {
        self.next_node_stack.push(path, self.arena);
      }
      self.skip_moving_next = true;
    }
  }

  #[inline]
  fn handle_rc_path(&mut self, print_item_path: &PrintItemPath<'a>, next_node: &Option<PrintItemPath<'a>>) {
    if let Some(path) = next_node {
      self.next_node_stack.push(path, self.arena);
    }
    self.current_node = Some(print_item_path);
    self.skip_moving_next = true;
  }

  #[inline]
  fn handle_string(&mut self, text: &'a StringContainer) {
    #[cfg(debug_assertions)]
    self.validate_string(text.text);

    if self.possible_new_line_save_point.is_some() && self.is_above_max_width(text.char_count) && self.allow_new_lines() {
      let save_point = self.possible_new_line_save_point.take();
      #[cfg(feature = "tracing")]
      self.trace_jump(|_| TraceJump::NewLine);
      self.update_state_to_save_point(save_point.get().unwrap(), true);
    } else {
      if self.printed_elsewhere_line.is_some() && self.is_writing_after_printed_elsewhere() {
        return self.fail_part("a part wrote on the line the text before it ended on");
      }
      self.writer.write(text);
    }
  }

  #[inline]
  fn allow_new_lines(&self) -> bool {
    self.force_no_newlines_depth == 0
  }

  #[cfg(debug_assertions)]
  fn validate_string(&self, text: &str) {
    // The ir_helpers::gen_from_raw_string(...) helper function might be useful if you get either of these panics.
    if text.contains('\t') {
      panic!(
        "Debug panic! Found a tab in the string. Before sending the string to the printer it needs to be broken up and the tab sent as a PrintItem::Tab. {0}",
        text
      );
    }
    if text.contains('\n') {
      panic!(
        "Debug panic! Found a newline in the string. Before sending the string to the printer it needs to be broken up and the newline sent as a PrintItem::NewLine. {0}",
        text
      );
    }
  }

  #[cfg(debug_assertions)]
  fn verify_no_look_ahead_save_points(&self) {
    // The look ahead save points should be empty when printing is finished. If it's not
    // then that indicates that the generator tried to resolve a condition or info that was
    // never added to the print items. In this scenario, the look ahead hash maps will
    // be cloned when creating a save point and contain items that don't need to exist
    // in them thus having an unnecessary performance impact.
    if let Some(save_point) = self.look_ahead_save_points.save_points().next() {
      self.panic_for_save_point_existing(save_point)
    }
  }

  #[cfg(debug_assertions)]
  fn panic_for_save_point_existing(&self, save_point: &SavePoint<'a>) {
    panic!(
      concat!(
        "Debug panic! '{}' was never added to the print items in this scenario. This can ",
        "have slight performance implications in large files."
      ),
      save_point.name
    );
  }

  #[cfg(debug_assertions)]
  fn ensure_counts_zero(&self) {
    if self.new_line_group_depth != 0 {
      panic!(
        "Debug panic! The new line group depth was not zero after printing. {0}",
        self.new_line_group_depth
      );
    }
    if self.force_no_newlines_depth != 0 {
      panic!(
        "Debug panic! The force no newlines depth was not zero after printing. {0}",
        self.force_no_newlines_depth
      );
    }
    if self.writer.indentation_level() != self.start_indent_level {
      panic!(
        "Debug panic! The writer indentation level was not zero after printing. {0}",
        self.writer.indentation_level()
      );
    }
    if self.writer.ignore_indent_count() != 0 {
      panic!(
        "Debug panic! The writer ignore indent count was not zero after printing. {0}",
        self.writer.ignore_indent_count()
      );
    }
    if self.writer.is_resetting_indent() {
      panic!("Debug panic! The writer was still resetting the indent after printing.");
    }
    if self.writer.is_aligning() {
      panic!("Debug panic! The writer was still aligning after printing.");
    }
    if self.writer.is_conditionally_indenting() {
      panic!("Debug panic! The writer was still conditionally indenting after printing.");
    }
  }
}

/// The save point to go back to for a new line when the text goes over the max width.
enum PossibleNewLineSavePoint<'a> {
  None,
  /// Kept in the printer instead of the arena because it's often replaced by the
  /// next possible new line before any save point references it.
  Inline(SavePoint<'a>),
  Allocated(&'a SavePoint<'a>),
}

impl<'a> PossibleNewLineSavePoint<'a> {
  fn is_some(&self) -> bool {
    !matches!(self, PossibleNewLineSavePoint::None)
  }

  fn get(&self) -> Option<&SavePoint<'a>> {
    match self {
      PossibleNewLineSavePoint::None => None,
      PossibleNewLineSavePoint::Inline(save_point) => Some(save_point),
      PossibleNewLineSavePoint::Allocated(save_point) => Some(save_point),
    }
  }

  fn take(&mut self) -> PossibleNewLineSavePoint<'a> {
    std::mem::replace(self, PossibleNewLineSavePoint::None)
  }

  /// Moves the save point into the arena when it's inline, so other save points can
  /// reference it without seeing it get replaced afterwards.
  fn alloc(&mut self, arena: &'a Arena) -> Option<&'a SavePoint<'a>> {
    let save_point = match self.take() {
      PossibleNewLineSavePoint::None => return None,
      PossibleNewLineSavePoint::Inline(save_point) => arena.alloc_save_point(save_point),
      PossibleNewLineSavePoint::Allocated(save_point) => save_point,
    };
    *self = PossibleNewLineSavePoint::Allocated(save_point);
    Some(save_point)
  }
}

fn look_ahead_key(info: &Info) -> LookAheadKey {
  match info {
    Info::LineNumber(info) => LookAheadKey::LineNumber(info.unique_id()),
    Info::ColumnNumber(info) => LookAheadKey::ColumnNumber(info.unique_id()),
    Info::IsStartOfLine(info) => LookAheadKey::IsStartOfLine(info.unique_id()),
    Info::IndentLevel(info) => LookAheadKey::IndentLevel(info.unique_id()),
    Info::LineStartColumnNumber(info) => LookAheadKey::LineStartColumnNumber(info.unique_id()),
    Info::LineStartIndentLevel(info) => LookAheadKey::LineStartIndentLevel(info.unique_id()),
  }
}

/// Encodes what a stored condition resolved to (`None` when it couldn't be resolved yet).
fn encode_resolved_condition(value: Option<bool>) -> u8 {
  match value {
    Some(false) => 0,
    Some(true) => 1,
    None => 2,
  }
}

fn decode_resolved_condition(value: u8) -> Option<bool> {
  match value {
    0 => Some(false),
    1 => Some(true),
    _ => None,
  }
}
