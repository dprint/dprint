use once_cell::sync::OnceCell;
use parking_lot::Mutex;
use std::borrow::Cow;
use std::collections::HashMap;
use std::collections::HashSet;
use std::ffi::OsStr;
use std::ffi::OsString;
use std::fs;
use std::hash::Hash;
use std::io;
use std::num::NonZeroUsize;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::time::SystemTime;
use sys_traits::BaseEnvVar;
use sys_traits::BaseFsCreateDir;
use sys_traits::BaseFsMetadata;
use sys_traits::BaseFsOpen;
use sys_traits::BaseFsRead;
use sys_traits::BaseFsReadDir;
use sys_traits::BaseFsRemoveFile;
use sys_traits::BaseFsRename;
use sys_traits::BaseFsSetPermissions;
use sys_traits::CreateDirOptions;
use sys_traits::SystemRandom;
use sys_traits::SystemTimeNow;
use sys_traits::ThreadSleep;
use sys_traits::impls::RealSys;
use sysinfo::ProcessRefreshKind;
use sysinfo::System;
use sysinfo::UpdateKind;

use dprint_core::async_runtime::async_trait;

use super::CanonicalizedPathBuf;
use super::DownloadedFile;
use super::Environment;
use super::FileLock;
use super::FilePermissions;
#[cfg(feature = "cli")]
use super::FilesWatcher;
use super::PathKind;
use super::UrlDownloader;
use crate::plugins::CompilationResult;
use crate::plugins::WasmError;
use crate::utils::AllowedRequest;
use crate::utils::DownloadError;
use crate::utils::DownloadPolicy;
use crate::utils::FastInsecureHasher;
use crate::utils::FileStat;
use crate::utils::LogLevel;
use crate::utils::Logger;
use crate::utils::LoggerOptions;
#[cfg(feature = "cli")]
use crate::utils::LoggerPromptTerminal;
use crate::utils::OutputSink;
use crate::utils::ProgressBars;
use crate::utils::ProgressBarsCell;
use crate::utils::PromptError;
#[cfg(feature = "cli")]
use crate::utils::PromptTerminal;
use crate::utils::RealUrlDownloader;
use crate::utils::ShowConfirmStrategy;
use crate::utils::UnsafelyIgnoreCertificates;
use crate::utils::is_terminal_interactive;
use crate::utils::log_action_with_progress;
#[cfg(feature = "cli")]
use crate::utils::show_confirm;
#[cfg(feature = "cli")]
use crate::utils::show_select;

// cache the global gitignore path because resolving it spawns a git subprocess
// and the path is stable for the process (used by the lsp and editor-service,
// which rebuild their file matchers on every config change)
static CACHED_GLOBAL_GITIGNORE_PATH: OnceCell<Option<PathBuf>> = OnceCell::new();
// cache the home dir because it's looked up for every `.config` directory
static CACHED_HOME_DIR: OnceCell<Option<CanonicalizedPathBuf>> = OnceCell::new();

pub struct RealEnvironmentOptions {
  pub log_level: LogLevel,
  pub is_stdout_machine_readable: bool,
  pub closed_stdout_exit_code: Option<i32>,
  pub cwd: Option<PathBuf>,
  pub cache_dir: Option<PathBuf>,
  pub env_vars: Option<HashMap<OsString, OsString>>,
  pub non_interactive: bool,
  pub output_sink: Option<Arc<dyn OutputSink>>,
}

impl Default for RealEnvironmentOptions {
  fn default() -> Self {
    Self {
      log_level: LogLevel::Info,
      is_stdout_machine_readable: false,
      closed_stdout_exit_code: None,
      cwd: None,
      cache_dir: None,
      env_vars: None,
      non_interactive: false,
      output_sink: None,
    }
  }
}

#[derive(Clone)]
pub struct RealEnvironment {
  cwd: CanonicalizedPathBuf,
  cache_dir: CanonicalizedPathBuf,
  env_vars: Option<Arc<HashMap<OsString, OsString>>>,
  non_interactive: bool,
  progress_bars: ProgressBarsCell,
  url_downloader: Arc<RealUrlDownloader>,
  logger: Arc<Logger>,
  system: Arc<Mutex<System>>,
  download_policy: Arc<Mutex<DownloadPolicy>>,
  read_paths: Arc<Mutex<super::ReadPaths>>,
}

impl RealEnvironment {
  pub fn new(options: RealEnvironmentOptions) -> io::Result<RealEnvironment> {
    let logger = Arc::new(Logger::new(&LoggerOptions {
      initial_context_name: "dprint".to_string(),
      is_stdout_machine_readable: options.is_stdout_machine_readable,
      closed_stdout_exit_code: options.closed_stdout_exit_code,
      log_level: options.log_level,
    }));
    let progress_bars = if let Some(sink) = options.output_sink {
      logger.set_sink(sink.clone());
      ProgressBarsCell::new(Some(Arc::new(ProgressBars::with_sink(sink))))
    } else if options.non_interactive {
      ProgressBarsCell::new(None)
    } else {
      ProgressBarsCell::new(ProgressBars::new(&logger).map(Arc::new))
    };
    let cwd = match options.cwd {
      Some(cwd) => canonicalize_path(cwd)?,
      None => {
        #[allow(clippy::disallowed_methods)]
        let current_dir = std::env::current_dir().map_err(|err| io::Error::new(err.kind(), format!("Error getting current working directory: {:#}", err)))?;
        canonicalize_path(current_dir)?
      }
    };
    let env_vars = options.env_vars.filter(|m| !m.is_empty()).map(Arc::new);
    let cache_dir = resolve_cache_dir(options.cache_dir, env_vars.as_deref())
      .map_err(|err| io::Error::new(err.kind(), format!("Error creating cache directory: {:#}", err)))?;
    let url_downloader = Arc::new(RealUrlDownloader::new(
      progress_bars.clone(),
      logger.clone(),
      UnsafelyIgnoreCertificates::from_env(),
    ));
    let environment = RealEnvironment {
      cwd,
      cache_dir,
      env_vars,
      non_interactive: options.non_interactive,
      url_downloader,
      logger,
      progress_bars,
      system: Default::default(),
      download_policy: Default::default(),
      read_paths: Default::default(),
    };

    Ok(environment)
  }

  /// Whether some output was lost for a reason other than the reader closing the pipe.
  pub fn had_write_error(&self) -> bool {
    self.logger.had_write_error()
  }

  /// Expands a leading `~` to the user's home directory, mirroring how git
  /// expands `core.excludesFile`.
  fn expand_user_path(&self, value: &str) -> Option<PathBuf> {
    if value == "~" {
      Some(self.get_home_dir()?.into_path_buf())
    } else if let Some(rest) = value.strip_prefix("~/") {
      Some(self.get_home_dir()?.join(rest))
    } else {
      Some(PathBuf::from(value))
    }
  }

