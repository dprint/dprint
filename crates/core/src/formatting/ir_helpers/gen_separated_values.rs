use std::cell::Cell;
use std::cell::RefCell;

use crate::formatting::condition_helpers;

use super::super::Arena;
use super::super::condition_resolvers;
use super::super::conditions::*;
use super::super::ir_helpers;
use super::super::print_items::*;

pub struct GenSeparatedValuesOptions<'a> {
  pub prefer_hanging: bool,
  pub force_use_new_lines: bool,
  /// The maximum number of consecutive blank lines to keep between values
  /// when multi-line, based on their `lines_span`. Use `0` to not keep any.
  pub max_blank_lines: u32,
  pub indent_width: u8,
  pub single_line_options: SingleLineOptions<'a>,
  pub multi_line_options: MultiLineOptions<'a>,
  /// Forces a possible newline at the start when there are values.
  /// If this isn't used, then a possible newline won't happen when
  /// the value is below the line
  pub force_possible_newline_at_start: bool,
}

pub enum BoolOrCondition<'a> {
  Bool(bool),
  Condition(ConditionResolver<'a>),
}

pub struct SingleLineOptions<'a> {
  pub space_at_start: bool,
  pub space_at_end: bool,
  pub separator: PrintItems<'a>,
}

impl<'a> SingleLineOptions<'a> {
  pub fn separated_same_line(separator: PrintItems<'a>) -> Self {
    SingleLineOptions {
      space_at_start: false,
      space_at_end: false,
      separator,
    }
  }

  pub fn same_line_maybe_space_separated(arena: &'a Arena) -> Self {
    Self::separated_same_line(Signal::SpaceOrNewLine.into_print_items(arena))
  }

  pub fn separated_line_starting_with_space(arena: &'a Arena) -> Self {
    SingleLineOptions {
      space_at_start: true,
      space_at_end: false,
      separator: Signal::SpaceOrNewLine.into_print_items(arena),
    }
  }

  pub fn surrounded_line(arena: &'a Arena) -> Self {
    SingleLineOptions {
      space_at_start: true,
      space_at_end: true,
      separator: Signal::SpaceOrNewLine.into_print_items(arena),
    }
  }
}

pub struct MultiLineOptions<'a> {
  pub newline_at_start: bool,
  pub newline_at_end: bool,
  pub with_indent: bool,
  pub with_hanging_indent: BoolOrCondition<'a>,
  /// Whether to maintain the line breaks between the values based on their `lines_span`
  /// when multi-line, or when hanging because of `prefer_hanging`.
  pub maintain_line_breaks: bool,
  /// When maintaining the line breaks and multi-line, whether a value goes on a new line
  /// when the value before it is on a single line based on its `lines_span`, but is
  /// printed on multiple lines.
  pub newline_after_value_made_multi_line: bool,
}

impl MultiLineOptions<'_> {
  pub fn new_line_start() -> Self {
    // todo: rename: newlinestarewithindent
    MultiLineOptions {
      newline_at_start: true,
      newline_at_end: false,
      with_indent: true,
      with_hanging_indent: BoolOrCondition::Bool(false),
      maintain_line_breaks: false,
      newline_after_value_made_multi_line: false,
    }
  }

  pub fn surround_newlines_indented() -> Self {
    MultiLineOptions {
      newline_at_start: true,
      newline_at_end: true,
      with_indent: true,
      with_hanging_indent: BoolOrCondition::Bool(false),
      maintain_line_breaks: false,
      newline_after_value_made_multi_line: false,
    }
  }

  pub fn same_line_start_hanging_indent() -> Self {
    MultiLineOptions {
      newline_at_start: false,
      newline_at_end: false,
      with_indent: false,
      with_hanging_indent: BoolOrCondition::Bool(true),
      maintain_line_breaks: false,
      newline_after_value_made_multi_line: false,
    }
  }

  pub fn same_line_no_indent() -> Self {
    MultiLineOptions {
      newline_at_start: false,
      newline_at_end: false,
      with_indent: false,
      with_hanging_indent: BoolOrCondition::Bool(false),
      maintain_line_breaks: false,
      newline_after_value_made_multi_line: false,
    }
  }

  pub fn maintain_line_breaks() -> Self {
    MultiLineOptions {
      newline_at_start: false,
      newline_at_end: false,
      with_indent: false,
      with_hanging_indent: BoolOrCondition::Bool(false),
      maintain_line_breaks: true,
      newline_after_value_made_multi_line: false,
    }
  }
}

