use dprint_core::formatting::IntoPrintItems;
use dprint_core::formatting::PrintItems;
use dprint_core::formatting::PrintOptions;
use dprint_core::formatting::ir_helpers;

/// Builds `depth` groups of separated values inside one another, each surrounded by brackets the way
/// a plugin writes an array, with the innermost group written over several lines.
///
/// Every group above the innermost one therefore has to be multi-line as well. When
/// `declare_known_multi_line` is set, each group is told that in advance rather than leaving it to
/// be found out by printing.
fn print_nested(depth: usize, declare_known_multi_line: bool) -> String {
  dprint_core::formatting::format(
    |arena| {
      let mut inner = {
        let mut items = PrintItems::new(arena);
        items.push_str("innermost");
        items
      };
      for i in 0..depth {
        let value = inner;
        let group = ir_helpers::gen_separated_values(
          |_| {
            vec![
              ir_helpers::GeneratedValue {
                items: value,
                lines_span: None,
                allow_inline_multi_line: false,
                allow_inline_single_line: false,
                // every group but the innermost holds a group that is already multi-line
                is_known_multi_line: declare_known_multi_line && i > 0,
              },
              ir_helpers::GeneratedValue {
                items: {
                  let mut items = PrintItems::new(arena);
                  items.push_str("second");
                  items
                },
                lines_span: None,
                allow_inline_multi_line: false,
                allow_inline_single_line: false,
                is_known_multi_line: false,
              },
            ]
          },
          ir_helpers::GenSeparatedValuesOptions {
            prefer_hanging: false,
            // the innermost group is the one already written over several lines
            force_use_new_lines: i == 0,
            max_blank_lines: 0,
            single_line_options: ir_helpers::SingleLineOptions::separated_same_line(", ".into_print_items(arena)),
            indent_width: 2,
            multi_line_options: ir_helpers::MultiLineOptions::surround_newlines_indented(),
            force_possible_newline_at_start: false,
          },
        )
        .items;
        inner = {
          let mut items = PrintItems::new(arena);
          items.push_str("[");
          items.extend(group);
          items.push_str("]");
          items
        };
      }
      inner
    },
    PrintOptions {
      indent_width: 2,
      max_width: 80,
      use_tabs: false,
      new_line_text: "\n",
      output_capacity: 0,
    },
  )
}

#[test]
fn should_print_nested_groups_over_multiple_lines() {
  // the separator is only used when a group fits on one line, so a caller that wants trailing
  // commas appends them to each value itself
  assert_eq!(print_nested(1, false), "[\n  innermost\n  second\n]");
  assert_eq!(
    print_nested(3, false),
    concat!(
      "[\n",
      "  [\n",
      "    [\n",
      "      innermost\n",
      "      second\n",
      "    ]\n",
      "    second\n",
      "  ]\n",
      "  second\n",
      "]",
    )
  );
}

#[test]
fn should_print_the_same_whether_or_not_multi_line_is_declared() {
  // declaring it only saves the work of finding out, so it must not change the result
  for depth in 1..8 {
    assert_eq!(print_nested(depth, true), print_nested(depth, false), "at depth {depth}");
  }
}

/// Printing this is exponential in the nesting depth either way, so it is a question of how large
/// the base is. Each group assumes it fits on one line and only finds out otherwise once its values
/// have been printed, and finding out moves them.
///
/// Discarding what was already known about the values whenever they moved, rather than only when
/// they moved to a different column, doubled that base, because every group then printed its values
/// twice. Depth 24 took over 15 seconds in a release build and now takes under one.
///
/// Not run by default because it measures elapsed time, which depends on the machine and on whether
/// optimisations are on. Run it with `cargo test --release -- --ignored`.
#[test]
#[ignore = "measures elapsed time; run explicitly and in release"]
fn should_not_print_values_twice_per_level() {
  let start = std::time::Instant::now();
  let text = print_nested(24, false);
  let elapsed = start.elapsed();
  assert!(text.contains("innermost"));
  assert!(elapsed.as_secs() < 5, "took {elapsed:?}, so the base of the growth has gone up again");

  // telling the groups what they would otherwise have to find out removes the guessing entirely,
  // so this is no longer exponential and a depth that could not be printed at all is instant
  let start = std::time::Instant::now();
  let text = print_nested(200, true);
  let elapsed = start.elapsed();
  assert!(text.contains("innermost"));
  assert!(elapsed.as_secs() < 5, "took {elapsed:?} for a depth that should now be linear");
}

