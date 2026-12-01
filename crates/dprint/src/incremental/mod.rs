mod file_stats;
mod incremental_file;
mod mode;

pub use file_stats::should_use_file_stats;
use incremental_file::INCREMENTAL_FILE_VERSION;
pub use incremental_file::IncrementalFile;
use incremental_file::IncrementalFilePath;
pub use mode::INCREMENTAL_ENV_VAR_NAME;
pub use mode::IncrementalMode;

use crate::configuration::ResolvedConfig;
use crate::environment::CanonicalizedPathBuf;
use crate::environment::Environment;
use crate::resolution::PluginsScope;
use crate::utils::get_bytes_hash;

pub struct GetIncrementalFileOptions {
  pub incremental_cli_arg: Option<IncrementalMode>,
  pub incremental_env_var: Option<IncrementalMode>,
  /// Whether the cli arguments limit the run to some of the files the
  /// configuration would otherwise cover (ex. file paths were specified).
  pub is_partial_run: bool,
}

pub fn get_incremental_file<TEnvironment: Environment>(
  options: GetIncrementalFileOptions,
  config: &ResolvedConfig,
  scope: &PluginsScope<TEnvironment>,
  environment: &TEnvironment,
) -> Option<IncrementalFile<TEnvironment>> {
  let mode = IncrementalMode::resolve(options.incremental_cli_arg, options.incremental_env_var, config.incremental);
  if mode == IncrementalMode::Disabled {
    return None;
  }

  let base_path = config.base_path.clone();
  let use_file_stats = should_use_file_stats(mode, environment);
  let path = get_incremental_file_path(&base_path, use_file_stats, environment)?;
  // running from a sub directory of the config only traverses that directory
  // (see paths.rs), so that's also a partial run
  let cwd = environment.cwd();
  let is_in_sub_dir = cwd != base_path && cwd.starts_with(&base_path);
  Some(IncrementalFile::new(
    IncrementalFilePath {
      path,
      base_path,
      use_file_stats,
    },
    scope.plugins_hash(),
    options.is_partial_run || is_in_sub_dir,
    environment.clone(),
  ))
}

/// Gets the path to store the incremental file at.
///
/// This is in the `node_modules/.cache/dprint` folder of the nearest
/// `node_modules` (see `find_node_modules_parent_dir`), so the file lives with
/// the project and is cleaned up along with it. Otherwise, or when disabled via
/// the `DPRINT_NODE_MODULES_CACHE` environment variable, it's stored in the cache
/// directory with a name based on the root directory.
fn get_incremental_file_path<TEnvironment: Environment>(
  base_path: &CanonicalizedPathBuf,
  use_file_stats: bool,
  environment: &TEnvironment,
) -> Option<CanonicalizedPathBuf> {
  // the format is different with stats, so it's a different file
  let suffix = format!("v{}{}", INCREMENTAL_FILE_VERSION, if use_file_stats { "-stats" } else { "" });
  get_node_modules_incremental_file_path(base_path, &suffix, environment).or_else(|| {
    let incremental_dir = environment.get_cache_dir().join_panic_relative("incremental");
    environment.mk_dir_all(&incremental_dir).ok()?;
    let base_path_hash = get_bytes_hash(base_path.to_string_lossy().as_bytes());
    Some(incremental_dir.join_panic_relative(format!("{}-{}", base_path_hash, suffix)))
  })
}

/// Gets the incremental file path in the nearest `node_modules` folder.
///
/// The file is named with a hash of the root directory's path relative to the
/// folder containing `node_modules` so that the config files of a workspace
/// each get their own file, and the name stays the same when the folder is
/// moved or shared between systems (ex. Windows and WSL).
fn get_node_modules_incremental_file_path<TEnvironment: Environment>(
  base_path: &CanonicalizedPathBuf,
  suffix: &str,
  environment: &TEnvironment,
) -> Option<CanonicalizedPathBuf> {
  if !is_node_modules_cache_enabled(environment) {
    return None;
  }
  let node_modules_parent_dir = find_node_modules_parent_dir(base_path, environment)?;
  let relative_path = base_path.strip_prefix(&node_modules_parent_dir).ok()?;
  // use forward slashes so the hash is the same on every system
  let relative_path = relative_path
    .components()
    .map(|component| component.as_os_str().to_string_lossy())
    .collect::<Vec<_>>()
    .join("/");
  let incremental_dir = node_modules_parent_dir
    .join_panic_relative("node_modules")
    .join_panic_relative(".cache")
    .join_panic_relative("dprint");
  match environment.mk_dir_all(&incremental_dir) {
    Ok(()) => Some(incremental_dir.join_panic_relative(format!("incremental-{}-{}", get_bytes_hash(relative_path.as_bytes()), suffix))),
    Err(err) => {
      log_debug!(
        environment,
        "Failed creating {}. Storing the incremental file in the cache directory instead. {:#}",
        incremental_dir.display(),
        err
      );
      None
    }
  }
}

/// Storing in `node_modules` is opted out of by setting the
/// `DPRINT_NODE_MODULES_CACHE` environment variable to `0` or `false`.
fn is_node_modules_cache_enabled(environment: &impl Environment) -> bool {
  !environment.env_var("DPRINT_NODE_MODULES_CACHE").is_some_and(|value| {
    let value = value.to_string_lossy();
    let value = value.trim();
    value == "0" || value.eq_ignore_ascii_case("false")
  })
}

/// Finds the nearest of the root directory and its ancestors that has a
/// `node_modules` folder (ex. the root of a workspace that hoists its
/// dependencies).
///
/// Ancestors are only searched up to the root of the git repository, so a
/// `node_modules` folder outside the project (ex. in the home directory) is
/// never used.
fn find_node_modules_parent_dir<TEnvironment: Environment>(base_path: &CanonicalizedPathBuf, environment: &TEnvironment) -> Option<CanonicalizedPathBuf> {
  let has_node_modules = |dir: &CanonicalizedPathBuf| environment.path_exists(dir.join_panic_relative("node_modules"));
  if has_node_modules(base_path) {
    return Some(base_path.clone());
  }
  let mut nearest = None;
  let mut dir = base_path.clone();
  loop {
    // a submodule or linked worktree has a .git file rather than a directory
    if environment.path_exists(dir.join_panic_relative(".git")) {
      return nearest;
    }
    dir = dir.parent()?;
    if nearest.is_none() && has_node_modules(&dir) {
      nearest = Some(dir.clone());
    }
  }
}
