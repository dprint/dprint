use super::super::Arena;
use super::super::condition_resolvers;
use super::super::print_items::*;
use super::InfoRegion;

pub fn surround_with_new_lines(item: PrintItems<'_>) -> PrintItems<'_> {
  if item.is_empty() {
    return item;
  }

  let mut items = PrintItems::new(item.arena());
  items.push_signal(Signal::NewLine);
  items.extend(item);
  items.push_signal(Signal::NewLine);
  items
}

pub fn with_indent(item: PrintItems<'_>) -> PrintItems<'_> {
  with_indent_times(item, 1)
}

pub fn with_queued_indent(item: PrintItems<'_>) -> PrintItems<'_> {
  if item.is_empty() {
    return item;
  }

  let mut items = PrintItems::new(item.arena());
  items.push_signal(Signal::QueueStartIndent);
  items.extend(item);
  items.push_signal(Signal::FinishIndent);
  items
}

pub fn with_indent_times(item: PrintItems<'_>, times: u32) -> PrintItems<'_> {
  if item.is_empty() {
    return item;
  }

  let mut items = PrintItems::new(item.arena());
  for _ in 0..times {
    items.push_signal(Signal::StartIndent);
  }
  items.extend(item);
  for _ in 0..times {
    items.push_signal(Signal::FinishIndent);
  }
  items
}

/// Indents the items when they start at the start of the line.
///
/// This prints the same as `conditions::indent_if_start_of_line`, but with signals
/// instead of a condition, which is faster to print.
pub fn indented_if_start_of_line(items: PrintItems<'_>) -> PrintItems<'_> {
  with_conditional_indent(Signal::StartIndentIfStartOfLine, items)
}

/// Indents the items when the start of the line they start on is indented.
///
/// This prints the same as `conditions::with_indent_if_start_of_line_indented`, but
/// with signals instead of a condition, which is faster to print.
pub fn indented_if_start_of_line_indented(items: PrintItems<'_>) -> PrintItems<'_> {
  with_conditional_indent(Signal::StartIndentIfStartOfLineIndented, items)
}

/// Indents the items when they start at the start of the line or the start of the
/// line they start on is indented.
///
/// This prints the same as `conditions::indent_if_start_of_line_or_start_of_line_indented`,
/// but with signals instead of a condition, which is faster to print.
pub fn indented_if_start_of_line_or_start_of_line_indented(items: PrintItems<'_>) -> PrintItems<'_> {
  with_conditional_indent(Signal::StartIndentIfStartOfLineOrStartOfLineIndented, items)
}

/// Generates the items with the indentation starting from no indentation
/// instead of the current indentation.
pub fn with_reset_indent(item: PrintItems<'_>) -> PrintItems<'_> {
  if item.is_empty() {
    return item;
  }

  let mut items = PrintItems::new(item.arena());
  items.push_signal(Signal::StartResettingIndent);
  items.extend(item);
  items.push_signal(Signal::FinishResettingIndent);
  items
}

/// Generates the items aligned by the number of columns of spaces after the indentation.
pub fn with_align(item: PrintItems<'_>, columns: u8) -> PrintItems<'_> {
  if item.is_empty() || columns == 0 {
    return item;
  }

  let mut items = PrintItems::new(item.arena());
  items.push_signal(Signal::StartAlign(columns));
  items.extend(item);
  items.push_signal(Signal::FinishAlign);
  items
}

pub fn with_no_new_lines(item: PrintItems<'_>) -> PrintItems<'_> {
  if item.is_empty() {
    return item;
  }

  let mut items = PrintItems::new(item.arena());
  items.push_signal(Signal::StartForceNoNewLines);
  items.extend(item);
  items.push_signal(Signal::FinishForceNoNewLines);
  items
}

pub fn new_line_group(item: PrintItems<'_>) -> PrintItems<'_> {
  if item.is_empty() {
    return item;
  }

  let mut items = PrintItems::new(item.arena());
  items.push_signal(Signal::StartNewLineGroup);
  items.extend(item);
  items.push_signal(Signal::FinishNewLineGroup);
  items
}

/// Generates IR from a string as is and ignores its indent.
///
/// The text isn't copied, so it needs to live as long as the arena. Allocate text
/// that doesn't in the arena (ex. `arena.bump().alloc_str(&text)`).
pub fn gen_from_raw_string<'a>(arena: &'a Arena, text: &'a str) -> PrintItems<'a> {
  gen_from_raw_string_lines(arena, text, gen_from_string_line)
}

/// Generates IR from a string trimming the end of each line and ignores its indent.
pub fn gen_from_raw_string_trim_line_ends<'a>(arena: &'a Arena, text: &'a str) -> PrintItems<'a> {
  gen_from_raw_string_lines(arena, text, |arena, line_text| gen_from_string_line(arena, line_text.trim_end()))
}

fn gen_from_raw_string_lines<'a>(arena: &'a Arena, text: &'a str, gen_line: impl Fn(&'a Arena, &'a str) -> PrintItems<'a>) -> PrintItems<'a> {
  let has_newline = text.contains('\n');
  let mut items = PrintItems::new(arena);
  if has_newline {
    items.push_signal(Signal::StartIgnoringIndent);
    items.extend(gen_string_lines(arena, text, gen_line));
    items.push_signal(Signal::FinishIgnoringIndent);
  } else {
    items.extend(gen_line(arena, text));
  }
  items
}

/// Generates IR from a string to a series of PrintItems.
///
/// The text isn't copied, so it needs to live as long as the arena. Allocate text
/// that doesn't in the arena (ex. `arena.bump().alloc_str(&text)`).
pub fn gen_from_string<'a>(arena: &'a Arena, text: &'a str) -> PrintItems<'a> {
  gen_string_lines(arena, text, gen_from_string_line)
}

/// Generates IR from a string to a series of PrintItems trimming the end of each line for whitespace.
pub fn gen_from_string_trim_line_ends<'a>(arena: &'a Arena, text: &'a str) -> PrintItems<'a> {
  gen_string_lines(arena, text, |arena, line_text| gen_from_string_line(arena, line_text.trim_end()))
}

fn gen_string_lines<'a>(arena: &'a Arena, text: &'a str, gen_line: impl Fn(&'a Arena, &'a str) -> PrintItems<'a>) -> PrintItems<'a> {
  let mut items = PrintItems::new(arena);

  for (i, line) in text.lines().enumerate() {
    if i > 0 {
      items.push_signal(Signal::NewLine);
    }

    items.extend(gen_line(arena, line));
  }

  // using .lines() will remove the last line, so add it back if it exists
  if text.ends_with('\n') {
    items.push_signal(Signal::NewLine)
  }

  items
}

fn gen_from_string_line<'a>(arena: &'a Arena, line: &'a str) -> PrintItems<'a> {
  let mut items = PrintItems::new(arena);
  push_string_line(&mut items, line);
  items
}

fn push_string_line<'a>(items: &mut PrintItems<'a>, line: &'a str) {
  for (i, part) in line.split('\t').enumerate() {
    if i > 0 {
      items.push_signal(Signal::Tab);
    }
    if !part.is_empty() {
      items.push_str_runtime_width_computed(part);
    }
  }
}

/// Surrounds the items with newlines and indentation if its on multiple lines.
/// Note: This currently inserts a possible newline at the start, but that might change or be made
/// conditional in the future.
pub fn surround_with_newlines_indented_if_multi_line(inner_items: PrintItems<'_>, indent_width: u8) -> PrintItems<'_> {
  if inner_items.is_empty() {
    return inner_items;
  }

  let arena = inner_items.arena();
  let mut items = PrintItems::new(arena);
  let start_name = "surroundWithNewLinesIndentedIfMultiLineStart";
  let start_ln = LineNumber::new(start_name);
  let end_ln = LineNumber::new("surroundWithNewLinesIndentedIfMultiLineEnd");
  let inner_items = inner_items.into_rc_path();

  let region = InfoRegion::new(arena);
  region.add(end_ln);
  items.push_info(start_ln);
  items.extend(region.gen_start(arena));
  let mut condition = Condition::new(
    "newlineIfMultiLine",
    ConditionProperties {
      true_path: Some(surround_with_new_lines(with_indent(inner_items.into_print_items(arena)))),
      false_path: Some({
        let mut items = PrintItems::new(arena);
        items.push_signal(Signal::PossibleNewLineIfAboveWidth(indent_width));
        items.extend(inner_items.into_print_items(arena));
        items
      }),
      condition: condition_resolvers::is_multiple_lines(start_ln, end_ln),
    },
  );
  let condition_reevaluation = condition.create_reevaluation();
  // nothing else uses it, so it's only printed again when it's multi-line
  condition.set_unknown_same_as_false();
  items.push_condition(condition);
  items.push_info(end_ln);
  items.extend(region.gen_end(arena));
  items.push_reevaluation(condition_reevaluation);

  items
}

/// Generates IR from the provided text to a JS-like comment line (ex. `// some text`)
///
/// The text is the text after the `//` and isn't copied, so it needs to live as long as the arena.
pub fn gen_js_like_comment_line<'a>(arena: &'a Arena, text: &'a str, force_space_after_slashes: bool) -> PrintItems<'a> {
  const DOUBLE_SLASH: StringContainer = StringContainer::proc_macro_new_with_char_count("//", 2);

  // the slashes are 1 byte each, so it's ok to index by them
  let non_slash_index = text.find(|c| c != '/').unwrap_or(text.len());
  let slashes = &text[..non_slash_index];
  let skip_space = force_space_after_slashes && text[non_slash_index..].starts_with(' ');
  let comment_text = text[if skip_space { non_slash_index + 1 } else { non_slash_index }..].trim_end();

  let mut items = PrintItems::new(arena);
  items.push_sc(&DOUBLE_SLASH);
  if !slashes.is_empty() {
    items.push_str_runtime_width_computed(slashes);
  }
  if !comment_text.is_empty() {
    if force_space_after_slashes {
      items.push_space();
    }
    push_string_line(&mut items, comment_text);
  }
  items.push_signal(Signal::ExpectNewLine);
  with_no_new_lines(items)
}

/// Generates IR from the provided text to a JS-like comment block (ex. `/** some text */`)
///
/// The text is the text between the `/*` and `*/` and isn't copied, so it needs to live as long as the arena.
pub fn gen_js_like_comment_block<'a>(arena: &'a Arena, text: &'a str) -> PrintItems<'a> {
  // need to do this manually in dprint-core since no access to the proc macro
  const LEADING_STAR_SLASH: StringContainer = StringContainer::proc_macro_new_with_char_count("/*", 2);
  const TRAILING_STAR_SLASH: StringContainer = StringContainer::proc_macro_new_with_char_count("*/", 2);

  let mut items = PrintItems::new(arena);
  let add_ignore_indent = text.contains('\n');
  let last_line_trailing_whitespace = get_last_line_trailing_whitespace(text);

  items.push_sc(&LEADING_STAR_SLASH);
  if add_ignore_indent {
    items.push_signal(Signal::StartIgnoringIndent);
  }
  items.extend(gen_from_string_trim_line_ends(arena, text));

  // add back the last line's trailing whitespace
  if !last_line_trailing_whitespace.is_empty() {
    items.extend(gen_from_raw_string(arena, last_line_trailing_whitespace));
  }

  if add_ignore_indent {
    items.push_signal(Signal::FinishIgnoringIndent);
  }
  items.push_sc(&TRAILING_STAR_SLASH);

  return items;

  fn get_last_line_trailing_whitespace(text: &str) -> &str {
    let end_text = &text[text.trim_end().len()..];
    if let Some(last_index) = end_text.rfind('\n') {
      &end_text[last_index + 1..]
    } else {
      end_text
    }
  }
}

/// Gets if the provided text has the provided searching text in it (ex. "dprint-ignore").
pub fn text_has_dprint_ignore(text: &str, searching_text: &str) -> bool {
  // check every occurrence because an earlier one may be part of another word
  text.match_indices(searching_text).any(|(pos, _)| {
    let char_before = text[..pos].chars().next_back();
    let char_after = text[pos + searching_text.len()..].chars().next();
    !char_before.is_some_and(char::is_alphanumeric) && !char_after.is_some_and(char::is_alphanumeric)
  })
}

fn with_conditional_indent(start_signal: Signal, item: PrintItems<'_>) -> PrintItems<'_> {
  if item.is_empty() {
    return item;
  }

  let mut items = PrintItems::new(item.arena());
  items.push_signal(start_signal);
  items.extend(item);
  items.push_signal(Signal::FinishConditionalIndent);
  items
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn text_has_dprint_ignore_checks_word_boundaries() {
    assert!(text_has_dprint_ignore("dprint-ignore", "dprint-ignore"));
    assert!(text_has_dprint_ignore("// dprint-ignore: reason", "dprint-ignore"));
    assert!(!text_has_dprint_ignore("adprint-ignore", "dprint-ignore"));
    assert!(!text_has_dprint_ignore("dprint-ignorea", "dprint-ignore"));
    assert!(!text_has_dprint_ignore("other", "dprint-ignore"));
  }

  #[test]
  fn text_has_dprint_ignore_non_ascii_char_before() {
    assert!(!text_has_dprint_ignore("cafédprint-ignore", "dprint-ignore"));
    assert!(text_has_dprint_ignore("café dprint-ignore", "dprint-ignore"));
  }

  #[test]
  fn text_has_dprint_ignore_later_occurrence() {
    assert!(text_has_dprint_ignore("adprint-ignore dprint-ignore", "dprint-ignore"));
  }
}
