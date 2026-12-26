use std::cell::UnsafeCell;
use std::mem;

use super::Arena;
use super::condition_helpers;
use super::condition_resolvers;
use super::printer::Printer;
use super::thread_state;
use super::writer::PrintPosition;

/// A list of print items allocated in an [`Arena`].
pub struct PrintItems<'a> {
  arena: &'a Arena,
  pub(super) first_node: Option<PrintItemPath<'a>>,
  last_node: Option<PrintItemPath<'a>>,
}

impl<'a> PrintItems<'a> {
  pub fn new(arena: &'a Arena) -> Self {
    Self {
      arena,
      first_node: None,
      last_node: None,
    }
  }

  /// Gets the arena the print items are allocated in.
  #[inline]
  pub fn arena(&self) -> &'a Arena {
    self.arena
  }

  pub fn into_rc_path(self) -> Option<PrintItemPath<'a>> {
    self.first_node
  }

  pub fn push_item(&mut self, item: PrintItem<'a>) {
    self.push_item_internal(item);
  }

  #[inline]
  fn push_item_internal(&mut self, item: PrintItem<'a>) {
    // the node is new, so it has no next node and is the last node
    let node = self.arena.alloc_print_node_cell(PrintNodeCell::new(item));
    if let Some(first_node) = &self.first_node {
      self.last_node.as_ref().unwrap_or(first_node).set_next(Some(node));
      self.last_node = Some(node);
    } else {
      self.first_node = Some(node);
    }
  }

  pub fn extend(&mut self, items: PrintItems<'a>) {
    if let Some(first_node) = items.first_node {
      if let Some(current_first_node) = &self.first_node {
        self.last_node.as_ref().unwrap_or(current_first_node).set_next(Some(first_node));

        if items.last_node.is_some() {
          self.last_node = items.last_node;
        } else if items.first_node.is_some() {
          self.last_node = items.first_node;
        }
      } else {
        self.first_node = items.first_node;
        self.last_node = items.last_node;
      }
    }
  }

  /// Pushes a string that will have its width computed at runtime.
  ///
  /// The string isn't copied, so this can be used for text that lives at least
  /// as long as the arena, such as the text of the file being formatted.
  ///
  /// Instead of using this, prefer to use `push_sc` where possible
  /// with the [`sc!`] macro.
  pub fn push_str_runtime_width_computed(&mut self, item: &'a str) {
    let string_container = self.arena.alloc_string_container(item);
    self.push_item_internal(PrintItem::String(string_container));
  }

  pub fn push_force_current_line_indentation(&mut self) {
    self.push_item_internal(PrintItem::String(sc!("")))
  }

  pub fn push_space(&mut self) {
    self.push_item_internal(PrintItem::String(sc!(" ")))
  }

  /// Pushes a string that's had its width computed at compile time.
  pub fn push_sc(&mut self, item: &'a StringContainer<'a>) {
    self.push_item_internal(PrintItem::String(item))
  }

  /// Pushes a string, copying it into the arena.
  pub fn push_string(&mut self, item: String) {
    self.push_str(&item);
  }

  /// Pushes a borrowed string, copying it into the arena, and computes its width at
  /// runtime.
  ///
  /// Prefer `push_sc` with the [`sc!`] macro for text known at compile time, and
  /// `push_str_runtime_width_computed` for text that lives as long as the arena, since
  /// neither copies. Use this for other text the caller doesn't own: it avoids building
  /// a `String` only for it to be copied and thrown away.
  pub fn push_str(&mut self, item: &str) {
    let string_container = self.arena.alloc_str(item);
    self.push_item_internal(PrintItem::String(string_container));
  }

  pub fn push_condition(&mut self, condition: Condition<'a>) {
    let condition = self.arena.alloc_condition(condition);
    self.push_item_internal(PrintItem::Condition(condition));
  }

  pub(super) fn push_action(&mut self, action: &'a Action<'a>) {
    self.push_item_internal(PrintItem::Action(action));
  }

  pub fn push_info(&mut self, info: impl Into<Info>) {
    self.push_item_internal(PrintItem::Info(info.into()));
  }

  pub fn push_line_and_column(&mut self, line_and_col: LineAndColumn) {
    self.push_info(line_and_col.line);
    self.push_info(line_and_col.column);
  }

  pub fn push_anchor(&mut self, anchor: impl Into<Anchor>) {
    self.push_item_internal(PrintItem::Anchor(anchor.into()));
  }

  pub fn push_reevaluation(&mut self, condition_reevaluation: ConditionReevaluation) {
    self.push_item_internal(PrintItem::ConditionReevaluation(condition_reevaluation));
  }

  pub fn push_signal(&mut self, signal: Signal) {
    self.push_item_internal(PrintItem::Signal(signal));
  }

  /// Pushes text that was printed on its own, copying it into the arena.
  ///
  /// It needs to be printed at the start of a line at the indentation level the text was
  /// printed at (see [`PrintedText::new`](super::PrintedText::new)), which printing it with
  /// [`PrintedText::print`](super::PrintedText::print) checks.
  pub fn push_printed_text(&mut self, printed: &super::PrintedText) {
    let item = self.arena.alloc_printed_text_item(PrintedTextItem {
      text: self.arena.bump().alloc_str(printed.text()),
      indent_level: printed.indent_level(),
      end: printed.end(),
    });
    self.push_item_internal(PrintItem::PrintedText(item));
  }

  pub fn push_path(&mut self, path: PrintItemPath<'a>) {
    self.push_item_internal(PrintItem::RcPath(path))
  }

  pub fn push_optional_path(&mut self, path: Option<PrintItemPath<'a>>) {
    if let Some(path) = path {
      self.push_path(path);
    }
  }

  pub fn is_empty(&self) -> bool {
    self.first_node.is_none()
  }

  // todo: clean this up
  #[cfg(debug_assertions)]
  pub fn get_as_text(&self) -> String {
    return if let Some(first_node) = &self.first_node {
      get_items_as_text(first_node, String::from(""))
    } else {
      String::new()
    };

    fn get_items_as_text(items: PrintItemPath, indent_text: String) -> String {
      let mut text = String::new();
      for item in PrintItemsIterator::new(items) {
        match item {
          PrintItem::Signal(signal) => text.push_str(&get_line(format!("Signal::{:?}", signal), &indent_text)),
          PrintItem::Condition(condition) => {
            text.push_str(&get_line(format!("Condition: {}", condition.name), &indent_text));
            if let Some(true_path) = &condition.true_path {
              text.push_str(&get_line(String::from("  true:"), &indent_text));
              text.push_str(&get_items_as_text(true_path, format!("{}    ", indent_text)));
            }
            if let Some(false_path) = &condition.false_path {
              text.push_str(&get_line(String::from("  false:"), &indent_text));
              text.push_str(&get_items_as_text(false_path, format!("{}    ", indent_text)));
            }
          }
          PrintItem::String(str_text) => text.push_str(&get_line(format!("`{}`", str_text.text), &indent_text)),
          PrintItem::RcPath(path) => text.push_str(&get_items_as_text(path, indent_text.clone())),
          PrintItem::Anchor(Anchor::LineNumber(line_number_anchor)) => {
            text.push_str(&get_line(format!("Line number anchor: {}", line_number_anchor.name()), &indent_text))
          }
          PrintItem::Info(info) => {
            let (desc, name) = match info {
              Info::LineNumber(info) => ("Line number", info.name()),
              Info::ColumnNumber(info) => ("Column number", info.name()),
              Info::IsStartOfLine(info) => ("Is start of line", info.name()),
              Info::IndentLevel(info) => ("Indent level", info.name()),
              Info::LineStartColumnNumber(info) => ("Line start column number", info.name()),
              Info::LineStartIndentLevel(info) => ("Line start indent level", info.name()),
            };
            text.push_str(&get_line(format!("{}: {}", desc, name), &indent_text))
          }
          PrintItem::ConditionReevaluation(reevaluation) => text.push_str(&get_line(format!("Condition reevaluation: {}", reevaluation.name()), &indent_text)),
          PrintItem::Action(action) => text.push_str(&get_line(format!("Action: {}", action.name()), &indent_text)),
          PrintItem::PrintedText(printed) => text.push_str(&get_line(format!("Printed text: {:?}", printed.text), &indent_text)),
        }
      }

      return text;

      fn get_line(text: String, indent_text: &str) -> String {
        format!("{}{}\n", indent_text, text)
      }
    }
  }

  pub fn iter(&self) -> PrintItemsIterator<'a> {
    PrintItemsIterator { node: self.first_node }
  }
}

