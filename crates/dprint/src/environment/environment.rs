use anyhow::Result;
use anyhow::bail;
use std::borrow::Cow;
use std::ffi::OsString;
use std::io;
use std::io::Read;
use std::io::Write;
use std::num::NonZeroUsize;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use url::Url;

use dprint_core::async_runtime::async_trait;
use sys_traits::BaseEnvVar;
use sys_traits::BaseFsCreateDir;
use sys_traits::BaseFsMetadata;
use sys_traits::BaseFsOpen;
use sys_traits::BaseFsRead;
use sys_traits::BaseFsReadDir;
use sys_traits::BaseFsRemoveFile;
use sys_traits::BaseFsRename;
use sys_traits::BaseFsSetPermissions;
use sys_traits::SystemRandom;
use sys_traits::SystemTimeNow;
use sys_traits::ThreadSleep;

use crate::plugins::CompilationResult;
use crate::utils::BasicShowConfirmStrategy;
use crate::utils::DownloadPolicy;
use crate::utils::FileStat;
use crate::utils::LogLevel;
use crate::utils::NpmrcProxy;
use crate::utils::OutputSink;
use crate::utils::ProgressBars;
use crate::utils::PromptTerminal;
use crate::utils::ShowConfirmStrategy;

use super::CanonicalizedPathBuf;

/// An exclusive lock of a file, which is released when it's dropped (see
/// `Environment::try_lock_file`).
pub struct FileLock {
  _guard: Box<dyn std::any::Any + Send + Sync>,
}

impl FileLock {
  pub fn new(guard: impl std::any::Any + Send + Sync) -> Self {
    Self { _guard: Box::new(guard) }
  }
}

impl std::fmt::Debug for FileLock {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("FileLock").finish_non_exhaustive()
  }
}

/// The kind of entry at a path on the file system.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathKind {
  File,
  Dir,
  Symlink,
}

#[derive(Debug, Clone)]
pub enum FilePermissions {
  Std(std::fs::Permissions),
  #[allow(dead_code)]
  Test(TestFilePermissions),
}

impl FilePermissions {
  pub fn readonly(&self) -> bool {
    match self {
      FilePermissions::Std(p) => p.readonly(),
      FilePermissions::Test(p) => p.readonly,
    }
  }
}

#[derive(Default, Debug, Clone)]
pub struct TestFilePermissions {
  pub readonly: bool,
}

pub struct DownloadedFile {
  pub headers: std::collections::HashMap<String, String>,
  pub content: Vec<u8>,
  /// Whether the server responded with 304 Not Modified to a request that
  /// had cache validators (see `DownloadOptions`). The content is empty and
  /// the headers are the ones to update the cached response with.
  pub not_modified: bool,
}

/// How a file should be requested.
#[derive(Debug, Default, Clone, Copy)]
pub struct DownloadOptions<'a> {
  /// Value of the `Authorization` header to send.
  pub auth: Option<&'a str>,
  pub proxy: DownloadProxy<'a>,
  /// Validators of a cached response to send (`If-None-Match` and
  /// `If-Modified-Since`) so the server can respond with 304 Not Modified
  /// instead of the content when it's unchanged.
  pub cache_validators: CacheValidators<'a>,
  /// Make a single attempt with a short timeout instead of retrying, for when
  /// there's a fallback (ex. a cached copy) and the user shouldn't wait on a
  /// server that can't be reached.
  pub fail_fast: bool,
  /// Whether the request is limited to the hosts in `DPRINT_ALLOWED_HOSTS`.
  pub host_restriction: HostRestriction,
  /// Fails when the content is larger than this many bytes, both as
  /// it's sent and once it's decompressed.
  pub max_size: Option<usize>,
}

/// Which hosts a request, what it's redirected to, and its proxy may be on.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum HostRestriction {
  /// Only the ones in `DPRINT_ALLOWED_HOSTS`, when it's set.
  #[default]
  AllowedHosts,
  /// Any host, but always only https (including what it's redirected to).
  ///
  /// IMPORTANT: Only use this for `dprint upgrade`, which the user explicitly
  /// runs and has urls that nothing in a project can change. Otherwise, the hosts
  /// it needs would have to be allowed for everything else (ex. plugins).
  AnyHttps,
}

