use std::path::Path;
use std::sync::Arc;

use dprint_core::formatting::utils::string_utils::format_code_frame;
use dprint_core::plugins::FormatDiagnostic;
use dprint_core::plugins::FormatDiagnosticsError;
use dprint_core::plugins::FormatError;
use dprint_core::plugins::error_to_string;

use crate::format::RunForFilePathError;

/// The diagnostics a plugin reported for the text of a file as it is on the
/// file system, which is what their lines and columns refer to.
#[derive(Debug, thiserror::Error)]
#[error("{diagnostics}")]
pub struct FileDiagnosticsError {
  diagnostics: FormatDiagnosticsError,
  file_text: Arc<Vec<u8>>,
}

/// Attaches the text the plugin formatted to the diagnostics it reported.
///
/// Only do this when the text is what's on the file system. Otherwise the
/// lines and columns wouldn't refer to the file.
pub fn with_file_text(err: FormatError, file_text: &Arc<Vec<u8>>) -> FormatError {
  match err.downcast_ref::<FormatDiagnosticsError>() {
    Some(diagnostics) => FormatError::new(FileDiagnosticsError {
      diagnostics: diagnostics.clone(),
      file_text: file_text.clone(),
    }),
    None => err,
  }
}

/// Removes the file text attached with [`with_file_text`] for when it turns
/// out not to be the text on the file system.
pub fn without_file_text(err: FormatError) -> FormatError {
  match err.downcast_ref::<FileDiagnosticsError>() {
    Some(err) => FormatError::new(err.diagnostics.clone()),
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
    .diagnostics
    .0
    .iter()
    .map(|diagnostic| get_diagnostic_message(file_path, diagnostic, file_text))
    .collect::<Vec<_>>();
  messages.join("\n")
}

fn get_diagnostic_message(file_path: &Path, diagnostic: &FormatDiagnostic, file_text: Option<&str>) -> String {
  let mut location = file_path.display().to_string();
  if let Some(line) = diagnostic.line {
    location.push_str(&format!(":{}", line + 1));
    if let Some(column) = diagnostic.column {
      location.push_str(&format!(":{}", column + 1));
    }
  }
  let mut message = format!("Error formatting {}. Message: {}", location, diagnostic.message);
  if let Some(code_frame) = file_text.and_then(|file_text| get_code_frame(file_text, diagnostic)) {
    message.push_str("\n\n");
    message.push_str(&code_frame);
  }
  message
}

fn get_code_frame(file_text: &str, diagnostic: &FormatDiagnostic) -> Option<String> {
  let line = diagnostic.line?;
  let Some(column) = diagnostic.column else {
    let start = get_byte_pos(file_text, line, 0)?;
    let end = get_byte_pos(file_text, line, u32::MAX)?;
    return Some(format_code_frame(file_text, (start, end)));
  };
  let start = get_byte_pos(file_text, line, column)?;
  let end = diagnostic
    .end_column
    .and_then(|end_column| get_byte_pos(file_text, diagnostic.end_line.unwrap_or(line), end_column))
    .filter(|end| *end > start)
    // otherwise underline the char it starts at
    .unwrap_or_else(|| start + file_text[start..].chars().next().map_or(0, char::len_utf8));
  Some(format_code_frame(file_text, (start, end)))
}

/// Gets the byte position of the 0-indexed line and UTF-16 column, which is
/// at the end of the line when the column is past it or at the start of the
/// char when the column is within it.
fn get_byte_pos(file_text: &str, line: u32, column: u32) -> Option<usize> {
  let mut line_start = 0;
  for _ in 0..line {
    line_start += file_text[line_start..].find('\n')? + 1;
  }
  let line_text = &file_text[line_start..];
  let line_text = &line_text[..line_text.find('\n').unwrap_or(line_text.len())];
  let line_text = line_text.strip_suffix('\r').unwrap_or(line_text);
  let column = column as usize;
  let mut utf16_offset = 0;
  let column_offset = line_text
    .char_indices()
    .find(|(_, c)| {
      utf16_offset += c.len_utf16();
      utf16_offset > column
    })
    .map(|(index, _)| index)
    .unwrap_or(line_text.len());
  Some(line_start + column_offset)
}

#[cfg(test)]
mod test {
  use super::*;

  fn diagnostic(line: Option<u32>, column: Option<u32>, end_line: Option<u32>, end_column: Option<u32>) -> FormatDiagnostic {
    FormatDiagnostic {
      message: "Failed.".to_string(),
      line,
      column,
      end_line,
      end_column,
    }
  }

  #[test]
  fn gets_byte_pos() {
    let text = "ab\r\nç😀d\n";
    assert_eq!(get_byte_pos(text, 0, 0), Some(0));
    assert_eq!(get_byte_pos(text, 0, 5), Some(2)); // before the \r\n
    assert_eq!(get_byte_pos(text, 1, 1), Some(6)); // after the 2 byte ç
    assert_eq!(get_byte_pos(text, 1, 2), Some(6)); // within the 2 code unit 😀
    assert_eq!(get_byte_pos(text, 1, 3), Some(10));
    assert_eq!(get_byte_pos(text, 2, 0), Some(12));
    assert_eq!(get_byte_pos(text, 3, 0), None);
  }

  #[test]
  fn gets_code_frame() {
    let text = "let 😀 = 5 b;\nnext\n";
    assert_eq!(get_code_frame(text, &diagnostic(None, Some(1), None, None)), None);
    assert_eq!(get_code_frame(text, &diagnostic(Some(5), Some(1), None, None)), None);
    assert_eq!(
      get_code_frame(text, &diagnostic(Some(0), None, None, None)).unwrap(),
      "  let 😀 = 5 b;\n  ~~~~~~~~~~~~"
    );
    assert_eq!(
      get_code_frame(text, &diagnostic(Some(0), Some(4), None, None)).unwrap(),
      "  let 😀 = 5 b;\n      ~"
    );
    // a column within a char underlines the char
    assert_eq!(
      get_code_frame(text, &diagnostic(Some(0), Some(5), None, None)).unwrap(),
      "  let 😀 = 5 b;\n      ~"
    );
    assert_eq!(
      get_code_frame(text, &diagnostic(Some(0), Some(9), None, Some(12))).unwrap(),
      "  let 😀 = 5 b;\n          ~~~"
    );
    // an end before the start underlines the start
    assert_eq!(
      get_code_frame(text, &diagnostic(Some(0), Some(9), None, Some(2))).unwrap(),
      "  let 😀 = 5 b;\n          ~"
    );
    assert_eq!(
      get_code_frame(text, &diagnostic(Some(0), Some(11), Some(1), Some(2))).unwrap(),
      "  let 😀 = 5 b;\n            ~~\n  next\n  ~~"
    );
  }
}
