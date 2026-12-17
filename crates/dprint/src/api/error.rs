use dprint_core::plugins::FormatError;
use dprint_core::plugins::error_to_string;
use thiserror::Error;

use crate::configuration::ResolveConfigError;
use crate::format::RunParallelizedError;
use crate::paths::NoFilesFoundError;
use crate::resolution::NoPluginsFoundError;
use crate::resolution::ResolvePluginsError;
use crate::resolution::ResolveScopeAndPathsError;
use crate::resolution::ValidateScopeError;
use crate::utils::GlobMatcherError;

pub(crate) const GENERAL_EXIT_CODE: i32 = 1;
pub(crate) const RESOLVE_CONFIG_EXIT_CODE: i32 = 11;
pub(crate) const RESOLVE_PLUGINS_EXIT_CODE: i32 = 12;
pub(crate) const NO_PLUGINS_FOUND_EXIT_CODE: i32 = 13;
pub(crate) const NO_FILES_FOUND_EXIT_CODE: i32 = 14;
/// Exit code used by the CLI when files are not formatted.
pub const CHECK_FAILED_EXIT_CODE: i32 = 20;

/// Broad category for a [`DprintError`], matching the CLI's error exit codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DprintErrorKind {
  /// Error resolving or parsing configuration.
  Config,
  /// Error resolving, downloading, compiling, or initializing a plugin.
  ResolvePlugins,
  /// No plugins were configured or supplied.
  NoPluginsFound,
  /// No matching files were found to format or check.
  NoFilesFound,
  /// Error while formatting one or more files.
  Format,
  /// Filesystem or I/O error.
  Io,
  /// Invalid option or argument combination.
  InvalidArgument,
  /// Any other error.
  Other,
}

impl DprintErrorKind {
  /// Corresponding CLI exit code for this error kind.
  pub fn exit_code(self) -> i32 {
    match self {
      Self::Config => RESOLVE_CONFIG_EXIT_CODE,
      Self::ResolvePlugins => RESOLVE_PLUGINS_EXIT_CODE,
      Self::NoPluginsFound => NO_PLUGINS_FOUND_EXIT_CODE,
      Self::NoFilesFound => NO_FILES_FOUND_EXIT_CODE,
      Self::Format | Self::Io | Self::InvalidArgument | Self::Other => GENERAL_EXIT_CODE,
    }
  }
}

/// Error returned by operations on [`crate::Dprint`] and [`crate::AsyncDprint`].
#[derive(Debug, Error)]
#[error("{}", error_to_string(.inner.as_ref()))]
pub struct DprintError {
  kind: DprintErrorKind,
  inner: Box<dyn std::error::Error + Send + Sync + 'static>,
}

impl DprintError {
  pub(crate) fn new(kind: DprintErrorKind, err: impl std::error::Error + Send + Sync + 'static) -> Self {
    Self { kind, inner: Box::new(err) }
  }

  pub(crate) fn message(kind: DprintErrorKind, msg: impl Into<String>) -> Self {
    Self {
      kind,
      inner: msg.into().into(),
    }
  }

  /// Broad category for this error.
  pub fn kind(&self) -> DprintErrorKind {
    self.kind
  }

  /// Corresponding CLI exit code for this error.
  pub fn exit_code(&self) -> i32 {
    self.kind.exit_code()
  }
}

impl From<std::io::Error> for DprintError {
  fn from(err: std::io::Error) -> Self {
    Self::new(DprintErrorKind::Io, err)
  }
}

impl From<ResolveConfigError> for DprintError {
  fn from(err: ResolveConfigError) -> Self {
    Self::new(DprintErrorKind::Config, err)
  }
}

impl From<ResolvePluginsError> for DprintError {
  fn from(err: ResolvePluginsError) -> Self {
    Self::new(DprintErrorKind::ResolvePlugins, err)
  }
}

impl From<NoPluginsFoundError> for DprintError {
  fn from(err: NoPluginsFoundError) -> Self {
    Self::new(DprintErrorKind::NoPluginsFound, err)
  }
}

impl From<NoFilesFoundError> for DprintError {
  fn from(err: NoFilesFoundError) -> Self {
    Self::new(DprintErrorKind::NoFilesFound, err)
  }
}

impl From<ValidateScopeError> for DprintError {
  fn from(err: ValidateScopeError) -> Self {
    match err {
      ValidateScopeError::ResolveConfig(err) => err.into(),
      ValidateScopeError::NoPluginsFound(err) => err.into(),
      ValidateScopeError::NoFilesFound(err) => err.into(),
    }
  }
}

impl From<ResolveScopeAndPathsError> for DprintError {
  fn from(err: ResolveScopeAndPathsError) -> Self {
    let kind = match &err {
      ResolveScopeAndPathsError::ResolveConfig(_) => DprintErrorKind::Config,
      ResolveScopeAndPathsError::ResolvePlugins(_) => DprintErrorKind::ResolvePlugins,
      ResolveScopeAndPathsError::Io(_) => DprintErrorKind::Io,
      ResolveScopeAndPathsError::ResolveMainConfigPath(_)
      | ResolveScopeAndPathsError::GetFilePaths(_)
      | ResolveScopeAndPathsError::NoConfigFileForOutsidePath { .. } => DprintErrorKind::Other,
    };
    Self::new(kind, err)
  }
}

impl From<RunParallelizedError> for DprintError {
  fn from(err: RunParallelizedError) -> Self {
    let kind = match &err {
      RunParallelizedError::Io(_) => DprintErrorKind::Io,
      RunParallelizedError::Format(_) | RunParallelizedError::Failed(_) => DprintErrorKind::Format,
    };
    Self::new(kind, err)
  }
}

impl From<FormatError> for DprintError {
  fn from(err: FormatError) -> Self {
    Self::new(DprintErrorKind::Format, err)
  }
}

impl From<GlobMatcherError> for DprintError {
  fn from(err: GlobMatcherError) -> Self {
    Self::new(DprintErrorKind::InvalidArgument, err)
  }
}

impl From<serde_json::Error> for DprintError {
  fn from(err: serde_json::Error) -> Self {
    Self::new(DprintErrorKind::Other, err)
  }
}