/// The validators of a cached response that let a server say it's unchanged.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct CacheValidators<'a> {
  /// Value of the cached response's `ETag` header.
  pub etag: Option<&'a str>,
  /// Value of the cached response's `Last-Modified` header.
  pub last_modified: Option<&'a str>,
}

impl CacheValidators<'_> {
  pub fn is_empty(&self) -> bool {
    self.etag.is_none() && self.last_modified.is_none()
  }
}

/// What a request is sent through.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum DownloadProxy<'a> {
  /// The proxy found in the environment (ex. `HTTPS_PROXY`), if any.
  #[default]
  Environment,
  /// This proxy instead of the one found in the environment.
  Url(&'a str),
  /// This proxy instead of the one found in the environment, which is from
  /// an `.npmrc` file that the download policy needs to allow sending
  /// downloads through (see `NpmrcProxy`).
  Npmrc { url: &'a str, source: &'a NpmrcProxy },
  /// No proxy, even when the environment has one.
  Direct,
}

#[async_trait(?Send)]
pub trait UrlDownloader {
  /// Downloads a file without following redirects. Returns the raw response
  /// headers and content. A redirect response will have a `location` header
  /// and empty content.
  async fn download_file_no_redirects(&self, url: &Url, options: DownloadOptions<'_>) -> Result<Option<DownloadedFile>>;

  /// Downloads a file, following redirects, and returns `None` on 404.
  async fn download_file<'a>(&self, url: &'a Url, options: DownloadOptions<'_>) -> Result<(Cow<'a, Url>, Option<DownloadedFile>)> {
    let original_origin = (url.scheme().to_string(), url.host_str().map(|h| h.to_string()), url.port_or_known_default());
    let mut current_url = Cow::Borrowed(url);
    let mut current_options = options;
    for _ in 0..=10 {
      let result = match self.download_file_no_redirects(&current_url, current_options).await? {
        Some(r) => r,
        None => return Ok((current_url, None)),
      };
      if let Some(location) = result.headers.get("location") {
        current_url = Cow::Owned(current_url.join(location)?);
        // drop the auth on a cross-origin redirect
        let new_origin = (
          current_url.scheme().to_string(),
          current_url.host_str().map(|h| h.to_string()),
          current_url.port_or_known_default(),
        );
        if new_origin != original_origin {
          current_options.auth = None;
        }
        continue;
      }
      return Ok((current_url, Some(result)));
    }
    bail!("Too many redirects for {}", url)
  }

  /// Downloads a file, following redirects, and errors when not found.
  async fn download_file_err_404<'a>(&self, url: &'a Url, options: DownloadOptions<'_>) -> Result<(Cow<'a, Url>, DownloadedFile)> {
    match self.download_file(url, options).await {
      Ok((url, Some(value))) => Ok((url, value)),
      Ok((url, None)) => bail!("Error downloading {} - 404 Not Found", url),
      Err(err) => Err(err),
    }
  }
}

// use a macro here so the expression provided is only evaluated when in debug mode
macro_rules! log_debug {
  ($logger:expr, $($arg:tt)*) => {
    if $logger.log_level().is_debug() {
      $logger.__log_stderr_with_level__($crate::utils::LogLevel::Debug, &format!($($arg)*));
    }
  }
}

macro_rules! log_stderr_info {
  ($logger:expr, $single_arg:expr $(,)? ) => {
    if $logger.log_level().is_info() {
      $logger.__log_stderr_with_level__($crate::utils::LogLevel::Info, $single_arg);
    }
  };
  ($logger:expr, $($arg:tt)*) => {
    if $logger.log_level().is_info() {
      $logger.__log_stderr_with_level__($crate::utils::LogLevel::Info, &format!($($arg)*));
    }
  }
}

macro_rules! log_stdout_info {
  ($logger:expr, $single_arg:expr $(,)? ) => {
    if $logger.log_level().is_info() {
      $logger.__log__($single_arg);
    }
  };
  ($logger:expr, $($arg:tt)*) => {
    if $logger.log_level().is_info() {
      $logger.__log__(&format!($($arg)*));
    }
  }
}