#[derive(Clone, Copy, Debug)]
pub struct LinesSpan {
  pub start_line: usize,
  pub end_line: usize,
}

pub struct GeneratedValue<'a> {
  pub items: PrintItems<'a>,
  pub lines_span: Option<LinesSpan>,
  /// Whether this value is allowed to start on the same line as the
  /// previous token and finish on the same line as the next token
  /// when multi-line.
  pub allow_inline_multi_line: bool,
  /// Whether this node is allowed to start on the same line as the
  /// previous token and finish on the same line as the next token
  /// when it is single line. In other words, it being on a single line
  /// won't trigger all the values to be multi-line.
  pub allow_inline_single_line: bool,
  /// Whether this value is already known to be written over more than one line.
  ///
  /// Set this when it can be told without printing the value — say because it holds a string that
  /// spans lines, or a collection the author had already broken up. It saves the values being
  /// printed on the assumption that they fit on one line, only for that to turn out wrong and the
  /// work to be done again, which for values nested inside one another repeats at every level.
  ///
  /// `false` means only that it isn't known in advance, not that the value is on a single line, so
  /// leaving it `false` is always safe.
  pub is_known_multi_line: bool,
}

impl<'a> GeneratedValue<'a> {
  /// Use this when you don't care about blank lines.
  pub fn from_items(items: PrintItems<'a>) -> GeneratedValue<'a> {
    GeneratedValue {
      items,
      lines_span: None,
      allow_inline_multi_line: false,
      allow_inline_single_line: false,
      is_known_multi_line: false,
    }
  }
}

pub struct GenSeparatedValuesResult<'a> {
  pub items: PrintItems<'a>,
  pub is_multi_line_condition_ref: ConditionReference,
}

/// The value datas, which are in the arena so the condition resolvers can reference them.
type ValueDatas<'a> = &'a RefCell<bumpalo::collections::Vec<'a, GeneratedValueData>>;

struct GeneratedValueData {
  is_start_of_line: IsStartOfLine,
  line_number: LineNumber,
  allow_inline_multi_line: bool,
  allow_inline_single_line: bool,
  is_known_multi_line: bool,
}

