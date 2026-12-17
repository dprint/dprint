use boxed_error::Boxed;
use deno_terminal::colors;
use std::ffi::OsString;
use std::path::Path;
use std::path::PathBuf;

use crate::environment::CanonicalizedPathBuf;
use crate::environment::Environment;
use crate::options::ConfigDiscovery;
use crate::options::ResolveOptions;
use crate::utils::AncestorPaths;
use crate::utils::Downloader;
use crate::utils::PathSource;
use crate::utils::ResolveUrlOrFilePathError;
use crate::utils::ResolvedFilePathWithTextRef;
use crate::utils::UntrustedDownloadError;
use crate::utils::resolve_url_or_file_path_to_file_with_cache;
use dprint_core::plugins::error_to_string;

#[derive(Debug, Boxed)]
pub struct ResolveMainConfigPathError(pub Box<ResolveMainConfigPathErrorKind>);

#[derive(Debug, thiserror::Error)]
pub enum ResolveMainConfigPathErrorKind {
  #[error(transparent)]
  ConfigFileOnAnotherMachine(#[from] ConfigFileOnAnotherMachineError),
  #[error(transparent)]
  ResolvePath(#[from] ResolveUrlOrFilePathError),
  #[error(transparent)]
  Utf8(#[from] std::string::FromUtf8Error),
  #[error(transparent)]
  Io(#[from] std::io::Error),
  #[error("Could not find global dprint.json file. Create one with `dprint init --global`")]
  GlobalConfigNotFound,
  #[error(
    "Could not find system config directory. \
    Maybe specify the DPRINT_CONFIG_DIR environment \
    variable to say where to store the global dprint configuration file"
  )]
  MissingSystemConfigDir(#[source] std::io::Error),
}

impl ResolveMainConfigPathError {
  pub fn as_config_file_on_another_machine(&self) -> Option<&ConfigFileOnAnotherMachineError> {
    match self.as_kind() {
      ResolveMainConfigPathErrorKind::ConfigFileOnAnotherMachine(err) => Some(err),
      ResolveMainConfigPathErrorKind::ResolvePath(_)
      | ResolveMainConfigPathErrorKind::Utf8(_)
      | ResolveMainConfigPathErrorKind::Io(_)
      | ResolveMainConfigPathErrorKind::GlobalConfigNotFound
      | ResolveMainConfigPathErrorKind::MissingSystemConfigDir(_) => None,
    }
  }

  pub fn as_untrusted_download(&self) -> Option<&UntrustedDownloadError> {
    match self.as_kind() {
      ResolveMainConfigPathErrorKind::ConfigFileOnAnotherMachine(err) => Some(&err.download),
      ResolveMainConfigPathErrorKind::ResolvePath(err) => err.as_untrusted_download(),
      ResolveMainConfigPathErrorKind::Utf8(_)
      | ResolveMainConfigPathErrorKind::Io(_)
      | ResolveMainConfigPathErrorKind::GlobalConfigNotFound
      | ResolveMainConfigPathErrorKind::MissingSystemConfigDir(_) => None,
    }
  }
}

pub static POSSIBLE_CONFIG_FILE_NAMES: [&str; 4] = ["dprint.json", "dprint.jsonc", ".dprint.json", ".dprint.jsonc"];
/// The directory a config file may be put in instead of the directory it
/// applies to in order to reduce clutter there (ex. `.config/dprint.json`).
///
/// A `.config` directory is treated as part of its parent directory: its
/// config file is found when searching the parent directory and applies to
/// the parent directory, though its anchored patterns (ex. `./src/**`) are
/// still relative to the `.config` directory. The exception is the home
/// directory's `.config`, which is where the system's configuration goes
/// (ex. `XDG_CONFIG_HOME`) and so is an ordinary directory.
pub const DOT_CONFIG_DIR_NAME: &str = ".config";
/// The config file names searched for within a `.config` directory.
pub static DOT_CONFIG_FILE_NAMES: [&str; 2] = ["dprint.json", "dprint.jsonc"];
/// The config file names of the global config file, in the order they're
/// looked for in the global config directory.
pub const GLOBAL_CONFIG_FILE_NAMES: [&str; 2] = ["dprint.jsonc", "dprint.json"];

#[derive(Debug, Clone)]
pub struct ResolvedConfigPathWithText {
  pub source: PathSource,
  pub is_first_download: bool,
  pub content: String,
  pub base_path: CanonicalizedPathBuf,
  /// The directory the config file's anchored patterns (ex. `./src/**`) are
  /// relative to when it's not the base path, which is the `.config`
  /// directory for a config file in one.
  pub anchored_patterns_base_path: Option<CanonicalizedPathBuf>,
  pub is_global_config: bool,
  /// The path a local config file was found at when that isn't its canonical
  /// path (see `get_config_file_found_path`), which is what identifies it.
  pub found_path: Option<PathBuf>,
}

impl ResolvedConfigPathWithText {
  /// Gets the path of a local config file that identifies it, which is the
  /// path it was found at (see `found_path`).
  pub fn file_path(&self) -> Option<&Path> {
    get_config_file_path(&self.source, self.found_path.as_deref())
  }

  /// Gets the config file as it's shown, which is what identifies it (see
  /// `file_path`).
  pub fn display(&self) -> String {
    get_config_file_display(&self.source, self.found_path.as_deref())
  }

  pub fn as_file_path_with_text_ref(&self) -> ResolvedFilePathWithTextRef<'_> {
    ResolvedFilePathWithTextRef {
      content: &self.content,
      source: &self.source,
    }
  }
}

/// The error for a config file that was found on another machine (ex. a
/// `dprint.json` that's a symlink to a UNC path), which the download policy
/// doesn't allow reading without asking the user because reading it contacts
/// the machine (see `DownloadPolicy::ensure_allows_path`).
#[derive(Debug)]
pub struct ConfigFileOnAnotherMachineError {
  /// Where the config file was found, which is what's read once it's allowed.
  /// It's in a `.config` directory when that directory is on another machine.
  pub config_path: PathBuf,
  /// The directory it was found for, which it applies to.
  pub dir: PathBuf,
  pub download: UntrustedDownloadError,
}

impl std::fmt::Display for ConfigFileOnAnotherMachineError {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    self.download.fmt(f)
  }
}

impl std::error::Error for ConfigFileOnAnotherMachineError {}

pub async fn resolve_main_config_path_and_bytes<TEnvironment: Environment>(
  options: &ResolveOptions,
  downloader: &Downloader<TEnvironment>,
) -> Result<Option<ResolvedConfigPathWithText>, ResolveMainConfigPathError> {
  let environment = downloader.environment();
  fn get_default_paths(options: &ResolveOptions, environment: &impl Environment) -> Result<Option<ResolvedConfigPathWithText>, ResolveMainConfigPathError> {
    let start_search_dir = get_start_search_directory(options, environment)?;
    // a `.config` directory is searched as part of its parent directory
    let start_search_dir = match start_search_dir.parent() {
      Some(parent) if is_dot_config_dir(environment, start_search_dir.as_ref()) => parent,
      _ => start_search_dir,
    };
    let ancestor_paths = environment.download_policy().ancestor_paths(start_search_dir.as_ref());
    let maybe_config_file = get_config_file_in_dir(start_search_dir.as_ref(), environment, &ancestor_paths, start_search_dir.as_ref())?;

    if let Some((path, content)) = maybe_config_file {
      let anchored_patterns_base_path = get_found_config_file_anchored_patterns_dir(&start_search_dir, start_search_dir.as_ref(), &path);
      let canonical_path = environment.canonicalize(&path)?;
      Ok(Some(ResolvedConfigPathWithText {
        found_path: get_found_config_file_path(&start_search_dir, start_search_dir.as_ref(), &path, canonical_path.as_ref()),
        source: PathSource::new_local(canonical_path),
        is_first_download: false,
        content,
        base_path: start_search_dir,
        anchored_patterns_base_path,
        is_global_config: false,
      }))
    } else {
      get_default_config_file_in_ancestor_directories(environment, environment.cwd().as_ref())
    }
  }

  fn get_start_search_directory(options: &ResolveOptions, environment: &impl Environment) -> std::io::Result<CanonicalizedPathBuf> {
    if let Some(file_name_or_path) = &options.stdin_file_path {
      // When formatting via stdin/memory, resolve the config file based on the
      // file path provided to the command. This is done for people who
      // format files in their editor.
      if environment.is_absolute_path(file_name_or_path)
        && let Some(parent) = PathBuf::from(file_name_or_path).parent()
      {
        return environment.canonicalize(parent);
      }
    }

    Ok(environment.cwd())
  }

  let config_discovery = options.config_discovery(environment);
  if let Some(config) = &options.config {
    let cwd = environment.cwd();
    let resolved_file = resolve_url_or_file_path_to_file_with_cache(config, &PathSource::new_local(cwd.clone()), options.remote_cache_mode(), downloader)
      .await?
      .into_text()?;
    // a local config file's patterns are relative to its directory, the same as
    // when it's discovered, but a remote or npm config file has no directory
    let (dirs, found_path) = match &resolved_file.source {
      PathSource::Local(source) => {
        let specified_path = get_specified_config_path(environment, config).unwrap_or_else(|| source.path.as_ref().to_path_buf());
        // it's used for the directory it was found in and known by its path there like when it's found, so what the
        // editors allow for it is the same (see `get_config_file_found_path`)
        let (dirs, found_path) = resolve_config_file_dirs_at_path(environment, &specified_path)?;
        (dirs, get_config_file_found_path(found_path, source.path.as_ref()))
      }
      PathSource::Remote(_) | PathSource::Npm(_) => (
        LocalConfigFileDirs {
          base_path: cwd,
          anchored_patterns_base_path: None,
        },
        None,
      ),
    };
    Ok(Some(ResolvedConfigPathWithText {
      content: resolved_file.content,
      source: resolved_file.source,
      is_first_download: resolved_file.is_first_download,
      base_path: dirs.base_path,
      anchored_patterns_base_path: dirs.anchored_patterns_base_path,
      is_global_config: false,
      found_path,
    }))
  } else if matches!(config_discovery, ConfigDiscovery::Global) {
    resolve_global_config_path_or_error(environment).map(Some)
  } else if config_discovery.traverse_ancestors()
    && let Some(path) = get_default_paths(options, environment)?
  {
    Ok(Some(path))
  } else if matches!(config_discovery, ConfigDiscovery::Default)
    && !options.has_explicit_plugins()
    && let ResolveGlobalConfigPathResult::Found(path) = resolve_global_config_path_and_text_detail(environment)?
  {
    Ok(Some(*path))
  } else {
    Ok(None)
  }
}

fn resolve_global_config_path_or_error(environment: &impl Environment) -> Result<ResolvedConfigPathWithText, ResolveMainConfigPathError> {
  match resolve_global_config_path_and_text_detail(environment)? {
    ResolveGlobalConfigPathResult::Found(resolved_config_path) => Ok(*resolved_config_path),
    ResolveGlobalConfigPathResult::NotFound => Err(ResolveMainConfigPathErrorKind::GlobalConfigNotFound.into_box()),
    ResolveGlobalConfigPathResult::FailedResolvingSystemDir(err) => Err(ResolveMainConfigPathErrorKind::MissingSystemConfigDir(err).into_box()),
  }
}

pub fn resolve_global_config_path_and_text(environment: &impl Environment) -> std::io::Result<Option<ResolvedConfigPathWithText>> {
  match resolve_global_config_path_and_text_detail(environment)? {
    ResolveGlobalConfigPathResult::Found(resolved_config_text) => Ok(Some(*resolved_config_text)),
    ResolveGlobalConfigPathResult::NotFound | ResolveGlobalConfigPathResult::FailedResolvingSystemDir { .. } => Ok(None),
  }
}

/// Gets the global config file based at the root directory of the provided
/// path so the path is within the resulting config's directory. The global
/// config file is otherwise based at the cwd, and a config file only formats
/// the files within its base directory.
pub fn resolve_global_config_path_and_text_at_path_root(environment: &impl Environment, path: &Path) -> std::io::Result<Option<ResolvedConfigPathWithText>> {
  let Some(config_file) = resolve_global_config_path_and_text(environment)? else {
    return Ok(None);
  };
  // ex. the drive root on Windows
  let root_dir = path.ancestors().last().unwrap_or(path);
  Ok(Some(ResolvedConfigPathWithText {
    base_path: environment.canonicalize(root_dir)?,
    ..config_file
  }))
}

/// Gets the path of the global config file without reading it, which is the
/// one `resolve_global_config_path_and_text` reads when there's one.
pub fn resolve_global_config_file_path(environment: &impl Environment) -> Option<PathBuf> {
  let global_folder = resolve_global_config_dir(environment).ok()?;
  GLOBAL_CONFIG_FILE_NAMES
    .iter()
    .map(|name| global_folder.join_panic_relative(name).into_path_buf())
    .find(|file_path| environment.path_exists(file_path))
}

enum ResolveGlobalConfigPathResult {
  Found(Box<ResolvedConfigPathWithText>),
  NotFound,
  FailedResolvingSystemDir(std::io::Error),
}

fn resolve_global_config_path_and_text_detail(environment: &impl Environment) -> std::io::Result<ResolveGlobalConfigPathResult> {
  let global_folder = match resolve_global_config_dir(environment) {
    Ok(dir) => dir,
    Err(err) => return Ok(ResolveGlobalConfigPathResult::FailedResolvingSystemDir(err)),
  };
  for name in GLOBAL_CONFIG_FILE_NAMES {
    let file_path = global_folder.join_panic_relative(name);
    if let Some(content) = environment.maybe_read_file(&file_path)? {
      return Ok(ResolveGlobalConfigPathResult::Found(Box::new(ResolvedConfigPathWithText {
        source: PathSource::new_local(file_path),
        is_first_download: false,
        content,
        base_path: environment.cwd(),
        anchored_patterns_base_path: None,
        is_global_config: true,
        found_path: None,
      })));
    }
  }
  Ok(ResolveGlobalConfigPathResult::NotFound)
}

pub fn resolve_global_config_dir(environment: &impl Environment) -> std::io::Result<CanonicalizedPathBuf> {
  if let Some(folder) = resolve_env_var_folder(environment, "DPRINT_CONFIG_DIR")
    && let Ok(folder) = resolve_or_create_folder(environment, &folder).inspect_err(|err| {
      log_warn!(
        environment,
        "{} Could not resolve DPRINT_CONFIG_DIR value '{}'. Falling back to system configuration directory.",
        colors::yellow("Warning"),
        folder.display(),
      );
      log_debug!(environment, "Reason: {}", error_to_string(err));
    })
  {
    Ok(folder)
  } else {
    match resolve_system_config_dir(environment) {
      Some(dir) => resolve_or_create_folder(environment, dir.join("dprint")),
      None => Err(std::io::Error::new(std::io::ErrorKind::NotFound, "Could not find system config directory.")),
    }
  }
}

/// Gets where the global config directory is without creating anything,
/// which is for reading a file that may be in it. Unlike
/// [`resolve_global_config_dir`], a `DPRINT_CONFIG_DIR` that doesn't exist is
/// still where to look, since there's nothing to fall back from until
/// something is written there.
///
/// IMPORTANT: Every version of dprint finds this directory the same way,
/// because the settings file, the approvals file and its lock are in it (see
/// `Settings` and `EditorApprovals`), and a version that found them elsewhere
/// wouldn't see what another one stored (ex. an "Always Deny"): it's
/// `DPRINT_CONFIG_DIR` when that isn't empty, and otherwise the `dprint`
/// directory of the system's config directory. That's the RoamingAppData known
/// folder on Windows (what `%APPDATA%` normally names), `XDG_CONFIG_HOME` when
/// it's an absolute path on Linux and otherwise `~/.config`, and on macOS
/// `XDG_CONFIG_HOME` when that isn't empty, then `~/Library/Application
/// Support` when its `dprint` directory exists, and otherwise `~/.config`. A
/// version that changes how it's found still reads and writes those files at
/// the place this finds.
///
/// A relative `DPRINT_CONFIG_DIR` (or `XDG_CONFIG_HOME` on macOS) is relative
/// to the current directory of each process, so the editor's server may find
/// another directory than dprint in a terminal. On macOS, creating
/// `~/Library/Application Support/dprint` later (ex. an older dprint that used
/// it, or the user) moves the directory there from `~/.config/dprint`, which
/// leaves the files in `~/.config/dprint` unused.
pub fn resolve_global_config_dir_path(environment: &impl Environment) -> Option<PathBuf> {
  match resolve_env_var_folder(environment, "DPRINT_CONFIG_DIR") {
    Some(folder) => Some(PathBuf::from(folder)),
    None => resolve_system_config_dir(environment).map(|dir| dir.join("dprint")),
  }
}

fn resolve_system_config_dir(environment: &impl Environment) -> Option<PathBuf> {
  if environment.os() == "macos" {
    resolve_mac_system_config_dir(environment)
  } else {
    environment.get_config_dir()
  }
}

/// For macOS, use XDG_CONFIG_HOME if available, otherwise check if the system config directory
/// exists, but fall back to $HOME/.config if it doesn't
fn resolve_mac_system_config_dir(environment: &impl Environment) -> Option<PathBuf> {
  // first, try XDG_CONFIG_HOME
  if let Some(xdg_config_home) = resolve_env_var_folder(environment, "XDG_CONFIG_HOME") {
    return Some(PathBuf::from(xdg_config_home));
  }

  // second, check if the system config directory exists
  if let Some(config_dir) = environment.get_config_dir() {
    // check if the dprint sub dir exists
    let dprint_config = config_dir.join("dprint");
    if environment.path_exists(&dprint_config) {
      return Some(config_dir);
    }
  }

  // fall back and prefer $HOME/.config
  if let Some(home_dir) = environment.get_home_dir() {
    return Some(home_dir.join(".config"));
  }

  None
}

fn resolve_env_var_folder(environment: &impl Environment, name: &str) -> Option<OsString> {
  environment.env_var(name).filter(|f| !f.is_empty())
}

fn resolve_or_create_folder(environment: &impl Environment, path: impl AsRef<Path>) -> std::io::Result<CanonicalizedPathBuf> {
  match environment.canonicalize(path.as_ref()) {
    Ok(path) => Ok(path),
    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
      if let (Some(parent), Some(filename)) = (path.as_ref().parent(), path.as_ref().file_name()) {
        _ = environment.mk_dir_all(parent);
        Ok(environment.canonicalize(parent)?.join_panic_relative(filename.to_string_lossy()))
      } else {
        Err(err)
      }
    }
    Err(err) => Err(err),
  }
}