pub struct PrintItemsIterator<'a> {
  node: Option<PrintItemPath<'a>>,
}

impl<'a> PrintItemsIterator<'a> {
  pub fn new(path: PrintItemPath<'a>) -> Self {
    Self { node: Some(path) }
  }
}

impl<'a> Iterator for PrintItemsIterator<'a> {
  type Item = PrintItem<'a>;

  fn next(&mut self) -> Option<PrintItem<'a>> {
    let node = self.node.take();

    match node {
      Some(node) => {
        self.node = node.get_next();
        Some(node.get_item())
      }
      None => None,
    }
  }
}

/// Converts a value into print items allocated in an arena.
pub trait IntoPrintItems<'a> {
  fn into_print_items(self, arena: &'a Arena) -> PrintItems<'a>;
}

impl<'a> IntoPrintItems<'a> for PrintItems<'a> {
  fn into_print_items(self, _arena: &'a Arena) -> PrintItems<'a> {
    self
  }
}

impl<'a> IntoPrintItems<'a> for &'a str {
  fn into_print_items(self, arena: &'a Arena) -> PrintItems<'a> {
    let mut items = PrintItems::new(arena);
    items.push_str_runtime_width_computed(self);
    items
  }
}

impl<'a> IntoPrintItems<'a> for &'a StringContainer<'a> {
  fn into_print_items(self, arena: &'a Arena) -> PrintItems<'a> {
    let mut items = PrintItems::new(arena);
    items.push_sc(self);
    items
  }
}

impl<'a> IntoPrintItems<'a> for String {
  fn into_print_items(self, arena: &'a Arena) -> PrintItems<'a> {
    let mut items = PrintItems::new(arena);
    items.push_string(self);
    items
  }
}

impl<'a> IntoPrintItems<'a> for Condition<'a> {
  fn into_print_items(self, arena: &'a Arena) -> PrintItems<'a> {
    let mut items = PrintItems::new(arena);
    items.push_condition(self);
    items
  }
}

impl<'a> IntoPrintItems<'a> for Signal {
  fn into_print_items(self, arena: &'a Arena) -> PrintItems<'a> {
    let mut items = PrintItems::new(arena);
    items.push_signal(self);
    items
  }
}

impl<'a> IntoPrintItems<'a> for PrintItemPath<'a> {
  fn into_print_items(self, arena: &'a Arena) -> PrintItems<'a> {
    let mut items = PrintItems::new(arena);
    items.push_path(self);
    items
  }
}

impl<'a, T: IntoPrintItems<'a>> IntoPrintItems<'a> for Option<T> {
  fn into_print_items(self, arena: &'a Arena) -> PrintItems<'a> {
    match self {
      Some(value) => value.into_print_items(arena),
      None => PrintItems::new(arena),
    }
  }
}

/** Tracing */

#[cfg(feature = "tracing")]
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Trace {
  /// The relative time of the trace from the start of printing in nanoseconds.
  pub nanos: u128,
  pub print_node_id: u32,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub writer_node_id: Option<u32>,
  /// Why printing the node made the printer go back to an earlier point, if it did.
  ///
  /// The printer continues from the print node of the next trace.
  #[serde(skip_serializing_if = "Option::is_none")]
  pub jump: Option<TraceJump>,
}

/// Why the printer went back to an earlier point.
#[cfg(feature = "tracing")]
#[derive(serde::Serialize)]
#[serde(tag = "kind", content = "content", rename_all = "camelCase")]
pub enum TraceJump {
  /// The line was too long, so the printer went back to the last
  /// possible newline to write a newline there.
  NewLine,
  /// An info was printed after a condition used it before it was resolved.
  Info(TraceInfoJump),
  /// A condition was printed after another condition used its value
  /// before it was resolved.
  Condition(TraceConditionJump),
  /// A condition was re-evaluated and its value changed.
  ConditionReevaluation(TraceConditionJump),
}

#[cfg(feature = "tracing")]
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TraceInfoJump {
  pub info: TraceInfo,
  /// The value the info resolved to.
  pub value: TraceInfoValue,
}

#[cfg(feature = "tracing")]
#[derive(serde::Serialize)]
#[serde(untagged)]
pub enum TraceInfoValue {
  Number(u32),
  Bool(bool),
}

#[cfg(feature = "tracing")]
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TraceConditionJump {
  pub condition_id: u32,
  pub name: String,
  /// The value the condition resolved to.
  pub value: Option<bool>,
}

#[cfg(feature = "tracing")]
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TraceWriterNode {
  pub writer_node_id: u32,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub previous_node_id: Option<u32>,
  pub text: String,
}

#[cfg(feature = "tracing")]
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TracePrintNode {
  pub print_node_id: u32,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub next_print_node_id: Option<u32>,
  pub print_item: TracePrintItem,
}

#[cfg(feature = "tracing")]
#[derive(serde::Serialize)]
#[serde(tag = "kind", content = "content", rename_all = "camelCase")]
pub enum TracePrintItem {
  String(String),
  Condition(TraceCondition),
  Info(TraceInfo),
  Signal(Signal),
  /// Identifier to the print node.
  RcPath(u32),
  Anchor(TraceLineNumberAnchor),
  ConditionReevaluation(TraceConditionReevaluation),
  Action(TraceAction),
}

#[cfg(feature = "tracing")]
#[derive(serde::Serialize)]
#[serde(tag = "kind", content = "content", rename_all = "camelCase")]
pub enum TraceInfo {
  LineNumber(TraceInfoInner),
  ColumnNumber(TraceInfoInner),
  IsStartOfLine(TraceInfoInner),
  IndentLevel(TraceInfoInner),
  LineStartColumnNumber(TraceInfoInner),
  LineStartIndentLevel(TraceInfoInner),
}

#[cfg(feature = "tracing")]
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TraceInfoInner {
  pub info_id: u32,
  pub name: String,
}

#[cfg(feature = "tracing")]
impl TraceInfoInner {
  pub fn new(info_id: u32, name: &str) -> Self {
    Self {
      info_id,
      name: name.to_string(),
    }
  }
}

#[cfg(feature = "tracing")]
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TraceLineNumberAnchor {
  pub anchor_id: u32,
  pub name: String,
}

#[cfg(feature = "tracing")]
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TraceConditionReevaluation {
  pub condition_id: u32,
  pub name: String,
}

#[cfg(feature = "tracing")]
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TraceAction {
  pub name: String,
}

#[cfg(feature = "tracing")]
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TraceCondition {
  pub condition_id: u32,
  pub name: String,
  pub is_stored: bool,
  pub store_save_point: bool,
  #[serde(skip_serializing_if = "Option::is_none")]
  /// Identifier to the true path print node.
  pub true_path: Option<u32>,
  #[serde(skip_serializing_if = "Option::is_none")]
  /// Identifier to the false path print node.
  pub false_path: Option<u32>,
}

pub struct PrintNode<'a> {
  pub(super) next: Option<PrintItemPath<'a>>,
  pub(super) item: PrintItem<'a>,
  #[cfg(feature = "tracing")]
  pub print_node_id: u32,
}

impl<'a> PrintNode<'a> {
  fn new(item: PrintItem<'a>) -> PrintNode<'a> {
    PrintNode {
      item,
      next: None,
      #[cfg(feature = "tracing")]
      print_node_id: thread_state::next_print_node_id(),
    }
  }

  fn set_next(&mut self, new_next: Option<PrintItemPath<'a>>) {
    let past_next = mem::replace(&mut self.next, new_next);

    if let Some(past_next) = past_next
      && let Some(new_next) = new_next
    {
      new_next.get_last_next().unwrap_or(new_next).set_next(Some(past_next));
    }
  }
}

/// A fast implementation of RefCell<PrintNode> that avoids runtime checks on borrows.
pub struct PrintNodeCell<'a> {
  value: UnsafeCell<PrintNode<'a>>,
}

impl<'a> PrintNodeCell<'a> {
  pub(super) fn new(item: PrintItem<'a>) -> PrintNodeCell<'a> {
    PrintNodeCell {
      value: UnsafeCell::new(PrintNode::new(item)),
    }
  }

  #[inline]
  pub(super) fn get_item(&self) -> PrintItem<'a> {
    unsafe { (*self.value.get()).item.clone() }
  }