  /// Resolves git's global excludes file path. Prefer the cached
  /// `global_gitignore_path` over calling this directly, as this spawns a git
  /// subprocess.
  fn resolve_global_gitignore_path(&self) -> Option<PathBuf> {
    // prefer the path configured via `git config core.excludesFile`
    let configured = Command::new("git")
      .arg("config")
      .arg("--get")
      .arg("core.excludesFile")
      .output()
      .ok()
      .filter(|output| output.status.success())
      .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
      .filter(|value| !value.is_empty());

    match configured {
      Some(value) => self.expand_user_path(&value),
      None => {
        // git's default location when `core.excludesFile` is unset
        let base = match std::env::var_os("XDG_CONFIG_HOME").filter(|value| !value.is_empty()) {
          Some(xdg) => PathBuf::from(xdg),
          None => self.get_home_dir()?.join(".config"),
        };
        Some(base.join("git").join("ignore"))
      }
    }
  }

  #[cfg(test)]
  pub fn run_test_with_real_env(run_with_env: impl Fn(RealEnvironment) -> dprint_core::async_runtime::LocalBoxFuture<'static, ()>) {
    let rt = tokio::runtime::Builder::new_current_thread()
      .enable_io()
      .enable_time()
      .thread_stack_size(crate::plugins::WASM_PLUGIN_THREAD_STACK_SIZE)
      .build()
      .unwrap();
    let env = RealEnvironment::new(RealEnvironmentOptions {
      log_level: LogLevel::Info,
      is_stdout_machine_readable: false,
      closed_stdout_exit_code: None,
      ..Default::default()
    })
    .unwrap();

    rt.block_on(async move { run_with_env(env).await });
  }
}

impl std::fmt::Debug for RealEnvironment {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("RealEnvironment").finish()
  }
}

impl BaseFsCreateDir for RealEnvironment {
  fn base_fs_create_dir(&self, path: &Path, options: &CreateDirOptions) -> io::Result<()> {
    RealSys.base_fs_create_dir(path, options)
  }
}

impl BaseEnvVar for RealEnvironment {
  fn base_env_var_os(&self, key: &OsStr) -> Option<OsString> {
    if let Some(env_vars) = &self.env_vars
      && let Some(value) = env_vars.get(key)
    {
      return Some(value.clone());
    }
    RealSys.base_env_var_os(key)
  }
}

impl BaseFsMetadata for RealEnvironment {
  type Metadata = sys_traits::impls::RealFsMetadata;

  fn base_fs_metadata(&self, path: &Path) -> io::Result<Self::Metadata> {
    RealSys.base_fs_metadata(path)
  }

  fn base_fs_symlink_metadata(&self, path: &Path) -> io::Result<Self::Metadata> {
    RealSys.base_fs_symlink_metadata(path)
  }
}

impl BaseFsOpen for RealEnvironment {
  type File = sys_traits::impls::RealFsFile;

  fn base_fs_open(&self, path: &Path, options: &sys_traits::OpenOptions) -> io::Result<Self::File> {
    RealSys.base_fs_open(path, options)
  }
}

impl BaseFsRead for RealEnvironment {
  fn base_fs_read(&self, path: &Path) -> io::Result<Cow<'static, [u8]>> {
    RealSys.base_fs_read(path)
  }
}

impl BaseFsReadDir for RealEnvironment {
  type ReadDirEntry = <RealSys as BaseFsReadDir>::ReadDirEntry;

  fn base_fs_read_dir(&self, path: &Path) -> io::Result<Box<dyn Iterator<Item = io::Result<Self::ReadDirEntry>>>> {
    RealSys.base_fs_read_dir(path)
  }
}

impl BaseFsRemoveFile for RealEnvironment {
  fn base_fs_remove_file(&self, path: &Path) -> io::Result<()> {
    RealSys.base_fs_remove_file(path)
  }
}

impl BaseFsRename for RealEnvironment {
  fn base_fs_rename(&self, from: &Path, to: &Path) -> io::Result<()> {
    RealSys.base_fs_rename(from, to)
  }
}

impl BaseFsSetPermissions for RealEnvironment {
  fn base_fs_set_permissions(&self, path: &Path, mode: u32) -> io::Result<()> {
    RealSys.base_fs_set_permissions(path, mode)
  }
}

impl ThreadSleep for RealEnvironment {
  fn thread_sleep(&self, duration: std::time::Duration) {
    std::thread::sleep(duration);
  }
}

impl SystemRandom for RealEnvironment {
  fn sys_random(&self, buf: &mut [u8]) -> io::Result<()> {
    use rand::RngCore;
    rand::rng().fill_bytes(buf);
    Ok(())
  }
}

impl SystemTimeNow for RealEnvironment {
  fn sys_time_now(&self) -> SystemTime {
    SystemTime::now()
  }
}

#[async_trait(?Send)]
impl UrlDownloader for RealEnvironment {
  async fn send_request(&self, request: &AllowedRequest<'_>) -> Result<Option<DownloadedFile>, DownloadError> {
    log_debug!(self, "Downloading url: {}", request.url());
    self.url_downloader.download(request).await
  }
}

#[async_trait]
impl Environment for RealEnvironment {
  fn is_real(&self) -> bool {
    true
  }

  fn env_var(&self, name: &str) -> Option<OsString> {
    self.base_env_var_os(OsStr::new(name))
  }

  fn read_file(&self, file_path: impl AsRef<Path>) -> io::Result<String> {
    let bytes = self.read_file_bytes(file_path.as_ref())?;
    String::from_utf8(bytes).map_err(|err| {
      io::Error::new(
        io::ErrorKind::InvalidData,
        format!("Error converting file to utf8 {}: {:#}", file_path.as_ref().display(), err),
      )
    })
  }

  fn read_file_bytes(&self, file_path: impl AsRef<Path>) -> io::Result<Vec<u8>> {
    log_debug!(self, "Reading file: {}", file_path.as_ref().display());
    #[allow(clippy::disallowed_methods)]
    match fs::read(&file_path) {
      Ok(bytes) => Ok(bytes),
      Err(err) => Err(io::Error::new(
        err.kind(),
        format!("Error reading file {}: {:#}", file_path.as_ref().display(), err),
      )),
    }
  }

  fn get_staged_files(&self) -> io::Result<Vec<PathBuf>> {
    let output = Command::new("git")
      .current_dir(self.cwd())
      .arg("diff")
      .arg("--name-only")
      .arg("--relative")
      .arg("--staged")
      .arg("--diff-filter=ACMR")
      .output()?;

    Ok(String::from_utf8_lossy(&output.stdout).lines().map(PathBuf::from).collect())
  }

  fn get_dirty_files(&self) -> io::Result<Vec<PathBuf>> {
    // collect every file with uncommitted changes in the working directory:
    // unstaged tracked changes, staged tracked changes, and untracked files
    // that aren't gitignored. each is gathered the same way `get_staged_files`
    // gathers staged files so the behaviour (e.g. renamed files yielding their
    // new path, deletions being skipped) stays consistent.
    let cwd = self.cwd();
    let git_lines = |args: &[&str]| -> io::Result<Vec<PathBuf>> {
      let output = Command::new("git").current_dir(&cwd).args(args).output()?;
      Ok(String::from_utf8_lossy(&output.stdout).lines().map(PathBuf::from).collect())
    };

    let mut files = Vec::new();
    let mut seen = HashSet::new();
    let groups = [
      // unstaged tracked changes
      git_lines(&["diff", "--name-only", "--relative", "--diff-filter=ACMR"])?,
      // staged tracked changes
      git_lines(&["diff", "--name-only", "--relative", "--staged", "--diff-filter=ACMR"])?,
      // untracked files that aren't gitignored
      git_lines(&["ls-files", "--others", "--exclude-standard"])?,
    ];
    for file in groups.into_iter().flatten() {
      if seen.insert(file.clone()) {
        files.push(file);
      }
    }
    Ok(files)
  }

