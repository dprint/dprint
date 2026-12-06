use super::writer::PrintPosition;
use super::*;

/// Options for printing the print items.
pub struct PrintOptions {
  /// The width the printer will attempt to keep the line under.
  pub max_width: u32,
  /// The number of columns to count when indenting or using a tab.
  pub indent_width: u8,
  /// Whether to use tabs for indenting.
  pub use_tabs: bool,
  /// The newline character to use when doing a new line.
  pub new_line_text: &'static str,
  /// The number of bytes to reserve for the output text up front, which avoids
  /// growing it while printing.
  ///
  /// The formatted text is usually about as long as the text being formatted, so pass
  /// its length plus a little (ex. `text.len() + text.len() / 16`), or `0` when unknown.
  pub output_capacity: usize,
}

impl PrintOptions {
  pub(super) fn to_printer_options(&self) -> PrinterOptions {
    PrinterOptions {
      indent_width: self.indent_width,
      max_width: self.max_width,
      use_tabs: self.use_tabs,
      new_line_text: self.new_line_text,
      output_capacity: self.output_capacity,
      #[cfg(feature = "tracing")]
      enable_tracing: false,
    }
  }
}

/// Creates the print items with the provided closure and prints them out as a string.
///
/// Use [`Arena::new`] and [`print`] instead when the print items need to borrow data
/// that's created outside the closure, such as the text of the file being formatted,
/// or use [`ArenaPool::create_arena`] to reuse the memory of the arena between formats.
pub fn format(get_print_items: impl for<'a> FnOnce(&'a Arena) -> PrintItems<'a>, options: PrintOptions) -> String {
  let arena = Arena::new();
  let print_items = get_print_items(&arena);
  print(print_items, options)
}

/// Prints out the print items using the provided options.
pub fn print(print_items: PrintItems, options: PrintOptions) -> String {
  Printer::new(print_items.arena(), print_items.first_node, options.to_printer_options()).print()
}

/// Text printed in parts, each from its own print items, which allows freeing the print
/// items of a part (ex. by resetting their arena) before generating the next one.
///
/// The text starts at the start of a line at an indentation level, and each part
/// continues from where the previous part ended as if it were printed along with it.
/// The text can then be inserted into other print items with
/// [`PrintItems::push_printed_text`].
///
/// ```ignore
/// let mut printed = PrintedText::new(0, text.len());
/// let mut arena = Arena::new();
/// for statement in statements {
///   printed.print(generate(&arena, statement), &options)?;
///   arena.reset();
/// }
/// let text = printed.into_text();
/// ```
pub struct PrintedText {
  text: String,
  indent_level: u8,
  end: PrintPosition,
}

impl PrintedText {
  /// Creates empty text that starts at the start of a line at the indentation level,
  /// reserving the capacity for the text up front.
  pub fn new(indent_level: u8, capacity: usize) -> Self {
    Self {
      text: String::with_capacity(capacity),
      indent_level,
      end: PrintPosition::line_start(indent_level),
    }
  }

  /// Prints the print items as the next part of the text.
  ///
  /// The print items are printed at the indentation level of the text, so they need to
  /// finish the indentation they start.
  ///
  /// This errors when the part might not print the same as it would along with the
  /// other parts, in which case the text needs to be printed at once instead:
  ///
  /// - A condition looked ahead at something that isn't in the part.
  /// - It writes on the line the previous part ended on, where the printer might have gone
  ///   back to a possible new line in the previous part.
  /// - Printed text in it (see [`PrintItems::push_printed_text`]) isn't at the start of
  ///   a line at the indentation level it was printed at, or the printer would go back
  ///   to before it or would look ahead past it.
  ///
  /// The text can't be used once this errors.
  pub fn print(&mut self, print_items: PrintItems, options: &PrintOptions) -> Result<(), PrintPartError> {
    let mut printer_options = options.to_printer_options();
    // the part is printed after the text
    printer_options.output_capacity = 0;
    Printer::new(print_items.arena(), print_items.first_node, printer_options).print_part(&mut self.text, self.indent_level, &mut self.end)
  }

  /// Gets the text that was printed so far.
  pub fn text(&self) -> &str {
    &self.text
  }