  #[inline]
  pub(super) fn get_next(&self) -> Option<PrintItemPath<'a>> {
    unsafe { (*self.value.get()).next }
  }

  #[inline]
  pub(super) fn set_next(&self, new_next: Option<PrintItemPath<'a>>) {
    unsafe {
      (*self.value.get()).set_next(new_next);
    }
  }

  #[inline]
  pub(super) fn get_last_next(&self) -> Option<PrintItemPath<'a>> {
    let mut current = self.get_next();
    loop {
      if let Some(last) = &current
        && let Some(next) = last.get_next()
      {
        current.replace(next);
        continue;
      }
      break;
    }

    current
  }

  #[cfg(feature = "tracing")]
  pub(super) fn get_node_id(&self) -> u32 {
    unsafe { (*self.get_node()).print_node_id }
  }

  /// Gets the node unsafely. Be careful when using this and ensure no mutation is
  /// happening during the borrow.
  #[inline]
  pub(super) unsafe fn get_node(&self) -> *mut PrintNode<'a> {
    self.value.get()
  }

  #[inline]
  pub fn take_next(self) -> Option<PrintItemPath<'a>> {
    self.value.into_inner().next.take()
  }
}

pub type PrintItemPath<'a> = &'a PrintNodeCell<'a>;

/* Print item and kinds */

/// The different items the printer could encounter.
#[derive(Clone)]
pub enum PrintItem<'a> {
  String(&'a StringContainer<'a>),
  Condition(&'a Condition<'a>),
  Signal(Signal),
  RcPath(PrintItemPath<'a>),
  Anchor(Anchor),
  Info(Info),
  ConditionReevaluation(ConditionReevaluation),
  Action(&'a Action<'a>),
  /// Text that was printed on its own (see [`PrintItems::push_printed_text`]).
  PrintedText(&'a PrintedTextItem<'a>),
}

/// Text that was printed on its own, which is written as is.
pub struct PrintedTextItem<'a> {
  pub(super) text: &'a str,
  /// The indentation level the text was printed at.
  pub(super) indent_level: u8,
  /// Where the text ended.
  pub(super) end: PrintPosition,
}