/// Generates the separated values.
///
/// The values can be returned in any collection with a known length, such as a
/// `Vec` allocated in the arena (ex. `bumpalo::collections::Vec::new_in(arena.bump())`).
pub fn gen_separated_values<'a, TValues>(
  generated_values: impl FnOnce(&ConditionReference) -> TValues,
  opts: GenSeparatedValuesOptions<'a>,
) -> GenSeparatedValuesResult<'a>
where
  TValues: IntoIterator<Item = GeneratedValue<'a>>,
  TValues::IntoIter: ExactSizeIterator,
{
  let arena = opts.single_line_options.separator.arena();
  let indent_width = opts.indent_width;
  let multi_line_options = opts.multi_line_options;
  // whether it's multi-line when that's known without printing
  let known_is_multi_line = if opts.force_use_new_lines {
    Some(true)
  } else if opts.prefer_hanging && !multi_line_options.newline_at_start {
    Some(false)
  } else {
    None
  };
  let start_cn = ColumnNumber::new("startSeparatedValues");
  let start_lscn = LineStartColumnNumber::new("startSeparatedValues");
  let start_ln = LineNumber::new("startSeparatedValues");
  let end_ln = LineNumber::new("endSeparatedValues");
  // the newline and indent of the multi-line path aren't used when the values start on their own line
  let uses_is_start_standalone_line = match known_is_multi_line {
    Some(is_multi_line) => is_multi_line && (multi_line_options.newline_at_start || multi_line_options.with_indent || multi_line_options.newline_at_end),
    None => true,
  };
  let mut is_start_standalone_line = uses_is_start_standalone_line.then(|| get_is_start_standalone_line(arena, start_cn, start_lscn));
  let is_start_standalone_line_ref = is_start_standalone_line.as_mut().map(|condition| condition.create_reference());
  let value_datas: Option<ValueDatas<'a>> = known_is_multi_line
    .is_none()
    .then(|| &*arena.bump().alloc(RefCell::new(bumpalo::collections::Vec::new_in(arena.bump()))));
  let mut is_multi_line_condition = match (known_is_multi_line, value_datas, is_start_standalone_line_ref) {
    (Some(true), _, _) => Condition::new_true(),
    (Some(false), _, _) => Condition::new_false(),
    (None, Some(value_datas), Some(is_start_standalone_line_ref)) => {
      if opts.prefer_hanging {
        get_is_multi_line_for_hanging(arena, value_datas, is_start_standalone_line_ref)
      } else {
        get_is_multi_line_for_multi_line(arena, start_ln, value_datas, is_start_standalone_line_ref, end_ln)
      }
    }
    (None, _, _) => unreachable!(),
  };
  let is_multi_line_condition_ref = is_multi_line_condition.create_reference();
  let is_multi_line = known_is_multi_line.is_none().then(|| is_multi_line_condition_ref.create_resolver(arena));

  // the infos about the values are only needed by the conditions that work out if it's multi-line,
  // or that maintain the line breaks between the values, and are kept correct when the values move
  // (it's not used when it turns out there aren't enough values for that)
  let region = match known_is_multi_line {
    None => true,
    Some(is_multi_line) => is_multi_line && multi_line_options.maintain_line_breaks,
  }
  .then(|| {
    let region = ir_helpers::InfoRegion::new(arena);
    region.add(end_ln);
    region
  });

  // the items before the values are allocated before generating the values, so that the printer
  // goes through memory in about the order it was allocated, which is noticeably faster to print
  let mut start_info_items = PrintItems::new(arena);
  if is_start_standalone_line.is_some() {
    start_info_items.push_info(start_cn);
    start_info_items.push_info(start_lscn);
    if known_is_multi_line.is_none() {
      start_info_items.push_info(start_ln);
    }
  }
  let region_start_items = region.as_ref().map(|region| region.gen_start(arena));
  let mut start_condition_items = PrintItems::new(arena);
  if let Some(is_start_standalone_line) = is_start_standalone_line {
    start_condition_items.push_condition(is_start_standalone_line);
  }
  // this is done before knowing if there are values for the same reason
  let is_multi_line_reevaluation = known_is_multi_line.is_none().then(|| is_multi_line_condition.create_reevaluation());
  start_condition_items.push_condition(is_multi_line_condition);

  let generated_values = (generated_values)(
    &is_multi_line_condition_ref, // need to use a sized value it seems...
  )
  .into_iter();
  let values_count = generated_values.len();
  let has_values = values_count > 0;
  let region = region.filter(|_| match known_is_multi_line {
    None => has_values,
    Some(_) => values_count > 1,
  });

  let mut items = start_info_items;
  if region.is_some()
    && let Some(region_start_items) = region_start_items
  {
    items.extend(region_start_items);
  }
  items.extend(start_condition_items);

  let inner_gen_result = inner_gen(
    generated_values,
    known_is_multi_line,
    is_multi_line,
    is_multi_line_condition_ref,
    opts.single_line_options.separator,
    &multi_line_options,
    opts.prefer_hanging,
    opts.max_blank_lines,
    value_datas,
    region,
  );
  let multi_line_items = |generated_values_items: PrintItems<'a>| {
    let mut items = PrintItems::new(arena);
    if multi_line_options.newline_at_start {
      items.push_signal(Signal::NewLine);
    }
    if multi_line_options.with_indent {
      items.push_signal(Signal::StartIndent);
    }
    items.extend(generated_values_items);
    if multi_line_options.with_indent {
      items.push_signal(Signal::FinishIndent);
    }
    if multi_line_options.newline_at_end {
      items.push_signal(Signal::NewLine);
    }
    items
  };
  let single_line_items = |generated_values_items: PrintItems<'a>| {
    let mut items = PrintItems::new(arena);
    let has_start_space = opts.single_line_options.space_at_start;
    if has_start_space {
      items.push_signal(Signal::SpaceIfNotTrailing);
      items.push_signal(Signal::PossibleNewLine);
    }
    if has_values && multi_line_options.newline_at_start {
      // place this after the space so the first item will start on a newline when there is a newline here
      items.push_condition(if_above_width(
        if opts.force_possible_newline_at_start {
          0
        } else {
          indent_width + if has_start_space { 1 } else { 0 }
        },
        Signal::PossibleNewLine.into_print_items(arena),
      ));
    }
    items.extend(generated_values_items);
    if opts.single_line_options.space_at_end {
      items.push_space();
    }
    items
  };
  let gen_multi_line = |generated_values_items: Option<PrintItemPath<'a>>| {
    match is_start_standalone_line_ref {
      Some(is_start_standalone_line_ref) => if_true_or(
        "newLineIndentedIfNotStandalone",
        arena.alloc_resolver(move |context| Some(!context.resolved_condition(&is_start_standalone_line_ref)?)),
        multi_line_items(generated_values_items.into_print_items(arena)),
        generated_values_items.into_print_items(arena),
      )
      .into_print_items(arena),
      // both paths are the same
      None => generated_values_items.into_print_items(arena),
    }
  };

  match known_is_multi_line {
    Some(true) => match is_start_standalone_line_ref {
      Some(_) => items.extend(gen_multi_line(inner_gen_result.into_rc_path())),
      None => items.extend(inner_gen_result),
    },
    Some(false) => items.extend(single_line_items(inner_gen_result)),
    // it's never multi-line without values, but it isn't resolved until the end
    // is, which is printed the same as when it's single-line
    None if !has_values => items.extend(single_line_items(inner_gen_result)),
    None => {
      let generated_values_items = inner_gen_result.into_rc_path();
      items.push_condition(Condition::new(
        "multiLineOrHanging",
        ConditionProperties {
          condition: is_multi_line.unwrap(),
          true_path: Some(gen_multi_line(generated_values_items)),
          false_path: Some(single_line_items(generated_values_items.into_print_items(arena))),
        },
      ));
    }
  }

  if known_is_multi_line.is_none() || region.is_some() {
    items.push_info(end_ln);
  }
  if let Some(region) = &region {
    items.extend(region.gen_end(arena));
  }
  // re-evaluating isn't needed when there are no values, where it's always single-line
  if let Some(is_multi_line_reevaluation) = is_multi_line_reevaluation.filter(|_| has_values) {
    items.push_reevaluation(is_multi_line_reevaluation);
  }

  return GenSeparatedValuesResult {
    items,
    is_multi_line_condition_ref,
  };

  #[allow(clippy::too_many_arguments)]
  fn inner_gen<'a>(
    generated_values: impl ExactSizeIterator<Item = GeneratedValue<'a>>,
    known_is_multi_line: Option<bool>,
    is_multi_line: Option<ConditionResolver<'a>>,
    is_multi_line_ref: ConditionReference,
    single_line_separator: PrintItems<'a>,
    multi_line_options: &MultiLineOptions<'a>,
    prefer_hanging: bool,
    max_blank_lines: u32,
    value_datas: Option<ValueDatas<'a>>,
    region: Option<ir_helpers::InfoRegion<'a>>,
  ) -> PrintItems<'a> {
    let arena = single_line_separator.arena();
    let mut items = PrintItems::new(arena);
    let values_count = generated_values.len();
    if let Some(value_datas) = value_datas {
      value_datas.borrow_mut().reserve(values_count);
    }
    if let Some(region) = &region {
      region.reserve(values_count * 3);
    }
    let single_line_separator = single_line_separator.into_rc_path();
    let mut last_lines_span: Option<LinesSpan> = None;
    let maintain_line_breaks = multi_line_options.maintain_line_breaks;
    let mut had_newline = false;
    let first_line_number = LineNumber::new("firstValue");
    let mut last_line_start_indent_level = None;
    let mut last_line_number = first_line_number;

    for (i, generated_value) in generated_values.enumerate() {
      let start_line_number = if i == 0 { first_line_number } else { LineNumber::new("value") };
      let start_is_start_of_line = IsStartOfLine::new("value");
      let start_line_start_indent_level = LineStartIndentLevel::new("value");
      if let Some(value_datas) = value_datas {
        value_datas.borrow_mut().push(GeneratedValueData {
          line_number: start_line_number,
          is_start_of_line: start_is_start_of_line,
          allow_inline_multi_line: generated_value.allow_inline_multi_line,
          allow_inline_single_line: generated_value.allow_inline_single_line,
          is_known_multi_line: generated_value.is_known_multi_line,
        });
      }
      // the value with its infos, when they're used
      let value_items = {
        let mut items = PrintItems::new(arena);
        if let Some(region) = &region {
          region.add(start_line_number);
          region.add(start_is_start_of_line);
          region.add(start_line_start_indent_level);
          items.push_info(start_line_number);
          items.push_info(start_is_start_of_line);
          items.push_info(start_line_start_indent_level);
        }
        items.extend(generated_value.items);
        items
      };

      if i == 0 {
        if multi_line_options.newline_at_start && values_count > 1 {
          items.push_condition(if_false(
            "isNotStartOfLine",
            condition_resolvers::is_start_of_line(),
            Signal::PossibleNewLine.into_print_items(arena),
          ));
        }

        items.extend(value_items);
      } else {
        let (has_new_line, blank_line_count) = match (last_lines_span, generated_value.lines_span) {
          (Some(last_lines_span), Some(current_lines_span)) => (
            last_lines_span.end_line < current_lines_span.start_line,
            current_lines_span.start_line.saturating_sub(last_lines_span.end_line + 1),
          ),
          _ => (false, 0),
        };
        let blank_line_count = blank_line_count.min(max_blank_lines as usize);
        let mut gen_multi_line_separator = || {
          let mut items = PrintItems::new(arena);
          for _ in 0..blank_line_count {
            items.push_signal(Signal::NewLine);
          }
          if !maintain_line_breaks || has_new_line {
            items.push_signal(Signal::NewLine);
            had_newline = true;
          } else {
            let space_or_newline = {
              if let Some(last_line_start_indent_level) = last_line_start_indent_level {
                // the line number of the last value when it should only be on that line
                let last_single_line_number =
                  if multi_line_options.newline_after_value_made_multi_line && last_lines_span.is_some_and(|span| span.start_line == span.end_line) {
                    Some(last_line_number)
                  } else {
                    None
                  };
                if_true_or(
                  "newlineIfHanging",
                  arena.alloc_resolver(move |context| {
                    if condition_helpers::is_hanging(context, last_line_start_indent_level, None)? {
                      return Some(true);
                    }
                    match last_single_line_number {
                      Some(line_number) => condition_helpers::is_on_different_line(context, line_number),
                      None => Some(false),
                    }
                  }),
                  Signal::NewLine.into_print_items(arena),
                  single_line_separator.into_print_items(arena),
                )
                .into_print_items(arena)
              } else {
                single_line_separator.into_print_items(arena)
              }
            };
            if i == values_count - 1 && !had_newline && !multi_line_options.newline_at_start {
              // If there hasn't been a newline, then this should be forced to be one
              // since this is in multi-line mode (meaning, since we're here, one of these
              // was a newline due to the line width so it must be this one). This isn't
              // necessary when there's a newline at the start because that newline is
              // what makes it multi-line.
              items.push_condition(if_true_or(
                "forcedNewLineIfNoNewLine",
                arena.alloc_resolver(move |context| condition_helpers::is_on_different_line(context, first_line_number)),
                space_or_newline,
                Signal::NewLine.into_print_items(arena),
              ))
            } else {
              items.extend(space_or_newline);
            }
          }
          items
        };
        let gen_single_line_separator = || {
          let mut items = PrintItems::new(arena);
          if maintain_line_breaks && prefer_hanging && has_new_line {
            // the false path is only used for being on a single line when not preferring hanging
            items.push_signal(Signal::NewLine);
          } else {
            items.extend(single_line_separator.into_print_items(arena)); // ex. Signal::SpaceOrNewLine
          }
          items
        };

        match (known_is_multi_line, is_multi_line) {
          (Some(true), _) => {
            items.extend(gen_multi_line_separator());
            match &multi_line_options.with_hanging_indent {
              BoolOrCondition::Bool(true) => items.push_condition(indent_if_start_of_line(value_items)),
              BoolOrCondition::Bool(false) => items.extend(value_items),
              BoolOrCondition::Condition(condition) => items.push_condition(with_indent_if(*condition, value_items)),
            }
          }
          (Some(false), _) => {
            items.extend(gen_single_line_separator());
            items.push_condition(indent_if_start_of_line(value_items));
          }
          (None, Some(is_multi_line)) => match &multi_line_options.with_hanging_indent {
            BoolOrCondition::Bool(false) => {
              // the value is in both paths, since only one of them indents it, which is
              // faster to print than another condition after this one would be
              let value_items = value_items.into_rc_path();
              items.push_condition(Condition::new(
                "multiLineOrHangingCondition",
                ConditionProperties {
                  condition: is_multi_line,
                  true_path: Some({
                    let mut items = gen_multi_line_separator();
                    items.extend(value_items.into_print_items(arena));
                    items
                  }),
                  false_path: Some({
                    let mut items = gen_single_line_separator();
                    items.push_condition(if_true_or(
                      "indentIfStartOfLine",
                      condition_resolvers::is_start_of_line(),
                      ir_helpers::with_indent(value_items.into_print_items(arena)),
                      value_items.into_print_items(arena),
                    ));
                    items
                  }),
                },
              ));
            }
            hanging_indent => {
              // the value is indented the same way in both paths when at the start of the line,
              // so it's not in the paths of this condition
              items.push_condition(Condition::new(
                "multiLineOrHangingSeparator",
                ConditionProperties {
                  condition: is_multi_line,
                  true_path: Some(gen_multi_line_separator()),
                  false_path: Some(gen_single_line_separator()),
                },
              ));
              match hanging_indent {
                BoolOrCondition::Bool(_) => items.push_condition(indent_if_start_of_line(value_items)),
                BoolOrCondition::Condition(condition) => {
                  let condition = *condition;
                  items.push_condition(with_indent_if(
                    arena.alloc_resolver(move |context| {
                      if context.resolved_condition(&is_multi_line_ref).unwrap_or(false) {
                        condition(context)
                      } else {
                        Some(context.writer_info.is_start_of_line())
                      }
                    }),
                    value_items,
                  ));
                }
              }
            }
          },
          (None, None) => unreachable!(),
        }
      }

      last_lines_span = generated_value.lines_span;
      last_line_start_indent_level.replace(start_line_start_indent_level);
      last_line_number = start_line_number;
    }

    items
  }
}