/// Builds `depth` calls inside one another like `a0.b0(a1.b1(a2.b2(z.y)))`, where each call's
/// arguments are separated values.
fn gen_nested_calls(arena: &dprint_core::formatting::Arena, depth: usize) -> PrintItems<'_> {
  let mut inner = "z.y".into_print_items(arena);
  for i in (0..depth).rev() {
    let value = inner;
    let args = ir_helpers::gen_separated_values(
      |_| {
        vec![ir_helpers::GeneratedValue {
          items: value,
          lines_span: None,
          allow_inline_multi_line: false,
          allow_inline_single_line: false,
          is_known_multi_line: false,
        }]
      },
      ir_helpers::GenSeparatedValuesOptions {
        prefer_hanging: false,
        force_use_new_lines: false,
        max_blank_lines: 0,
        single_line_options: ir_helpers::SingleLineOptions::separated_same_line(", ".into_print_items(arena)),
        indent_width: 2,
        multi_line_options: ir_helpers::MultiLineOptions::surround_newlines_indented(),
        force_possible_newline_at_start: false,
      },
    )
    .items;
    inner = {
      let mut items = PrintItems::new(arena);
      items.push_string(format!("a{i}.b{i}("));
      items.extend(args);
      items.push_str(")");
      items
    };
  }
  inner
}

fn nested_calls_print_options() -> PrintOptions {
  PrintOptions {
    indent_width: 2,
    max_width: 80,
    use_tabs: false,
    new_line_text: "
",
    output_capacity: 0,
  }
}

#[test]
fn should_print_nested_calls_over_multiple_lines() {
  let text = dprint_core::formatting::format(|arena| gen_nested_calls(arena, 16), nested_calls_print_options());
  assert_eq!(
    text,
    concat!(
      "a0.b0(
",
      "  a1.b1(
",
      "    a2.b2(
",
      "      a3.b3(
",
      "        a4.b4(
",
      "          a5.b5(
",
      "            a6.b6(
",
      "              a7.b7(
",
      "                a8.b8(
",
      "                  a9.b9(
",
      "                    a10.b10(a11.b11(a12.b12(a13.b13(a14.b14(a15.b15(z.y))))))
",
      "                  )
",
      "                )
",
      "              )
",
      "            )
",
      "          )
",
      "        )
",
      "      )
",
      "    )
",
      "  )
",
      ")",
    )
  );
}

/// When a call's arguments become multi-line, the calls within them move to a different column,
/// which used to make each of them work out again whether its arguments are multi-line. Each of
/// those then moved the calls within it, so the printer went back exponentially many times
/// (3.4 million times at depth 24).
#[test]
#[cfg(feature = "tracing")]
fn should_not_go_back_exponentially_many_times_for_nested_calls() {
  use dprint_core::formatting::*;

  let arena = Arena::new();
  let result = trace_printing(gen_nested_calls(&arena, 24), nested_calls_print_options());
  let jump_count = result.traces.iter().filter(|trace| trace.jump.is_some()).count();
  assert!(jump_count < 20_000, "went back {jump_count} times");
}

/// Whether the arguments are multi-line isn't known until they're printed, so they're printed as
/// if they're on one line. When they turn out to be, the printer doesn't go back to print the
/// same thing again.
#[test]
#[cfg(feature = "tracing")]
fn should_not_go_back_for_nested_calls_on_one_line() {
  use dprint_core::formatting::*;

  let arena = Arena::new();
  let result = trace_printing(gen_nested_calls(&arena, 3), nested_calls_print_options());
  let jump_count = result.traces.iter().filter(|trace| trace.jump.is_some()).count();
  assert_eq!(jump_count, 0);
  let text = dprint_core::formatting::format(|arena| gen_nested_calls(arena, 3), nested_calls_print_options());
  assert_eq!(text, "a0.b0(a1.b1(a2.b2(z.y)))");
}
