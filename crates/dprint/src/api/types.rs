use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use dprint_core::configuration::ConfigKeyMap;
use indexmap::IndexMap;
use serde::Deserialize;
use serde::Serialize;

use crate::incremental::IncrementalMode;
use crate::options::DiffFormat;
use crate::options::FileLineRanges;
use crate::options::FilePatternArgs;
use crate::options::LineRange;
use crate::utils::UnifiedDifferenceOptions;
use crate::utils::get_difference;
use crate::utils::get_unified_difference;

/// File matching patterns and filters.
pub type FilePatterns = FilePatternArgs;

/// Callback invoked for each file formatted by [`crate::Dprint::format`].
pub type OnFormattedFile = Arc<dyn Fn(&FormattedFileEvent<'_>) + Send + Sync>;

/// Callback invoked for each unformatted file found by [`crate::Dprint::check`].
pub type OnUnformattedFile = Arc<dyn Fn(&UnformattedFileEvent<'_>) + Send + Sync>;

/// Event passed to [`FormatOptions::on_file`] for each changed file.
pub struct FormattedFileEvent<'a> {
  pub file_path: &'a Path,
  pub original_bytes: &'a [u8],
  pub formatted_bytes: &'a [u8],
}

impl FormattedFileEvent<'_> {
  /// Renders a diff between original and formatted bytes in the requested format.
  /// Returns `None` if either slice is not valid UTF-8.
  pub fn diff(&self, format: DiffFormat, cwd: Option<&Path>) -> Option<String> {
    render_diff(self.file_path, self.original_bytes, self.formatted_bytes, format, cwd)
  }
}

/// Event passed to [`CheckOptions::on_file`] for each unformatted file.
pub struct UnformattedFileEvent<'a> {
  pub file_path: &'a Path,
  pub original_bytes: &'a [u8],
  pub formatted_bytes: &'a [u8],
}

impl UnformattedFileEvent<'_> {
  /// Renders a diff between original and formatted bytes in the requested format.
  /// Returns `None` if either slice is not valid UTF-8.
  pub fn diff(&self, format: DiffFormat, cwd: Option<&Path>) -> Option<String> {
    render_diff(self.file_path, self.original_bytes, self.formatted_bytes, format, cwd)
  }
}

/// Options for [`crate::Dprint::format`] / [`crate::AsyncDprint::format`].
#[derive(Clone)]
pub struct FormatOptions {
  pub patterns: FilePatterns,
  pub incremental: Option<IncrementalMode>,
  /// Re-format changed files until output stabilizes. Defaults to `true`.
  pub enable_stable_format: bool,
  /// Succeed instead of returning a `NoFilesFound` error when no files match.
  pub allow_no_files: bool,
  /// Optional per-file line ranges to limit formatting to.
  pub line_ranges: Vec<FileLineRanges>,
  /// Retain before/after bytes on each [`FormattedFile`] in [`FormatSummary`].
  /// Defaults to `false` to avoid holding large file contents in memory.
  pub collect_diffs: bool,
  /// Optional callback invoked as each file is formatted.
  pub on_file: Option<OnFormattedFile>,
}

impl Default for FormatOptions {
  fn default() -> Self {
    Self {
      patterns: FilePatterns::default(),
      incremental: None,
      enable_stable_format: true,
      allow_no_files: false,
      line_ranges: Vec::new(),
      collect_diffs: false,
      on_file: None,
    }
  }
}

impl std::fmt::Debug for FormatOptions {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("FormatOptions")
      .field("patterns", &self.patterns)
      .field("incremental", &self.incremental)
      .field("enable_stable_format", &self.enable_stable_format)
      .field("allow_no_files", &self.allow_no_files)
      .field("line_ranges", &self.line_ranges)
      .field("collect_diffs", &self.collect_diffs)
      .field("on_file", &self.on_file.as_ref().map(|_| ".."))
      .finish()
  }
}

/// Summary returned by [`crate::Dprint::format`] / [`crate::AsyncDprint::format`].
#[derive(Debug, Clone, Default)]
pub struct FormatSummary {
  pub formatted_count: usize,
  pub formatted_files: Vec<FormattedFile>,
}