/// Indents the items when the condition is true.
fn with_indent_if<'a>(condition: ConditionResolver<'a>, items: PrintItems<'a>) -> Condition<'a> {
  let arena = items.arena();
  let items = items.into_rc_path();
  if_true_or(
    "valueIndent",
    condition,
    ir_helpers::with_indent(items.into_print_items(arena)),
    items.into_print_items(arena),
  )
}

fn get_is_start_standalone_line(arena: &Arena, start_cn: ColumnNumber, start_lscn: LineStartColumnNumber) -> Condition<'_> {
  Condition::new(
    "isStartStandaloneLine",
    ConditionProperties {
      condition: arena.alloc_resolver(move |condition_context| {
        let start_cn = condition_context.resolved_column_number(start_cn);
        let start_lscn = condition_context.resolved_line_start_column_number(start_lscn);
        let is_column_number_at_line_start = start_cn? == start_lscn?;
        Some(is_column_number_at_line_start)
      }),
      false_path: None,
      true_path: None,
    },
  )
}

fn get_is_multi_line_for_hanging<'a>(arena: &'a Arena, value_datas: ValueDatas<'a>, is_start_standalone_line_ref: ConditionReference) -> Condition<'a> {
  Condition::new(
    "isMultiLineForHanging",
    ConditionProperties {
      condition: arena.alloc_resolver(move |condition_context| {
        let is_start_standalone_line = condition_context.resolved_condition(&is_start_standalone_line_ref)?;
        if is_start_standalone_line {
          // check if the second value is on a newline
          if let Some(second_value_data) = value_datas.borrow().get(1) {
            return condition_context.resolved_is_start_of_line(second_value_data.is_start_of_line);
          }
        } else {
          // check if the first value is at the beginning of the line
          if let Some(first_value_data) = value_datas.borrow().iter().next() {
            return condition_context.resolved_is_start_of_line(first_value_data.is_start_of_line);
          }
        }

        Some(false)
      }),
      false_path: None,
      true_path: None,
    },
  )
}