  fn global_gitignore_path(&self) -> Option<PathBuf> {
    CACHED_GLOBAL_GITIGNORE_PATH.get_or_init(|| self.resolve_global_gitignore_path()).clone()
  }

  fn write_file_bytes(&self, file_path: impl AsRef<Path>, bytes: &[u8]) -> io::Result<()> {
    log_debug!(self, "Writing file: {}", file_path.as_ref().display());
    #[allow(clippy::disallowed_methods)]
    match fs::write(&file_path, bytes) {
      Ok(_) => Ok(()),
      Err(err) => Err(io::Error::new(
        err.kind(),
        format!("Error writing file '{}': {:#}", file_path.as_ref().display(), err),
      )),
    }
  }

  fn rename(&self, path_from: impl AsRef<Path>, path_to: impl AsRef<Path>) -> io::Result<()> {
    log_debug!(self, "Renaming {} -> {}", path_from.as_ref().display(), path_to.as_ref().display());
    #[allow(clippy::disallowed_methods)]
    fs::rename(&path_from, &path_to).map_err(|err| {
      io::Error::new(
        err.kind(),
        format!(
          "Error renaming '{}' to '{}': {:#}",
          path_from.as_ref().display(),
          path_to.as_ref().display(),
          err
        ),
      )
    })
  }

  fn remove_file(&self, file_path: impl AsRef<Path>) -> io::Result<()> {
    log_debug!(self, "Deleting file: {}", file_path.as_ref().display());
    #[allow(clippy::disallowed_methods)]
    match fs::remove_file(&file_path) {
      Ok(_) => Ok(()),
      Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
      Err(err) => Err(io::Error::new(
        err.kind(),
        format!("Error deleting file '{}': {:#}", file_path.as_ref().display(), err),
      )),
    }
  }

  fn remove_dir_all(&self, dir_path: impl AsRef<Path>) -> io::Result<()> {
    log_debug!(self, "Deleting directory: {}", dir_path.as_ref().display());
    #[allow(clippy::disallowed_methods)]
    match fs::remove_dir_all(&dir_path) {
      Ok(_) => Ok(()),
      Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
      Err(err) => Err(io::Error::new(
        err.kind(),
        format!("Error deleting directory '{}': {:#}", dir_path.as_ref().display(), err),
      )),
    }
  }

  fn kill_processes_using_dir(&self, dir_path: impl AsRef<Path>) -> usize {
    let dir_path = dir_path.as_ref();
    let refresh = |system: &mut System| system.refresh_processes(sysinfo::ProcessesToUpdate::All, true);
    kill_processes(self, refresh, |process, _| {
      let Some(exe) = process.exe() else {
        return false;
      };
      if exe.starts_with(dir_path) {
        log_debug!(self, "Killing process {} using executable: {}", process.pid(), exe.display());
        true
      } else {
        false
      }
    })
  }

  fn kill_dprint_processes_using_cache_dir(&self, should_kill: impl Fn(&[String]) -> bool) -> usize {
    let cache_dir = self.get_cache_dir();
    // the arguments and the environment variables of a process aren't refreshed by default
    let refresh = |system: &mut System| {
      let refresh_kind = ProcessRefreshKind::nothing()
        .with_exe(UpdateKind::OnlyIfNotSet)
        .with_cmd(UpdateKind::OnlyIfNotSet)
        .with_environ(UpdateKind::OnlyIfNotSet)
        .with_user(UpdateKind::OnlyIfNotSet);
      system.refresh_processes_specifics(sysinfo::ProcessesToUpdate::All, true, refresh_kind)
    };
    kill_processes(self, refresh, |process, current_process| {
      let Some(current_process) = current_process else {
        return false;
      };
      if process.pid() == current_process.pid() || !is_dprint_process_using_cache_dir(process, current_process, &cache_dir) {
        return false;
      }
      let args = process.cmd().iter().map(|arg| arg.to_string_lossy().into_owned()).collect::<Vec<_>>();
      if !should_kill(&args) {
        return false;
      }
      log_debug!(self, "Killing the dprint process {}", process.pid());
      true
    })
  }

  fn try_lock_file(&self, file_path: impl AsRef<Path>) -> io::Result<Option<FileLock>> {
    let file_path = file_path.as_ref();
    log_debug!(self, "Locking file: {}", file_path.display());
    let with_context = |err: io::Error| io::Error::new(err.kind(), format!("Error locking file '{}': {:#}", file_path.display(), err));
    let file = fs::OpenOptions::new()
      .read(true)
      .write(true)
      .create(true)
      .truncate(false)
      .open(file_path)
      .map_err(with_context)?;
    // IMPORTANT: Every version of dprint needs to take the same kind of lock (see `EditorApprovals` and
    // `SessionFile`), which is `flock(2)` on Unix and `LockFileEx` of the whole file on Windows. fs3 calls
    // them directly, unlike std's `File::try_lock`, which may change what it uses with the toolchain.
    match fs3::FileExt::try_lock_exclusive(&file) {
      // IMPORTANT: Another process may have deleted the file while this opened it (ex. a cleanup of a stale session
      // lock), and then a lock of the file that was opened doesn't exclude a process that locks the file at the path
      // now, so it's only locked when the path still names the file this opened (see `SessionFile`).
      Ok(()) => match is_same_file_at_path(&file, file_path) {
        // closing the file releases the lock
        Ok(true) => Ok(Some(FileLock::new(file))),
        Ok(false) => Ok(None),
        Err(err) => Err(with_context(err)),
      },
      Err(err) if err.raw_os_error().is_some() && err.raw_os_error() == fs3::lock_contended_error().raw_os_error() => Ok(None),
      Err(err) => Err(with_context(err)),
    }
  }

  fn path_exists(&self, file_path: impl AsRef<Path>) -> bool {
    log_debug!(self, "Checking path exists: {}", file_path.as_ref().display());
    #[allow(clippy::disallowed_methods)]
    file_path.as_ref().exists()
  }

  fn path_is_file(&self, file_path: impl AsRef<Path>) -> bool {
    log_debug!(self, "Checking path is file: {}", file_path.as_ref().display());
    #[allow(clippy::disallowed_methods)]
    file_path.as_ref().is_file()
  }

  fn path_kind(&self, file_path: impl AsRef<Path>) -> Option<PathKind> {
    log_debug!(self, "Statting path: {}", file_path.as_ref().display());
    #[allow(clippy::disallowed_methods)]
    let file_type = file_path.as_ref().symlink_metadata().ok()?.file_type();
    Some(if file_type.is_symlink() {
      PathKind::Symlink
    } else if file_type.is_dir() {
      PathKind::Dir
    } else {
      PathKind::File
    })
  }

  fn file_stat(&self, path: &Path) -> io::Result<FileStat> {
    crate::utils::real_file_stat(path)
  }