/// Finds the config file in the directory or the closest ancestor directory.
///
/// IMPORTANT: It errors with a `ConfigFileOnAnotherMachineError` when the
/// download policy doesn't allow reading the config file it finds (or the
/// `.config` directory it's in) without asking the user, which is checked
/// before it's read because reading it contacts the machine. One on the same
/// share as the directory is read. It isn't skipped though, because that would
/// use another config file than the CLI would.
pub fn get_default_config_file_in_ancestor_directories(
  environment: &impl Environment,
  start_dir: &Path,
) -> Result<Option<ResolvedConfigPathWithText>, ResolveMainConfigPathError> {
  let ancestor_paths = environment.download_policy().ancestor_paths(start_dir);
  // a `.config` directory is searched as part of its parent directory, which is next, and what's
  // above the root of a share isn't on it (ex. `/net/dprint.json` is a host named `dprint.json`)
  for ancestor_dir in ancestor_paths
    .ancestors(environment)
    .into_iter()
    .filter(|dir| !is_dot_config_dir(environment, dir))
  {
    if let Some((ancestor_config_path, content)) = get_config_file_in_dir(ancestor_dir, environment, &ancestor_paths, start_dir)? {
      let base_path = environment.canonicalize(ancestor_dir)?;
      let canonical_path = environment.canonicalize(&ancestor_config_path)?;
      return Ok(Some(ResolvedConfigPathWithText {
        found_path: get_found_config_file_path(&base_path, ancestor_dir, &ancestor_config_path, canonical_path.as_ref()),
        source: PathSource::new_local(canonical_path),
        is_first_download: false,
        content,
        anchored_patterns_base_path: get_found_config_file_anchored_patterns_dir(&base_path, ancestor_dir, &ancestor_config_path),
        base_path,
        is_global_config: false,
      }));
    }
  }

  Ok(None)
}