fn get_is_multi_line_for_multi_line<'a>(
  arena: &'a Arena,
  start_ln: LineNumber,
  value_datas: ValueDatas<'a>,
  is_start_standalone_line_ref: ConditionReference,
  end_ln: LineNumber,
) -> Condition<'a> {
  let last_result: &Cell<bool> = arena.bump().alloc(Cell::new(false));
  let mut condition = Condition::new(
    "isMultiLineForMultiLine",
    ConditionProperties {
      condition: arena.alloc_resolver(move |condition_context| {
        let result = evaluate(start_ln, value_datas, &is_start_standalone_line_ref, end_ln, condition_context);
        // If the last result was ever true and this result is `Some(false)`,
        // that means something trailing on the last line is causing it the
        // condition to be multi-line and we shouldn't revert back to not being
        // multi-line which would cause an infinite loop. Additionally, we know
        // that the start position hasn't changed since it's not `None` where
        // the infos have been cleared on position change.
        // See https://github.com/dprint/dprint-plugin-typescript/issues/372 for more details
        if last_result.get() && matches!(result, Some(false)) {
          return Some(true);
        }
        last_result.set(result.unwrap_or(false));
        result
      }),
      false_path: None,
      true_path: None,
    },
  );
  // the conditions using it print the same when it's not resolved yet as when it's false
  // (ex. a separator on the same line), so it's only printed again when it's multi-line
  condition.set_unknown_same_as_false();
  return condition;

  fn evaluate(
    start_ln: LineNumber,
    value_datas: ValueDatas,
    is_start_standalone_line_ref: &ConditionReference,
    end_ln: LineNumber,
    condition_context: &mut ConditionResolverContext,
  ) -> Option<bool> {
    // todo: This is slightly confusing because it works on the "last" value rather than the current
    let is_start_standalone_line = condition_context.resolved_condition(is_start_standalone_line_ref)?;

    // A value the caller already knows spans lines settles this before anything has to be printed.
    // Reaching the same answer by printing means printing the values on the assumption they fit on
    // one line, finding out they don't, and doing it again — at every level of nesting.
    //
    // The first value is passed over when the group starts a line of its own, matching the loop
    // below, which ignores it because it is always at the start of its line.
    for (i, value_data) in value_datas.borrow().iter().enumerate() {
      if i == 0 && is_start_standalone_line {
        continue;
      }
      if value_data.is_known_multi_line && !value_data.allow_inline_multi_line {
        return Some(true);
      }
    }

    let start_ln = condition_context.resolved_line_number(start_ln)?;
    let end_ln = condition_context.resolved_line_number(end_ln)?;
    let mut last_ln = start_ln;
    let mut last_allows_multi_line = true;
    let mut last_allows_single_line = false;
    let mut has_multi_line_value = false;
    let value_datas = value_datas.borrow();

    for (i, value_data) in value_datas.iter().enumerate() {
      // ignore, it will always be at the start of the line
      if i == 0 && is_start_standalone_line {
        continue;
      }

      let value_start_is_start_of_line = condition_context.resolved_is_start_of_line(value_data.is_start_of_line)?;
      // check if any of the value starts are at the beginning of the line
      if value_start_is_start_of_line {
        return Some(true);
      }
      let value_start_ln = condition_context.resolved_line_number(value_data.line_number)?;

      if i >= 1 {
        // todo: consolidate with below
        let last_is_multi_line_value = last_ln < value_start_ln;
        if last_is_multi_line_value {
          has_multi_line_value = true;
        }

        if check_value_should_make_multi_line(last_is_multi_line_value, last_allows_multi_line, last_allows_single_line, has_multi_line_value) {
          return Some(true);
        }
      }

      last_ln = value_start_ln;
      last_allows_multi_line = value_data.allow_inline_multi_line;
      last_allows_single_line = value_data.allow_inline_single_line;
    }

    // check if the last node is single-line
    // todo: consolidate with above
    let last_is_multi_line_value = last_ln < end_ln;
    if last_is_multi_line_value {
      has_multi_line_value = true;
    }
    Some(check_value_should_make_multi_line(
      last_is_multi_line_value,
      last_allows_multi_line,
      last_allows_single_line,
      has_multi_line_value,
    ))
  }

  fn check_value_should_make_multi_line(is_multi_line_value: bool, allows_multi_line: bool, allows_single_line: bool, has_multi_line_value: bool) -> bool {
    if is_multi_line_value {
      !allows_multi_line
    } else {
      has_multi_line_value && !allows_single_line
    }
  }
}