macro_rules! log_warn {
  ($logger:expr, $single_arg:expr $(,)? ) => {
    if $logger.log_level().is_warn() {
      $logger.__log_stderr_with_level__($crate::utils::LogLevel::Warn, $single_arg);
    }
  };
  ($logger:expr, $($arg:tt)*) => {
    if $logger.log_level().is_warn() {
      $logger.__log_stderr_with_level__($crate::utils::LogLevel::Warn, &format!($($arg)*));
    }
  }
}

macro_rules! log_error {
  ($logger:expr, $single_arg:expr $(,)? ) => {
    if $logger.log_level().is_error() {
      $logger.__log_stderr_with_level__($crate::utils::LogLevel::Error, $single_arg);
    }
  };
  ($logger:expr, $($arg:tt)*) => {
    if $logger.log_level().is_error() {
      $logger.__log_stderr_with_level__($crate::utils::LogLevel::Error, &format!($($arg)*));
    }
  }
}

macro_rules! log_all {
  ($logger:expr, $single_arg:expr $(,)? ) => {
    $logger.__log_stderr__($single_arg);
  };
  ($logger:expr, $($arg:tt)*) => {
    $logger.__log_stderr__(&format!($($arg)*));
  }
}

/// The paths that files name along with the directory each one is relative
/// to (see `Environment::add_read_path`).
pub type ReadPaths = Vec<(PathBuf, Option<PathBuf>)>;