/// Information about a file changed during formatting.
#[derive(Debug, Clone)]
pub struct FormattedFile {
  pub file_path: PathBuf,
  /// Populated when [`FormatOptions::collect_diffs`] is `true`.
  pub original_bytes: Option<Vec<u8>>,
  /// Populated when [`FormatOptions::collect_diffs`] is `true`.
  pub formatted_bytes: Option<Vec<u8>>,
}

impl FormattedFile {
  /// Renders a diff if `original_bytes` and `formatted_bytes` were collected and are valid UTF-8.
  pub fn diff(&self, format: DiffFormat, cwd: Option<&Path>) -> Option<String> {
    let original = self.original_bytes.as_deref()?;
    let formatted = self.formatted_bytes.as_deref()?;
    render_diff(&self.file_path, original, formatted, format, cwd)
  }
}

/// Options for [`crate::Dprint::check`] / [`crate::AsyncDprint::check`].
#[derive(Clone)]
pub struct CheckOptions {
  pub patterns: FilePatterns,
  pub incremental: Option<IncrementalMode>,
  /// Succeed instead of returning a `NoFilesFound` error when no files match.
  pub allow_no_files: bool,
  /// Stop checking as soon as the first unformatted file is found.
  pub fail_fast: bool,
  /// Retain before/after bytes on each [`UnformattedFile`] in [`CheckSummary`].
  /// Defaults to `true`.
  pub collect_diffs: bool,
  /// Optional callback invoked as each unformatted file is found.
  pub on_file: Option<OnUnformattedFile>,
}

impl Default for CheckOptions {
  fn default() -> Self {
    Self {
      patterns: FilePatterns::default(),
      incremental: None,
      allow_no_files: false,
      fail_fast: false,
      collect_diffs: true,
      on_file: None,
    }
  }
}

impl std::fmt::Debug for CheckOptions {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("CheckOptions")
      .field("patterns", &self.patterns)
      .field("incremental", &self.incremental)
      .field("allow_no_files", &self.allow_no_files)
      .field("fail_fast", &self.fail_fast)
      .field("collect_diffs", &self.collect_diffs)
      .field("on_file", &self.on_file.as_ref().map(|_| ".."))
      .finish()
  }
}

/// Summary returned by [`crate::Dprint::check`] / [`crate::AsyncDprint::check`].
#[derive(Debug, Clone, Default)]
pub struct CheckSummary {
  pub unformatted_count: usize,
  pub unformatted_files: Vec<UnformattedFile>,
  pub stopped_early: bool,
}

impl CheckSummary {
  /// Returns `true` when every checked file is already formatted.
  pub fn is_formatted(&self) -> bool {
    self.unformatted_count == 0
  }
}

/// Information about a file that did not match formatted output during a check.
#[derive(Debug, Clone)]
pub struct UnformattedFile {
  pub file_path: PathBuf,
  /// Populated when [`CheckOptions::collect_diffs`] is `true`.
  pub original_bytes: Option<Vec<u8>>,
  /// Populated when [`CheckOptions::collect_diffs`] is `true`.
  pub formatted_bytes: Option<Vec<u8>>,
}

impl UnformattedFile {
  /// Renders a diff if `original_bytes` and `formatted_bytes` were collected and are valid UTF-8.
  pub fn diff(&self, format: DiffFormat, cwd: Option<&Path>) -> Option<String> {
    let original = self.original_bytes.as_deref()?;
    let formatted = self.formatted_bytes.as_deref()?;
    render_diff(&self.file_path, original, formatted, format, cwd)
  }
}