/// Errors with a `ConfigFileOnAnotherMachineError` when the download policy
/// doesn't allow reading the config file at a path that didn't come from
/// looking for it (ex. the uri of one that an editor sent) without asking the
/// user, like `get_default_config_file_in_ancestor_directories` does for one
/// it finds. One on the same share as its directory is allowed.
///
/// IMPORTANT: It's checked before the config file is read or canonicalized,
/// and before its directory is canonicalized (ex. to tell whether it's a
/// `.config` directory), because that contacts the machine.
pub fn ensure_allows_reading_config_file(environment: &impl Environment, config_path: &Path) -> Result<(), ConfigFileOnAnotherMachineError> {
  let Some(dir) = config_path.parent() else {
    return Ok(());
  };
  // the directory a config file in a `.config` directory applies to, which is only from the names (in another
  // case too on a case insensitive file system) because telling whether it's the home directory's or the same
  // directory canonicalizes it
  let is_looked_up_name = |name: Option<&std::ffi::OsStr>, looked_up_names: &[&str]| {
    name.and_then(|name| name.to_str()).is_some_and(|name| {
      looked_up_names
        .iter()
        .any(|looked_up_name| name == *looked_up_name || is_case_insensitive_file_system() && name.eq_ignore_ascii_case(looked_up_name))
    })
  };
  let is_in_dot_config_dir = is_looked_up_name(dir.file_name(), &[DOT_CONFIG_DIR_NAME]) && is_looked_up_name(config_path.file_name(), &DOT_CONFIG_FILE_NAMES);
  let base_dir = match dir.parent() {
    Some(parent) if is_in_dot_config_dir => parent,
    _ => dir,
  };
  environment
    .download_policy()
    .ensure_allows_path(environment, config_path, Some(base_dir))
    .map_err(|download| ConfigFileOnAnotherMachineError {
      config_path: config_path.to_path_buf(),
      dir: base_dir.to_path_buf(),
      download,
    })
}