#[derive(Clone, PartialEq, Eq, Copy, Debug, serde::Serialize)]
pub enum Signal {
  /// Signal that a new line should occur based on the printer settings.
  NewLine,
  /// Signal that a tab should occur based on the printer settings.
  Tab,
  /// Signal that the current location could be a newline when
  /// exceeding the line width.
  PossibleNewLine,
  /// Signal that the current location should be a space, but
  /// could be a newline if exceeding the line width.
  SpaceOrNewLine,
  /// Expect the next character to be a newline. If it's not, force a newline.
  ExpectNewLine,
  /// Queue a start indent to be set after the next written item.
  QueueStartIndent,
  /// Signal the start of a section that should be indented.
  StartIndent,
  /// Signal the end of a section that should be indented.
  FinishIndent,
  /// Signal the start of a group of print items that have a lower precedence
  /// for being broken up with a newline for exceeding the line width.
  StartNewLineGroup,
  /// Signal the end of a newline group.
  FinishNewLineGroup,
  /// Signal that a single indent should occur based on the printer settings.
  SingleIndent,
  /// Signal to the printer that it should stop using indentation.
  StartIgnoringIndent,
  /// Signal to the printer that it should start using indentation again.
  FinishIgnoringIndent,
  /// Signal the start of a section whose indentation starts from no indentation
  /// instead of the current indentation, which can then be indented with `StartIndent`
  /// (ex. to indent relative to text written as is while ignoring the indentation).
  ///
  /// The indent levels in the section (ex. of an `IndentLevel` info) count from the
  /// start of the section, so they shouldn't be compared with the indent levels from
  /// outside of it. The column numbers are the actual columns. A `QueueStartIndent`
  /// from before the section is applied after it.
  StartResettingIndent,
  /// Signal the end of a section that reset the indentation, which restores the
  /// indentation from before. The indents and aligns started in the section must be
  /// finished first.
  FinishResettingIndent,
  /// Signal the start of a section that's aligned by the number of columns of spaces
  /// after the indentation (ex. to line up with text that isn't at an indent level).
  /// The alignment always goes after the indentation, so with tabs it's tabs then spaces.
  ///
  /// The alignment isn't part of the indent levels (ex. of an `IndentLevel` info),
  /// but it's included in the column numbers.
  StartAlign(u8),
  /// Signal the end of the most recent section that aligns.
  FinishAlign,
  /// Signal to the printer that it shouldn't print any new lines.
  StartForceNoNewLines,
  /// Signal to the printer that it should finish not printing any new lines.
  FinishForceNoNewLines,
  /// Signal that a space should occur if not trailing.
  SpaceIfNotTrailing,
  /// Signal that the current location could be a newline when exceeding the line
  /// width, but only when the current column number is more than the specified width
  /// past the column the line started at (see `conditions::if_above_width`).
  PossibleNewLineIfAboveWidth(u8),
  /// Signal that the current location could be a newline when exceeding the line
  /// width, but only when it's not at the start of the line.
  PossibleNewLineIfNotStartOfLine,
  /// Signal the start of a section that's indented when it starts at the start of
  /// the line. Finish it with `FinishConditionalIndent`.
  StartIndentIfStartOfLine,
  /// Signal the start of a section that's indented when the start of the line is
  /// indented. Finish it with `FinishConditionalIndent`.
  StartIndentIfStartOfLineIndented,
  /// Signal the start of a section that's indented when it starts at the start of
  /// the line or the start of the line is indented. Finish it with `FinishConditionalIndent`.
  StartIndentIfStartOfLineOrStartOfLineIndented,
  /// Signal the end of the most recent section that's conditionally indented, which
  /// finishes its indent when it was indented.
  FinishConditionalIndent,
}

#[derive(Clone)]
pub enum Anchor {
  LineNumber(LineNumberAnchor),
}

impl From<LineNumberAnchor> for Anchor {
  fn from(anchor: LineNumberAnchor) -> Self {
    Anchor::LineNumber(anchor)
  }
}

/// Handles updating the position of a future resolved line
/// number if the anchor changes.
#[derive(Clone)]
pub struct LineNumberAnchor {
  id: u32,
  line_number: LineNumber,
}

impl LineNumberAnchor {
  pub fn new(line_number: LineNumber) -> Self {
    Self {
      id: thread_state::next_line_number_anchor_id(),
      line_number,
    }
  }

  #[inline]
  pub fn unique_id(&self) -> u32 {
    self.id
  }

  #[inline]
  pub fn line_number_id(&self) -> u32 {
    self.line_number.id
  }

  #[inline]
  pub fn name(&self) -> &'static str {
    self.line_number.name()
  }
}

#[derive(Clone, PartialEq, Eq, Copy, Debug)]
pub enum Info {
  LineNumber(LineNumber),
  ColumnNumber(ColumnNumber),
  IsStartOfLine(IsStartOfLine),
  IndentLevel(IndentLevel),
  LineStartColumnNumber(LineStartColumnNumber),
  LineStartIndentLevel(LineStartIndentLevel),
}

impl From<LineNumber> for Info {
  fn from(info: LineNumber) -> Self {
    Info::LineNumber(info)
  }
}

impl From<ColumnNumber> for Info {
  fn from(info: ColumnNumber) -> Self {
    Info::ColumnNumber(info)
  }
}

impl From<IsStartOfLine> for Info {
  fn from(info: IsStartOfLine) -> Self {
    Info::IsStartOfLine(info)
  }
}

impl From<IndentLevel> for Info {
  fn from(info: IndentLevel) -> Self {
    Info::IndentLevel(info)
  }
}

impl From<LineStartColumnNumber> for Info {
  fn from(info: LineStartColumnNumber) -> Self {
    Info::LineStartColumnNumber(info)
  }
}

impl From<LineStartIndentLevel> for Info {
  fn from(info: LineStartIndentLevel) -> Self {
    Info::LineStartIndentLevel(info)
  }
}

/// Helper IR that holds line and column number IR.
#[derive(Clone, PartialEq, Eq, Copy, Debug)]
pub struct LineAndColumn {
  pub line: LineNumber,
  pub column: ColumnNumber,
}

impl LineAndColumn {
  pub fn new(name: &'static str) -> Self {
    Self {
      line: LineNumber::new(name),
      column: ColumnNumber::new(name),
    }
  }
}

#[derive(Clone, PartialEq, Eq, Copy, Debug)]
pub struct LineNumber {
  id: u32,
  /// Name for debugging purposes.
  #[cfg(debug_assertions)]
  name: &'static str,
}

impl LineNumber {
  pub fn new(_name: &'static str) -> Self {
    Self {
      id: thread_state::next_line_number_id(),
      #[cfg(debug_assertions)]
      name: _name,
    }
  }

  #[inline]
  pub fn unique_id(&self) -> u32 {
    self.id
  }

  #[inline]
  pub fn name(&self) -> &'static str {
    #[cfg(debug_assertions)]
    return self.name;
    #[cfg(not(debug_assertions))]
    return "line_number";
  }
}

#[derive(Clone, PartialEq, Eq, Copy, Debug)]
pub struct ColumnNumber {
  id: u32,
  /// Name for debugging purposes.
  #[cfg(debug_assertions)]
  name: &'static str,
}

impl ColumnNumber {
  pub fn new(_name: &'static str) -> Self {
    Self {
      id: thread_state::next_column_number_id(),
      #[cfg(debug_assertions)]
      name: _name,
    }
  }

  #[inline]
  pub fn unique_id(&self) -> u32 {
    self.id
  }

  #[inline]
  pub fn name(&self) -> &'static str {
    #[cfg(debug_assertions)]
    return self.name;
    #[cfg(not(debug_assertions))]
    return "column_number";
  }
}

#[derive(Clone, PartialEq, Eq, Copy, Debug)]
pub struct IsStartOfLine {
  id: u32,
  /// Name for debugging purposes.
  #[cfg(debug_assertions)]
  name: &'static str,
}

impl IsStartOfLine {
  pub fn new(_name: &'static str) -> Self {
    Self {
      id: thread_state::next_is_start_of_line_id(),
      #[cfg(debug_assertions)]
      name: _name,
    }
  }

  #[inline]
  pub fn unique_id(&self) -> u32 {
    self.id
  }

