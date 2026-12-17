use std::str::FromStr;
use std::sync::Arc;

use crate::cache::RemoteCacheMode;
use crate::env_settings::EnvSettings;
use crate::environment::Environment;
use crate::plugins::AutoInstall;

/// How dprint discovers configuration files.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum ConfigDiscovery {
  /// Search ancestor and descendant directories, falling back to the global config file.
  #[default]
  Default,
  /// Always use the global configuration file.
  Global,
  /// Search ancestor directories only and ignore descendant configuration files.
  IgnoreDescendants,
  /// Disable configuration file discovery entirely.
  Disabled,
}

impl FromStr for ConfigDiscovery {
  type Err = String;

  fn from_str(s: &str) -> Result<Self, Self::Err> {
    match s.to_ascii_lowercase().as_str() {
      "default" | "true" | "1" => Ok(ConfigDiscovery::Default),
      "false" | "0" => Ok(ConfigDiscovery::Disabled),
      "global" => Ok(ConfigDiscovery::Global),
      "ignore-descendants" => Ok(ConfigDiscovery::IgnoreDescendants),
      _ => Err(format!("expected 'default', 'ignore-descendants' or 'false', got '{s}'")),
    }
  }
}

impl ConfigDiscovery {
  pub fn is_global(&self) -> bool {
    matches!(self, ConfigDiscovery::Global)
  }

  pub fn traverse_ancestors(&self) -> bool {
    match self {
      ConfigDiscovery::Default => true,
      ConfigDiscovery::IgnoreDescendants => true,
      ConfigDiscovery::Global => false,
      ConfigDiscovery::Disabled => false,
    }
  }

  pub fn traverse_descendants(&self) -> bool {
    match self {
      ConfigDiscovery::Default => true,
      ConfigDiscovery::IgnoreDescendants => false,
      ConfigDiscovery::Global => false,
      ConfigDiscovery::Disabled => false,
    }
  }
}

/// What to re-fetch from remote servers instead of using cached copies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ReloadArg {
  /// Remote configuration files.
  pub config: bool,
  /// Remote plugins.
  pub plugins: bool,
}

impl FromStr for ReloadArg {
  type Err = String;

  fn from_str(s: &str) -> Result<Self, Self::Err> {
    match s.to_ascii_lowercase().as_str() {
      "all" => Ok(ReloadArg { config: true, plugins: true }),
      "config" => Ok(ReloadArg { config: true, plugins: false }),
      "plugins" => Ok(ReloadArg { config: false, plugins: true }),
      _ => Err(format!("expected 'config', 'plugins' or 'all', got '{s}'")),
    }
  }
}

/// Format used when rendering diffs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DiffFormat {
  /// Human readable diff with line numbers and colors.
  #[default]
  Pretty,
  /// Standard unified diff that can be piped to other tools or applied with `patch`.
  Unified,
}

/// An inclusive range of 1-based line numbers (ex. `10-20`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LineRange {
  pub first: usize,
  pub last: usize,
}

impl LineRange {
  /// Creates a new inclusive 1-based line range. Returns `None` if `first == 0`
  /// or `first > last`.
  pub fn new(first: usize, last: usize) -> Option<Self> {
    if first == 0 || first > last { None } else { Some(Self { first, last }) }
  }
}

/// Ranges of lines to format and the file they're for (ex. `--lines src/main.ts:10-20,35-40`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileLineRanges {
  /// `None` when no file was specified (ex. `--lines 10-20`), which applies to
  /// the single file being formatted.
  pub path: Option<String>,
  pub ranges: Vec<LineRange>,
}

impl FromStr for FileLineRanges {
  type Err = String;

  fn from_str(s: &str) -> Result<Self, Self::Err> {
    fn looks_like_line_ranges(text: &str) -> bool {
      fn is_number(text: &str) -> bool {
        !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit())
      }

      text.split(',').all(|range| {
        let (first, last) = range.split_once('-').unwrap_or((range, range));
        is_number(first) && is_number(last)
      })
    }

    fn parse_line_range(text: &str) -> Result<LineRange, String> {
      fn parse_line(text: &str) -> Result<usize, String> {
        match text.parse::<usize>() {
          Ok(0) => Err("line numbers start at 1".to_string()),
          Ok(line) => Ok(line),
          Err(_) => Err(format!("expected a line number, got '{text}'")),
        }
      }

      // a single line number is a range of that one line
      let (first, last) = text.split_once('-').unwrap_or((text, text));
      let (first, last) = (parse_line(first)?, parse_line(last)?);
      if first > last {
        return Err(format!("the first line ({first}) was after the last line ({last})"));
      }
      Ok(LineRange { first, last })
    }