/// Gets if the directory is a `.config` directory, which is treated as part
/// of its parent directory (see [`DOT_CONFIG_DIR_NAME`]).
pub fn is_dot_config_dir(environment: &impl Environment, dir: &Path) -> bool {
  is_dot_config_dir_name(environment, dir) && dir.parent().is_some_and(|parent| !is_home_dir(environment, parent))
}

/// Gets whether the directory has the name dprint looks up for a `.config`
/// directory, which a case insensitive file system finds in another case too
/// (ex. `.Config`) when that's the same directory.
pub fn is_dot_config_dir_name(environment: &impl Environment, dir: &Path) -> bool {
  match dir.file_name().and_then(|name| name.to_str()) {
    Some(name) => name == DOT_CONFIG_DIR_NAME || is_looked_up_path_in_another_case(environment, dir, name, DOT_CONFIG_DIR_NAME),
    None => false,
  }
}

/// The directories of a local config file.
pub struct LocalConfigFileDirs {
  /// The directory the config file applies to.
  pub base_path: CanonicalizedPathBuf,
  /// The directory the config file's anchored patterns are relative to when
  /// it's not the base path (see [`ResolvedConfigPathWithText`]).
  pub anchored_patterns_base_path: Option<CanonicalizedPathBuf>,
}

/// Resolves the directories of a local config file at a path that didn't
/// come from looking for it (ex. the uri of one that an editor sent), with the
/// path it's at where the directory it's used for is canonicalized (see
/// `get_config_file_found_path`).
///
/// It's used for the directory it's in (or the parent of its `.config`
/// directory) rather than the directory of its canonical path, like when it's
/// found for a file in that directory.
pub fn resolve_config_file_dirs_at_path(environment: &impl Environment, config_path: &Path) -> std::io::Result<(LocalConfigFileDirs, PathBuf)> {
  let Some(lookup) = get_config_file_lookup(environment, config_path) else {
    return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "The config file path has no directory."));
  };
  let base_path = environment.canonicalize(lookup.base_dir)?;
  let path = base_path.as_ref().join(lookup.relative_path());
  let dirs = LocalConfigFileDirs {
    anchored_patterns_base_path: lookup.is_in_dot_config_dir.then(|| base_path.join_panic_relative(DOT_CONFIG_DIR_NAME)),
    base_path,
  };
  Ok((dirs, path))
}