  #[inline]
  pub fn name(&self) -> &'static str {
    #[cfg(debug_assertions)]
    return self.name;
    #[cfg(not(debug_assertions))]
    return "is_start_of_line";
  }
}

#[derive(Clone, PartialEq, Eq, Copy, Debug)]
pub struct LineStartColumnNumber {
  id: u32,
  /// Name for debugging purposes.
  #[cfg(debug_assertions)]
  name: &'static str,
}

impl LineStartColumnNumber {
  pub fn new(_name: &'static str) -> Self {
    Self {
      id: thread_state::next_line_start_column_number_id(),
      #[cfg(debug_assertions)]
      name: _name,
    }
  }

  #[inline]
  pub fn unique_id(&self) -> u32 {
    self.id
  }

  #[inline]
  pub fn name(&self) -> &'static str {
    #[cfg(debug_assertions)]
    return self.name;
    #[cfg(not(debug_assertions))]
    return "line_start_column_number";
  }
}

#[derive(Clone, PartialEq, Eq, Copy, Debug)]
pub struct IndentLevel {
  id: u32,
  /// Name for debugging purposes.
  #[cfg(debug_assertions)]
  name: &'static str,
}

impl IndentLevel {
  pub fn new(_name: &'static str) -> Self {
    Self {
      id: thread_state::next_indent_level_id(),
      #[cfg(debug_assertions)]
      name: _name,
    }
  }

  #[inline]
  pub fn unique_id(&self) -> u32 {
    self.id
  }

  #[inline]
  pub fn name(&self) -> &'static str {
    #[cfg(debug_assertions)]
    return self.name;
    #[cfg(not(debug_assertions))]
    return "indent_level";
  }
}

#[derive(Clone, PartialEq, Eq, Copy, Debug)]
pub struct LineStartIndentLevel {
  id: u32,
  /// Name for debugging purposes.
  #[cfg(debug_assertions)]
  name: &'static str,
}

impl LineStartIndentLevel {
  pub fn new(_name: &'static str) -> Self {
    Self {
      id: thread_state::next_line_start_indent_level_id(),
      #[cfg(debug_assertions)]
      name: _name,
    }
  }

  #[inline]
  pub fn unique_id(&self) -> u32 {
    self.id
  }

  #[inline]
  pub fn name(&self) -> &'static str {
    #[cfg(debug_assertions)]
    return self.name;
    #[cfg(not(debug_assertions))]
    return "line_start_indent_level";
  }
}

/// Used to re-evaluate a condition.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct ConditionReevaluation {
  pub(crate) condition_reevaluation_id: u32,
  pub(crate) condition_id: u32,
  /// Name for debugging purposes.
  #[cfg(debug_assertions)]
  name: &'static str,
}

impl ConditionReevaluation {
  pub(crate) fn new(_name: &'static str, condition_id: u32) -> Self {
    ConditionReevaluation {
      condition_reevaluation_id: thread_state::next_condition_reevaluation_id(),
      condition_id,
      #[cfg(debug_assertions)]
      name: _name,
    }
  }

  pub fn name(&self) -> &'static str {
    #[cfg(debug_assertions)]
    return self.name;
    #[cfg(not(debug_assertions))]
    return "condition_reevaluation";
  }
}

/// Conditionally print items based on a condition.
///
/// These conditions are extremely flexible and can even be resolved based on
/// information found later on in the file.
#[derive(Clone)]
pub struct Condition<'a> {
  /// Unique identifier.
  ///
  /// Once the condition is stored, this has `STORED_CONDITION_ID_BIT` set and the
  /// other bits are its index among the stored conditions, so the printer can keep
  /// what the stored conditions resolved to in vectors instead of hash maps.
  id: u32,
  /// Name for debugging purposes.
  #[cfg(debug_assertions)]
  name: &'static str,
  /// If a reference has been created for the condition via `create_reference()`. If so, the printer
  /// will store the condition and it will be retrievable via a condition resolver.
  pub(super) is_stored: bool,
  pub(super) store_save_point: bool,
  /// If what's printed when the condition isn't resolved yet is the same as when it's false.
  pub(super) is_unknown_same_as_false: bool,
  /// The condition to resolve.
  pub(super) condition: ConditionResolver<'a>,
  /// The items to print when the condition is true.
  pub(super) true_path: Option<PrintItemPath<'a>>,
  /// The items to print when the condition is false or undefined (not yet resolved).
  pub(super) false_path: Option<PrintItemPath<'a>>,
}

impl<'a> Condition<'a> {
  pub fn new(name: &'static str, properties: ConditionProperties<'a>) -> Self {
    Self::new_internal(name, properties)
  }

  pub fn new_true() -> Self {
    Self::new_internal(
      "trueCondition",
      ConditionProperties {
        condition: condition_resolvers::true_resolver(),
        true_path: None,
        false_path: None,
      },
    )
  }

  pub fn new_false() -> Self {
    Self::new_internal(
      "falseCondition",
      ConditionProperties {
        condition: condition_resolvers::false_resolver(),
        true_path: None,
        false_path: None,
      },
    )
  }

  fn new_internal(_name: &'static str, properties: ConditionProperties<'a>) -> Self {
    Self {
      id: thread_state::next_condition_id(),
      is_stored: false,
      store_save_point: false,
      is_unknown_same_as_false: false,
      #[cfg(debug_assertions)]
      name: _name,
      condition: properties.condition,
      true_path: properties.true_path.and_then(|x| x.first_node),
      false_path: properties.false_path.and_then(|x| x.first_node),
    }
  }

  #[inline]
  pub fn unique_id(&self) -> u32 {
    self.id
  }

  #[inline]
  pub fn name(&self) -> &'static str {
    #[cfg(debug_assertions)]
    return self.name;
    #[cfg(not(debug_assertions))]
    return "condition";
  }

  #[inline]
  pub fn true_path(&self) -> &Option<PrintItemPath<'a>> {
    &self.true_path
  }

  #[inline]
  pub fn false_path(&self) -> &Option<PrintItemPath<'a>> {
    &self.false_path
  }

  #[inline]
  pub(super) fn resolve(&self, context: &mut ConditionResolverContext) -> Option<bool> {
    self.condition.resolve(context)
  }

  pub fn create_reference(&mut self) -> ConditionReference {
    ConditionReference::new(self.name(), self.store())
  }

  pub fn create_reevaluation(&mut self) -> ConditionReevaluation {
    self.store_save_point = true;
    ConditionReevaluation::new(self.name(), self.store())
  }

  /// Says that what's printed when the condition isn't resolved yet is the same as when it's
  /// false, including by the conditions using its value. When it looked ahead and turns out to be
  /// false, the printer then doesn't go back to print the same thing again.
  ///
  /// This is only needed when the condition has a reference, since the printer already doesn't
  /// go back to a condition without one when it takes the same path as before.
  pub fn set_unknown_same_as_false(&mut self) {
    self.is_unknown_same_as_false = true;
  }

  /// Marks the condition as stored, giving it a stored condition id the first time, and returns its id.
  fn store(&mut self) -> u32 {
    if !self.is_stored {
      self.is_stored = true;
      self.id = STORED_CONDITION_ID_BIT | thread_state::next_stored_condition_id();
    }
    self.id
  }
}