#[async_trait]
pub trait Environment:
  Clone
  + Send
  + Sync
  + std::fmt::Debug
  + UrlDownloader
  + BaseEnvVar
  + BaseFsCreateDir
  + BaseFsMetadata
  + BaseFsOpen
  + BaseFsRead
  + BaseFsReadDir
  + BaseFsRemoveFile
  + BaseFsRename
  + BaseFsSetPermissions
  + ThreadSleep
  + SystemRandom
  + SystemTimeNow
  + 'static
{
  fn is_real(&self) -> bool;

  fn env_var(&self, name: &str) -> Option<OsString>;

  fn get_staged_files(&self) -> Result<Vec<PathBuf>>;
  /// Resolves the files that have uncommitted changes in the git working
  /// directory: staged, unstaged, and untracked (but not gitignored) files.
  fn get_dirty_files(&self) -> Result<Vec<PathBuf>>;
  /// Resolves the path to git's global excludes file (the `core.excludesFile`
  /// config value, falling back to `$XDG_CONFIG_HOME/git/ignore`). Used only when
  /// global gitignore support is opted into via `DPRINT_GLOBAL_GITIGNORE`. The
  /// path is not guaranteed to exist; the caller handles a missing file when
  /// reading it. Returns `None` only when no path can be resolved at all.
  fn global_gitignore_path(&self) -> Option<PathBuf>;
  fn read_file(&self, file_path: impl AsRef<Path>) -> io::Result<String>;
  fn maybe_read_file(&self, file_path: impl AsRef<Path>) -> io::Result<Option<String>> {
    match self.read_file(file_path) {
      Ok(value) => Ok(Some(value)),
      Err(err) => match err.kind() {
        std::io::ErrorKind::NotFound => Ok(None),
        _ => Err(err),
      },
    }
  }
  fn read_file_bytes(&self, file_path: impl AsRef<Path>) -> io::Result<Vec<u8>>;
  fn write_file(&self, file_path: impl AsRef<Path>, file_text: &str) -> io::Result<()> {
    self.write_file_bytes(file_path, file_text.as_bytes())
  }
  fn write_file_bytes(&self, file_path: impl AsRef<Path>, bytes: &[u8]) -> io::Result<()>;
  /// An atomic write, which will write to a temporary file and then rename it to the destination.
  fn atomic_write_file_bytes(&self, file_path: impl AsRef<Path>, bytes: &[u8]) -> io::Result<()> {
    crate::utils::fs::atomic_write_file_with_retries(self, file_path.as_ref(), bytes, 0o644)
  }
  /// An atomic write of a file the user may keep elsewhere through a symlink
  /// (ex. in a dotfiles repository), which replaces the file the symlink
  /// leads to rather than the symlink, in that file's directory so it's
  /// renamed on the same file system, and keeps that file's permissions.
  ///
  /// It fails rather than writing over what may have something the writer
  /// couldn't read: a symlink that doesn't lead to a file (ex. its volume
  /// isn't mounted yet) and a read-only file.
  fn atomic_write_file_bytes_through_symlinks(&self, file_path: impl AsRef<Path>, bytes: &[u8]) -> io::Result<()> {
    let file_path = file_path.as_ref();
    let file_path = match self.canonicalize(file_path) {
      Ok(canonical_path) => canonical_path.into_path_buf(),
      Err(err) if self.path_kind(file_path) == Some(PathKind::Symlink) => {
        return Err(io::Error::new(
          err.kind(),
          format!("{} is a symlink to a file that can't be found: {:#}", file_path.display(), err),
        ));
      }
      // a file that doesn't exist yet is created at the path
      Err(_) => file_path.to_path_buf(),
    };
    let permissions = self.file_permissions(&file_path).ok();
    if permissions.as_ref().is_some_and(|permissions| permissions.readonly()) {
      return Err(io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!("{} is read-only.", file_path.display()),
      ));
    }
    self.atomic_write_file_bytes(&file_path, bytes)?;
    // the content was written, which a file system that doesn't support permissions doesn't change
    if let Some(permissions) = permissions {
      _ = self.set_file_permissions(&file_path, permissions);
    }
    Ok(())
  }
  fn rename(&self, path_from: impl AsRef<Path>, path_to: impl AsRef<Path>) -> io::Result<()>;
  fn remove_file(&self, file_path: impl AsRef<Path>) -> io::Result<()>;
  fn remove_dir_all(&self, dir_path: impl AsRef<Path>) -> io::Result<()>;
  /// Removes a directory and all of its contents as best-effort cleanup,
  /// logging any failure at debug level rather than returning it. Use this
  /// for cleanup that shouldn't abort the surrounding operation, while still
  /// surfacing the cause in `--log-level=debug` output.
  fn try_remove_dir_all(&self, dir_path: impl AsRef<Path>) {
    if let Err(err) = self.remove_dir_all(dir_path) {
      log_debug!(self, "{:#}", err);
    }
  }
  /// Tries to take an exclusive lock of the file, which is created when it
  /// doesn't exist. The lock is held until it's dropped or the process exits,
  /// and it's `None` when the file is locked already, including by another
  /// lock of this process, or when the path doesn't name the file that was
  /// locked anymore (ex. another process deleted it while this opened it).
  ///
  /// IMPORTANT: It's `flock(2)` on Unix and `LockFileEx` of the whole file on
  /// Windows, which every version of dprint uses for the same files (see
  /// `EditorApprovals` and `SessionFile`), so it never changes.
  fn try_lock_file(&self, file_path: impl AsRef<Path>) -> io::Result<Option<FileLock>>;
  /// Kills any running process whose executable lives under the given directory
  /// and returns how many were killed. Used when clearing the cache so a process
  /// plugin that's still running can't stop its executable from being deleted
  /// (e.g. on Windows a running executable can't be removed). This is best-effort
  /// and never fails.
  fn kill_processes_using_dir(&self, dir_path: impl AsRef<Path>) -> usize;
  /// Kills the other running dprint processes of the user that use this
  /// process's cache directory and whose arguments, which start with the
  /// executable, it says to, and returns how many were killed. Used when
  /// clearing the cache, which the language servers use (ex. their plugins and
  /// session files), so that an editor starts them again with nothing from
  /// before. This is best-effort and never fails.
  fn kill_dprint_processes_using_cache_dir(&self, should_kill: impl Fn(&[String]) -> bool) -> usize;
  /// Gets whether anything exists at the path (follows symlinks, so a broken
  /// symlink does not count as existing).
  fn path_exists(&self, path: impl AsRef<Path>) -> bool;
  /// Gets whether the path exists and is a file (follows symlinks).
  fn path_is_file(&self, path: impl AsRef<Path>) -> bool;
  /// Stats the path in a single call, saying whether it's a file, directory,
  /// or symlink (`None` when the path doesn't exist). Symlinks are not
  /// followed—canonicalize and stat again to see what a symlink points at.
  fn path_kind(&self, path: impl AsRef<Path>) -> Option<PathKind>;
  /// Reads what a symlink points at without following it any further, which
  /// may be relative to the symlink's directory.
  /// Stats a path without opening it or following symlinks. This is an
  /// `Unsupported` error when the system is not capable of it.
  fn file_stat(&self, path: &Path) -> io::Result<FileStat> {
    FileStat::from_symlink_metadata(self, path)
  }
  fn read_link(&self, path: impl AsRef<Path>) -> io::Result<PathBuf>;
  /// Gets whether the directory is the root of an automounter's file system
  /// (ex. `autofs` for `/net` on Linux and macOS), where looking up a child
  /// may mount it from another machine. It doesn't look up the children, so
  /// it doesn't mount them, and on Linux it doesn't mount what an automounter
  /// mounts at the directory itself either (ex. the share of a direct map).
  /// It's `false` when it can't be told.
  fn is_automount_dir(&self, dir_path: impl AsRef<Path>) -> bool;
  /// Gets whether the path is where a share is mounted from another machine
  /// when it's looked up (ex. what Linux marks as an automount point, like an
  /// AFS cell or a DFS link of a CIFS share), without mounting it. It's
  /// `false` when it can't be told.
  fn is_automount_point(&self, path: impl AsRef<Path>) -> bool;
  fn canonicalize(&self, path: impl AsRef<Path>) -> io::Result<CanonicalizedPathBuf>;
  /// Canonicalizes a path that might not exist (ex. an unsaved file in an editor)
  /// by canonicalizing its closest existing ancestor and adding back the rest.
  fn canonicalize_maybe_not_exists(&self, path: impl AsRef<Path>) -> io::Result<CanonicalizedPathBuf> {
    canonicalize_path_maybe_not_exists(path.as_ref(), |path| self.canonicalize(path))
  }
  fn is_absolute_path(&self, path: impl AsRef<Path>) -> bool;
  fn file_permissions(&self, path: impl AsRef<Path>) -> io::Result<FilePermissions>;
  fn set_file_permissions(&self, path: impl AsRef<Path>, permissions: FilePermissions) -> io::Result<()>;
  fn mk_dir_all(&self, path: impl AsRef<Path>) -> io::Result<()>;
  fn cwd(&self) -> CanonicalizedPathBuf;
  fn current_exe(&self) -> io::Result<PathBuf>;
  /// Don't ever call this directly in the code. That's why this has this weird name.
  fn __log__(&self, text: &str);
  /// Don't ever call this directly in the code. That's why this has this weird name.
  fn __log_stderr__(&self, text: &str) {
    self.__log_stderr_with_level__(LogLevel::Info, text);
  }
  /// Don't ever call this directly in the code. That's why this has this weird name.
  fn __log_stderr_with_level__(&self, level: LogLevel, text: &str) {
    self.log_stderr_with_context(level, text, "dprint");
  }
  /// Logs an error to the console providing the context name.
  /// This will cause the logger to output the context name when appropriate.
  /// Ex. Will log the dprint process plugin name.
  fn log_stderr_with_context(&self, level: LogLevel, text: &str, context_name: &str);
  /// Sends what's logged and the progress of what's being done to the sink
  /// instead of stderr from now on (ex. for an editor that shows them).
  fn set_output_sink(&self, sink: Arc<dyn OutputSink>);
  /// Gets what may be downloaded without asking the user.
  fn download_policy(&self) -> DownloadPolicy;
  /// Remembers a path that a file names (ex. a plugin of a config file) with
  /// the directory it's relative to, which is only for what's read without
  /// asking the user (see `take_read_paths`).
  fn add_read_path(&self, path: PathBuf, base: Option<PathBuf>);
  /// Takes the paths that the files that were read name, which is for
  /// allowing the ones on another machine in the editors once the user ran
  /// dprint with them (see `store_network_path_allows`).
  fn take_read_paths(&self) -> ReadPaths;
  /// Only downloads what the policy allows from now on (ex. for an editor),
  /// which includes each redirect. Anything else fails with an
  /// `UntrustedDownloadError`.
  fn set_download_policy(&self, policy: DownloadPolicy);
  /// Watches the files for changes, which may not exist yet. Their
  /// directories need to exist.
  fn watch_files(&self, file_paths: &[PathBuf]) -> io::Result<FilesWatcher>;
  /// Information to force output when the environment is in "machine readable mode".
  fn log_machine_readable(&self, bytes: &[u8]);
  fn log_action_with_progress<TResult: Send + Sync, TCreate: FnOnce(Box<dyn Fn(usize)>) -> TResult + Send + Sync>(
    &self,
    message: &str,
    action: TCreate,
    total_size: usize,
  ) -> TResult;
  fn get_cache_dir(&self) -> CanonicalizedPathBuf;
  fn get_config_dir(&self) -> Option<PathBuf>;
  fn get_home_dir(&self) -> Option<CanonicalizedPathBuf>;
  /// Gets the CPU architecture.
  fn cpu_arch(&self) -> String;
  /// Gets the operating system.
  fn os(&self) -> String;
  fn available_parallelism(&self) -> Option<NonZeroUsize>;
  fn max_threads(&self) -> usize {
    resolve_max_threads(
      self.env_var("DPRINT_MAX_THREADS").as_deref().and_then(|s| s.to_str()),
      self.available_parallelism(),
    )
  }
  /// Gets the CLI version
  fn cli_version(&self) -> String;
  fn get_time_secs(&self) -> u64;
  fn get_selection(&self, prompt_message: &str, item_indent_width: u16, items: &[String]) -> Result<usize>;
  /// The terminal that an interactive prompt draws itself on and reads keys
  /// from, which is all a prompt uses of the terminal (ex. see
  /// `show_multi_select`).
  fn prompt_terminal(&self) -> Box<dyn PromptTerminal + '_>;
  fn confirm(&self, prompt_message: &str, default_value: bool) -> Result<bool> {
    self.confirm_with_strategy(&BasicShowConfirmStrategy {
      prompt: prompt_message,
      default_value,
    })
  }
  fn confirm_with_strategy(&self, strategy: &dyn ShowConfirmStrategy) -> Result<bool>;
  fn run_command_get_status(&self, args: Vec<OsString>) -> io::Result<Option<i32>>;
  fn is_ci(&self) -> bool;
  fn is_terminal_interactive(&self) -> bool;
  fn log_level(&self) -> LogLevel;
  fn set_log_level(&self, log_level: LogLevel);
  fn compile_wasm(&self, wasm_bytes: &[u8]) -> Result<CompilationResult>;
  fn wasm_cache_key(&self) -> String;
  /// Returns the current CPU usage as a value from 0-100.
  async fn cpu_usage(&self) -> u8;
  fn stdout(&self) -> Box<dyn Write + Send>;
  fn stdin(&self) -> Box<dyn Read + Send>;
  fn progress_bars(&self) -> Option<Arc<ProgressBars>> {
    None
  }
  #[cfg(windows)]
  fn ensure_system_path(&self, directory_path: &str) -> io::Result<()>;
  #[cfg(windows)]
  fn remove_system_path(&self, directory_path: &str) -> io::Result<()>;
}