/// How dprint looks up a local config file at a path (see
/// `get_config_file_lookup`).
pub struct ConfigFileLookup<'a> {
  /// The directory the config file is used for.
  pub base_dir: &'a Path,
  /// The file name as dprint looks it up (ex. `dprint.json` for a
  /// `Dprint.json` on a case insensitive file system).
  pub file_name: OsString,
  /// Whether it's a config file in a `.config` directory of the base
  /// directory.
  pub is_in_dot_config_dir: bool,
  /// Whether the directory it's in is a `.config` directory, which only has
  /// the config files of `DOT_CONFIG_FILE_NAMES`.
  pub is_parent_dot_config_dir: bool,
}

impl ConfigFileLookup<'_> {
  /// Gets its path relative to the base directory (ex. `.config/dprint.json`).
  pub fn relative_path(&self) -> PathBuf {
    match self.is_in_dot_config_dir {
      true => Path::new(DOT_CONFIG_DIR_NAME).join(&self.file_name),
      false => PathBuf::from(&self.file_name),
    }
  }
}

/// Gets the directory that a local config file at the path is used for, with
/// the names dprint looks up for it (ex. `.config/dprint.json`), which a case
/// insensitive file system finds in another case too (ex.
/// `.Config/Dprint.json`).
pub fn get_config_file_lookup<'a>(environment: &impl Environment, config_path: &'a Path) -> Option<ConfigFileLookup<'a>> {
  let parent = config_path.parent()?;
  let file_name = config_path.file_name()?;
  let file_name = match file_name.to_str() {
    Some(name) => POSSIBLE_CONFIG_FILE_NAMES
      .iter()
      .find(|looked_up_name| name == **looked_up_name || is_looked_up_path_in_another_case(environment, config_path, name, looked_up_name))
      .map(OsString::from)
      .unwrap_or_else(|| file_name.to_os_string()),
    None => file_name.to_os_string(),
  };
  let is_parent_dot_config_dir = is_dot_config_dir(environment, parent);
  let base_dir = parent
    .parent()
    .filter(|_| is_parent_dot_config_dir && file_name.to_str().is_some_and(|name| DOT_CONFIG_FILE_NAMES.contains(&name)));
  Some(ConfigFileLookup {
    base_dir: base_dir.unwrap_or(parent),
    file_name,
    is_in_dot_config_dir: base_dir.is_some(),
    is_parent_dot_config_dir,
  })
}

/// Gets the path a local config file was found at to identify it by when
/// that isn't its canonical path, which is when it's a symlink to another
/// file (ex. `~/proj/dprint.json -> ~/dotfiles/dprint.json`) or it's in a
/// `.config` directory that's a symlink. The path that's provided has the
/// directory it was found for canonicalized.
///
/// A user knows the config file by where it was found, which is also where
/// it's used, so two symlinks to the same file are two config files. It's
/// still resolved from its canonical path (ex. what it extends is relative to
/// that).
///
/// It's known by the names dprint looked up (ex. `.config/dprint.json`) when
/// they're in another case on disk too (ex. `.Config` on a case insensitive
/// file system), so what tells a config file's directory and role from its
/// path sees them (see `get_config_file_lookup`).
pub fn get_config_file_found_path(found_path: PathBuf, canonical_path: &Path) -> Option<PathBuf> {
  (found_path != canonical_path).then_some(found_path)
}

fn is_case_insensitive_file_system() -> bool {
  cfg!(any(windows, target_os = "macos"))
}

/// Gets the path of a local config file that was specified (ex. with
/// `--config`) as it was specified, which is what it's found at (see
/// `resolve_config_file_dirs_at_path`), and `None` for a url that isn't a file
/// url. A `~/` path is in the home directory.
pub fn get_specified_config_path(environment: &impl Environment, config: &str) -> Option<PathBuf> {
  if let Some(path) = config.strip_prefix("~/") {
    return Some(environment.get_home_dir()?.join(path));
  }
  if is_file_url(config) {
    return url::Url::parse(config).ok()?.to_file_path().ok();
  }
  if config.contains("://") || config.starts_with("npm:") {
    return None;
  }
  Some(environment.cwd().as_ref().join(config))
}

/// Gets whether a specified config file is a `file:` url, whose scheme is in
/// any case like the one of any url.
pub fn is_file_url(config: &str) -> bool {
  config.get(..5).is_some_and(|scheme| scheme.eq_ignore_ascii_case("file:"))
}

/// Gets the path of a local config file that identifies it (see
/// `get_config_file_found_path`).
pub fn get_config_file_path<'a>(source: &'a PathSource, found_path: Option<&'a Path>) -> Option<&'a Path> {
  found_path.or_else(|| source.maybe_local_path().map(|path| path.as_ref()))
}

