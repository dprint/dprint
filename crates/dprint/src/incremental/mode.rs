use std::ffi::OsString;

use crate::environment::EnvSetting;

pub const INCREMENTAL_ENV_VAR_NAME: &str = "DPRINT_INCREMENTAL";

/// How to determine that a file doesn't need to be formatted because it hasn't
/// changed since it was last known to be formatted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IncrementalMode {
  /// Always formats every file.
  Disabled,
  /// Chooses what's best for the system.
  Auto,
  /// Opens every file and compares its contents.
  Content,
  /// Doesn't open the files whose metadata is the same.
  Metadata,
}

impl IncrementalMode {
  /// The values that can be specified, with the booleans being strings on the
  /// command line and booleans in the configuration file.
  pub const VALUES: [&'static str; 4] = ["true", "false", "content", "metadata"];

  pub fn parse(text: &str) -> Option<Self> {
    match text {
      "true" => Some(Self::Auto),
      "false" => Some(Self::Disabled),
      "content" => Some(Self::Content),
      "metadata" => Some(Self::Metadata),
      _ => None,
    }
  }

  pub fn from_bool(value: bool) -> Self {
    if value { Self::Auto } else { Self::Disabled }
  }

  /// Parses the value of the `DPRINT_INCREMENTAL` environment variable, where an
  /// unknown value is the same as not setting it.
  pub fn parse_env_var(value: Option<OsString>) -> EnvSetting<Option<Self>> {
    let value = value.unwrap_or_default();
    let value = value.to_string_lossy();
    let mode = match value.trim().to_ascii_lowercase().as_str() {
      "" => None,
      "1" => Some(Self::Auto),
      "0" => Some(Self::Disabled),
      text => match Self::parse(text) {
        Some(mode) => Some(mode),
        None => {
          let warning = format!(
            "Ignoring unknown value \"{}\" in {}. Expected \"true\", \"false\", \"content\", or \"metadata\".",
            value, INCREMENTAL_ENV_VAR_NAME,
          );
          return EnvSetting::with_warnings(None, vec![warning]);
        }
      },
    };
    EnvSetting::new(mode)
  }

  /// Resolves what to use from what's specified on the command line, in the
  /// environment variable, and in the configuration file.
  pub fn resolve(cli_arg: Option<Self>, env_var: Option<Self>, config: Option<Self>) -> Self {
    let mut values = [cli_arg, env_var, config].into_iter().flatten();
    match values.next() {
      // only says to enable it, so keep how a lower precedence value says to do it
      Some(Self::Auto) | None => values.find(|value| matches!(value, Self::Content | Self::Metadata)).unwrap_or(Self::Auto),
      Some(mode) => mode,
    }
  }
}

#[cfg(test)]
mod test {
  use super::*;
  use crate::environment::Environment;
  use crate::environment::TestEnvironment;

  #[test]
  fn resolves() {
    use IncrementalMode::*;
    let resolve = IncrementalMode::resolve;
    assert_eq!(resolve(None, None, None), Auto);
    for mode in [Disabled, Auto, Content, Metadata] {
      assert_eq!(resolve(None, None, Some(mode)), mode);
      assert_eq!(resolve(None, Some(mode), None), mode);
      assert_eq!(resolve(Some(mode), None, None), mode);
      for lower in [Disabled, Auto, Content, Metadata] {
        let expected = if mode == Auto && matches!(lower, Content | Metadata) { lower } else { mode };
        assert_eq!(resolve(Some(mode), None, Some(lower)), expected);
        assert_eq!(resolve(Some(mode), Some(lower), None), expected);
        assert_eq!(resolve(None, Some(mode), Some(lower)), expected);
      }
    }
    // all three
    assert_eq!(resolve(Some(Auto), Some(Metadata), Some(Content)), Metadata);
    assert_eq!(resolve(Some(Auto), Some(Disabled), Some(Metadata)), Metadata);
    assert_eq!(resolve(Some(Auto), Some(Auto), Some(Content)), Content);
    assert_eq!(resolve(Some(Auto), Some(Disabled), Some(Disabled)), Auto);
    assert_eq!(resolve(Some(Disabled), Some(Metadata), Some(Content)), Disabled);
    assert_eq!(resolve(Some(Content), Some(Disabled), Some(Metadata)), Content);
  }

  #[test]
  fn parses_env() {
    use IncrementalMode::*;
    let environment = TestEnvironment::new();
    let warning =
      |value: &str| format!("Ignoring unknown value \"{value}\" in DPRINT_INCREMENTAL. Expected \"true\", \"false\", \"content\", or \"metadata\".");
    for (value, expected, warnings) in [
      (None, None, vec![]),
      (Some(""), None, vec![]),
      (Some("1"), Some(Auto), vec![]),
      (Some("true"), Some(Auto), vec![]),
      (Some("0"), Some(Disabled), vec![]),
      (Some(" FALSE "), Some(Disabled), vec![]),
      (Some("content"), Some(Content), vec![]),
      (Some("Metadata"), Some(Metadata), vec![]),
      (Some("Other"), None, vec![warning("Other")]),
    ] {
      environment.set_env_var(INCREMENTAL_ENV_VAR_NAME, value);
      let setting = &environment.env_settings().incremental;
      assert_eq!(setting.value, expected, "{:?}", value);
      setting.log_warnings(&environment);
      assert_eq!(environment.take_stderr_messages(), warnings, "{:?}", value);
    }
  }

  #[test]
  fn parses() {
    for value in IncrementalMode::VALUES {
      assert!(IncrementalMode::parse(value).is_some(), "{}", value);
    }
    assert_eq!(IncrementalMode::parse("other"), None);
  }
}
