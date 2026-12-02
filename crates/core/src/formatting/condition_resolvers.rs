use super::print_items::*;

pub fn true_resolver() -> ConditionResolver<'static> {
  ConditionResolver::from_kind(ConditionResolverKind::True)
}

pub fn false_resolver() -> ConditionResolver<'static> {
  ConditionResolver::from_kind(ConditionResolverKind::False)
}

pub fn is_start_of_line() -> ConditionResolver<'static> {
  ConditionResolver::from_kind(ConditionResolverKind::IsStartOfLine)
}

pub fn is_not_start_of_line() -> ConditionResolver<'static> {
  ConditionResolver::from_kind(ConditionResolverKind::IsNotStartOfLine)
}

pub fn is_start_of_line_indented() -> ConditionResolver<'static> {
  ConditionResolver::from_kind(ConditionResolverKind::IsStartOfLineIndented)
}

pub fn is_start_of_line_or_is_start_of_line_indented() -> ConditionResolver<'static> {
  ConditionResolver::from_kind(ConditionResolverKind::IsStartOfLineOrIsStartOfLineIndented)
}

/// Resolves to true when the column number is at the line start column number.
///
/// Unlike `is_start_of_line`, this is false when a newline is only expected next.
pub fn is_column_number_at_line_start() -> ConditionResolver<'static> {
  ConditionResolver::from_kind(ConditionResolverKind::IsColumnNumberAtLineStart)
}

pub fn is_forcing_no_newlines() -> ConditionResolver<'static> {
  ConditionResolver::from_kind(ConditionResolverKind::IsForcingNoNewLines)
}

/// Resolves to if the current position is on a different line than the line number
/// (see `condition_helpers::is_on_different_line`).
pub fn is_on_different_line(line_number: LineNumber) -> ConditionResolver<'static> {
  ConditionResolver::from_kind(ConditionResolverKind::IsOnDifferentLine(line_number))
}

/// Resolves to if the end line number is after the start line number
/// (see `condition_helpers::is_multiple_lines`).
pub fn is_multiple_lines(start_ln: LineNumber, end_ln: LineNumber) -> ConditionResolver<'static> {
  ConditionResolver::from_kind(ConditionResolverKind::IsMultipleLines(start_ln, end_ln))
}

/// Resolves to if the indent level at the start of the line at the end, or the current
/// position when there's no end, is more than at the start (see `condition_helpers::is_hanging`).
pub fn is_hanging(start_lsil: LineStartIndentLevel, end_lsil: Option<LineStartIndentLevel>) -> ConditionResolver<'static> {
  ConditionResolver::from_kind(ConditionResolverKind::IsHanging(start_lsil, end_lsil))
}