  /// Gets the text, which ends with the space that's written once something is written
  /// after it on the line, if any.
  pub fn into_text(mut self) -> String {
    if self.end.pending_space {
      self.text.push(' ');
    }
    self.text
  }

  pub(super) fn indent_level(&self) -> u8 {
    self.indent_level
  }

  pub(super) fn end(&self) -> PrintPosition {
    self.end
  }
}

/// The reason a part of [`PrintedText`] might not print the same as when printing the
/// text at once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PrintPartError(pub(super) &'static str);

impl std::fmt::Display for PrintPartError {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.write_str(self.0)
  }
}

impl std::error::Error for PrintPartError {}

#[cfg(feature = "tracing")]
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TracingResult {
  pub traces: Vec<Trace>,
  pub writer_nodes: Vec<TraceWriterNode>,
  pub print_nodes: Vec<TracePrintNode>,
}

/// Gets trace information for analysis purposes.
#[cfg(feature = "tracing")]
pub fn trace_printing(print_items: PrintItems, options: PrintOptions) -> TracingResult {
  {
    let tracing_result = Printer::new(print_items.arena(), print_items.first_node, {
      let mut printer_options = options.to_printer_options();
      printer_options.enable_tracing = true;
      printer_options
    })
    .print_for_tracing();

    TracingResult {
      traces: tracing_result.traces,
      writer_nodes: tracing_result
        .writer_nodes
        .into_iter()
        .map(|node| {
          let mut text = String::new();
          node.item.push_text(&mut text, options.indent_width, options.use_tabs, options.new_line_text);
          TraceWriterNode {
            writer_node_id: node.graph_node_id,
            previous_node_id: node.previous.map(|n| n.graph_node_id),
            text,
          }
        })
        .collect(),
      print_nodes: super::get_trace_print_nodes(print_items.first_node),
    }
  }
}

#[cfg(test)]
mod test {
  use crate::formatting::LineNumber;

  use super::super::Arena;
  use super::super::IntoPrintItems;
  use super::super::PrintItems;
  use super::super::Signal;
  use super::super::conditions;
  use super::super::ir_helpers::with_indent;
  use super::PrintOptions;
  use super::PrintPartError;
  use super::PrintedText;
  use super::format;

  #[test]
  fn test_format_in_format() {
    assert_eq!(
      format(
        |arena| {
          let mut items = PrintItems::new(arena);
          assert_eq!(LineNumber::new("").unique_id(), 0);
          assert_eq!(LineNumber::new("").unique_id(), 1);
          assert_eq!(LineNumber::new("").unique_id(), 2);
          items.push_str_runtime_width_computed("test");
          items.push_string(format(
            |arena| {
              // It's important that these start incrementing from
              // 0 when formatting within a format because these
              // are stored as resolved within the printer using
              // a vector and the id is the index
              assert_eq!(LineNumber::new("").unique_id(), 0);
              assert_eq!(LineNumber::new("").unique_id(), 1);
              "test".into_print_items(arena)
            },
            get_print_options(),
          ));
          // now ensure it goes back to where it left off
          assert_eq!(LineNumber::new("").unique_id(), 3);
          items
        },
        get_print_options(),
      ),
      "testtest"
    );
  }

  #[test]
  fn test_reset_indent() {
    use super::super::Signal;

    assert_eq!(
      format(
        |arena| {
          let mut items = PrintItems::new(arena);
          items.push_signal(Signal::StartIndent);
          items.push_str_runtime_width_computed("a");
          items.push_signal(Signal::NewLine);
          items.push_signal(Signal::StartIgnoringIndent);
          items.push_str_runtime_width_computed("    b");
          items.push_signal(Signal::FinishIgnoringIndent);
          // indent relative to the text written as is
          items.push_signal(Signal::StartResettingIndent);
          items.push_signal(Signal::StartIndent);
          items.push_signal(Signal::StartIndent);
          items.push_signal(Signal::StartIndent);
          items.push_signal(Signal::NewLine);
          items.push_str_runtime_width_computed("c");
          items.push_signal(Signal::FinishIndent);
          items.push_signal(Signal::FinishIndent);
          items.push_signal(Signal::FinishIndent);
          items.push_signal(Signal::FinishResettingIndent);
          items.push_signal(Signal::NewLine);
          items.push_str_runtime_width_computed("d");
          items.push_signal(Signal::FinishIndent);
          items
        },
        get_print_options(),
      ),
      "  a\n    b\n      c\n  d"
    );
  }

