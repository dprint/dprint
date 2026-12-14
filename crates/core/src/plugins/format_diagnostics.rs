use serde::Deserialize;
use serde::Serialize;

use super::FormatError;

/// A problem a plugin found in the text it was asked to format.
///
/// Plugins report these by making their error message a JSON serialized
/// diagnostic or an array of them. Unknown properties are ignored so that
/// more can be added later.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FormatDiagnostic {
  pub message: String,
  /// The 0-indexed line the problem starts on.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub line: Option<u32>,
  /// The 0-indexed column the problem starts at in Unicode scalar values
  /// (chars). Only used when there's a `line`.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub column: Option<u32>,
  /// The 0-indexed line the problem ends on, which is the `line` when not set.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub end_line: Option<u32>,
  /// The 0-indexed, exclusive column the problem ends at in Unicode scalar
  /// values (chars). Only used when there's a `column`.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub end_column: Option<u32>,
}

impl std::fmt::Display for FormatDiagnostic {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    match (self.line, self.column) {
      (Some(line), Some(column)) => write!(f, "Line {}, column {}: {}", line + 1, column + 1, self.message),
      (Some(line), None) => write!(f, "Line {}: {}", line + 1, self.message),
      (None, _) => f.write_str(&self.message),
    }
  }
}

/// The diagnostics a plugin reported as its error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormatDiagnosticsError(pub Vec<FormatDiagnostic>);

impl std::fmt::Display for FormatDiagnosticsError {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    for (i, diagnostic) in self.0.iter().enumerate() {
      if i > 0 {
        f.write_str("\n")?;
      }
      write!(f, "{}", diagnostic)?;
    }
    Ok(())
  }
}

impl std::error::Error for FormatDiagnosticsError {}

impl FormatDiagnosticsError {
  /// Parses an error message that's a JSON serialized diagnostic or a
  /// non-empty array of them.
  pub fn parse(message: &str) -> Option<Self> {
    let trimmed = message.trim();
    let is_json = (trimmed.starts_with('{') && trimmed.ends_with('}')) || (trimmed.starts_with('[') && trimmed.ends_with(']'));
    if !is_json {
      return None;
    }
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Diagnostics {
      Single(FormatDiagnostic),
      Multiple(Vec<FormatDiagnostic>),
    }
    let diagnostics = match serde_json::from_str::<Diagnostics>(trimmed).ok()? {
      Diagnostics::Single(diagnostic) => vec![diagnostic],
      Diagnostics::Multiple(diagnostics) => diagnostics,
    };
    if diagnostics.is_empty() {
      return None;
    }
    Some(FormatDiagnosticsError(diagnostics))
  }
}

impl FormatError {
  /// Creates an error from the error message of a plugin, which is a
  /// [`FormatDiagnosticsError`] when the message is JSON serialized diagnostics.
  pub fn from_plugin_message(message: String) -> Self {
    match FormatDiagnosticsError::parse(&message) {
      Some(err) => FormatError::new(err),
      None => FormatError::new(message),
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn parses_single_diagnostic() {
    let err = FormatDiagnosticsError::parse(r#"  {"line": 1, "column": 2, "message": "Expected ';'.", "unknown": true} "#).unwrap();
    assert_eq!(
      err.0,
      vec![FormatDiagnostic {
        message: "Expected ';'.".to_string(),
        line: Some(1),
        column: Some(2),
        end_line: None,
        end_column: None,
      }]
    );
    assert_eq!(err.to_string(), "Line 2, column 3: Expected ';'.");
  }

  #[test]
  fn parses_diagnostic_array() {
    let err = FormatDiagnosticsError::parse(
      r#"[{"message": "First."}, {"line": 0, "message": "Second."}, {"line": 4, "column": 0, "endLine": 5, "endColumn": 1, "message": "Third."}]"#,
    )
    .unwrap();
    assert_eq!(err.0.len(), 3);
    assert_eq!(err.0[2].end_line, Some(5));
    assert_eq!(err.0[2].end_column, Some(1));
    assert_eq!(err.to_string(), "First.\nLine 1: Second.\nLine 5, column 1: Third.");
  }

  #[test]
  fn does_not_parse_other_messages() {
    assert_eq!(FormatDiagnosticsError::parse("Did error."), None);
    assert_eq!(FormatDiagnosticsError::parse("{ not json }"), None);
    assert_eq!(FormatDiagnosticsError::parse("[]"), None);
    assert_eq!(FormatDiagnosticsError::parse(r#"{"line": 1}"#), None);
    assert_eq!(FormatDiagnosticsError::parse(r#"{"line": -1, "message": "Negative."}"#), None);
    assert_eq!(FormatDiagnosticsError::parse(r#"[{"message": "Valid."}, {"line": 1}]"#), None);
  }

  #[test]
  fn creates_format_error_from_plugin_message() {
    let err = FormatError::from_plugin_message(r#"{"message": "Failed."}"#.to_string());
    assert!(err.downcast_ref::<FormatDiagnosticsError>().is_some());
    let err = FormatError::from_plugin_message("Failed.".to_string());
    assert!(err.downcast_ref::<FormatDiagnosticsError>().is_none());
    assert_eq!(err.to_string(), "Failed.");
  }
}