fn resolve_max_threads(env_var: Option<&str>, available_parallelism: Option<NonZeroUsize>) -> usize {
  fn maybe_specified_threads(env_var: Option<&str>) -> Option<usize> {
    let value = env_var?.parse::<usize>().ok()?;
    if value > 0 { Some(value) } else { None }
  }

  let maybe_actual_count = available_parallelism.map(|p| p.get());
  match maybe_specified_threads(env_var) {
    Some(specified_count) => match maybe_actual_count {
      Some(actual_count) if specified_count > actual_count => actual_count,
      _ => specified_count,
    },
    _ => maybe_actual_count.unwrap_or(4),
  }
}

/// Canonicalizes a path that might not exist by going up its ancestors until one
/// canonicalizes, then adding back the remaining path components.
fn canonicalize_path_maybe_not_exists(mut path: &Path, canonicalize: impl Fn(&Path) -> io::Result<CanonicalizedPathBuf>) -> io::Result<CanonicalizedPathBuf> {
  let mut names = Vec::new();
  loop {
    match canonicalize(path) {
      Ok(canonicalized_path) => {
        let mut path = canonicalized_path.into_path_buf();
        for name in names.into_iter().rev() {
          path.push(name);
        }
        return Ok(CanonicalizedPathBuf::new(path));
      }
      Err(err) if err.kind() == io::ErrorKind::NotFound => {
        let Some(name) = path.file_name() else {
          return Err(err);
        };
        names.push(name);
        path = match path.parent() {
          // a relative path's last parent is empty, which is the cwd
          Some(parent) if parent.as_os_str().is_empty() => Path::new("."),
          Some(parent) => parent,
          None => return Err(err),
        };
      }
      Err(err) => return Err(err),
    }
  }
}