  fn read_link(&self, path: impl AsRef<Path>) -> io::Result<PathBuf> {
    log_debug!(self, "Reading symlink: {}", path.as_ref().display());
    #[allow(clippy::disallowed_methods)]
    fs::read_link(path)
  }

  fn is_automount_dir(&self, dir_path: impl AsRef<Path>) -> bool {
    log_debug!(self, "Getting the file system of: {}", dir_path.as_ref().display());
    is_automount_dir(dir_path.as_ref())
  }

  fn is_automount_point(&self, path: impl AsRef<Path>) -> bool {
    log_debug!(self, "Getting whether a share is mounted at: {}", path.as_ref().display());
    is_automount_point(path.as_ref())
  }

  fn canonicalize(&self, path: impl AsRef<Path>) -> io::Result<CanonicalizedPathBuf> {
    canonicalize_path(path)
  }

  fn is_absolute_path(&self, path: impl AsRef<Path>) -> bool {
    path.as_ref().is_absolute()
  }

  fn file_permissions(&self, path: impl AsRef<Path>) -> io::Result<FilePermissions> {
    Ok(FilePermissions::Std(
      #[allow(clippy::disallowed_methods)]
      fs::metadata(&path)
        .map_err(|err| {
          io::Error::new(
            err.kind(),
            format!("Error getting file permissions for '{}': {:#}", path.as_ref().display(), err),
          )
        })?
        .permissions(),
    ))
  }

  fn set_file_permissions(&self, path: impl AsRef<Path>, permissions: FilePermissions) -> io::Result<()> {
    let permissions = match permissions {
      FilePermissions::Std(p) => p,
      _ => panic!("Programming error. Permissions did not contain an std permission."),
    };
    #[allow(clippy::disallowed_methods)]
    fs::set_permissions(&path, permissions).map_err(|err| {
      io::Error::new(
        err.kind(),
        format!("Error setting file permissions for '{}': {:#}", path.as_ref().display(), err),
      )
    })?;
    Ok(())
  }

  fn mk_dir_all(&self, path: impl AsRef<Path>) -> io::Result<()> {
    log_debug!(self, "Creating directory: {}", path.as_ref().display());
    #[allow(clippy::disallowed_methods)]
    match fs::create_dir_all(&path) {
      Ok(_) => Ok(()),
      Err(err) => Err(io::Error::new(
        err.kind(),
        format!("Error creating directory '{}': {:#}", path.as_ref().display(), err),
      )),
    }
  }

  fn cwd(&self) -> CanonicalizedPathBuf {
    self.cwd.clone()
  }

  fn current_exe(&self) -> io::Result<PathBuf> {
    std::env::current_exe().map_err(|err| io::Error::new(err.kind(), format!("Error getting current executable: {:#}", err)))
  }

  fn __log__(&self, text: &str) {
    self.logger.log(text, "dprint");
  }

  fn log_machine_readable(&self, bytes: &[u8]) {
    self.logger.log_machine_readable(bytes);
  }

  fn log_stderr_with_context(&self, level: LogLevel, text: &str, context_name: &str) {
    self.logger.log_stderr_with_context(level, text, context_name);
  }

  fn set_output_sink(&self, sink: Arc<dyn OutputSink>) {
    self.logger.set_sink(sink.clone());
    self.progress_bars.set(Some(Arc::new(ProgressBars::with_sink(sink))));
  }

  fn download_policy(&self) -> DownloadPolicy {
    self.download_policy.lock().clone()
  }

  fn set_download_policy(&self, policy: DownloadPolicy) {
    *self.download_policy.lock() = policy;
  }

  fn add_read_path(&self, path: PathBuf, base: Option<PathBuf>) {
    let mut read_paths = self.read_paths.lock();
    if !read_paths.iter().any(|(read_path, read_base)| *read_path == path && *read_base == base) {
      read_paths.push((path, base));
    }
  }

  fn take_read_paths(&self) -> super::ReadPaths {
    std::mem::take(&mut *self.read_paths.lock())
  }

  #[cfg(feature = "cli")]
  fn watch_files(&self, file_paths: &[PathBuf]) -> io::Result<FilesWatcher> {
    use notify::Watcher;

    let (sender, changes) = tokio::sync::mpsc::unbounded_channel();
    let file_names = file_paths
      .iter()
      .filter_map(|path| path.file_name().map(|name| name.to_os_string()))
      .collect::<HashSet<_>>();
    let mut watcher = notify::recommended_watcher(move |result: notify::Result<notify::Event>| {
      // the directories are watched, so only their files with these names are changes
      if let Ok(event) = result
        && event.paths.iter().any(|path| path.file_name().is_some_and(|name| file_names.contains(name)))
      {
        let _ = sender.send(());
      }
    })
    .map_err(io::Error::other)?;
    // a file may not exist yet (ex. it's created later), so its directory is watched
    let mut dir_paths = Vec::new();
    for dir_path in file_paths.iter().filter_map(|path| path.parent()) {
      if !dir_paths.contains(&dir_path) {
        dir_paths.push(dir_path);
      }
    }
    for dir_path in dir_paths {
      watcher.watch(dir_path, notify::RecursiveMode::NonRecursive).map_err(io::Error::other)?;
    }
    Ok(FilesWatcher::new(changes, watcher))
  }

  fn log_action_with_progress<TResult: Send + Sync, TCreate: FnOnce(Box<dyn Fn(usize)>) -> TResult + Send + Sync>(
    &self,
    message: &str,
    action: TCreate,
    total_size: usize,
  ) -> TResult {
    log_action_with_progress(self.progress_bars.get().as_deref(), message, action, total_size)
  }

  fn get_cache_dir(&self) -> CanonicalizedPathBuf {
    self.cache_dir.clone()
  }

  fn get_config_dir(&self) -> Option<PathBuf> {
    dirs::config_dir()
  }

  fn get_home_dir(&self) -> Option<CanonicalizedPathBuf> {
    CACHED_HOME_DIR
      // the home directory might not exist (ex. `HOME=/nonexistent` in a container)
      .get_or_init(|| dirs::home_dir().and_then(|path| self.canonicalize(path).ok()))
      .clone()
  }

  fn cpu_arch(&self) -> String {
    std::env::consts::ARCH.to_string()
  }

  fn os(&self) -> String {
    let target = env!("TARGET");
    if target.contains("linux-musl") {
      "linux-musl".to_string()
    } else {
      std::env::consts::OS.to_string()
    }
  }

  fn available_parallelism(&self) -> Option<NonZeroUsize> {
    std::thread::available_parallelism().ok()
  }

  fn cli_version(&self) -> String {
    env!("CARGO_PKG_VERSION").to_string()
  }

  fn get_time_secs(&self) -> u64 {
    SystemTime::now().duration_since(std::time::SystemTime::UNIX_EPOCH).unwrap().as_secs()
  }

  fn get_selection(&self, _prompt_message: &str, _item_indent_width: u16, _items: &[String]) -> Result<usize, PromptError> {
    #[cfg(feature = "cli")]
    {
      show_select(&self.logger, "dprint", _prompt_message, _item_indent_width, _items)
    }
    #[cfg(not(feature = "cli"))]
    {
      Err(PromptError::SelectionCancelled)
    }
  }