/// Gets how a config file is shown, which is what identifies it (see
/// `get_config_file_path`).
pub fn get_config_file_display(source: &PathSource, found_path: Option<&Path>) -> String {
  match found_path {
    Some(path) => path.display().to_string(),
    None => source.display(),
  }
}

/// Gets the paths a config file may be at within the `.config` directory of
/// the provided directory, which is empty when there's no `.config` directory.
///
/// Checking for the `.config` directory first means a directory without one,
/// which is most of them, only costs a single stat.
pub fn get_dot_config_file_paths(environment: &impl Environment, dir: &Path) -> Vec<PathBuf> {
  let dot_config_dir = dir.join(DOT_CONFIG_DIR_NAME);
  if environment.path_exists(&dot_config_dir) && is_dot_config_dir(environment, &dot_config_dir) {
    DOT_CONFIG_FILE_NAMES.iter().map(|name| dot_config_dir.join(name)).collect()
  } else {
    Vec::new()
  }
}

/// Gets the config file in the directory, which is the base directory or one
/// of its ancestors that a config file is looked for in (see
/// `get_default_config_file_in_ancestor_directories`).
fn get_config_file_in_dir(
  dir: &Path,
  environment: &impl Environment,
  ancestor_paths: &AncestorPaths,
  base: &Path,
) -> Result<Option<(PathBuf, String)>, ResolveMainConfigPathError> {
  // IMPORTANT: Each path is checked before it's looked up because that may contact another machine.
  // Checking it looks it up, so it's only read when that didn't find that it doesn't exist.
  let ensure_allows = |path: &Path, config_path: &Path| {
    ancestor_paths
      .ensure_allows_existing(environment, path, Some(base))
      .map_err(|download| ConfigFileOnAnotherMachineError {
        config_path: config_path.to_path_buf(),
        dir: dir.to_path_buf(),
        download,
      })
  };
  for file_name in &POSSIBLE_CONFIG_FILE_NAMES {
    let config_path = dir.join(file_name);
    if ensure_allows(&config_path, &config_path)?
      && let Some(text) = environment.maybe_read_file(&config_path)?
    {
      return Ok(Some((config_path, text)));
    }
  }
  let dot_config_dir = dir.join(DOT_CONFIG_DIR_NAME);
  if !ensure_allows(&dot_config_dir, &dot_config_dir.join(DOT_CONFIG_FILE_NAMES[0]))? {
    return Ok(None);
  }
  for config_path in get_dot_config_file_paths(environment, dir) {
    // check it's a file first because reading within a `.config` that's
    // not a directory errors on some platforms rather than not finding it
    if ensure_allows(&config_path, &config_path)?
      && environment.path_is_file(&config_path)
      && let Some(text) = environment.maybe_read_file(&config_path)?
    {
      return Ok(Some((config_path, text)));
    }
  }
  Ok(None)
}

/// Gets the path a config file that was found in the directory is known by
/// (see `get_config_file_found_path`).
fn get_found_config_file_path(base_path: &CanonicalizedPathBuf, dir: &Path, config_path: &Path, canonical_path: &Path) -> Option<PathBuf> {
  let relative_path = config_path.strip_prefix(dir).ok()?;
  get_config_file_found_path(base_path.as_ref().join(relative_path), canonical_path)
}

/// Gets the directory the anchored patterns of a config file found in the
/// provided directory by [`get_config_file_in_dir`] are relative to, which is
/// its `.config` directory when that's where the config file was found.
fn get_found_config_file_anchored_patterns_dir(base_path: &CanonicalizedPathBuf, dir: &Path, config_path: &Path) -> Option<CanonicalizedPathBuf> {
  (config_path.parent() != Some(dir)).then(|| base_path.join_panic_relative(DOT_CONFIG_DIR_NAME))
}

fn is_home_dir(environment: &impl Environment, dir: &Path) -> bool {
  let Some(home_dir) = environment.get_home_dir() else {
    return false;
  };
  // the directory might not be canonicalized (ex. from a uri in the lsp), but
  // only canonicalize when necessary since this is called for every `.config`
  home_dir.as_ref() == dir
    // IMPORTANT: Canonicalizing follows symlinks, which contacts another machine (ex. a directory from
    // the editor that's a symlink to a share), so one that may not be read isn't the home directory.
    || (environment.download_policy().ensure_allows_path(environment, dir, dir.parent()).is_ok()
      && environment.canonicalize(dir).is_ok_and(|dir| dir == home_dir))
}

