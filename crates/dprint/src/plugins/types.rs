use std::fmt;

use crate::environment::Environment;
use crate::plugins::ReceivedPluginInfo;
use crate::utils::ParseNpmSpecifierError;
use crate::utils::PathSource;
use crate::utils::PluginKind;
use crate::utils::ResolveUrlOrFilePathError;
use crate::utils::UntrustedDownloadError;
use crate::utils::parse_checksum_path_or_url;
use crate::utils::parse_npm_specifier;
use crate::utils::resolve_url_or_file_path_to_path_source;
use crate::utils::validate_plugin_extension;

#[derive(Debug, thiserror::Error)]
pub enum ParsePluginSourceReferenceError {
  #[error(transparent)]
  NpmSpecifier(#[from] ParseNpmSpecifierError),
  #[error(transparent)]
  ResolvePath(#[from] ResolveUrlOrFilePathError),
}

impl ParsePluginSourceReferenceError {
  pub fn as_untrusted_download(&self) -> Option<&UntrustedDownloadError> {
    match self {
      Self::ResolvePath(err) => err.as_untrusted_download(),
      Self::NpmSpecifier(_) => None,
    }
  }
}

#[derive(Clone)]
pub struct CompilationResult {
  pub bytes: Vec<u8>,
  pub plugin_info: ReceivedPluginInfo,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PluginSourceReference {
  pub path_source: PathSource,
  pub checksum: Option<String>,
}

impl PluginSourceReference {
  /// Gets the source for display purposes without a checksum.
  pub fn display(&self) -> String {
    self.path_source.display()
  }

  pub fn plugin_kind(&self) -> Option<PluginKind> {
    self.path_source.plugin_kind()
  }

  /// Whether the plugin is downloaded to be used, which is a url or an npm
  /// package with a version as opposed to a file (ex. in node_modules).
  pub fn is_downloaded(&self) -> bool {
    match &self.path_source {
      PathSource::Remote(_) => true,
      PathSource::Npm(npm_source) => npm_source.specifier.version.is_some(),
      PathSource::Local(_) => false,
    }
  }

  /// Whether the plugin is an npm package that's resolved from node_modules,
  /// which is one without a version.
  pub fn is_from_node_modules(&self) -> bool {
    matches!(&self.path_source, PathSource::Npm(npm_source) if npm_source.specifier.version.is_none())
  }

  pub fn without_checksum(&self) -> PluginSourceReference {
    PluginSourceReference {
      path_source: self.path_source.clone(),
      checksum: None,
    }
  }

  pub fn to_full_string(&self) -> String {
    if let Some(checksum) = &self.checksum {
      format!("{}@{}", self.path_source, checksum)
    } else {
      self.path_source.display()
    }
  }

  #[cfg(test)]
  pub fn new_local(path: impl AsRef<std::path::Path>) -> PluginSourceReference {
    use crate::environment::CanonicalizedPathBuf;

    PluginSourceReference {
      path_source: PathSource::new_local(CanonicalizedPathBuf::new_for_testing(path)),
      checksum: None,
    }
  }

  #[cfg(test)]
  pub fn new_remote_from_str(url: &str) -> PluginSourceReference {
    PluginSourceReference {
      path_source: PathSource::new_remote_from_str(url),
      checksum: None,
    }
  }
}

impl fmt::Display for PluginSourceReference {
  fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
    write!(f, "{}", self.to_full_string())
  }
}

pub fn parse_plugin_source_reference(
  text: &str,
  base: &PathSource,
  environment: &impl Environment,
) -> Result<PluginSourceReference, ParsePluginSourceReferenceError> {
  // intercept npm: specifiers before the general checksum/url parsing
  if text.starts_with("npm:") {
    let parsed = parse_npm_specifier(text)?;
    // The parser stays permissive about extensions because npm: specifiers
    // also appear inside process plugin manifests pointing at `.zip` files.
    // For a top-level plugin reference, restrict to `.wasm` / `.json` here.
    validate_plugin_extension(&parsed.specifier, text)?;
    // store the config directory for node_modules resolution. Callers pass the
    // directory to resolve plugin references from, not the config file path.
    let base_dir = match base {
      PathSource::Local(local) => Some(local.path.clone()),
      // a config file from the npm registry, so use the directory it was resolved from
      PathSource::Npm(npm) => npm.base_dir.clone(),
      PathSource::Remote(_) => None,
    };
    return Ok(PluginSourceReference {
      path_source: PathSource::new_npm(parsed.specifier, base_dir),
      checksum: parsed.checksum,
    });
  }

  let checksum_reference = parse_checksum_path_or_url(text);
  let path_source = resolve_url_or_file_path_to_path_source(&checksum_reference.path_or_url, base, environment)?;

  Ok(PluginSourceReference {
    path_source,
    checksum: checksum_reference.checksum,
  })
}

#[cfg(test)]
mod tests {

  use crate::environment::CanonicalizedPathBuf;
  use crate::environment::TestEnvironment;

  use super::*;

  #[test]
  fn should_not_change_how_a_plugin_is_shown() {
    // IMPORTANT: This is how a plugin is stored in the approvals file (see `EditorApprovals`), which every version
    // makes the same way.
    let plugin = PluginSourceReference {
      path_source: PathSource::new_remote_from_str("https://plugins.dprint.dev/exec-0.5.0.json"),
      checksum: Some("abc".to_string()),
    };
    assert_eq!(plugin.to_full_string(), "https://plugins.dprint.dev/exec-0.5.0.json@abc");
    let plugin = PluginSourceReference {
      path_source: PathSource::new_remote_from_str("https://plugins.dprint.dev/exec-0.5.0.json"),
      checksum: None,
    };
    assert_eq!(plugin.to_full_string(), "https://plugins.dprint.dev/exec-0.5.0.json");
    let parsed = crate::utils::parse_npm_specifier("npm:@dprint/exec@0.5.0/plugin.json@abc").unwrap();
    let plugin = PluginSourceReference {
      path_source: PathSource::new_npm(parsed.specifier, None),
      checksum: parsed.checksum,
    };
    assert_eq!(plugin.to_full_string(), "npm:@dprint/exec@0.5.0/plugin.json@abc");
  }

  #[test]
  fn should_parse_plugin_without_checksum() {
    let environment = TestEnvironment::new();
    let result = parse_plugin_source_reference(
      "http://dprint.dev/wasm_plugin.wasm",
      &PathSource::new_local(CanonicalizedPathBuf::new_for_testing("/")),
      &environment,
    )
    .unwrap();
    assert_eq!(
      result,
      PluginSourceReference {
        path_source: PathSource::new_remote_from_str("http://dprint.dev/wasm_plugin.wasm"),
        checksum: None,
      }
    );
  }

  #[test]
  fn should_parse_plugin_with_checksum() {
    let environment = TestEnvironment::new();
    let result = parse_plugin_source_reference(
      "http://dprint.dev/wasm_plugin.wasm@checksum",
      &PathSource::new_local(CanonicalizedPathBuf::new_for_testing("/")),
      &environment,
    )
    .unwrap();
    assert_eq!(
      result,
      PluginSourceReference {
        path_source: PathSource::new_remote_from_str("http://dprint.dev/wasm_plugin.wasm"),
        checksum: Some(String::from("checksum")),
      }
    );
  }

  #[test]
  fn should_not_error_multiple_at_symbols() {
    let environment = TestEnvironment::new();
    let plugin_text = "http://dprint.dev/@other/wasm_plugin.wasm@checksum";
    let result = parse_plugin_source_reference(&plugin_text, &PathSource::new_local(CanonicalizedPathBuf::new_for_testing("/")), &environment).unwrap();
    assert_eq!(
      result,
      PluginSourceReference {
        path_source: PathSource::new_remote_from_str("http://dprint.dev/@other/wasm_plugin.wasm"),
        checksum: Some(String::from("checksum")),
      }
    );
  }

  #[test]
  fn should_parse_non_wasm_plugin_with_checksum() {
    let environment = TestEnvironment::new();
    let result = parse_plugin_source_reference(
      "http://dprint.dev/plugin.json@checksum",
      &PathSource::new_local(CanonicalizedPathBuf::new_for_testing("/")),
      &environment,
    )
    .unwrap();
    assert_eq!(
      result,
      PluginSourceReference {
        path_source: PathSource::new_remote_from_str("http://dprint.dev/plugin.json"),
        checksum: Some(String::from("checksum")),
      }
    );
  }

  #[test]
  fn should_parse_npm_specifier_with_version() {
    let environment = TestEnvironment::new();
    let result = parse_plugin_source_reference(
      "npm:@dprint/typescript@0.23.0",
      &PathSource::new_local(CanonicalizedPathBuf::new_for_testing("/")),
      &environment,
    )
    .unwrap();
    assert!(matches!(result.path_source, PathSource::Npm(_)));
    assert_eq!(result.checksum, None);
    assert_eq!(result.display(), "npm:@dprint/typescript@0.23.0");
  }

  #[test]
  fn should_parse_npm_specifier_with_version_and_checksum() {
    let environment = TestEnvironment::new();
    let result = parse_plugin_source_reference(
      "npm:@dprint/prettier@0.23.0@abc123",
      &PathSource::new_local(CanonicalizedPathBuf::new_for_testing("/")),
      &environment,
    )
    .unwrap();
    assert!(matches!(result.path_source, PathSource::Npm(_)));
    assert_eq!(result.checksum, Some("abc123".to_string()));
    assert_eq!(result.display(), "npm:@dprint/prettier@0.23.0");
    assert_eq!(result.to_full_string(), "npm:@dprint/prettier@0.23.0@abc123");
  }

  #[test]
  fn should_parse_npm_specifier_without_version() {
    let environment = TestEnvironment::new();
    let result = parse_plugin_source_reference(
      "npm:@dprint/typescript",
      &PathSource::new_local(CanonicalizedPathBuf::new_for_testing("/")),
      &environment,
    )
    .unwrap();
    assert!(matches!(result.path_source, PathSource::Npm(_)));
    assert_eq!(result.checksum, None);
    assert_eq!(result.display(), "npm:@dprint/typescript");
  }

  #[test]
  fn should_not_error_for_non_wasm_plugin_no_checksum() {
    // this now errors at a higher level when verifying the checksum instead
    let environment = TestEnvironment::new();
    let result = parse_plugin_source_reference(
      "http://dprint.dev/plugin.json",
      &PathSource::new_local(CanonicalizedPathBuf::new_for_testing("/")),
      &environment,
    )
    .unwrap();
    assert_eq!(
      result,
      PluginSourceReference {
        path_source: PathSource::new_remote_from_str("http://dprint.dev/plugin.json"),
        checksum: None,
      }
    );
  }
}