#[derive(Clone, PartialEq, Eq, Copy, Debug)]
pub struct ConditionReference {
  #[cfg(debug_assertions)]
  pub(super) name: &'static str,
  pub(super) id: u32,
}

impl ConditionReference {
  pub(super) fn new(_name: &'static str, id: u32) -> ConditionReference {
    ConditionReference {
      #[cfg(debug_assertions)]
      name: _name,
      id,
    }
  }

  #[inline]
  pub(super) fn name(&self) -> &'static str {
    #[cfg(debug_assertions)]
    return self.name;
    #[cfg(not(debug_assertions))]
    return "conditionRef";
  }

  /// Creates a condition resolver that checks the value of the condition this references.
  ///
  /// This doesn't allocate in the arena.
  pub fn create_resolver<'a>(&self, _arena: &'a Arena) -> ConditionResolver<'a> {
    ConditionResolver::from_kind(ConditionResolverKind::ResolvedCondition(*self))
  }
}

/// Set in the id of a stored condition. The other bits are its index among the stored conditions.
const STORED_CONDITION_ID_BIT: u32 = 1 << 31;

/// Gets the index among the stored conditions from the id of a stored condition.
#[inline]
pub(super) fn stored_condition_index(condition_id: u32) -> u32 {
  debug_assert!(condition_id & STORED_CONDITION_ID_BIT != 0, "the condition isn't stored");
  condition_id & !STORED_CONDITION_ID_BIT
}

/// Properties for the condition.
pub struct ConditionProperties<'a> {
  /// The condition to resolve.
  pub condition: ConditionResolver<'a>,
  /// The items to print when the condition is true.
  pub true_path: Option<PrintItems<'a>>,
  /// The items to print when the condition is false or undefined (not yet resolved).
  pub false_path: Option<PrintItems<'a>>,
}

/// Runs when the printer reaches it (see `actions::action`).
pub struct Action<'a> {
  /// Name for debugging purposes.
  #[cfg(debug_assertions)]
  name: &'static str,
  action: &'a dyn Fn(&mut ConditionResolverContext),
}

impl<'a> Action<'a> {
  pub(super) fn new(_name: &'static str, action: &'a dyn Fn(&mut ConditionResolverContext)) -> Self {
    Self {
      #[cfg(debug_assertions)]
      name: _name,
      action,
    }
  }

  #[inline]
  pub fn name(&self) -> &'static str {
    #[cfg(debug_assertions)]
    return self.name;
    #[cfg(not(debug_assertions))]
    return "action";
  }

  #[inline]
  pub(super) fn run(&self, context: &mut ConditionResolverContext) {
    (self.action)(context)
  }
}

/// Resolves a condition.
///
/// Create one with a function allocated in an arena with [`Arena::alloc_resolver`],
/// or use one of the built-in ones in `condition_resolvers` (or
/// [`ConditionReference::create_resolver`]), which the printer resolves without
/// calling a function.
#[derive(Clone, Copy)]
pub struct ConditionResolver<'a>(ConditionResolverKind<'a>);

#[derive(Clone, Copy)]
pub(super) enum ConditionResolverKind<'a> {
  True,
  False,
  IsStartOfLine,
  IsNotStartOfLine,
  IsStartOfLineIndented,
  IsStartOfLineOrIsStartOfLineIndented,
  IsColumnNumberAtLineStart,
  IsForcingNoNewLines,
  /// See `conditions::if_above_width`.
  IsAboveWidth(u8),
  ResolvedCondition(ConditionReference),
  IsOnDifferentLine(LineNumber),
  IsMultipleLines(LineNumber, LineNumber),
  IsHanging(LineStartIndentLevel, Option<LineStartIndentLevel>),
  Custom(&'a dyn Fn(&mut ConditionResolverContext) -> Option<bool>),
}

impl<'a> ConditionResolver<'a> {
  #[inline]
  pub(super) const fn from_kind(kind: ConditionResolverKind<'a>) -> Self {
    Self(kind)
  }

  /// Resolves the condition, returning `None` when it's not yet known.
  #[inline]
  pub fn resolve(&self, context: &mut ConditionResolverContext) -> Option<bool> {
    use ConditionResolverKind::*;
    match self.0 {
      True => Some(true),
      False => Some(false),
      IsStartOfLine => Some(context.writer_info.is_start_of_line()),
      IsNotStartOfLine => Some(!context.writer_info.is_start_of_line()),
      IsStartOfLineIndented => Some(context.writer_info.is_start_of_line_indented()),
      IsStartOfLineOrIsStartOfLineIndented => Some(context.writer_info.is_start_of_line_indented() || context.writer_info.is_start_of_line()),
      IsColumnNumberAtLineStart => Some(context.writer_info.is_column_number_at_line_start()),
      IsForcingNoNewLines => Some(context.is_forcing_no_newlines()),
      IsAboveWidth(width) => {
        let writer_info = &context.writer_info;
        let first_indent_col = writer_info.line_start_column_number() + (width as u32);
        Some(writer_info.column_number > first_indent_col)
      }
      ResolvedCondition(condition_reference) => context.resolved_condition(&condition_reference),
      IsOnDifferentLine(line_number) => condition_helpers::is_on_different_line(context, line_number),
      IsMultipleLines(start_ln, end_ln) => condition_helpers::is_multiple_lines(context, start_ln, end_ln),
      IsHanging(start_lsil, end_lsil) => condition_helpers::is_hanging(context, start_lsil, end_lsil),
      Custom(resolver) => resolver(context),
    }
  }
}

impl<'a> From<&'a dyn Fn(&mut ConditionResolverContext) -> Option<bool>> for ConditionResolver<'a> {
  fn from(resolver: &'a dyn Fn(&mut ConditionResolverContext) -> Option<bool>) -> Self {
    Self(ConditionResolverKind::Custom(resolver))
  }
}

/// Context used when resolving a condition.
pub struct ConditionResolverContext<'a, 'b> {
  printer: &'a mut Printer<'b>,
  /// Gets the writer info at the condition's location.
  pub writer_info: WriterInfo,
}

impl<'a, 'b> ConditionResolverContext<'a, 'b> {
  pub(super) fn new(printer: &'a mut Printer<'b>, writer_info: WriterInfo) -> Self {
    ConditionResolverContext { printer, writer_info }
  }