  #[test]
  fn should_reserve_the_output_capacity() {
    let text = format(
      |arena| {
        let mut items = PrintItems::new(arena);
        items.push_str_runtime_width_computed("test");
        items
      },
      PrintOptions {
        output_capacity: 100,
        ..get_print_options()
      },
    );
    assert_eq!(text, "test");
    assert!(text.capacity() >= 100);
  }

  #[test]
  fn should_print_in_parts_like_at_once() {
    fn gen_statement<'a>(arena: &'a Arena, text: &'static str, is_first: bool) -> PrintItems<'a> {
      let mut items = PrintItems::new(arena);
      if !is_first {
        items.push_signal(Signal::NewLine);
      }
      items.push_str_runtime_width_computed(text);
      items.push_signal(Signal::SpaceIfNotTrailing);
      items
    }

    let texts = ["a;", "b;", "c;"];
    let expected = format(
      |arena| {
        let mut items = PrintItems::new(arena);
        for (i, text) in texts.iter().enumerate() {
          items.extend(gen_statement(arena, text, i == 0));
        }
        with_indent(items)
      },
      get_print_options(),
    );
    assert_eq!(expected, "  a;\n  b;\n  c; ");

    let mut printed = PrintedText::new(1, 0);
    let mut arena = Arena::new();
    for (i, text) in texts.iter().enumerate() {
      printed.print(gen_statement(&arena, text, i == 0), &get_print_options()).unwrap();
      arena.reset();
    }
    // the space isn't written until something is written after it
    assert_eq!(printed.text(), "  a;\n  b;\n  c;");
    assert_eq!(printed.into_text(), expected);
  }

  #[test]
  fn should_insert_printed_text() {
    let mut body = PrintedText::new(1, 0);
    for (i, text) in ["a;", "b;"].into_iter().enumerate() {
      let arena = Arena::new();
      let mut items = PrintItems::new(&arena);
      if i > 0 {
        items.push_signal(Signal::NewLine);
      }
      items.push_str_runtime_width_computed(text);
      body.print(items, &get_print_options()).unwrap();
    }

    let arena = Arena::new();
    let mut items = PrintItems::new(&arena);
    let end_ln = LineNumber::new("end");
    items.push_str_runtime_width_computed("{");
    items.push_signal(Signal::NewLine);
    items.extend(with_indent(printed_text_items(&arena, &body)));
    items.push_signal(Signal::NewLine);
    items.push_str_runtime_width_computed("}");
    items.push_info(end_ln);
    // looks back at the line the printed text ended the outer print on
    items.push_condition(conditions::if_true(
      "isFourthLine",
      arena.alloc_resolver(move |context| Some(context.resolved_line_number(end_ln)? == 3)),
      ";".into_print_items(&arena),
    ));
    assert_eq!(print_part(items).unwrap(), "{\n  a;\n  b;\n};");
  }

  #[test]
  fn should_error_when_printed_text_is_not_at_its_indentation() {
    let body = print_part_text(1, "a;");
    let arena = Arena::new();
    assert_eq!(
      print_part(printed_text_items(&arena, &body)).unwrap_err().to_string(),
      "printed text wasn't at the start of a line at the indentation level it was printed at"
    );

    let mut items = PrintItems::new(&arena);
    items.push_str_runtime_width_computed("{");
    items.extend(with_indent(printed_text_items(&arena, &body)));
    assert_eq!(
      print_part(items).unwrap_err().to_string(),
      "printed text wasn't at the start of a line at the indentation level it was printed at"
    );
  }

