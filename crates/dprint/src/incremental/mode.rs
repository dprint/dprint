use crate::environment::Environment;

const INCREMENTAL_ENV_VAR_NAME: &str = "DPRINT_INCREMENTAL";

/// Warns about an unknown value in the `DPRINT_INCREMENTAL` environment variable,
/// which is separate from getting its value so it's only done once.
pub fn warn_unknown_incremental_value(environment: &impl Environment) {
  if let Err(value) = IncrementalMode::parse_env(environment) {
    log_warn!(
      environment,
      "Ignoring unknown value \"{}\" in {}. Expected \"true\", \"false\", \"content\", or \"metadata\".",
      value,
      INCREMENTAL_ENV_VAR_NAME,
    );
  }
}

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

  /// Gets the value of the `DPRINT_INCREMENTAL` environment variable, where an
  /// unknown value is the same as not setting it.
  pub fn from_env(environment: &impl Environment) -> Option<Self> {
    Self::parse_env(environment).ok().flatten()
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

  /// Gets the value of the environment variable or the unknown value as an error.
  fn parse_env(environment: &impl Environment) -> Result<Option<Self>, String> {
    let Some(value) = environment.env_var(INCREMENTAL_ENV_VAR_NAME) else {
      return Ok(None);
    };
    let value = value.to_string_lossy();
    match value.trim().to_ascii_lowercase().as_str() {
      "" => Ok(None),
      "1" => Ok(Some(Self::Auto)),
      "0" => Ok(Some(Self::Disabled)),
      text => Self::parse(text).map(Some).ok_or_else(|| value.to_string()),
    }
  }
}

#[cfg(test)]
mod test {
  use super::*;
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
    assert_eq!(IncrementalMode::from_env(&environment), None);
    for (value, expected) in [
      ("", None),
      ("1", Some(Auto)),
      ("true", Some(Auto)),
      ("0", Some(Disabled)),
      (" FALSE ", Some(Disabled)),
      ("content", Some(Content)),
      ("Metadata", Some(Metadata)),
    ] {
      environment.set_env_var("DPRINT_INCREMENTAL", Some(value));
      assert_eq!(IncrementalMode::parse_env(&environment), Ok(expected), "{:?}", value);
    }
    environment.set_env_var("DPRINT_INCREMENTAL", Some("Other"));
    assert_eq!(IncrementalMode::parse_env(&environment), Err("Other".to_string()));
    assert_eq!(IncrementalMode::from_env(&environment), None);
  }

  #[test]
  fn parses() {
    for value in IncrementalMode::VALUES {
      assert!(IncrementalMode::parse(value).is_some(), "{}", value);
    }
    assert_eq!(IncrementalMode::parse("other"), None);
  }
}