  /// Gets if a condition was true, false, or returns None when not yet resolved.
  /// A condition reference can be retrieved by calling the `create_reference()` on a condition.
  pub fn resolved_condition(&mut self, condition_reference: &ConditionReference) -> Option<bool> {
    self.printer.resolved_condition(condition_reference)
  }

  /// Gets a resolved line and column.
  pub fn resolved_line_and_column(&mut self, line_and_column: LineAndColumn) -> Option<(u32, u32)> {
    let line = self.printer.resolved_line_number(line_and_column.line)?;
    let column = self.printer.resolved_column_number(line_and_column.column)?;
    Some((line, column))
  }

  /// Gets the line number or returns None when not yet resolved.
  pub fn resolved_line_number(&mut self, line_number: LineNumber) -> Option<u32> {
    self.printer.resolved_line_number(line_number)
  }

  /// Gets the column number or returns None when not yet resolved.
  pub fn resolved_column_number(&mut self, column_number: ColumnNumber) -> Option<u32> {
    self.printer.resolved_column_number(column_number)
  }

  /// Gets if the info is at the start of the line or returns None when not yet resolved.
  pub fn resolved_is_start_of_line(&mut self, is_start_of_line: IsStartOfLine) -> Option<bool> {
    self.printer.resolved_is_start_of_line(is_start_of_line)
  }

  /// Gets if the indent level at this info or returns None when not yet resolved.
  pub fn resolved_indent_level(&mut self, indent_level: IndentLevel) -> Option<u8> {
    self.printer.resolved_indent_level(indent_level)
  }

  /// Gets the column number at the start of the line this info appears or returns None when not yet resolved.
  pub fn resolved_line_start_column_number(&mut self, line_start_column_number: LineStartColumnNumber) -> Option<u32> {
    self.printer.resolved_line_start_column_number(line_start_column_number)
  }

  /// Gets the indent level at the start of the line this info appears or returns None when not yet resolved.
  pub fn resolved_line_start_indent_level(&mut self, line_start_indent_level: LineStartIndentLevel) -> Option<u8> {
    self.printer.resolved_line_start_indent_level(line_start_indent_level)
  }

  /// Clears the line and column from being stored.
  pub fn clear_line_and_column(&mut self, lc: LineAndColumn) {
    self.clear_info(lc.line);
    self.clear_info(lc.column);
  }

  /// Clears the info from being stored.
  pub fn clear_info(&mut self, info: impl Into<Info>) {
    self.printer.clear_info(info.into())
  }

  /// Moves an already resolved line number by `delta` lines.
  ///
  /// Use this instead of clearing when the text the line number refers to has only moved up or down
  /// the page, so that it stays correct relative to everything around it.
  pub fn shift_line_number(&mut self, info: LineNumber, delta: isize) {
    self.printer.shift_line_number(info, delta)
  }

  /// Gets the maximum width of a line.
  pub fn max_width(&self) -> u32 {
    self.printer.max_width()
  }

  /// Runs `f` without the printer going back to this condition once the infos and conditions
  /// it gets that aren't resolved yet are resolved.
  ///
  /// This is for a condition that's re-evaluated after them (see `Condition::create_reevaluation`),
  /// which only goes back when its value changes, so it can assume a value until then.
  pub fn without_looking_ahead<T>(&mut self, f: impl FnOnce(&mut Self) -> T) -> T {
    let was_not_looking_ahead = self.printer.replace_is_not_looking_ahead(true);
    let result = f(self);
    self.printer.replace_is_not_looking_ahead(was_not_looking_ahead);
    result
  }

  /// Gets the line number when it's resolved, without looking ahead to it when it isn't.
  pub fn peek_line_number(&self, line_number: LineNumber) -> Option<u32> {
    self.printer.peek_line_number(line_number)
  }

  /// Sets the line number to a value that was worked out before (ex. when the text it
  /// refers to is printed at the same position again).
  pub fn set_line_number(&mut self, line_number: LineNumber, value: u32) {
    self.printer.set_line_number(line_number, value)
  }

  /// Gets if the printer is currently forcing no newlines.
  pub fn is_forcing_no_newlines(&self) -> bool {
    self.printer.is_forcing_no_newlines()
  }
}

/// Creates a static [`StringContainer`](crate::formatting::StringContainer) at compile time
/// for a printable ASCII string, suitable for passing to
/// [`PrintItems::push_sc`](crate::formatting::PrintItems::push_sc).
///
/// ```
/// use dprint_core::formatting::Arena;
/// use dprint_core::formatting::PrintItems;
/// use dprint_core::formatting::sc;
///
/// let arena = Arena::new();
/// let mut items = PrintItems::new(&arena);
/// items.push_sc(sc!("async"));
/// ```
///
/// Non-printable-ASCII characters fail at compile time:
///
/// ```compile_fail
/// use dprint_core::formatting::sc;
///
/// let _ = sc!("é");
/// ```
///
/// ```compile_fail
/// use dprint_core::formatting::sc;
///
/// let _ = sc!("\n");
/// ```
///
/// Non-constant strings fail at compile time:
///
/// ```compile_fail
/// use dprint_core::formatting::sc;
///
/// let text = String::from("async");
/// let _ = sc!(text.as_str());
/// ```
#[macro_export]
macro_rules! sc {
  ($value:expr) => {{
    // a const item (rather than an inline `const { ... }`) is evaluated even in
    // uninstantiated generic functions, so invalid strings always fail to compile
    const STRING_CONTAINER: $crate::formatting::StringContainer<'static> = $crate::formatting::StringContainer::new_printable_ascii($value);
    &STRING_CONTAINER
  }};
}

pub use crate::sc;

/// A container that holds the string's value and character count.
#[derive(Clone)]
pub struct StringContainer<'a> {
  /// The string value.
  pub text: &'a str,
  /// The cached character count.
  /// It is much faster to cache this than to recompute it all the time.
  pub(super) char_count: u32,
}

impl<'a> StringContainer<'a> {
  /// Creates a new string container.
  pub fn new(text: &'a str) -> Self {
    // fast path: every printable ascii character (0x20..=0x7e) has a width of one
    let char_count = if is_printable_ascii(text.as_bytes()) {
      text.len() as u32
    } else {
      unicode_width::UnicodeWidthStr::width(text) as u32
    };
    Self { text, char_count }
  }

  /// Creates a new string container from a printable ASCII string (`0x20..=0x7e`).
  ///
  /// Panics if `text` contains any character outside printable ASCII or is longer
  /// than `u32::MAX` bytes. Prefer the [`sc!`] macro so the value is evaluated at
  /// compile time.
  pub const fn new_printable_ascii(text: &'a str) -> Self {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
      assert!(
        matches!(bytes[i], 0x20..=0x7e),
        "Unsupported character. Only printable ASCII characters (0x20..=0x7e) are known to have a Unicode width of 1."
      );
      i += 1;
    }
    assert!(bytes.len() as u64 <= u32::MAX as u64, "String length exceeds u32::MAX.");
    Self {
      text,
      char_count: bytes.len() as u32,
    }
  }

  /// Used by the `dprint-core-macros` crate; callers should use [`sc!`] instead
  /// because the character count is pre-computed.
  #[doc(hidden)]
  pub const fn proc_macro_new_with_char_count(text: &'a str, char_count: u32) -> Self {
    Self { text, char_count }
  }
}