  #[cfg(feature = "cli")]
  fn prompt_terminal(&self) -> Box<dyn PromptTerminal + '_> {
    Box::new(LoggerPromptTerminal::new(&self.logger))
  }

  fn confirm_with_strategy(&self, _strategy: &dyn ShowConfirmStrategy) -> Result<bool, PromptError> {
    #[cfg(feature = "cli")]
    {
      show_confirm(&self.logger, "dprint", _strategy)
    }
    #[cfg(not(feature = "cli"))]
    {
      Err(PromptError::ConfirmationCancelled)
    }
  }

  fn run_command_get_status(&self, mut args: Vec<OsString>) -> io::Result<Option<i32>> {
    let command_name = args.remove(0);
    let command_path = which::which(command_name).map_err(|err| io::Error::new(io::ErrorKind::NotFound, err))?;
    std::process::Command::new(command_path).args(args).status().map(|s| s.code())
  }

  fn is_ci(&self) -> bool {
    match self.env_var("CI") {
      Some(value) => {
        let value = value.to_string_lossy();
        matches!(value.as_ref(), "true" | "1")
      }
      None => false,
    }
  }

  fn is_terminal_interactive(&self) -> bool {
    !self.non_interactive && is_terminal_interactive()
  }

  #[inline]
  fn log_level(&self) -> LogLevel {
    self.logger.log_level()
  }

  fn set_log_level(&self, log_level: LogLevel) {
    self.logger.set_log_level(log_level);
  }

  fn compile_wasm(&self, wasm_bytes: &[u8]) -> Result<CompilationResult, WasmError> {
    crate::plugins::compile_wasm(wasm_bytes, self.max_threads())
  }

  fn wasm_cache_key(&self) -> String {
    let cpu = self.cpu_arch();
    let mut hash = FastInsecureHasher::default();
    // wasmtime tunes native code to the host CPU features and refuses to
    // deserialize an artifact compiled for incompatible ones (the caller then
    // recompiles), so include what it checks in the key. that way artifacts for
    // different CPUs get distinct cache entries and coexist in a cache directory
    // shared across machines, such as one restored from a CI cache, rather than
    // each machine overwriting the other's. the rustc version is hashed too
    // because deserialization can break across a rust upgrade.
    // https://github.com/dprint/dprint/issues/735
    env!("RUSTC_VERSION_TEXT").hash(&mut hash);
    crate::plugins::wasm_precompile_compatibility_hash().hash(&mut hash);
    format!("{}-{}", cpu, hash.finish())
  }

  async fn cpu_usage(&self) -> u8 {
    // the documentation recommends calling this twice in order
    // to get a more accurate cpu reading
    let system = self.system.clone();
    let Ok(system) = dprint_core::async_runtime::spawn_blocking(move || {
      {
        let mut system = system.lock();
        system.refresh_cpu_usage();
      }
      system
    })
    .await
    else {
      return 0;
    };

    // wait a duration that allows getting a more accurate cpu usage
    tokio::time::sleep(sysinfo::MINIMUM_CPU_UPDATE_INTERVAL).await;

    dprint_core::async_runtime::spawn_blocking(move || {
      let mut system = system.lock();
      system.refresh_cpu_usage();
      let utilization = system.cpus().iter().map(|c| c.cpu_usage()).sum::<f32>() / system.cpus().len() as f32;
      if utilization > 101f32 {
        0 // something wrong, so just return 0 for "cannot figure out cpu usage"
      } else {
        utilization as u8
      }
    })
    .await
    .unwrap_or(0)
  }

  fn stdout(&self) -> Box<dyn io::Write + Send> {
    Box::new(io::stdout())
  }

  fn stdin(&self) -> Box<dyn io::Read + Send> {
    Box::new(io::stdin())
  }

  fn progress_bars(&self) -> Option<Arc<ProgressBars>> {
    self.progress_bars.get()
  }

  #[cfg(all(windows, feature = "cli"))]
  fn ensure_system_path(&self, directory_path: &str) -> io::Result<()> {
    use winreg::RegKey;
    use winreg::enums::*;
    log_debug!(self, "Ensuring '{}' is on the path.", directory_path);

    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let (env, _) = hkcu.create_subkey("Environment")?;
    let mut path: String = env.get_value("Path")?;

    // add to the path if it doesn't have this entry
    if !path.split(';').any(|p| p == directory_path) {
      if !path.is_empty() && !path.ends_with(';') {
        path.push(';')
      }
      path.push_str(directory_path);
      env.set_value("Path", &path)?;
    }
    Ok(())
  }

  #[cfg(all(windows, feature = "cli"))]
  fn remove_system_path(&self, directory_path: &str) -> io::Result<()> {
    use winreg::RegKey;
    use winreg::enums::*;
    log_debug!(self, "Ensuring '{}' is on the path.", directory_path);

    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let (env, _) = hkcu.create_subkey("Environment")?;
    let path: String = env.get_value("Path")?;
    let mut paths = path.split(';').collect::<Vec<_>>();
    let original_len = paths.len();

    paths.retain(|p| p != &directory_path);

    let was_removed = original_len != paths.len();
    if was_removed {
      env.set_value("Path", &paths.join(";"))?;
    }
    Ok(())
  }
}

fn canonicalize_path(path: impl AsRef<Path>) -> io::Result<CanonicalizedPathBuf> {
  // use this to avoid //?//C:/etc... like paths on windows (UNC)
  match dunce::canonicalize(path.as_ref()) {
    Ok(result) => Ok(CanonicalizedPathBuf::new(result)),
    Err(err) => Err(io::Error::new(
      err.kind(),
      format!("Error canonicalizing path '{}': {:#}", path.as_ref().display(), err),
    )),
  }
}

const CACHE_DIR_ENV_VAR_NAME: &str = "DPRINT_CACHE_DIR";

fn resolve_cache_dir(explicit_cache_dir: Option<PathBuf>, env_vars: Option<&HashMap<OsString, OsString>>) -> io::Result<CanonicalizedPathBuf> {
  let get_env_var = |var_name: &str| {
    if let Some(env_vars) = env_vars
      && let Some(value) = env_vars.get(OsStr::new(var_name))
    {
      return value.to_str().map(String::from);
    }
    #[allow(clippy::disallowed_methods)]
    std::env::var(var_name).ok()
  };
  let cache_dir = match explicit_cache_dir {
    Some(dir_path) => dir_path,
    None => get_cache_dir_internal(get_env_var, dirs::cache_dir)?,
  };
  #[allow(clippy::disallowed_methods)]
  std::fs::create_dir_all(&cache_dir).map_err(|err| create_cache_dir_error(&cache_dir, err, get_env_var))?;
  canonicalize_path(cache_dir)
}