/// Gets whether the path, whose last component has the name, is the path
/// with the name dprint looks up in another case, which it is on a case
/// insensitive file system unless the directory or volume is case sensitive
/// (ex. an APFS volume that is, or a directory created from WSL).
///
/// IMPORTANT: The paths are only canonicalized to compare them when reading
/// them is allowed (see `DownloadPolicy::ensure_allows_path`), because that
/// contacts the machine they're on.
fn is_looked_up_path_in_another_case(environment: &impl Environment, path: &Path, name: &str, looked_up_name: &str) -> bool {
  if !is_case_insensitive_file_system() || name == looked_up_name || !name.eq_ignore_ascii_case(looked_up_name) {
    return false;
  }
  let looked_up_path = path.with_file_name(looked_up_name);
  let allows_reading = |path: &Path| environment.download_policy().ensure_allows_path(environment, path, path.parent()).is_ok();
  allows_reading(path)
    && allows_reading(&looked_up_path)
    && matches!((environment.canonicalize(path), environment.canonicalize(&looked_up_path)), (Ok(path), Ok(looked_up_path)) if path == looked_up_path)
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::environment::TestEnvironment;

  #[test]
  fn should_know_a_config_file_by_where_it_was_found_only_when_that_is_another_file() {
    // a symlink to another file
    assert_eq!(
      get_config_file_found_path(PathBuf::from("/p/dprint.json"), Path::new("/shared/base.json")),
      Some(PathBuf::from("/p/dprint.json"))
    );
    assert_eq!(
      get_config_file_found_path(PathBuf::from("/p/.config/dprint.json"), Path::new("/other/dprint.json")),
      Some(PathBuf::from("/p/.config/dprint.json"))
    );
    assert_eq!(get_config_file_found_path(PathBuf::from("/p/dprint.json"), Path::new("/p/dprint.json")), None);
    // which is known by the names that were looked up when they're in another case on disk
    assert_eq!(
      get_config_file_found_path(PathBuf::from("/p/.config/dprint.json"), Path::new("/p/.Config/dprint.json")),
      Some(PathBuf::from("/p/.config/dprint.json"))
    );
  }

  #[test]
  fn should_not_change_how_the_global_config_file_is_known() {
    // IMPORTANT: This is how the global config file is stored in the approvals file (see `EditorApprovals`), which
    // every version makes the same way.
    let env = crate::environment::TestEnvironmentBuilder::new().with_global_config(|_| {}).build();
    let config_file = resolve_global_config_path_and_text(&env).unwrap().unwrap();
    let file_path = Path::new("/global-config").join("dprint.json");
    assert_eq!(config_file.found_path, None);
    assert_eq!(config_file.display(), file_path.display().to_string());
    assert_eq!(resolve_global_config_file_path(&env), Some(file_path.clone()));
    // it's known by where it was found when that isn't its canonical path (ex. a symlink to a dotfiles repository)
    env.add_canonical_path("/global-config/dprint.json", "/dotfiles/dprint.json");
    let config_file = resolve_global_config_path_and_text(&env).unwrap().unwrap();
    assert_eq!(config_file.display(), file_path.display().to_string());
    assert_eq!(resolve_global_config_file_path(&env), Some(file_path));
    // and a `dprint.jsonc` is used over it, which `dprint init --global` creates
    env.write_file("/global-config/dprint.jsonc", "{}").unwrap();
    let file_path = Path::new("/global-config").join("dprint.jsonc");
    let config_file = resolve_global_config_path_and_text(&env).unwrap().unwrap();
    assert_eq!(config_file.display(), file_path.display().to_string());
    assert_eq!(resolve_global_config_file_path(&env), Some(file_path));
  }

  #[test]
  fn should_get_the_path_a_config_file_was_specified_with() {
    let env = TestEnvironment::new();
    env.mk_dir_all("/project").unwrap();
    env.set_cwd("/project");
    let home_dir = env.get_home_dir().unwrap();
    assert_eq!(get_specified_config_path(&env, "~/dprint.json"), Some(home_dir.join("dprint.json")));
    assert_eq!(get_specified_config_path(&env, "sub/dprint.json"), Some(env.cwd().join("sub/dprint.json")));
    let file_path = PathBuf::from(if cfg!(windows) { r"C:\project\dprint.json" } else { "/project/dprint.json" });
    let file_url = url::Url::from_file_path(&file_path).unwrap();
    assert_eq!(get_specified_config_path(&env, file_url.as_str()), Some(file_path));
    assert_eq!(get_specified_config_path(&env, "https://example.com/dprint.json"), None);
    assert_eq!(get_specified_config_path(&env, "npm:@scope/config/dprint.json"), None);
  }

  #[test]
  fn should_not_canonicalize_a_directory_on_another_machine_to_tell_whether_it_is_the_home_dir() {
    let env = TestEnvironment::new();
    env.set_download_policy(crate::utils::DownloadPolicy::for_editor(&env));
    env.mk_dir_all("/project").unwrap();
    let network_dir = if cfg!(windows) { r"\\server\share\dir" } else { "/net/server/share/dir" };
    env.symlink(network_dir, "/project/link").unwrap();
    // its `.config` directory is an ordinary one, which isn't read to tell
    assert!(is_dot_config_dir(&env, Path::new("/project/link/.config")));
    assert_eq!(env.canonicalize_count("/project/link"), 0);
    assert!(is_dot_config_dir(&env, Path::new("/project/.config")));
    assert_eq!(env.canonicalize_count("/project"), 1);
  }

  #[test]
  fn test_resolve_system_config_dir_macos_with_xdg_config_home() {
    let env = TestEnvironment::new();
    env.set_os("macos");
    env.set_env_var("XDG_CONFIG_HOME", Some("/custom/xdg/config"));

    let result = resolve_system_config_dir(&env);
    assert_eq!(result, Some(PathBuf::from("/custom/xdg/config")));
  }

  #[test]
  fn test_resolve_system_config_dir_macos_with_empty_xdg_config_home() {
    let env = TestEnvironment::new();
    env.set_os("macos");
    env.set_env_var("XDG_CONFIG_HOME", Some(""));

    // Empty XDG_CONFIG_HOME should be ignored, fall back to $HOME/.config
    let result = resolve_system_config_dir(&env);
    assert_eq!(result, Some(PathBuf::from("/home/.config")));
  }

  #[test]
  fn test_resolve_system_config_dir_macos_with_existing_dprint_dir() {
    let env = TestEnvironment::new();
    env.set_os("macos");
    env.mk_dir_all("/config/dprint").unwrap();

    let result = resolve_system_config_dir(&env);
    assert_eq!(result, Some(PathBuf::from("/config")));
  }

  #[test]
  fn test_resolve_system_config_dir_macos_without_existing_dprint_dir() {
    let env = TestEnvironment::new();
    env.set_os("macos");
    // Don't create /config/dprint

    // Should fall back to $HOME/.config
    let result = resolve_system_config_dir(&env);
    assert_eq!(result, Some(PathBuf::from("/home/.config")));
  }

  #[test]
  fn test_resolve_system_config_dir_macos_priority_xdg_over_existing() {
    let env = TestEnvironment::new();
    env.set_os("macos");
    env.set_env_var("XDG_CONFIG_HOME", Some("/custom/xdg"));
    env.mk_dir_all("/config/dprint").unwrap();

    // XDG_CONFIG_HOME should take priority even if dprint dir exists
    let result = resolve_system_config_dir(&env);
    assert_eq!(result, Some(PathBuf::from("/custom/xdg")));
  }

  #[test]
  fn test_resolve_system_config_dir_linux() {
    let env = TestEnvironment::new();
    env.set_os("linux");

    // Non-macOS should use config_dir
    let result = resolve_system_config_dir(&env);
    assert_eq!(result, Some(PathBuf::from("/config")));
  }

  #[test]
  fn test_resolve_system_config_dir_windows() {
    let env = TestEnvironment::new();
    env.set_os("windows");

    // Non-macOS should use config_dir
    let result = resolve_system_config_dir(&env);
    assert_eq!(result, Some(PathBuf::from("/config")));
  }

  #[test]
  fn test_resolve_mac_system_config_dir_xdg_priority() {
    let env = TestEnvironment::new();
    env.set_env_var("XDG_CONFIG_HOME", Some("/xdg"));
    env.mk_dir_all("/config/dprint").unwrap();

    let result = resolve_mac_system_config_dir(&env);
    assert_eq!(result, Some(PathBuf::from("/xdg")));
  }

  #[test]
  fn test_resolve_mac_system_config_dir_existing_dprint_priority() {
    let env = TestEnvironment::new();
    env.mk_dir_all("/config/dprint").unwrap();

    let result = resolve_mac_system_config_dir(&env);
    assert_eq!(result, Some(PathBuf::from("/config")));
  }

  #[test]
  fn test_resolve_mac_system_config_dir_home_fallback() {
    let env = TestEnvironment::new();
    // No XDG_CONFIG_HOME, no existing dprint dir

    let result = resolve_mac_system_config_dir(&env);
    assert_eq!(result, Some(PathBuf::from("/home/.config")));
  }

  #[test]
  fn test_resolve_env_var_folder_with_value() {
    let env = TestEnvironment::new();
    env.set_env_var("TEST_VAR", Some("/some/path"));

    let result = resolve_env_var_folder(&env, "TEST_VAR");
    assert_eq!(result, Some(OsString::from("/some/path")));
  }

  #[test]
  fn test_resolve_env_var_folder_with_empty_value() {
    let env = TestEnvironment::new();
    env.set_env_var("TEST_VAR", Some(""));

    let result = resolve_env_var_folder(&env, "TEST_VAR");
    assert_eq!(result, None);
  }

  #[test]
  fn test_resolve_env_var_folder_not_set() {
    let env = TestEnvironment::new();

    let result = resolve_env_var_folder(&env, "NONEXISTENT_VAR");
    assert_eq!(result, None);
  }

  #[test]
  fn should_only_read_the_config_files_the_editors_found_when_checking_them() {
    let env = TestEnvironment::new();
    env.mk_dir_all("/repo/a/b").unwrap();
    env.write_file("/repo/dprint.json", "{}").unwrap();
    env.set_download_policy(crate::utils::DownloadPolicy::for_editor(&env));
    let config = get_default_config_file_in_ancestor_directories(&env, Path::new("/repo/a/b")).unwrap().unwrap();
    assert_eq!(config.base_path, CanonicalizedPathBuf::new_for_testing("/repo"));
    // checking that a path isn't on another machine looks it up, so one that doesn't exist isn't read
    for dir in ["/repo/a/b", "/repo/a"] {
      for file_name in POSSIBLE_CONFIG_FILE_NAMES {
        assert_eq!(env.file_read_count(Path::new(dir).join(file_name)), 0, "{} {}", dir, file_name);
      }
    }
    assert_eq!(env.file_read_count("/repo/dprint.json"), 1);
  }

  #[cfg(windows)]
  #[test]
  fn should_need_reading_a_config_file_found_on_another_machine_allowed_by_the_editors() {
    let env = TestEnvironment::new();
    env.mk_dir_all("/repo/src/sub").unwrap();
    env.write_file("/repo/dprint.json", "{}").unwrap();
    env.symlink(r"\\server\share\dprint.json", "/repo/src/dprint.json").unwrap();
    env.symlink(r"\\server\share\config", "/repo/src/sub/.config").unwrap();
    let find = |dir: &str| get_default_config_file_in_ancestor_directories(&env, Path::new(dir));
    // the test environment can't read what's on another machine, so this is what's asked about
    let find_asked = |dir: &str| {
      let err = find(dir).err()?;
      let err = err.as_config_file_on_another_machine()?;
      Some((err.config_path.clone(), err.dir.clone(), err.download.download.clone()))
    };
    // the cli reads it
    assert_eq!(find_asked("/repo/src"), None);

    // the editors ask before contacting the machine, and don't use the config file of an ancestor directory instead
    env.set_download_policy(crate::utils::DownloadPolicy::for_editor(&env));
    let config_path = Path::new("/repo/src").join("dprint.json");
    let (path, dir, download) = find_asked("/repo/src").unwrap();
    assert_eq!(path, config_path);
    assert_eq!(dir, Path::new("/repo/src"));
    assert_eq!(download, format!(r"{} -> \\server\share\dprint.json", config_path.display()));
    // which includes a `.config` directory on another machine
    let dot_config_dir = Path::new("/repo/src/sub").join(".config");
    let (path, dir, dot_config_download) = find_asked("/repo/src/sub").unwrap();
    assert_eq!(path, dot_config_dir.join("dprint.json"));
    assert_eq!(dir, Path::new("/repo/src/sub"));
    assert_eq!(dot_config_download, format!(r"{} -> \\server\share\config", dot_config_dir.display()));
    env.download_policy().allow(&[download]);
    assert_eq!(find_asked("/repo/src"), None);

    env.mk_dir_all("/repo/other").unwrap();
    let config = find("/repo/other").unwrap().unwrap();
    assert_eq!(config.base_path, CanonicalizedPathBuf::new_for_testing("/repo"));
  }
}