/// Watches files for changes (see `Environment::watch_files`), which stops
/// once it's dropped.
pub struct FilesWatcher {
  /// Receives a message when one of the files may have changed, which may be
  /// several messages for one change (ex. an atomic write).
  pub changes: tokio::sync::mpsc::UnboundedReceiver<()>,
  _watcher: Box<dyn std::any::Any>,
}

impl FilesWatcher {
  pub fn new(changes: tokio::sync::mpsc::UnboundedReceiver<()>, watcher: impl std::any::Any) -> Self {
    Self {
      changes,
      _watcher: Box::new(watcher),
    }
  }
}

#[cfg(test)]
mod test {
  use super::*;

  fn real_canonicalize(path: &Path) -> io::Result<CanonicalizedPathBuf> {
    dunce::canonicalize(path).map(CanonicalizedPathBuf::new)
  }

  #[test]
  #[allow(clippy::disallowed_methods)]
  fn should_canonicalize_path_maybe_not_exists() {
    let temp_dir = tempfile::tempdir().unwrap();
    let real_dir = real_canonicalize(temp_dir.path()).unwrap();
    std::fs::create_dir(real_dir.join("sub")).unwrap();
    std::fs::write(real_dir.join("sub").join("file.txt"), "").unwrap();

    // existing path
    let path = temp_dir.path().join("sub").join("file.txt");
    assert_eq!(
      canonicalize_path_maybe_not_exists(&path, real_canonicalize).unwrap().into_path_buf(),
      real_dir.join("sub").join("file.txt")
    );
    // file that doesn't exist in an existing directory
    let path = temp_dir.path().join("sub").join("Untitled.json");
    assert_eq!(
      canonicalize_path_maybe_not_exists(&path, real_canonicalize).unwrap().into_path_buf(),
      real_dir.join("sub").join("Untitled.json")
    );
    // multiple components that don't exist
    let path = temp_dir.path().join("new").join("dir").join("file.txt");
    assert_eq!(
      canonicalize_path_maybe_not_exists(&path, real_canonicalize).unwrap().into_path_buf(),
      real_dir.join("new").join("dir").join("file.txt")
    );
  }