/// Whether every byte is printable ascii (0x20..=0x7e), checked eight bytes at a time.
#[inline]
fn is_printable_ascii(bytes: &[u8]) -> bool {
  const HIGH: u64 = 0x8080_8080_8080_8080;
  // with the high bits clear, adding 0x60 sets a byte's high bit when it's at
  // least 0x20, and adding 0x01 sets it when it's 0x7f, without carrying
  #[inline(always)]
  fn is_printable_word(word: u64) -> bool {
    word & HIGH == 0 && (word.wrapping_add(0x6060_6060_6060_6060) & !word.wrapping_add(0x0101_0101_0101_0101) & HIGH) == HIGH
  }
  let len = bytes.len();
  if len < 8 {
    return bytes.iter().all(|b| b.wrapping_sub(0x20) < 0x5f);
  }
  let mut index = 0;
  while index + 8 <= len {
    if !is_printable_word(u64::from_le_bytes(bytes[index..index + 8].try_into().unwrap())) {
      return false;
    }
    index += 8;
  }
  // the last bytes are checked within the eight that end the text
  index == len || is_printable_word(u64::from_le_bytes(bytes[len - 8..].try_into().unwrap()))
}

/// Information about a certain location being printed.
#[derive(Clone, Debug)]
pub struct WriterInfo {
  pub line_number: u32,
  pub column_number: u32,
  pub indent_level: u8,
  pub line_start_indent_level: u8,
  /// The columns of spaces after the indentation that the line started with.
  pub line_start_align_columns: u32,
  pub indent_width: u8,
  pub expect_newline_next: bool,
}

impl WriterInfo {
  /// Gets if the current column number equals the line start column number
  /// or if a newline is expected next.
  pub fn is_start_of_line(&self) -> bool {
    self.expect_newline_next || self.is_column_number_at_line_start()
  }

  /// Gets if the start of the line is indented.
  pub fn is_start_of_line_indented(&self) -> bool {
    self.line_start_indent_level > self.indent_level
  }

  /// Gets if the current column number is at the line start column number.
  pub fn is_column_number_at_line_start(&self) -> bool {
    self.column_number == self.line_start_column_number()
  }

  pub fn line_start_column_number(&self) -> u32 {
    (self.line_start_indent_level as u32) * (self.indent_width as u32) + self.line_start_align_columns
  }

  /// Gets the line and column number.
  pub fn line_and_column(&self) -> (u32, u32) {
    (self.line_number, self.column_number)
  }
}

#[cfg(test)]
mod test {
  use super::StringContainer;
  use super::is_printable_ascii;

  #[test]
  fn is_printable_ascii_checks_every_byte() {
    let scalar = |bytes: &[u8]| bytes.iter().all(|b| b.wrapping_sub(0x20) < 0x5f);
    // every byte value at every position of texts up to two words long, within printable text
    for len in 1..=17 {
      for position in 0..len {
        for byte in 0..=u8::MAX {
          let mut bytes = vec![b'a'; len];
          bytes[position] = byte;
          assert_eq!(is_printable_ascii(&bytes), scalar(&bytes), "{bytes:?}");
        }
      }
    }
    assert!(is_printable_ascii(b""));
  }

  #[test]
  fn string_container_ascii_width_matches_unicode_width() {
    let width = |text: &str| unicode_width::UnicodeWidthStr::width(text) as u32;
    let ascii = (0u8..=0x7f).map(|b| (b as char).to_string()).collect::<Vec<_>>();
    for a in &ascii {
      assert_eq!(StringContainer::new(a).char_count, width(a), "{:?}", a);
      for b in &ascii {
        let text = format!("{}{}", a, b);
        assert_eq!(StringContainer::new(&text).char_count, width(&text), "{:?}", text);
      }
    }
    for text in ["", "const a = 5;", "a\u{1F600}b", "\u{4E2D}\u{6587}", "e\u{301}", "tab\tafter"] {
      assert_eq!(StringContainer::new(text).char_count, width(text), "{:?}", text);
    }
  }

  #[test]
  fn sc_macro_creates_static_string_container() {
    const CONST_TEXT: &str = "const_text";
    const CONST_SC: &StringContainer<'static> = crate::formatting::sc!("const_sc");
    static STATIC_SC: &StringContainer<'static> = crate::sc!("static_sc");

    let empty = crate::sc!("");
    assert_eq!(empty.text, "");
    assert_eq!(empty.char_count, 0);

    let raw = crate::formatting::sc!(r"a\b");
    assert_eq!(raw.text, r"a\b");
    assert_eq!(raw.char_count, 3);

    let concatenated = crate::sc!(concat!("foo", "bar"));
    assert_eq!(concatenated.text, "foobar");
    assert_eq!(concatenated.char_count, 6);

    let from_const = crate::sc!(CONST_TEXT);
    assert_eq!(from_const.text, "const_text");
    assert_eq!(from_const.char_count, 10);

    assert_eq!(CONST_SC.text, "const_sc");
    assert_eq!(CONST_SC.char_count, 8);
    assert_eq!(STATIC_SC.text, "static_sc");
    assert_eq!(STATIC_SC.char_count, 9);

    let all_printable = crate::sc!(" !\"#$%&'()*+,-./0123456789:;<=>?@ABCDEFGHIJKLMNOPQRSTUVWXYZ[\\]^_`abcdefghijklmnopqrstuvwxyz{|}~");
    assert_eq!(all_printable.char_count, StringContainer::new(all_printable.text).char_count);
    assert_eq!(all_printable.char_count, 95);
  }

  #[test]
  fn new_printable_ascii_validates_every_ascii_byte() {
    for byte in 0u8..=0x7f {
      let text = String::from(byte as char);
      let result = std::panic::catch_unwind(|| StringContainer::new_printable_ascii(&text));
      if matches!(byte, 0x20..=0x7e) {
        let sc = result.unwrap_or_else(|_| panic!("expected printable ascii byte {byte:#x} to succeed"));
        assert_eq!(sc.text, text);
        assert_eq!(sc.char_count, 1);
      } else {
        assert!(result.is_err(), "expected control byte {byte:#x} to panic");
      }
    }
    for non_ascii in ["é", "a\u{1F600}b", "\u{4E2D}\u{6587}", "e\u{301}"] {
      assert!(
        std::panic::catch_unwind(|| StringContainer::new_printable_ascii(non_ascii)).is_err(),
        "expected {non_ascii:?} to panic"
      );
    }
  }
}
