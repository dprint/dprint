use serde::Deserialize;
use serde::Serialize;

use super::FormatError;

/// A problem a plugin found in the text it was asked to format.
///
/// Plugins report these by making their error message a JSON serialized
/// [`FormatDiagnosticsError`]. The properties match the ones of a diagnostic
/// in the Language Server Protocol, except that the range is optional.
/// Unknown properties are ignored so that more can be added later.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FormatDiagnostic {
  pub message: String,
  /// The tool specific code of the problem (ex. `TS1005`).
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub code: Option<FormatDiagnosticCode>,
  /// Where the problem is in the text.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub range: Option<FormatDiagnosticRange>,
}

impl std::fmt::Display for FormatDiagnostic {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    if let Some(range) = &self.range {
      write!(f, "Line {}, column {}: ", range.start.line + 1, range.start.character + 1)?;
    }
    f.write_str(&self.message)?;
    if let Some(code) = &self.code {
      write!(f, " ({})", code)?;
    }
    Ok(())
  }
}

/// A range in the text, the same as in the Language Server Protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FormatDiagnosticRange {
  pub start: FormatDiagnosticPosition,
  /// The exclusive end, which is the `start` for an empty range.
  pub end: FormatDiagnosticPosition,
}

/// A position in the text, the same as in the Language Server Protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FormatDiagnosticPosition {
  /// The 0-indexed line.
  pub line: u32,
  /// The 0-indexed offset in the line in UTF-16 code units, the same as
  /// editors.
  pub character: u32,
}

/// The code of a [`FormatDiagnostic`], which is a string or number like in
/// the Language Server Protocol.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum FormatDiagnosticCode {
  Number(i64),
  String(String),
}

impl std::fmt::Display for FormatDiagnosticCode {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    match self {
      FormatDiagnosticCode::Number(code) => write!(f, "{}", code),
      FormatDiagnosticCode::String(code) => f.write_str(code),
    }
  }
}

/// The diagnostics a plugin reported as its error, which is serialized as
/// `{ "diagnostics": [...] }`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FormatDiagnosticsError {
  pub diagnostics: Vec<FormatDiagnostic>,
}

impl std::fmt::Display for FormatDiagnosticsError {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    for (i, diagnostic) in self.diagnostics.iter().enumerate() {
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
  /// Parses an error message that's a JSON serialized [`FormatDiagnosticsError`]
  /// with at least one diagnostic.
  pub fn parse(message: &str) -> Option<Self> {
    let trimmed = message.trim();
    if !trimmed.starts_with('{') || !trimmed.ends_with('}') {
      return None;
    }
    let err = serde_json::from_str::<FormatDiagnosticsError>(trimmed).ok()?;
    (!err.diagnostics.is_empty()).then_some(err)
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

  fn range(start: (u32, u32), end: (u32, u32)) -> Option<FormatDiagnosticRange> {
    Some(FormatDiagnosticRange {
      start: FormatDiagnosticPosition {
        line: start.0,
        character: start.1,
      },
      end: FormatDiagnosticPosition { line: end.0, character: end.1 },
    })
  }

  #[test]
  fn parses_diagnostics() {
    let err = FormatDiagnosticsError::parse(concat!(
      r#"  {"diagnostics": [{"message": "First.", "code": 5}, "#,
      r#"{"range": {"start": {"line": 1, "character": 2}, "end": {"line": 1, "character": 3}}, "#,
      r#""message": "Expected ';'.", "code": "TS1005", "severity": 1}], "unknown": true} "#,
    ))
    .unwrap();
    assert_eq!(
      err.diagnostics,
      vec![
        FormatDiagnostic {
          message: "First.".to_string(),
          code: Some(FormatDiagnosticCode::Number(5)),
          range: None,
        },
        FormatDiagnostic {
          message: "Expected ';'.".to_string(),
          code: Some(FormatDiagnosticCode::String("TS1005".to_string())),
          range: range((1, 2), (1, 3)),
        }
      ]
    );
    assert_eq!(err.to_string(), "First. (5)\nLine 2, column 3: Expected ';'. (TS1005)");
  }

  #[test]
  fn serializes_diagnostics() {
    let err = FormatDiagnosticsError {
      diagnostics: vec![FormatDiagnostic {
        message: "Failed.".to_string(),
        code: None,
        range: range((0, 1), (0, 2)),
      }],
    };
    let text = serde_json::to_string(&err).unwrap();
    assert_eq!(
      text,
      r#"{"diagnostics":[{"message":"Failed.","range":{"start":{"line":0,"character":1},"end":{"line":0,"character":2}}}]}"#
    );
    assert_eq!(FormatDiagnosticsError::parse(&text), Some(err));
  }

  #[test]
  fn does_not_parse_other_messages() {
    let parse = |diagnostics: &str| FormatDiagnosticsError::parse(&format!(r#"{{"diagnostics": {}}}"#, diagnostics));
    assert_eq!(FormatDiagnosticsError::parse("Did error."), None);
    assert_eq!(FormatDiagnosticsError::parse("{ not json }"), None);
    assert_eq!(FormatDiagnosticsError::parse(r#"{"message": "Not in diagnostics."}"#), None);
    assert_eq!(FormatDiagnosticsError::parse(r#"[{"message": "Not in diagnostics."}]"#), None);
    assert_eq!(parse("[]"), None);
    assert_eq!(parse(r#"[{"code": 1}]"#), None);
    assert_eq!(parse(r#"[{"message": "Valid."}, {"code": 1}]"#), None);
    assert_eq!(parse(r#"[{"range": {"start": {"line": 1, "character": 0}}, "message": "No end."}]"#), None);
    assert_eq!(
      parse(r#"[{"range": {"start": {"line": 1}, "end": {"line": 1, "character": 0}}, "message": "No character."}]"#),
      None
    );
    assert_eq!(
      parse(r#"[{"range": {"start": {"line": -1, "character": 0}, "end": {"line": 1, "character": 0}}, "message": "Negative."}]"#),
      None
    );
  }

  #[test]
  fn creates_format_error_from_plugin_message() {
    let err = FormatError::from_plugin_message(r#"{"diagnostics": [{"message": "Failed."}]}"#.to_string());
    assert!(err.downcast_ref::<FormatDiagnosticsError>().is_some());
    let err = FormatError::from_plugin_message("Failed.".to_string());
    assert!(err.downcast_ref::<FormatDiagnosticsError>().is_none());
    assert_eq!(err.to_string(), "Failed.");
  }
}