    // the path may contain colons (ex. C:\file.ts:10-20), so the
    // lines are the most text at the end that looks like them
    let Some(ranges_start) = std::iter::once(0)
      .chain(s.match_indices(':').map(|(i, _)| i + 1))
      .find(|start| looks_like_line_ranges(&s[*start..]))
    else {
      return Err(format!("expected it to end with the lines to format (ex. 10-20), got '{s}'"));
    };
    let path = match ranges_start {
      0 => None,
      1 => return Err("expected a file path before the lines".to_string()),
      _ => Some(s[..ranges_start - 1].to_string()),
    };
    let ranges = s[ranges_start..].split(',').map(parse_line_range).collect::<Result<Vec<_>, _>>()?;
    Ok(FileLineRanges { path, ranges })
  }
}

/// File matching patterns and filters.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct FilePatternArgs {
  /// File patterns or paths to include.
  ///
  /// `None` means none were specified, which differs from `Some(vec![])`
  /// (explicitly empty list matching no files).
  pub include_patterns: Option<Vec<String>>,
  /// Patterns overriding the configuration file's `includes`.
  pub include_pattern_overrides: Option<Vec<String>>,
  /// Additional patterns to exclude.
  pub exclude_patterns: Vec<String>,
  /// Patterns overriding the configuration file's `excludes`.
  pub exclude_pattern_overrides: Option<Vec<String>>,
  /// Whether to allow matching files inside `node_modules`.
  pub allow_node_modules: bool,
  /// Whether to ignore `.gitignore` rules.
  pub no_gitignore: bool,
  /// Only match git staged files.
  pub only_staged: bool,
  /// Only match git dirty (staged, unstaged, untracked) files.
  pub only_dirty: bool,
}

impl FilePatternArgs {
  /// Whether the arguments limit the run to a subset of the files the
  /// configuration would otherwise cover.
  pub fn is_partial_run(&self) -> bool {
    self.include_patterns.is_some()
      || self.include_pattern_overrides.is_some()
      || !self.exclude_patterns.is_empty()
      || self.exclude_pattern_overrides.is_some()
      || self.only_staged
      || self.only_dirty
  }
}

/// Internal options for resolving configuration, plugins, and file scopes.
#[derive(Clone)]
pub(crate) struct ResolveOptions {
  pub config: Option<String>,
  pub plugins: Vec<String>,
  pub reload: ReloadArg,
  pub config_discovery: Option<ConfigDiscovery>,
  pub env_settings: Arc<EnvSettings>,
  pub auto_install: AutoInstall,
  pub allow_no_files: bool,
  pub allow_skipping_paths: bool,
  /// File path used as the starting directory for config discovery when
  /// formatting a single file from memory/stdin.
  pub stdin_file_path: Option<String>,
  /// Whether formatting with a discovered global config file requires
  /// interactive confirmation when no explicit file patterns were provided.
  pub confirm_global_config_fmt: bool,
  /// The include patterns passed by the caller, used when validating whether
  /// empty scopes should error.
  pub include_patterns: Option<Vec<String>>,
  /// Whether direct in-process/bundled plugins were added on the client, which
  /// allows running without a configuration file just like `--plugins`.
  pub has_direct_plugins: bool,
}

impl ResolveOptions {
  pub fn new(env_settings: Arc<EnvSettings>) -> Self {
    let auto_install = env_settings.auto_install.value;
    Self {
      config: None,
      plugins: Vec::new(),
      reload: ReloadArg::default(),
      config_discovery: None,
      env_settings,
      auto_install,
      allow_no_files: false,
      allow_skipping_paths: false,
      stdin_file_path: None,
      confirm_global_config_fmt: false,
      include_patterns: None,
      has_direct_plugins: false,
    }
  }

  #[cfg(test)]
  pub fn empty() -> Self {
    Self::new(EnvSettings::empty())
  }

  pub fn has_explicit_plugins(&self) -> bool {
    !self.plugins.is_empty() || self.has_direct_plugins
  }

  pub fn remote_cache_mode(&self) -> RemoteCacheMode {
    if self.reload.config { RemoteCacheMode::Reload } else { RemoteCacheMode::Use }
  }

  pub fn extends_remote_cache_mode(&self) -> RemoteCacheMode {
    if self.auto_install.config_files {
      self.remote_cache_mode()
    } else {
      RemoteCacheMode::CacheOnly { reload: self.reload.config }
    }
  }

  pub fn config_discovery_arg_set(&self) -> bool {
    self.config_discovery.is_some()
  }

  pub fn config_discovery(&self, env: &impl Environment) -> ConfigDiscovery {
    match self.config_discovery {
      Some(value) => value,
      None => env
        .env_var("DPRINT_CONFIG_DISCOVERY")
        .as_ref()
        .and_then(|value| value.to_str())
        .and_then(|value| ConfigDiscovery::from_str(value).ok())
        .unwrap_or(ConfigDiscovery::Default),
    }
  }
}