  #[test]
  fn should_error_when_looking_ahead_past_printed_text() {
    let body = print_part_text(0, "a;");
    let arena = Arena::new();
    let end_ln = LineNumber::new("end");
    let mut items = PrintItems::new(&arena);
    items.push_condition(conditions::if_true(
      "isMultiLine",
      arena.alloc_resolver(move |context| Some(context.resolved_line_number(end_ln)? > 0)),
      "x".into_print_items(&arena),
    ));
    items.push_printed_text(&body);
    items.push_info(end_ln);
    assert_eq!(
      print_part(items).unwrap_err().to_string(),
      "printed text was after something that might change once it's printed"
    );
  }

  #[test]
  fn should_error_when_going_back_to_before_printed_text() {
    let body = print_part_text(0, "a;");
    let arena = Arena::new();
    let is_printed: &std::cell::Cell<bool> = arena.bump().alloc(std::cell::Cell::new(false));
    let mut items = PrintItems::new(&arena);
    let mut condition = conditions::if_true("isPrinted", arena.alloc_resolver(move |_| Some(is_printed.get())), "x".into_print_items(&arena));
    let reevaluation = condition.create_reevaluation();
    items.push_condition(condition);
    items.push_printed_text(&body);
    items.push_condition(conditions::if_true(
      "setPrinted",
      arena.alloc_resolver(move |_| {
        is_printed.set(true);
        Some(false)
      }),
      "".into_print_items(&arena),
    ));
    // goes back to the condition since it changed
    items.push_reevaluation(reevaluation);
    assert_eq!(print_part(items).unwrap_err().to_string(), "the printer went back to before printed text");
  }

  #[test]
  fn should_go_back_to_right_after_empty_printed_text() {
    let body = PrintedText::new(0, 0);
    let arena = Arena::new();
    let mut items = PrintItems::new(&arena);
    items.push_printed_text(&body);
    items.push_signal(Signal::PossibleNewLine);
    items.push_str_runtime_width_computed("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
    assert_eq!(print_part(items).unwrap(), "\naaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
  }

  #[test]
  fn should_error_when_a_part_looks_ahead_at_another_part() {
    let arena = Arena::new();
    let end_ln = LineNumber::new("end");
    let mut items = PrintItems::new(&arena);
    items.push_condition(conditions::if_true(
      "isMultiLine",
      arena.alloc_resolver(move |context| Some(context.resolved_line_number(end_ln)? > 0)),
      "x".into_print_items(&arena),
    ));
    assert_eq!(
      print_part(items).unwrap_err().to_string(),
      "a condition looked ahead at something that isn't in the part"
    );
  }

  #[test]
  fn should_error_when_a_part_writes_on_the_line_the_previous_part_ended_on() {
    let arena = Arena::new();
    let mut printed = print_part_text(0, "a;");
    let mut items = PrintItems::new(&arena);
    items.push_str_runtime_width_computed(" b;");
    assert_eq!(
      printed.print(items, &get_print_options()).unwrap_err().to_string(),
      "a part wrote on the line the text before it ended on"
    );

    // fine after a new line
    let mut printed = print_part_text(0, "a;");
    let mut items = PrintItems::new(&arena);
    items.push_signal(Signal::NewLine);
    items.push_str_runtime_width_computed("b;");
    printed.print(items, &get_print_options()).unwrap();
    assert_eq!(printed.into_text(), "a;\nb;");
  }

  fn print_part_text(indent_level: u8, text: &'static str) -> PrintedText {
    let arena = Arena::new();
    let mut items = PrintItems::new(&arena);
    items.push_str_runtime_width_computed(text);
    let mut printed = PrintedText::new(indent_level, 0);
    printed.print(items, &get_print_options()).unwrap();
    printed
  }

  fn printed_text_items<'a>(arena: &'a Arena, printed: &PrintedText) -> PrintItems<'a> {
    let mut items = PrintItems::new(arena);
    items.push_printed_text(printed);
    items
  }

  fn print_part(items: PrintItems) -> Result<String, PrintPartError> {
    let mut printed = PrintedText::new(0, 0);
    printed.print(items, &get_print_options())?;
    Ok(printed.into_text())
  }

  fn get_print_options() -> PrintOptions {
    PrintOptions {
      max_width: 40,
      indent_width: 2,
      use_tabs: false,
      new_line_text: "\n",
      output_capacity: 0,
    }
  }
}
