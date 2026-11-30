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

  /// Resolves what to use from what's specified on the command line and in the
  /// configuration file.
  pub fn resolve(cli_arg: Option<Self>, config: Option<Self>) -> Self {
    match (cli_arg, config) {
      // only says to enable it, so keep how the configuration file says to do it
      (Some(Self::Auto), Some(config @ (Self::Content | Self::Metadata))) => config,
      (Some(cli_arg), _) => cli_arg,
      (None, config) => config.unwrap_or(Self::Auto),
    }
  }
}

#[cfg(test)]
mod test {
  use super::*;

  #[test]
  fn resolves() {
    use IncrementalMode::*;
    let resolve = IncrementalMode::resolve;
    assert_eq!(resolve(None, None), Auto);
    for mode in [Disabled, Auto, Content, Metadata] {
      assert_eq!(resolve(None, Some(mode)), mode);
      assert_eq!(resolve(Some(mode), None), mode);
      for config in [Disabled, Auto, Content, Metadata] {
        let expected = if mode == Auto && matches!(config, Content | Metadata) { config } else { mode };
        assert_eq!(resolve(Some(mode), Some(config)), expected);
      }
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