/// Options for [`crate::Dprint::format_text`] / [`crate::AsyncDprint::format_text`].
#[derive(Debug, Clone)]
pub struct FormatTextOptions {
  /// File name or path (used for plugin selection, config overrides, and
  /// config discovery when absolute).
  pub file_path: PathBuf,
  /// Input bytes to format.
  pub file_bytes: Vec<u8>,
  /// Optional exclusion/matching rules applied when `file_path` is absolute and
  /// `apply_exclusions` is `true`.
  pub patterns: FilePatterns,
  /// When `true` and `file_path` is absolute, returns [`FormatTextResult::Ignored`]
  /// if the path is excluded by config or `.gitignore` (matching `--stdin`).
  pub apply_exclusions: bool,
  /// Re-format changed output until it stabilizes. Defaults to `true`.
  pub enable_stable_format: bool,
  /// Optional 1-based line ranges to restrict formatting to.
  pub line_ranges: Vec<LineRange>,
  /// Per-call plugin configuration overrides.
  pub override_config: ConfigKeyMap,
}

impl FormatTextOptions {
  /// Creates options from a file path and raw bytes.
  pub fn new(file_path: impl Into<PathBuf>, file_bytes: impl Into<Vec<u8>>) -> Self {
    Self {
      file_path: file_path.into(),
      file_bytes: file_bytes.into(),
      patterns: FilePatterns::default(),
      apply_exclusions: true,
      enable_stable_format: true,
      line_ranges: Vec::new(),
      override_config: ConfigKeyMap::new(),
    }
  }

  /// Creates options from a file path and UTF-8 string.
  pub fn from_str(file_path: impl Into<PathBuf>, text: impl Into<String>) -> Self {
    Self::new(file_path, text.into().into_bytes())
  }
}

/// Outcome of [`crate::Dprint::format_text`] / [`crate::AsyncDprint::format_text`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FormatTextResult {
  /// Formatting produced modified bytes.
  Formatted(Vec<u8>),
  /// Formatting succeeded with no changes.
  Unchanged,
  /// The file path was excluded by configuration or `.gitignore` rules.
  Ignored,
}

impl FormatTextResult {
  /// Returns `true` if formatting changed the input.
  pub fn is_changed(&self) -> bool {
    matches!(self, Self::Formatted(_))
  }

  /// Returns the formatted bytes if changed, otherwise `None`.
  pub fn as_formatted_bytes(&self) -> Option<&[u8]> {
    match self {
      Self::Formatted(bytes) => Some(bytes),
      Self::Unchanged | Self::Ignored => None,
    }
  }

  /// Returns the formatted bytes if changed, otherwise `original`.
  pub fn into_bytes(self, original: Vec<u8>) -> Vec<u8> {
    match self {
      Self::Formatted(bytes) => bytes,
      Self::Unchanged | Self::Ignored => original,
    }
  }

  /// Returns the formatted text as UTF-8 if changed, otherwise `original`.
  pub fn into_string(self, original: String) -> Result<String, std::string::FromUtf8Error> {
    match self {
      Self::Formatted(bytes) => String::from_utf8(bytes),
      Self::Unchanged | Self::Ignored => Ok(original),
    }
  }
}

/// Options for [`crate::Dprint::output_file_paths`] / [`crate::AsyncDprint::output_file_paths`].
#[derive(Debug, Default, Clone)]
pub struct OutputFilePathsOptions {
  pub patterns: FilePatterns,
}

/// Options for [`crate::Dprint::output_resolved_config`] / [`crate::AsyncDprint::output_resolved_config`].
#[derive(Debug, Default, Clone)]
pub struct OutputResolvedConfigOptions {
  /// When set, restricts the output to plugins that would format this file.
  pub file_path: Option<PathBuf>,
}

/// Resolved plugin configurations returned by `output_resolved_config`.
#[derive(Debug, Clone, Default)]
pub struct ResolvedConfigOutput {
  /// Map from plugin `config_key` to its pretty-printed JSON configuration string.
  pub plugins: IndexMap<String, String>,
}

impl ResolvedConfigOutput {
  /// Formats the resolved configurations as a single JSON object matching the
  /// CLI's `output-resolved-config` output.
  pub fn to_json_string(&self) -> String {
    if self.plugins.is_empty() {
      "{}".to_string()
    } else {
      let entries = self
        .plugins
        .iter()
        .map(|(key, pretty_json)| format!("\"{}\": {}", key, pretty_json))
        .collect::<Vec<_>>()
        .join(",\n");
      let indented = entries.lines().map(|l| format!("  {}", l)).collect::<Vec<_>>().join("\n");
      format!("{{\n{}\n}}", indented)
    }
  }

