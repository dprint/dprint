use std::ops::Range;

#[derive(PartialEq, Eq, Debug)]
pub struct Spec {
  pub file_name: String,
  pub message: String,
  pub file_text: String,
  /// Byte range of `file_text` to format, marked in the spec with `[|` and `|]`.
  pub range: Option<Range<usize>>,
  pub expected_text: String,
  /// Byte range of `expected_text` to format when formatting it a second time.
  pub expected_range: Option<Range<usize>>,
  pub is_only: bool,
  pub is_trace: bool,
  pub skip: bool,
  pub skip_format_twice: bool,
  pub config: SpecConfigMap,
}

/// Marks the start of the range to format in a spec's text.
pub const RANGE_START: &str = "[|";
/// Marks the end of the range to format in a spec's text.
pub const RANGE_END: &str = "|]";

pub type SpecConfigMap = serde_json::Map<String, serde_json::Value>;

#[derive(Debug, Clone)]
pub struct ParseSpecOptions {
  /// The default file name for a parsed spec.
  pub default_file_name: &'static str,
}

pub fn parse_specs(file_text: String, options: &ParseSpecOptions) -> Vec<Spec> {
  // this function needs a rewrite
  let file_text = file_text.replace("\r\n", "\n");
  let (file_path, file_text) = parse_file_path(file_text, options);
  let (config, file_text) = parse_config(file_text);
  let lines = file_text.split('\n').collect::<Vec<_>>();
  let spec_starts = get_spec_starts(&file_path, &lines);
  let mut specs = Vec::new();

  for i in 0..spec_starts.len() {
    let start_index = spec_starts[i];
    let end_index = if spec_starts.len() == i + 1 { lines.len() } else { spec_starts[i + 1] };
    let message_line = lines[start_index];
    let spec = parse_single_spec(&file_path, message_line, &lines[(start_index + 1)..end_index], &config);

    specs.push(spec);
  }

  return specs;

  fn parse_file_path(file_text: String, options: &ParseSpecOptions) -> (String, String) {
    if !file_text.starts_with("--") {
      return (options.default_file_name.into(), file_text);
    }
    let last_index = file_text.find("--\n").expect("Could not find final --");

    (file_text["--".len()..last_index].trim().into(), file_text[(last_index + "--\n".len())..].into())
  }

  fn parse_config(file_text: String) -> (SpecConfigMap, String) {
    if !file_text.starts_with("~~") {
      return (Default::default(), file_text);
    }
    let last_index = file_text.find("~~\n").expect("Could not find final ~~\\n");

    let config_text = file_text["~~".len()..last_index].replace('\n', "");
    let config_text = config_text.trim();
    let mut config: SpecConfigMap = Default::default();

    if config_text.starts_with('{') {
      config = serde_json::from_str(config_text).expect("Error parsing config json.");
    } else {
      for item in config_text.split(',') {
        let first_colon = item.find(':').expect("Could not find colon in config option.");
        let key = item[0..first_colon].trim();
        let value = item[first_colon + ":".len()..].trim();

        config.insert(
          key.into(),
          match value.parse::<bool>() {
            Ok(value) => value.into(),
            Err(_) => match value.parse::<i32>() {
              Ok(value) => value.into(),
              Err(_) => value.into(),
            },
          },
        );
      }
    }

    (config, file_text[(last_index + "~~\n".len())..].into())
  }

  fn get_spec_starts(file_name: &str, lines: &[&str]) -> Vec<usize> {
    let mut result = Vec::new();
    let message_separator = get_message_separator(file_name);

    if !lines.first().unwrap().starts_with(message_separator) {
      panic!("All spec files should start with a message. (ex. {0} Message {0})", message_separator);
    }

    for (i, line) in lines.iter().enumerate() {
      if line.starts_with(message_separator) {
        result.push(i);
      }
    }

    result
  }

  fn parse_single_spec(file_name: &str, message_line: &str, lines: &[&str], config: &SpecConfigMap) -> Spec {
    let file_text = lines.join("\n");
    let parts = file_text.split("[expect]").collect::<Vec<&str>>();
    let (start_text, range) = parse_range(&parts[0][0..parts[0].len() - "\n".len()]); // remove last newline
    let (expected_text, expected_range) = parse_range(&parts[1]["\n".len()..]); // remove first newline
    assert!(
      range.is_some() || expected_range.is_none(),
      "Only a spec with a range in its text can have a range in its expected text."
    );
    let lower_case_message_line = message_line.to_ascii_lowercase();
    let message_separator = get_message_separator(file_name);
    let is_trace = lower_case_message_line.contains("(trace)");

    Spec {
      file_name: String::from(file_name),
      message: message_line[message_separator.len()..message_line.len() - message_separator.len()]
        .trim()
        .into(),
      file_text: start_text,
      range,
      expected_text,
      expected_range,
      is_only: lower_case_message_line.contains("(only)") || is_trace,
      is_trace,
      skip: lower_case_message_line.contains("(skip)"),
      skip_format_twice: lower_case_message_line.contains("(skip-format-twice)"),
      config: config.clone(),
    }
  }

  fn parse_range(text: &str) -> (String, Option<Range<usize>>) {
    let Some(start) = text.find(RANGE_START) else {
      assert!(!text.contains(RANGE_END), "Found {} without {}.", RANGE_END, RANGE_START);
      return (text.to_string(), None);
    };
    let inner_start = start + RANGE_START.len();
    let inner_end = text[inner_start..]
      .find(RANGE_END)
      .map(|index| inner_start + index)
      .unwrap_or_else(|| panic!("Found {} without {}.", RANGE_START, RANGE_END));
    let (before, inner, after) = (&text[..start], &text[inner_start..inner_end], &text[inner_end + RANGE_END.len()..]);
    assert!(
      !before.contains(RANGE_END) && !inner.contains(RANGE_START) && !after.contains(RANGE_START) && !after.contains(RANGE_END),
      "Only one range may be specified per text."
    );
    (format!("{}{}{}", before, inner, after), Some(start..start + inner.len()))
  }

  fn get_message_separator(file_name: &str) -> &'static str {
    // lines starting with `==` are headings in these
    if [".md", ".adoc", ".asciidoc"].iter().any(|extension| file_name.ends_with(extension)) {
      "!!"
    } else {
      "=="
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn it_parses() {
    let specs = parse_specs(
      vec![
        "== message 1 ==",
        "start",
        "multiple",
        "",
        "[expect]",
        "expected",
        "multiple",
        "",
        "== message 2 (only) (skip) (skip-format-twice) ==",
        "start2",
        "",
        "[expect]",
        "expected2",
        "",
        "== message 3 (trace) ==",
        "test",
        "",
        "[expect]",
        "test",
        "",
      ]
      .join("\n"),
      &ParseSpecOptions { default_file_name: "test.ts" },
    );

    assert_eq!(specs.len(), 3);
    assert_eq!(
      specs[0],
      Spec {
        file_name: "test.ts".into(),
        file_text: "start\nmultiple\n".into(),
        range: None,
        expected_text: "expected\nmultiple\n".into(),
        expected_range: None,
        message: "message 1".into(),
        is_only: false,
        is_trace: false,
        skip: false,
        skip_format_twice: false,
        config: Default::default(),
      }
    );
    assert_eq!(
      specs[1],
      Spec {
        file_name: "test.ts".into(),
        file_text: "start2\n".into(),
        range: None,
        expected_text: "expected2\n".into(),
        expected_range: None,
        message: "message 2 (only) (skip) (skip-format-twice)".into(),
        is_only: true,
        is_trace: false,
        skip: true,
        skip_format_twice: true,
        config: Default::default(),
      }
    );
    assert_eq!(
      specs[2],
      Spec {
        file_name: "test.ts".into(),
        file_text: "test\n".into(),
        range: None,
        expected_text: "test\n".into(),
        expected_range: None,
        message: "message 3 (trace)".into(),
        is_only: true,
        is_trace: true,
        skip: false,
        skip_format_twice: false,
        config: Default::default(),
      }
    );
  }

  #[test]
  fn it_parses_with_file_name() {
    let specs = parse_specs(
      vec!["-- asdf.ts --", "== message ==", "start", "[expect]", "expected"].join("\n"),
      &ParseSpecOptions { default_file_name: "test.ts" },
    );

    assert_eq!(specs.len(), 1);
    assert_eq!(
      specs[0],
      Spec {
        file_name: "asdf.ts".into(),
        file_text: "start".into(),
        range: None,
        expected_text: "expected".into(),
        expected_range: None,
        message: "message".into(),
        is_only: false,
        is_trace: false,
        skip: false,
        skip_format_twice: false,
        config: Default::default(),
      }
    );
  }

  #[test]
  fn it_parses_with_config() {
    let specs = parse_specs(
      vec![
        "-- asdf.ts --",
        "~~ test.test: other, lineWidth: 40 ~~",
        "== message ==",
        "start",
        "[expect]",
        "expected",
      ]
      .join("\n"),
      &ParseSpecOptions { default_file_name: "test.ts" },
    );

    assert_eq!(specs.len(), 1);
    assert_eq!(
      specs[0],
      Spec {
        file_name: "asdf.ts".into(),
        file_text: "start".into(),
        range: None,
        expected_text: "expected".into(),
        expected_range: None,
        message: "message".into(),
        is_only: false,
        is_trace: false,
        skip: false,
        skip_format_twice: false,
        config: [("test.test".into(), "other".into()), ("lineWidth".into(), 40.into())]
          .iter()
          .cloned()
          .collect(),
      }
    );
  }

  #[test]
  fn it_parses_ranges() {
    let specs = parse_specs(
      [
        "== message ==",
        "a [|b|] c",
        "[expect]",
        "a [|B|] c",
        "",
        "== cursor ==",
        "a [||]b",
        "[expect]",
        "a b",
      ]
      .join("\n"),
      &ParseSpecOptions { default_file_name: "test.ts" },
    );

    assert_eq!(specs.len(), 2);
    assert_eq!(specs[0].file_text, "a b c");
    assert_eq!(specs[0].range, Some(2..3));
    assert_eq!(specs[0].expected_text, "a B c\n");
    assert_eq!(specs[0].expected_range, Some(2..3));
    assert_eq!(specs[1].file_text, "a b");
    assert_eq!(specs[1].range, Some(2..2));
    assert_eq!(specs[1].expected_text, "a b");
    assert_eq!(specs[1].expected_range, None);
  }

  #[test]
  #[should_panic(expected = "Found [| without |].")]
  fn it_panics_on_unclosed_range() {
    parse_range_spec("a [|b");
  }

  #[test]
  #[should_panic(expected = "Found [| without |].")]
  fn it_panics_on_overlapping_markers() {
    parse_range_spec("a [|]b");
  }

  #[test]
  #[should_panic(expected = "Only one range may be specified per text.")]
  fn it_panics_on_end_before_start() {
    parse_range_spec("a |] [|b|]");
  }

  #[test]
  #[should_panic(expected = "Only one range may be specified per text.")]
  fn it_panics_on_multiple_ranges() {
    parse_range_spec("[|a|] [|b|]");
  }

  #[test]
  #[should_panic(expected = "Only a spec with a range in its text can have a range in its expected text.")]
  fn it_panics_on_range_only_in_expected() {
    parse_specs(
      ["== message ==", "a b", "[expect]", "a [|b|]"].join("\n"),
      &ParseSpecOptions { default_file_name: "test.ts" },
    );
  }

  fn parse_range_spec(text: &str) -> Vec<Spec> {
    parse_specs(
      ["== message ==", text, "[expect]", "a b"].join("\n"),
      &ParseSpecOptions { default_file_name: "test.ts" },
    )
  }

  #[test]
  fn it_parses_markdown() {
    let specs = parse_specs(
      vec![
        "!! message 1 !!",
        "start",
        "multiple",
        "",
        "[expect]",
        "expected",
        "multiple",
        "",
        "!! message 2 (only) (skip) (skip-format-twice) !!",
        "start2",
        "",
        "[expect]",
        "expected2",
        "",
      ]
      .join("\n"),
      &ParseSpecOptions { default_file_name: "test.md" },
    );

    assert_eq!(specs.len(), 2);
    assert_eq!(
      specs[0],
      Spec {
        file_name: "test.md".into(),
        file_text: "start\nmultiple\n".into(),
        range: None,
        expected_text: "expected\nmultiple\n".into(),
        expected_range: None,
        message: "message 1".into(),
        is_only: false,
        is_trace: false,
        skip: false,
        skip_format_twice: false,
        config: Default::default(),
      }
    );
    assert_eq!(
      specs[1],
      Spec {
        file_name: "test.md".into(),
        file_text: "start2\n".into(),
        range: None,
        expected_text: "expected2\n".into(),
        expected_range: None,
        message: "message 2 (only) (skip) (skip-format-twice)".into(),
        is_only: true,
        is_trace: false,
        skip: true,
        skip_format_twice: true,
        config: Default::default(),
      }
    );
  }

  #[test]
  fn it_parses_asciidoc() {
    for file_name in ["test.adoc", "test.asciidoc"] {
      let specs = parse_specs(
        vec![
          "!! message 1 !!",
          "== Section",
          "",
          "[expect]",
          "== Section",
          "",
          "!! message 2 !!",
          "=== Subsection",
          "",
          "[expect]",
          "=== Subsection",
          "",
        ]
        .join("\n"),
        &ParseSpecOptions { default_file_name: file_name },
      );

      assert_eq!(specs.len(), 2);
      assert_eq!(specs[0].message, "message 1");
      assert_eq!(specs[0].file_text, "== Section\n");
      assert_eq!(specs[0].expected_text, "== Section\n");
      assert_eq!(specs[1].message, "message 2");
      assert_eq!(specs[1].file_text, "=== Subsection\n");
    }
  }
}