fn get_cache_dir_internal(get_env_var: impl Fn(&str) -> Option<String>, get_user_cache_dir: impl FnOnce() -> Option<PathBuf>) -> io::Result<PathBuf> {
  if let Some(dir_path) = get_env_var(CACHE_DIR_ENV_VAR_NAME)
    && !dir_path.trim().is_empty()
  {
    let dir_path = PathBuf::from(dir_path);
    // seems dangerous to allow a relative path as this directory may be deleted
    return if !dir_path.is_absolute() {
      Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("The {} environment variable must specify an absolute path.", CACHE_DIR_ENV_VAR_NAME),
      ))
    } else {
      Ok(dir_path)
    };
  }

  match get_user_cache_dir() {
    Some(dir) => Ok(dir.join("dprint").join("cache")),
    None => Err(io::Error::new(io::ErrorKind::NotFound, "Expected to find cache directory.")),
  }
}

/// Adds the path of the cache directory to an error creating it and, when it's
/// the default one, a hint to set `DPRINT_CACHE_DIR` (ex. a Nix build sets
/// `HOME` to a directory that doesn't exist and can't be created).
fn create_cache_dir_error(cache_dir: &Path, err: io::Error, get_env_var: impl Fn(&str) -> Option<String>) -> io::Error {
  let is_env_var_set = get_env_var(CACHE_DIR_ENV_VAR_NAME).is_some_and(|dir_path| !dir_path.trim().is_empty());
  let hint = if is_env_var_set {
    String::new()
  } else {
    format!(
      "\n\nSet the {} environment variable to the absolute path of a writable directory to use it instead.",
      CACHE_DIR_ENV_VAR_NAME
    )
  };
  io::Error::new(err.kind(), format!("{}: {}{}", cache_dir.display(), err, hint))
}

/// Gets whether the directory is the root of an automounter's file system
/// (see `Environment::is_automount_dir`) from the type of its file system.
///
/// IMPORTANT: Linux's `statfs` mounts what an automounter mounts at the
/// directory (ex. the share of a direct map), so the type is gotten from a
/// descriptor that `O_PATH` opens, which doesn't mount it, and that doesn't
/// look up the directory's children either.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn is_automount_dir(dir_path: &Path) -> bool {
  use std::os::fd::AsRawFd;
  use std::os::fd::FromRawFd;
  use std::os::fd::OwnedFd;
  use std::os::unix::ffi::OsStrExt;

  let Ok(dir_path) = std::ffi::CString::new(dir_path.as_os_str().as_bytes()) else {
    return false;
  };
  // SAFETY: the path is nul terminated
  let fd = unsafe { libc::open(dir_path.as_ptr(), libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC) };
  if fd < 0 {
    return false;
  }
  // SAFETY: the descriptor was just opened and nothing else owns it
  let fd = unsafe { OwnedFd::from_raw_fd(fd) };
  let mut stat = std::mem::MaybeUninit::<libc::statfs>::uninit();
  // SAFETY: the descriptor is open and the buffer has the size of what's written to it
  if unsafe { libc::fstatfs(fd.as_raw_fd(), stat.as_mut_ptr()) } != 0 {
    return false;
  }
  // SAFETY: it succeeded, so it was written
  let stat = unsafe { stat.assume_init() };
  // the type's size and sign differ between the targets
  #[allow(clippy::unnecessary_cast)]
  let is_autofs = stat.f_type as u64 == AUTOFS_SUPER_MAGIC;
  is_autofs
}

/// Gets whether the directory is the root of an automounter's file system
/// (see `Environment::is_automount_dir`) from the type of its file system,
/// which `statfs` gets without looking up the directory's children.
#[cfg(any(target_vendor = "apple", target_os = "freebsd"))]
fn is_automount_dir(dir_path: &Path) -> bool {
  use std::os::unix::ffi::OsStrExt;

  let Ok(dir_path) = std::ffi::CString::new(dir_path.as_os_str().as_bytes()) else {
    return false;
  };
  let mut stat = std::mem::MaybeUninit::<libc::statfs>::uninit();
  // SAFETY: the path is nul terminated and the buffer has the size of what's written to it
  if unsafe { libc::statfs(dir_path.as_ptr(), stat.as_mut_ptr()) } != 0 {
    return false;
  }
  // SAFETY: it succeeded, so it was written
  let stat = unsafe { stat.assume_init() };
  // SAFETY: the name is nul terminated
  let type_name = unsafe { std::ffi::CStr::from_ptr(stat.f_fstypename.as_ptr()) };
  type_name.to_bytes() == b"autofs"
}

#[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple", target_os = "freebsd")))]
fn is_automount_dir(_dir_path: &Path) -> bool {
  false
}

/// Gets whether a share is mounted at the path when it's looked up (see
/// `Environment::is_automount_point`) from `statx`, which doesn't mount it
/// with `AT_NO_AUTOMOUNT`.
///
/// It's called with `syscall` because the C libraries that dprint is built
/// with may not have it (musl, and glibc before 2.28), and it's `false` when
/// the kernel doesn't have it either (before Linux 4.11).
#[cfg(target_os = "linux")]
fn is_automount_point(path: &Path) -> bool {
  use std::os::unix::ffi::OsStrExt;

  let Ok(path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
    return false;
  };
  let mut stat = Statx {
    _mask_and_block_size: [0; 2],
    stx_attributes: 0,
    _rest: [0; 30],
  };
  // SAFETY: the path is nul terminated and the buffer has the size of what the kernel writes to it
  let result = unsafe {
    libc::syscall(
      libc::SYS_statx,
      libc::AT_FDCWD,
      path.as_ptr(),
      libc::AT_SYMLINK_NOFOLLOW | libc::AT_NO_AUTOMOUNT,
      STATX_TYPE,
      &mut stat as *mut Statx,
    )
  };
  result == 0 && (stat.stx_attributes & STATX_ATTR_AUTOMOUNT) != 0
}

#[cfg(not(target_os = "linux"))]
fn is_automount_point(_path: &Path) -> bool {
  false
}

#[cfg(any(target_os = "linux", target_os = "android"))]
const AUTOFS_SUPER_MAGIC: u64 = 0x0187;

/// What `statx` is asked for, which is only the type because the attributes
/// are always gotten. The `libc` crate only has it and the attribute below
/// for some C libraries (ex. not musl).
#[cfg(target_os = "linux")]
const STATX_TYPE: libc::c_uint = 0x0001;

#[cfg(target_os = "linux")]
const STATX_ATTR_AUTOMOUNT: u64 = 0x1000;

/// The `statx` struct of Linux, which is 256 bytes on every architecture,
/// where only the attributes are read.
#[cfg(target_os = "linux")]
#[repr(C)]
struct Statx {
  /// `stx_mask` and `stx_blksize`.
  _mask_and_block_size: [u32; 2],
  stx_attributes: u64,
  _rest: [u64; 30],
}

#[cfg(target_os = "linux")]
const _: () = assert!(std::mem::size_of::<Statx>() == 256);

/// Gets whether the path names the file that's open, which isn't the case
/// when it was deleted or replaced since it was opened.
fn is_same_file_at_path(file: &fs::File, file_path: &Path) -> io::Result<bool> {
  let open_file = same_file::Handle::from_file(file.try_clone()?)?;
  match same_file::Handle::from_path(file_path) {
    Ok(file_at_path) => Ok(open_file == file_at_path),
    Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
    // a file system that deletes a file once its last handle is closed (ex. FAT on Windows) denies opening it
    // while it's deleted
    Err(err) if cfg!(windows) && err.kind() == io::ErrorKind::PermissionDenied => Ok(false),
    Err(err) => Err(err),
  }
}