  /// Parses each plugin's resolved configuration into a [`serde_json::Value`].
  pub fn to_json_values(&self) -> Result<IndexMap<String, serde_json::Value>, serde_json::Error> {
    let mut values = IndexMap::with_capacity(self.plugins.len());
    for (key, json) in &self.plugins {
      values.insert(key.clone(), serde_json::from_str(json)?);
    }
    Ok(values)
  }
}

/// Options for [`crate::Dprint::output_format_times`] / [`crate::AsyncDprint::output_format_times`].
#[derive(Debug, Default, Clone)]
pub struct OutputFormatTimesOptions {
  pub patterns: FilePatterns,
  pub allow_no_files: bool,
}

/// Timing measurement for formatting a single file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileFormatTime {
  pub file_path: PathBuf,
  pub duration: Duration,
}

/// Incremental cache state across all discovered configuration files.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct IncrementalState {
  pub configs: Vec<ConfigIncrementalState>,
}

/// Incremental cache state for a single configuration file.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ConfigIncrementalState {
  pub path: String,
  pub hash: String,
  pub plugins: Vec<PluginIncrementalState>,
}

/// Plugin version entry within [`ConfigIncrementalState`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PluginIncrementalState {
  pub name: String,
  pub version: String,
}

/// License texts for dprint and its configured plugins.
#[derive(Debug, Clone)]
pub struct LicensesInfo {
  pub dprint_license: String,
  pub plugins: Vec<PluginLicense>,
}

/// License text for a single plugin.
#[derive(Debug, Clone)]
pub struct PluginLicense {
  pub name: String,
  pub text: String,
}

/// Editor integration metadata matching `dprint editor-info`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct EditorInfo {
  pub schema_version: u32,
  pub cli_version: String,
  pub config_schema_url: String,
  pub plugins: Vec<EditorPluginInfo>,
}

/// Per-plugin metadata inside [`EditorInfo`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct EditorPluginInfo {
  pub name: String,
  pub version: String,
  pub config_key: String,
  pub file_extensions: Vec<String>,
  pub file_names: Vec<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub config_schema_url: Option<String>,
  pub help_url: String,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub update_url: Option<String>,
}

/// Options for [`crate::Dprint::install_plugins`] / [`crate::AsyncDprint::install_plugins`].
#[derive(Debug, Default, Clone)]
pub struct InstallPluginsOptions {
  /// Also install plugins from configuration files in descendant directories.
  pub recursive: bool,
}

/// Result of installing plugins.
#[derive(Debug, Clone, Default)]
pub struct InstallPluginsSummary {
  pub plugins: Vec<InstalledPlugin>,
}

/// A plugin processed by [`crate::Dprint::install_plugins`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledPlugin {
  pub name: String,
  pub version: String,
  /// `true` if this run downloaded/compiled/extracted the plugin, `false` if it was already cached.
  pub was_set_up: bool,
}

/// Renders a diff between two byte slices if both are valid UTF-8.
pub fn render_diff(file_path: &Path, original_bytes: &[u8], formatted_bytes: &[u8], format: DiffFormat, cwd: Option<&Path>) -> Option<String> {
  let file_text = std::str::from_utf8(original_bytes).ok()?;
  let formatted_text = std::str::from_utf8(formatted_bytes).ok()?;
  Some(match format {
    DiffFormat::Pretty => get_difference(file_text, formatted_text),
    DiffFormat::Unified => {
      let path = cwd.and_then(|base| file_path.strip_prefix(base).ok()).unwrap_or(file_path);
      let display_path = path.to_string_lossy().replace('\\', "/");
      get_unified_difference(UnifiedDifferenceOptions {
        old_text: file_text,
        new_text: formatted_text,
        old_header: &format!("a/{}", display_path),
        new_header: &format!("b/{}", display_path),
      })
    }
  })
}