  #[cfg(windows)]
  #[test]
  fn should_canonicalize_path_maybe_not_exists_with_different_casing() {
    let temp_dir = tempfile::tempdir().unwrap();
    let real_dir = real_canonicalize(temp_dir.path()).unwrap();
    // ex. vscode provides paths with a lowercase drive letter
    let lowercase_dir = PathBuf::from(real_dir.to_string_lossy().to_lowercase());
    let path = lowercase_dir.join("Untitled.json");
    assert_eq!(
      canonicalize_path_maybe_not_exists(&path, real_canonicalize).unwrap().into_path_buf(),
      real_dir.join("Untitled.json")
    );
  }

  #[test]
  fn should_error_canonicalize_path_maybe_not_exists_on_other_errors() {
    let result = canonicalize_path_maybe_not_exists(Path::new("/a/b.txt"), |_| Err(io::Error::other("failed")));
    assert_eq!(result.unwrap_err().to_string(), "failed");
  }

  #[test]
  fn should_resolve_num_threads() {
    assert_eq!(resolve_max_threads(None, None), 4);
    assert_eq!(resolve_max_threads(None, NonZeroUsize::new(1)), 1);
    assert_eq!(resolve_max_threads(None, NonZeroUsize::new(4)), 4);
    assert_eq!(resolve_max_threads(Some("2"), NonZeroUsize::new(4)), 2);
    assert_eq!(resolve_max_threads(Some("0"), NonZeroUsize::new(4)), 4);
    assert_eq!(resolve_max_threads(Some("5"), NonZeroUsize::new(4)), 4);
    assert_eq!(resolve_max_threads(Some("4"), NonZeroUsize::new(4)), 4);
  }
}