/// Kills the running processes it says to, which is provided the process
/// and this process, and waits for them to exit, then returns how many were
/// killed.
fn kill_processes(
  environment: &RealEnvironment,
  refresh: impl FnOnce(&mut System) -> usize,
  should_kill: impl Fn(&sysinfo::Process, Option<&sysinfo::Process>) -> bool,
) -> usize {
  let mut system = environment.system.lock();
  refresh(&mut system);
  let current_process = system.process(sysinfo::Pid::from_u32(std::process::id()));
  let killed_pids = system
    .processes()
    .values()
    .filter(|process| should_kill(process, current_process) && process.kill())
    .map(|process| process.pid())
    .collect::<Vec<_>>();

  // wait for the killed processes to actually exit so their files are no longer
  // locked before the caller deletes them. poll with a timeout rather than
  // `Process::wait`, which blocks indefinitely (e.g. on a process we couldn't
  // kill, or a zombie its real parent hasn't reaped yet).
  if !killed_pids.is_empty() {
    let mut remaining_polls = 100; // ~2s at 20ms per poll
    while remaining_polls > 0 {
      system.refresh_processes(sysinfo::ProcessesToUpdate::Some(&killed_pids), true);
      if killed_pids.iter().all(|pid| system.process(*pid).is_none()) {
        break;
      }
      remaining_polls -= 1;
      std::thread::sleep(std::time::Duration::from_millis(20));
    }
  }

  killed_pids.len()
}

/// Gets whether the process is a `dprint` executable of the user of this
/// process that uses the cache directory, which is from its environment
/// variables. It's not one when they can't be read (ex. it's another user's).
fn is_dprint_process_using_cache_dir(process: &sysinfo::Process, current_process: &sysinfo::Process, cache_dir: &CanonicalizedPathBuf) -> bool {
  let is_dprint = process
    .exe()
    .and_then(|exe| exe.file_stem())
    .is_some_and(|stem| stem.eq_ignore_ascii_case("dprint"));
  // the default cache directory is the user's
  if !is_dprint || process.user_id() != current_process.user_id() || process.environ().is_empty() {
    return false;
  }
  let get_env_var = |var_name: &str| get_environ_var(process.environ(), var_name);
  let process_cache_dir = get_cache_dir_internal(get_env_var, || get_user_cache_dir_with_env(get_env_var));
  process_cache_dir
    .and_then(canonicalize_path)
    .is_ok_and(|process_cache_dir| process_cache_dir == *cache_dir)
}

/// Gets the cache directory of the user like `dirs::cache_dir()` does, but
/// from the environment variables of another process of the user, because
/// it's from the ones of this process otherwise (ex. `XDG_CACHE_HOME`).
fn get_user_cache_dir_with_env(get_env_var: impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
  // it's not from the environment variables on Windows
  if cfg!(windows) {
    return dirs::cache_dir();
  }
  let get_home_dir = || {
    get_env_var("HOME")
      .filter(|home_dir| !home_dir.is_empty())
      .map(PathBuf::from)
      .or_else(dirs::home_dir)
  };
  if cfg!(target_os = "macos") {
    get_home_dir().map(|home_dir| home_dir.join("Library").join("Caches"))
  } else {
    get_env_var("XDG_CACHE_HOME")
      .map(PathBuf::from)
      .filter(|cache_dir| cache_dir.is_absolute())
      .or_else(|| get_home_dir().map(|home_dir| home_dir.join(".cache")))
  }
}

/// Gets an environment variable from the environment variables of a process,
/// which are each `<name>=<value>`.
fn get_environ_var(environ: &[OsString], var_name: &str) -> Option<String> {
  environ.iter().find_map(|var| {
    let var = var.to_string_lossy();
    let (name, value) = var.split_once('=')?;
    let is_name = match cfg!(windows) {
      true => name.eq_ignore_ascii_case(var_name),
      false => name == var_name,
    };
    is_name.then(|| value.to_string())
  })
}

#[cfg(test)]
mod test {
  use super::*;

  #[cfg(feature = "cli")]
  #[test]
  fn should_watch_files_that_may_not_exist() {
    use dprint_core::async_runtime::FutureExt;

    RealEnvironment::run_test_with_real_env(|environment| {
      async move {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("settings.json");
        let mut watcher = environment.watch_files(std::slice::from_ref(&file_path)).unwrap();
        // another file in the directory isn't a change
        environment.write_file(temp_dir.path().join("other.json"), "{}").unwrap();
        environment.write_file(&file_path, "{}").unwrap();
        let change = tokio::time::timeout(std::time::Duration::from_secs(10), watcher.changes.recv()).await;
        assert!(matches!(change, Ok(Some(()))));
        assert!(environment.watch_files(&[temp_dir.path().join("missing").join("settings.json")]).is_err());
      }
      .boxed_local()
    });
  }

  #[test]
  #[allow(clippy::disallowed_methods)]
  fn should_write_a_file_atomically_through_a_symlink() {
    let environment = RealEnvironment::new(RealEnvironmentOptions {
      log_level: LogLevel::Info,
      is_stdout_machine_readable: false,
      closed_stdout_exit_code: None,
      ..Default::default()
    })
    .unwrap();
    let temp_dir = tempfile::tempdir().unwrap();
    // ex. a dotfiles repository
    let target_path = temp_dir.path().join("dotfiles").join("settings.json");
    fs::create_dir_all(target_path.parent().unwrap()).unwrap();
    fs::write(&target_path, "{}").unwrap();
    let link_path = temp_dir.path().join("settings.json");
    #[cfg(unix)]
    let result = std::os::unix::fs::symlink(&target_path, &link_path);
    #[cfg(windows)]
    let result = std::os::windows::fs::symlink_file(&target_path, &link_path);
    // creating a symlink needs developer mode or elevation on Windows
    if result.is_err() {
      return;
    }
    #[cfg(unix)]
    {
      use std::os::unix::fs::PermissionsExt;
      fs::set_permissions(&target_path, fs::Permissions::from_mode(0o600)).unwrap();
    }
    environment.atomic_write_file_bytes_through_symlinks(&link_path, b"new").unwrap();
    // the file it leads to is written with its permissions, and it's still a symlink to it
    assert_eq!(fs::read_to_string(&target_path).unwrap(), "new");
    assert!(fs::symlink_metadata(&link_path).unwrap().file_type().is_symlink());
    #[cfg(unix)]
    {
      use std::os::unix::fs::PermissionsExt;
      assert_eq!(fs::metadata(&target_path).unwrap().permissions().mode() & 0o777, 0o600);
    }
    let new_path = temp_dir.path().join("new.json");
    environment.atomic_write_file_bytes_through_symlinks(&new_path, b"new").unwrap();
    assert_eq!(fs::read_to_string(&new_path).unwrap(), "new");
    // a read-only file isn't written over
    let mut permissions = fs::metadata(&target_path).unwrap().permissions();
    permissions.set_readonly(true);
    fs::set_permissions(&target_path, permissions.clone()).unwrap();
    assert!(environment.atomic_write_file_bytes_through_symlinks(&link_path, b"other").is_err());
    assert_eq!(fs::read_to_string(&target_path).unwrap(), "new");
    #[allow(clippy::permissions_set_readonly_false)]
    permissions.set_readonly(false);
    fs::set_permissions(&target_path, permissions).unwrap();
    // and neither is a symlink that doesn't lead to a file (ex. its volume isn't mounted yet)
    fs::remove_file(&target_path).unwrap();
    assert!(environment.atomic_write_file_bytes_through_symlinks(&link_path, b"other").is_err());
    assert!(fs::symlink_metadata(&link_path).unwrap().file_type().is_symlink());
  }

