use std::path::Path;
use std::sync::Arc;

use dprint_core::formatting::utils::string_utils::format_code_frame;
use dprint_core::plugins::FormatDiagnostic;
use dprint_core::plugins::FormatDiagnosticPosition;
use dprint_core::plugins::FormatDiagnosticsError;
use dprint_core::plugins::FormatError;
use dprint_core::plugins::error_to_string;

use crate::format::RunForFilePathError;

/// The diagnostics a plugin reported for the text of a file as it is on the
/// file system, which is what their lines and columns refer to.
#[derive(Debug, thiserror::Error)]
#[error("{error}")]
pub struct FileDiagnosticsError {
  error: FormatDiagnosticsError,
  file_text: Arc<Vec<u8>>,
}

/// Attaches the text the plugin formatted to the diagnostics it reported.
///
/// Only do this when the text is what's on the file system. Otherwise the
/// lines and columns wouldn't refer to the file.
pub fn with_file_text(err: FormatError, file_text: &Arc<Vec<u8>>) -> FormatError {
  match err.downcast_ref::<FormatDiagnosticsError>() {
    Some(diagnostics) => FormatError::new(FileDiagnosticsError {
      error: diagnostics.clone(),
      file_text: file_text.clone(),
    }),
    None => err,
  }
}

/// Removes the file text attached with [`with_file_text`] for when it turns
/// out not to be the text on the file system.
pub fn without_file_text(err: FormatError) -> FormatError {
  match err.downcast_ref::<FileDiagnosticsError>() {
    Some(err) => FormatError::new(err.error.clone()),
    None => err,
  }
}

/// Gets the message to show for an error formatting the file, which points
/// at the lines and columns of the file a plugin reported diagnostics for.
pub fn get_file_error_message(file_path: &Path, err: &RunForFilePathError) -> String {
  let file_diagnostics = match err {
    RunForFilePathError::Format(err) => err.downcast_ref::<FileDiagnosticsError>(),
    _ => None,
  };
  let Some(err) = file_diagnostics else {
    return format!("Error formatting {}. Message: {}", file_path.display(), error_to_string(err));
  };
  let file_text = std::str::from_utf8(&err.file_text).ok();
  let messages = err
    .error
    .diagnostics
    .iter()
    .map(|diagnostic| get_diagnostic_message(file_path, diagnostic, file_text))
    .collect::<Vec<_>>();
  messages.join("\n")
}

fn get_diagnostic_message(file_path: &Path, diagnostic: &FormatDiagnostic, file_text: Option<&str>) -> String {
  let mut message = format!("Error formatting {}", file_path.display());
  if let Some(range) = diagnostic.range {
    message.push_str(&format!(":{}:{}", range.start.line + 1, range.start.character + 1));
  }
  message.push_str(&format!(". Message: {}", diagnostic.message));
  if let Some(code) = &diagnostic.code {
    message.push_str(&format!(" ({})", code));
  }
  if let Some(code_frame) = file_text.and_then(|file_text| get_code_frame(file_text, diagnostic)) {
    message.push_str("\n\n");
    message.push_str(&code_frame);
  }
  message
}

fn get_code_frame(file_text: &str, diagnostic: &FormatDiagnostic) -> Option<String> {
  let range = diagnostic.range?;
  let start = get_byte_pos(file_text, range.start)?;
  let end = get_byte_pos(file_text, range.end)
    .filter(|end| *end > start)
    // otherwise underline the char it starts at
    .unwrap_or_else(|| start + file_text[start..].chars().next().map_or(0, char::len_utf8));
  Some(format_code_frame(file_text, (start, end)))
}

/// Gets the byte position of the position, which is at the end of the line
/// when the character is past it or at the start of the char when the
/// character is within it.
fn get_byte_pos(file_text: &str, position: FormatDiagnosticPosition) -> Option<usize> {
  let mut line_start = 0;
  for _ in 0..position.line {
    line_start += file_text[line_start..].find('\n')? + 1;
  }
  let line_text = &file_text[line_start..];
  let line_text = &line_text[..line_text.find('\n').unwrap_or(line_text.len())];
  let line_text = line_text.strip_suffix('\r').unwrap_or(line_text);
  let character = position.character as usize;
  let mut utf16_offset = 0;
  let character_offset = line_text
    .char_indices()
    .find(|(_, c)| {
      utf16_offset += c.len_utf16();
      utf16_offset > character
    })
    .map(|(index, _)| index)
    .unwrap_or(line_text.len());
  Some(line_start + character_offset)
}

#[cfg(test)]
mod test {
  use dprint_core::plugins::FormatDiagnosticRange;

  use super::*;

  fn position(line: u32, character: u32) -> FormatDiagnosticPosition {
    FormatDiagnosticPosition { line, character }
  }

  fn diagnostic(start: (u32, u32), end: (u32, u32)) -> FormatDiagnostic {
    FormatDiagnostic {
      message: "Failed.".to_string(),
      code: None,
      range: Some(FormatDiagnosticRange {
        start: position(start.0, start.1),
        end: position(end.0, end.1),
      }),
    }
  }

  #[test]
  fn gets_byte_pos() {
    let text = "ab\r\nç😀d\n";
    assert_eq!(get_byte_pos(text, position(0, 0)), Some(0));
    assert_eq!(get_byte_pos(text, position(0, 5)), Some(2)); // before the \r\n
    assert_eq!(get_byte_pos(text, position(1, 1)), Some(6)); // after the 2 byte ç
    assert_eq!(get_byte_pos(text, position(1, 2)), Some(6)); // within the 2 code unit 😀
    assert_eq!(get_byte_pos(text, position(1, 3)), Some(10));
    assert_eq!(get_byte_pos(text, position(2, 0)), Some(12));
    assert_eq!(get_byte_pos(text, position(3, 0)), None);
  }

  #[test]
  fn gets_code_frame() {
    let text = "let 😀 = 5 b;\nnext\n";
    let no_range = FormatDiagnostic {
      range: None,
      ..diagnostic((0, 0), (0, 1))
    };
    assert_eq!(get_code_frame(text, &no_range), None);
    assert_eq!(get_code_frame(text, &diagnostic((5, 1), (5, 2))), None);
    assert_eq!(get_code_frame(text, &diagnostic((0, 4), (0, 6))).unwrap(), "  let 😀 = 5 b;\n      ~");
    // a character within a char points at the char
    assert_eq!(get_code_frame(text, &diagnostic((0, 5), (0, 6))).unwrap(), "  let 😀 = 5 b;\n      ~");
    assert_eq!(get_code_frame(text, &diagnostic((0, 9), (0, 12))).unwrap(), "  let 😀 = 5 b;\n          ~~~");
    // an empty range or an end before the start underlines the start
    assert_eq!(get_code_frame(text, &diagnostic((0, 9), (0, 9))).unwrap(), "  let 😀 = 5 b;\n          ~");
    assert_eq!(get_code_frame(text, &diagnostic((0, 9), (0, 2))).unwrap(), "  let 😀 = 5 b;\n          ~");
    assert_eq!(
      get_code_frame(text, &diagnostic((0, 11), (1, 2))).unwrap(),
      "  let 😀 = 5 b;\n            ~~\n  next\n  ~~"
    );
  }
}