  #[test]
  fn should_lock_a_file_once() {
    use dprint_core::async_runtime::FutureExt;

    RealEnvironment::run_test_with_real_env(|environment| {
      async move {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("session.lock");
        let lock = environment.try_lock_file(&file_path).unwrap().unwrap();
        assert!(environment.path_exists(&file_path));
        // including by another lock of this process
        assert!(environment.try_lock_file(&file_path).unwrap().is_none());
        // a held lock can be deleted
        environment.remove_file(&file_path).unwrap();
        drop(lock);
        let lock = environment.try_lock_file(&file_path).unwrap();
        assert!(lock.is_some());
      }
      .boxed_local()
    });
  }

  #[test]
  #[allow(clippy::disallowed_methods)]
  fn should_only_take_a_lock_of_the_file_the_path_still_names() {
    let temp_dir = tempfile::tempdir().unwrap();
    let file_path = temp_dir.path().join("session.lock");
    fs::write(&file_path, "").unwrap();
    let file = fs::File::open(&file_path).unwrap();
    assert!(is_same_file_at_path(&file, &file_path).unwrap());
    // another process deleted it while this opened it
    fs::remove_file(&file_path).unwrap();
    assert!(!is_same_file_at_path(&file, &file_path).unwrap());
    // and another one created and locked a new one
    fs::write(&file_path, "").unwrap();
    assert!(!is_same_file_at_path(&file, &file_path).unwrap());
  }

  #[cfg(windows)]
  #[test]
  fn should_keep_the_verbatim_prefix_of_a_long_canonical_path() {
    use dprint_core::async_runtime::FutureExt;

    // IMPORTANT: A canonical path is how a local config file is stored in the approvals file (see
    // `EditorApprovals`), which keeps `\\?\` when it's too long to be without it, which every version does too.
    RealEnvironment::run_test_with_real_env(|environment| {
      async move {
        let temp_dir = tempfile::tempdir().unwrap();
        let mut dir_path = temp_dir.path().to_path_buf();
        while dir_path.as_os_str().len() < 300 {
          dir_path.push("a".repeat(50));
        }
        environment.mk_dir_all(&dir_path).unwrap();
        let canonical_path = environment.canonicalize(&dir_path).unwrap();
        assert!(canonical_path.to_string_lossy().starts_with(r"\\?\"), "{}", canonical_path.display());
        let short_path = environment.canonicalize(temp_dir.path()).unwrap();
        assert!(!short_path.to_string_lossy().starts_with(r"\\?\"), "{}", short_path.display());
      }
      .boxed_local()
    });
  }

  #[test]
  fn should_get_cache_dir_based_on_env_var() {
    let default_dir = dirs::cache_dir().unwrap().join("dprint").join("cache");
    let value = if cfg!(target_os = "windows") {
      "C:/.dprint-cache"
    } else {
      "/home/david/.dprint-cache"
    };
    assert_eq!(
      get_cache_dir_internal(|_| Some(value.to_string()), dirs::cache_dir).unwrap().to_string_lossy(),
      value
    );
    assert_eq!(get_cache_dir_internal(|_| Some("".to_string()), dirs::cache_dir).unwrap(), default_dir);
    assert_eq!(get_cache_dir_internal(|_| Some("  ".to_string()), dirs::cache_dir).unwrap(), default_dir);
    assert_eq!(get_cache_dir_internal(|_| None, dirs::cache_dir).unwrap(), default_dir);
  }

  #[test]
  fn should_get_environ_var() {
    let environ = ["PATH=/bin", "DPRINT_CACHE_DIR=/cache=dir", "EMPTY="].map(OsString::from);
    assert_eq!(get_environ_var(&environ, "DPRINT_CACHE_DIR"), Some("/cache=dir".to_string()));
    assert_eq!(get_environ_var(&environ, "EMPTY"), Some("".to_string()));
    assert_eq!(get_environ_var(&environ, "OTHER"), None);
    assert_eq!(get_environ_var(&environ, "dprint_cache_dir").is_some(), cfg!(windows));
  }

  #[test]
  fn should_get_the_user_cache_dir_from_the_environment_variables_of_a_process() {
    let get =
      |vars: &[(&str, &str)]| get_user_cache_dir_with_env(|var_name| vars.iter().find(|(name, _)| *name == var_name).map(|(_, value)| value.to_string()));
    let vars = [("HOME", "/other/home"), ("XDG_CACHE_HOME", "/other/cache")];
    if cfg!(windows) {
      assert_eq!(get(&vars), dirs::cache_dir());
    } else if cfg!(target_os = "macos") {
      assert_eq!(get(&vars), Some(PathBuf::from("/other/home/Library/Caches")));
    } else {
      assert_eq!(get(&vars), Some(PathBuf::from("/other/cache")));
      assert_eq!(get(&vars[..1]), Some(PathBuf::from("/other/home/.cache")));
      // one that's not absolute isn't used
      assert_eq!(
        get(&[("HOME", "/other/home"), ("XDG_CACHE_HOME", "cache")]),
        Some(PathBuf::from("/other/home/.cache"))
      );
    }
    // which is the one of this process with its environment variables
    assert_eq!(get_user_cache_dir_with_env(|var_name| std::env::var(var_name).ok()), dirs::cache_dir());
  }

  #[test]
  fn should_hint_cache_dir_env_var_when_creating_default_cache_dir_fails() {
    let err = || io::Error::new(io::ErrorKind::ReadOnlyFilesystem, "Read-only file system (os error 30)");
    let cache_dir = Path::new("/homeless-shelter/.cache/dprint/cache");
    assert_eq!(
      create_cache_dir_error(cache_dir, err(), |_| None).to_string(),
      concat!(
        "/homeless-shelter/.cache/dprint/cache: Read-only file system (os error 30)\n\n",
        "Set the DPRINT_CACHE_DIR environment variable to the absolute path of a writable directory to use it instead."
      )
    );
    // no hint when it's already set
    let result = create_cache_dir_error(cache_dir, err(), |_| Some("/homeless-shelter/.cache/dprint/cache".to_string()));
    assert_eq!(result.kind(), io::ErrorKind::ReadOnlyFilesystem);
    assert_eq!(result.to_string(), "/homeless-shelter/.cache/dprint/cache: Read-only file system (os error 30)");
  }

  #[test]
  fn should_error_when_cache_dir_env_var_relative() {
    let result = get_cache_dir_internal(|_| Some("./dir".to_string()), || None).err();
    assert_eq!(
      result.unwrap().to_string(),
      "The DPRINT_CACHE_DIR environment variable must specify an absolute path."
    );
  }
}
