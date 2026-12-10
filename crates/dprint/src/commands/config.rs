use deno_semver::Version;
use deno_terminal::colors;
use dprint_core::async_runtime::future;
use dprint_core::plugins;
use dprint_core::plugins::error_to_string;
use std::collections::HashMap;
use std::collections::HashSet;
use std::ffi::OsString;
use std::path::Path;
use std::path::PathBuf;
use std::rc::Rc;
use thiserror::Error;
use url::Url;

use crate::arg_parser::CliArgs;
use crate::arg_parser::FilePatternArgs;
use crate::arg_parser::InstallSubCommand;
use crate::arg_parser::OutputResolvedConfigSubCommand;
use crate::cache::RemoteCacheMode;
use crate::commands::process_plugin_approval::allow_process_plugins_in_editors;
use crate::configuration::GetInitConfigFileTextOptions;
use crate::configuration::get_init_config_file_text;
use crate::configuration::*;
use crate::environment::CanonicalizedPathBuf;
use crate::environment::Environment;
use crate::paths::get_plugin_names_for_file_on_disk;
use crate::plugins::FetchNpmLatestInfo;
use crate::plugins::InfoFilePluginInfo;
use crate::plugins::NpmResolutionError;
use crate::plugins::PluginCacheError;
use crate::plugins::PluginNpmInfo;
use crate::plugins::PluginResolver;
use crate::plugins::PluginSourceReference;
use crate::plugins::PluginUpdateUrlInfo;
use crate::plugins::PluginWrapper;
use crate::plugins::ReadInfoFileError;
use crate::plugins::ReadUpdateUrlError;
use crate::plugins::ResolveNpmLatestOptions;
use crate::plugins::ResolveNpmPluginError;
use crate::plugins::ResolvePluginError;
use crate::plugins::detect_npm_plugin_kind_in_node_modules;
use crate::plugins::fetch_npm_latest_info;
use crate::plugins::parse_plugin_source_reference;
use crate::plugins::read_info_file;
use crate::plugins::read_update_url;
use crate::plugins::resolve_dependency_age_cutoff;
use crate::plugins::resolve_npm_latest_version;
use crate::resolution::GetPluginResult;
use crate::resolution::ResolvePluginsError;
use crate::resolution::ResolvePluginsScopeAndPathsOptions;
use crate::resolution::ResolveScopeAndPathsError;
use crate::resolution::resolve_plugins_scope;
use crate::resolution::resolve_plugins_scope_and_paths;
use crate::utils::CachedDownloader;
use crate::utils::DependencyAgeCutoff;
use crate::utils::Downloader;
use crate::utils::MinimumDependencyAgeArg;
use crate::utils::ParseNpmSpecifierError;
use crate::utils::PathSource;
use crate::utils::PluginKind;
use crate::utils::PromptError;
use crate::utils::parse_npm_specifier;
use crate::utils::pretty_print_json_text;

#[derive(Debug, Error)]
pub enum ConfigCommandError {
  #[error(transparent)]
  ResolveConfig(#[from] ResolveConfigError),
  #[error(transparent)]
  ResolveMainConfigPath(#[from] ResolveMainConfigPathError),
  #[error(transparent)]
  ResolvePlugins(#[from] ResolvePluginsError),
  #[error(transparent)]
  ResolveScopeAndPaths(#[from] ResolveScopeAndPathsError),
  #[error(transparent)]
  InitConfig(#[from] InitConfigError),
  #[error(transparent)]
  ParseConfigFile(#[from] ParseConfigFileError),
  #[error(transparent)]
  WriteInitPreferences(#[from] WriteInitPreferencesError),
  #[error(transparent)]
  Prompt(#[from] PromptError),
  #[error(transparent)]
  ResolveNpmPlugin(#[from] ResolveNpmPluginError),
  #[error(transparent)]
  PluginCache(#[from] PluginCacheError),
  #[error(transparent)]
  NpmResolution(#[from] NpmResolutionError),
  #[error(transparent)]
  ParseNpmSpecifier(#[from] ParseNpmSpecifierError),
  #[error(transparent)]
  ReadUpdateUrl(#[from] ReadUpdateUrlError),
  #[error(transparent)]
  UrlParse(#[from] url::ParseError),
  #[error(transparent)]
  Format(#[from] plugins::FormatError),
  #[error(transparent)]
  Json(#[from] serde_json::Error),
  #[error(transparent)]
  Io(#[from] std::io::Error),
  #[error(
    "Could not find system config directory. \
    Maybe specify the DPRINT_CONFIG_DIR environment \
    variable to say where to store the global dprint configuration file"
  )]
  SystemConfigDirNotFound(#[source] std::io::Error),
  #[error("Configuration file '{}' already exists.", .0.display())]
  ConfigFileAlreadyExists(PathBuf),
  #[error("Changing the plugins to prefer needs an interactive terminal.")]
  PreferencesNeedInteractiveTerminal,
  #[error("Could not find a configuration file. Create one with `dprint init{}`", if *is_global { " --global" } else { "" })]
  ConfigNotFoundForEdit { is_global: bool },
  #[error("Cannot edit a remote configuration file '{0}'")]
  CannotEditRemoteConfig(Url),
  #[error("Cannot edit an npm configuration '{0}'")]
  CannotEditNpmConfig(String),
  #[error("Failed to launch editor with command: {command}")]
  LaunchEditor {
    command: String,
    #[source]
    err: std::io::Error,
  },
  #[error("Editor exited with code: {0}")]
  EditorExitedWithCode(i32),
  #[error("Cannot update plugins in a remote configuration.")]
  CannotUpdateRemoteConfig,
  #[error("--no-version / --package-json require an explicit `npm:` specifier.")]
  NoVersionRequiresNpmSpecifier,
  #[error("Could not find any plugins to add. Please provide one by specifying `dprint add <plugin-url>`.")]
  NoPluginsToAdd,
  #[error("--no-version / --package-json only apply to `npm:` specifiers (got '{0}').")]
  NoVersionOnlyForNpm(String),
  #[error("Failed finding the plugin by name. Maybe specify an npm package instead (ex. `dprint add npm:{suggestion}`)")]
  FindPluginByNameHostNotAllowed {
    suggestion: String,
    #[source]
    err: Box<ReadUpdateUrlError>,
  },
  #[error("Could not find plugin with name '{name}'. Please fix the name or try a url instead.{trailing_message}")]
  PluginNameNotFound { name: String, trailing_message: String },
  #[error("Config path {} has no parent directory.", .0.display())]
  ConfigPathHasNoParent(PathBuf),
  #[error("--no-version cannot be combined with a versioned specifier: {0}")]
  NoVersionWithVersionedSpecifier(String),
  #[error("Resolving latest version for package.json entry of {name}")]
  ResolveLatestForPackageJson {
    name: String,
    #[source]
    err: NpmResolutionError,
  },
  #[error("Failed parsing {}", path.display())]
  ParsePackageJson {
    path: PathBuf,
    #[source]
    err: jsonc_parser::errors::ParseError,
  },
  #[error("Failed downloading info file")]
  DownloadInfoFile(#[source] ReadInfoFileError),
  #[error("Cannot specify plugins for this sub command. Sorry, too much work for me.")]
  CannotSpecifyPluginsForUpdate,
  #[error("Failed running plugin config updates")]
  RunPluginConfigUpdates(#[source] Box<ConfigCommandError>),
  #[error("Plugin had {0} diagnostic(s)")]
  PluginHadDiagnostics(usize),
}

pub struct InitConfigFileOptions<'a> {
  pub global: bool,
  pub config_arg: Option<&'a str>,
  pub remote_cache_mode: RemoteCacheMode,
  /// Skip the interactive plugin prompt and accept the smart defaults.
  pub non_interactive: bool,
  /// Don't write an npm plugin version published more recently than this.
  pub minimum_dependency_age: Option<MinimumDependencyAgeArg>,
}

pub async fn init_config_file<TEnvironment: Environment>(
  environment: &TEnvironment,
  plugin_resolver: &Rc<PluginResolver<TEnvironment>>,
  options: InitConfigFileOptions<'_>,
) -> Result<(), ConfigCommandError> {
  let result = init_config_file_inner(environment, plugin_resolver, options).await;
  // a plugin may have been started in order to show its options
  plugin_resolver.clear_and_shutdown_initialized().await;
  result
}

async fn init_config_file_inner<TEnvironment: Environment>(
  environment: &TEnvironment,
  plugin_resolver: &Rc<PluginResolver<TEnvironment>>,
  options: InitConfigFileOptions<'_>,
) -> Result<(), ConfigCommandError> {
  struct ConfigPaths {
    /// Where to look for an existing config file, in order of precedence.
    candidates: Vec<PathBuf>,
    /// Where to create the config file when there's no existing one.
    create_path: PathBuf,
  }

  impl ConfigPaths {
    fn create_first(candidates: Vec<PathBuf>) -> Self {
      Self {
        create_path: candidates[0].clone(),
        candidates,
      }
    }
  }

  fn get_config_paths(environment: &impl Environment, options: &InitConfigFileOptions<'_>) -> Result<ConfigPaths, ConfigCommandError> {
    if options.global {
      let directory = crate::configuration::resolve_global_config_dir(environment).map_err(ConfigCommandError::SystemConfigDirNotFound)?;
      Ok(ConfigPaths::create_first(Vec::from([
        directory.join("dprint.jsonc"),
        directory.join("dprint.json"),
      ])))
    } else if let Some(config_arg) = options.config_arg {
      Ok(ConfigPaths::create_first(Vec::from([PathBuf::from(config_arg)])))
    } else {
      let mut paths = ConfigPaths::create_first(POSSIBLE_CONFIG_FILE_NAMES.iter().map(PathBuf::from).collect::<Vec<_>>());
      let dot_config_dir = environment.cwd().as_ref().join(DOT_CONFIG_DIR_NAME);
      // the home directory's `.config` isn't searched as part of it
      if is_dot_config_dir(environment, &dot_config_dir) {
        let dot_config_paths = DOT_CONFIG_FILE_NAMES
          .iter()
          .map(|name| Path::new(DOT_CONFIG_DIR_NAME).join(name))
          .collect::<Vec<_>>();
        // keep the config file out of the directory when it already has a `.config` directory
        if environment.path_exists(&dot_config_dir) && !environment.path_is_file(&dot_config_dir) {
          paths.create_path = dot_config_paths[0].clone();
        }
        paths.candidates.extend(dot_config_paths);
      }
      Ok(paths)
    }
  }

  let config_file_paths = get_config_paths(environment, &options)?;
  // skip the interactive prompt when asked to or when there's no interactive terminal (ex. CI)
  let non_interactive = options.non_interactive || !environment.is_terminal_interactive();
  if let Some(existing_path) = config_file_paths.candidates.iter().find(|path| environment.path_exists(path)) {
    // there's nothing to prompt with when there's no terminal, so keep telling
    // the user the file is there rather than doing something they didn't ask for
    if non_interactive {
      return Err(ConfigCommandError::ConfigFileAlreadyExists(existing_path.clone()));
    }
    return add_missing_plugins_to_config_file(environment, plugin_resolver, existing_path.clone(), &options).await;
  }
  let config_file_path = config_file_paths.create_path;
  // a relative path (the default file names, or a relative --config) is
  // relative to the cwd; resolved so the .npmrc walk starts from the right place
  let config_dir = environment.cwd().join(&config_file_path).parent().map(|dir| dir.to_path_buf());
  let text = get_init_config_file_text(
    plugin_resolver.downloader(),
    GetInitConfigFileTextOptions {
      non_interactive,
      minimum_dependency_age: options.minimum_dependency_age,
      config_dir,
      options_loader: Some(Rc::new(PluginResolverOptionsLoader::new(environment.clone(), plugin_resolver.clone()))),
    },
  )
  .await?;
  if let Some(parent) = config_file_path.parent() {
    _ = environment.mk_dir_all(parent);
  }
  environment.write_file(&config_file_path, &text)?;
  log_stdout_info!(environment, "\nCreated {}", config_file_path.display());
  if options.global {
    log_stdout_info!(environment, "\nRun `dprint config edit --global` to modify this file in the future.");
  }
  log_stdout_info!(
    environment,
    "\nIf you are working in a commercial environment please consider sponsoring dprint: https://dprint.dev/sponsor"
  );
  Ok(())
}

/// Lets the user change the plugins `dprint init` prefers, which is what
/// `dprint init --preferences` does.
pub async fn edit_init_preferences<TEnvironment: Environment>(
  environment: &TEnvironment,
  plugin_resolver: &Rc<PluginResolver<TEnvironment>>,
) -> Result<(), ConfigCommandError> {
  if !environment.is_terminal_interactive() {
    return Err(ConfigCommandError::PreferencesNeedInteractiveTerminal);
  }
  let options_loader = Rc::new(PluginResolverOptionsLoader::new(environment.clone(), plugin_resolver.clone()));
  let result = prompt_for_init_preferences(plugin_resolver.downloader(), Some(options_loader)).await;
  // a plugin may have been started in order to show its options
  plugin_resolver.clear_and_shutdown_initialized().await;
  Ok(result?)
}

/// Adds plugins to a config file that already exists, which is what `dprint
/// init` does instead of erroring when it's run interactively in a directory
/// that's already set up. The plugins the config file has are shown in the
/// prompt, but can't be selected. A plugin goes where the user left it among
/// them.
async fn add_missing_plugins_to_config_file<TEnvironment: Environment>(
  environment: &TEnvironment,
  plugin_resolver: &Rc<PluginResolver<TEnvironment>>,
  config_file_path: PathBuf,
  options: &InitConfigFileOptions<'_>,
) -> Result<(), ConfigCommandError> {
  let (dirs, _) = resolve_config_file_dirs_at_path(environment, &environment.cwd().as_ref().join(&config_file_path))?;
  let config_file_path = environment.canonicalize(&config_file_path)?;
  let config_dir = config_file_path.parent();
  let file_text = environment.read_file(&config_file_path)?;
  // along with the config file it inherits from, since the plugins of that
  // one are used here too
  let config = resolve_config_from_path_with_ancestors(
    &ResolvedConfigPathWithText {
      source: PathSource::new_local(config_file_path.clone()),
      is_first_download: false,
      content: file_text.clone(),
      base_path: dirs.base_path,
      anchored_patterns_base_path: dirs.anchored_patterns_base_path,
      is_global_config: options.global,
      found_path: None,
    },
    options.remote_cache_mode,
    plugin_resolver.downloader(),
  )
  .await?;
  // the plugins of the file's own `plugins` array go first in its order
  // because that's where a plugin can be added, then the ones that come
  // from elsewhere (ex. a config it extends)
  let config_file_base = PathSource::new_local(config_file_path.clone()).parent();
  let file_plugin_references = get_plugin_entries_in_config(&file_text)?
    .into_iter()
    .map(|entry| parse_plugin_source_reference(&entry?, &config_file_base, environment).ok())
    .collect::<Vec<_>>();
  let mut existing_plugins = get_resolved_config_file_plugins(environment, plugin_resolver, config.plugins)
    .await
    .into_iter()
    .map(|(plugin_reference, plugin)| {
      // not the checksum, which may have come from another entry for the plugin
      let file_index = file_plugin_references.iter().position(|reference| {
        reference
          .as_ref()
          .is_some_and(|reference| reference.path_source == plugin_reference.path_source)
      });
      (plugin.info().name.to_string(), file_index)
    })
    .collect::<Vec<_>>();
  existing_plugins.sort_by_key(|(_, file_index)| file_index.unwrap_or(usize::MAX));
  let plugins_to_add = get_init_plugins_to_add(
    plugin_resolver.downloader(),
    GetInitPluginsToAddOptions {
      existing_plugin_names: existing_plugins.iter().map(|(name, _)| name.clone()).collect(),
      minimum_dependency_age: options.minimum_dependency_age.clone(),
      config_dir: config_dir.map(|dir| dir.into_path_buf()),
      options_loader: Some(Rc::new(PluginResolverOptionsLoader::new(environment.clone(), plugin_resolver.clone()))),
    },
  )
  .await?;
  let plugins = match plugins_to_add {
    InitPluginsToAdd::AllPluginsConfigured => {
      log_stdout_info!(environment, "{} already has every plugin dprint knows about.", config_file_path.display());
      return Ok(());
    }
    InitPluginsToAdd::Plugins(plugins) => plugins,
  };
  if plugins.is_empty() {
    log_stdout_info!(environment, "\nNo plugins were added.");
    return Ok(());
  }
  let entries = plugins
    .iter()
    .map(|plugin| PluginEntryToInsert {
      entry: plugin.entry.clone(),
      before_index: plugin
        .before
        .as_ref()
        .and_then(|before| existing_plugins.iter().find(|(name, _)| name == before))
        .and_then(|(_, file_index)| *file_index),
    })
    .collect::<Vec<_>>();
  let config_blocks = plugins.into_iter().filter_map(|plugin| plugin.config).collect::<Vec<_>>();

  let file_text = insert_plugins_in_config(&file_text, &entries)?;
  let config_blocks_result = add_plugin_config_blocks(&file_text, &config_blocks)?;
  for config_key in &config_blocks_result.skipped_keys {
    log_warn!(
      environment,
      "Did not write what was chosen for \"{}\" because {} already has a property with that name.",
      config_key,
      config_file_path.display()
    );
  }
  environment.write_file(&config_file_path, &config_blocks_result.new_text)?;
  log_stdout_info!(
    environment,
    "\nAdded {} to {}",
    if entries.len() == 1 {
      "1 plugin".to_string()
    } else {
      format!("{} plugins", entries.len())
    },
    config_file_path.display()
  );
  Ok(())
}

pub async fn edit_config_file<TEnvironment: Environment>(args: &CliArgs, downloader: &Downloader<TEnvironment>) -> Result<(), ConfigCommandError> {
  let environment = downloader.environment();
  let config_path_and_bytes = resolve_main_config_path_and_bytes(args, downloader)
    .await?
    .ok_or_else(|| ConfigCommandError::ConfigNotFoundForEdit {
      is_global: args.config_discovery(environment).is_global(),
    })?;

  let config_path = match config_path_and_bytes.source {
    PathSource::Local(source) => source.path,
    PathSource::Remote(source) => {
      return Err(ConfigCommandError::CannotEditRemoteConfig(source.url));
    }
    PathSource::Npm(source) => {
      return Err(ConfigCommandError::CannotEditNpmConfig(source.specifier.display()));
    }
  };

  let args = select_editor_args(environment)
    .into_iter()
    .map(OsString::from)
    .chain(std::iter::once(config_path.into_path_buf().into_os_string()))
    .collect::<Vec<OsString>>();
  let command_text_for_err = args
    .iter()
    .map(|s| format!("\"{}\"", s.to_string_lossy().replace("\"", "\\\"")))
    .collect::<Vec<_>>()
    .join(" ");
  let exit_code = environment.run_command_get_status(args).map_err(|err| ConfigCommandError::LaunchEditor {
    command: command_text_for_err,
    err,
  })?;

  if let Some(exit_code) = exit_code.filter(|c| *c != 0) {
    // todo: use an exit code error
    return Err(ConfigCommandError::EditorExitedWithCode(exit_code));
  }

  Ok(())
}

pub struct AddPluginsOptions<'a> {
  pub plugin_names_or_urls: &'a [String],
  /// Skip auto-pinning `dist-tags.latest` for `npm:` specifiers — write the
  /// unversioned form (deferring to node_modules / package.json).
  pub no_version: bool,
  /// In addition to writing the unversioned spec to dprint.json, add each
  /// `npm:` package to the nearest `package.json`'s `devDependencies`
  /// (as a caret range). Implies `no_version`.
  pub update_package_json: bool,
  /// Force a checksum onto each written entry, even for Wasm plugins (which
  /// are otherwise added without one).
  pub checksum: bool,
  /// Don't resolve a version published more recently than this. A version the
  /// user wrote out themselves is always written as-is.
  pub minimum_dependency_age: Option<MinimumDependencyAgeArg>,
}

pub async fn add_plugin_config_file<TEnvironment: Environment>(
  args: &CliArgs,
  options: AddPluginsOptions<'_>,
  environment: &TEnvironment,
  plugin_resolver: &Rc<PluginResolver<TEnvironment>>,
) -> Result<(), ConfigCommandError> {
  let AddPluginsOptions {
    plugin_names_or_urls,
    no_version,
    update_package_json,
    checksum,
    minimum_dependency_age,
  } = options;
  let config = resolve_config_from_args(args, plugin_resolver.downloader()).await?;
  let config_path = match config.source {
    PathSource::Local(source) => source.path,
    PathSource::Remote(_) | PathSource::Npm(_) => return Err(ConfigCommandError::CannotUpdateRemoteConfig),
  };
  // the config file's directory is where an .npmrc setting `min-release-age`
  // is looked for, the same place the registry is resolved from
  let config_dir = config_path.parent();
  let age_cutoff = resolve_dependency_age_cutoff(minimum_dependency_age.as_ref(), config_dir.as_ref().map(|dir| dir.as_ref()), environment);

  // Track npm packages we still need to write to package.json after the
  // config update succeeds. Walked-up package.json lookup happens once at
  // the end so a batch add only touches the file once.
  let mut package_json_additions: Vec<(String, String)> = Vec::new();
  // npm packages whose pre-existing config entry should be dropped before the
  // freshly-resolved specifier is appended (so re-adding replaces rather than
  // duplicates). Applied alongside the additions in the single read/write below.
  let mut npm_packages_to_replace: Vec<String> = Vec::new();

  let plugin_urls_to_add = if plugin_names_or_urls.is_empty() {
    if no_version || update_package_json {
      return Err(ConfigCommandError::NoVersionRequiresNpmSpecifier);
    }
    let mut possible_plugins = get_possible_plugins_to_add(environment, plugin_resolver, config.plugins).await?;
    if possible_plugins.is_empty() {
      return Err(ConfigCommandError::NoPluginsToAdd);
    }
    let index = environment.get_selection(
      "Select a plugin to add:",
      0,
      &possible_plugins.iter().map(|p| p.display_name().to_string()).collect::<Vec<_>>(),
    )?;
    let selected = possible_plugins.remove(index);
    let npm_options = ResolveNpmLatestOptions {
      force_checksum: checksum,
      base_dir: config_dir.clone(),
      minimum_dependency_age: age_cutoff.clone(),
    };
    let url = match selected.resolve_npm(plugin_resolver.downloader(), npm_options).await {
      Some(resolved) => resolved?.config_file_entry(),
      None if checksum => ensure_url_checksum(selected.full_url(), plugin_resolver).await?,
      None => selected.full_url_no_wasm_checksum(),
    };
    vec![url]
  } else {
    let mut urls = Vec::with_capacity(plugin_names_or_urls.len());
    for plugin_name_or_url in plugin_names_or_urls {
      if let Some(resolved) = resolve_plugin_url_to_add(
        ResolvePluginUrlOptions {
          plugin_name_or_url,
          config_path: &config_path,
          config_plugins: &config.plugins,
          no_version,
          update_package_json,
          checksum,
          minimum_dependency_age: age_cutoff.as_ref(),
        },
        &mut package_json_additions,
        &mut npm_packages_to_replace,
        environment,
        plugin_resolver,
      )
      .await?
      {
        urls.push(resolved);
      }
    }
    urls
  };

  let file_text = environment.read_file(&config_path)?;
  let file_text = add_plugins_to_config(&file_text, &npm_packages_to_replace, &plugin_urls_to_add)?;
  environment.write_file(&config_path, &file_text)?;

  if update_package_json && !package_json_additions.is_empty() {
    apply_package_json_additions(&config_path, &package_json_additions, environment)?;
  }

  Ok(())
}

/// Inputs to [`resolve_plugin_url_to_add`]. Bundled to keep the function
/// signature manageable; the environment and plugin resolver are passed
/// alongside as services rather than fields here.
struct ResolvePluginUrlOptions<'a> {
  plugin_name_or_url: &'a str,
  config_path: &'a CanonicalizedPathBuf,
  config_plugins: &'a [PluginSourceReference],
  no_version: bool,
  update_package_json: bool,
  checksum: bool,
  minimum_dependency_age: Option<&'a DependencyAgeCutoff>,
}

/// What `resolve_npm_plugin_to_add` decided to write into the config plus
/// (when `--package-json` was set and the package needed pinning) the
/// devDependencies entry the caller should queue.
#[derive(Debug)]
struct ResolvedNpmPluginAdd {
  url: String,
  /// The package name, so the caller can drop any pre-existing entry for the
  /// same package before appending this one.
  package_name: String,
  package_json_addition: Option<(String, String)>,
}

/// Resolves a plugin name or URL to a plugin URL to add to the config.
///
/// Returns `Some(url)` for new plugins, or `None` if the plugin was already
/// present and was updated in-place. When the input is an `npm:` specifier
/// resolved with `--package-json`, the caller queues the returned
/// devDependencies entry via `package_json_additions`.
async fn resolve_plugin_url_to_add<TEnvironment: Environment>(
  options: ResolvePluginUrlOptions<'_>,
  package_json_additions: &mut Vec<(String, String)>,
  npm_packages_to_replace: &mut Vec<String>,
  environment: &TEnvironment,
  plugin_resolver: &Rc<PluginResolver<TEnvironment>>,
) -> Result<Option<String>, ConfigCommandError> {
  let ResolvePluginUrlOptions {
    plugin_name_or_url,
    config_path,
    config_plugins,
    no_version,
    update_package_json,
    checksum,
    minimum_dependency_age,
  } = options;
  // intercept npm: specifiers before URL parsing. For unversioned forms,
  // defer to package.json devDependencies if present (so npm/node_modules
  // manages the version), otherwise resolve dist-tags.latest and compute
  // the tarball checksum for process plugins. Url::parse would otherwise
  // accept `npm:foo` as a valid URL and pass it through without pinning.
  if plugin_name_or_url.starts_with("npm:") {
    let resolved = resolve_npm_plugin_to_add(
      ResolveNpmAddOptions {
        text: plugin_name_or_url,
        config_path,
        no_version,
        update_package_json,
        checksum,
        minimum_dependency_age,
      },
      environment,
      plugin_resolver,
    )
    .await?;
    if let Some(addition) = resolved.package_json_addition {
      package_json_additions.push(addition);
    }
    // drop any pre-existing entry for the same package (any version) so the
    // freshly-resolved specifier replaces it rather than appending a
    // duplicate. The caller prunes these names from the config in the same
    // read/write that appends `resolved.url`.
    npm_packages_to_replace.push(resolved.package_name);
    return Ok(Some(resolved.url));
  }
  if no_version || update_package_json {
    return Err(ConfigCommandError::NoVersionOnlyForNpm(plugin_name_or_url.to_string()));
  }
  match Url::parse(plugin_name_or_url) {
    Ok(url) => {
      let url = url.to_string();
      let url = if checksum { ensure_url_checksum(url, plugin_resolver).await? } else { url };
      Ok(Some(url))
    }
    Err(_) => {
      let cached_downloader = CachedDownloader::new(plugin_resolver.downloader().clone());
      let plugin_name = if plugin_name_or_url.contains('/') {
        plugin_name_or_url.to_string()
      } else {
        format!("dprint/{}", plugin_name_or_url)
      };
      let plugin = match read_update_url(
        &cached_downloader,
        &Url::parse(&format!("https://plugins.dprint.dev/{}/latest.json", plugin_name))?,
      )
      .await
      .map_err(|err| match err.is_host_not_allowed() {
        true => ConfigCommandError::FindPluginByNameHostNotAllowed {
          suggestion: match plugin_name_or_url.contains('/') {
            true => "<package>".to_string(),
            false => format!("@dprint/{}", plugin_name_or_url),
          },
          err: Box::new(err),
        },
        false => ConfigCommandError::ReadUpdateUrl(err),
      })? {
        Some(result) => result,
        None => {
          let trailing_message = match get_possible_plugins_to_add(environment, plugin_resolver, config_plugins.to_vec()).await {
            Ok(possible_plugins) if possible_plugins.is_empty() => String::new(),
            Ok(possible_plugins) => format!(
              "\n\nPlugins:\n{}",
              possible_plugins
                .iter()
                .map(|p| format!(" * {}", p.display_name()))
                .collect::<Vec<_>>()
                .join("\n")
            ),
            Err(err) => {
              log_warn!(environment, "Failed getting the plugins that could be added. {}", error_to_string(&err));
              String::new()
            }
          };
          return Err(ConfigCommandError::PluginNameNotFound {
            name: plugin_name_or_url.to_string(),
            trailing_message,
          });
        }
      };
      plugin.warn_if_deprecated(plugin_name_or_url, environment);
      // when the plugin is distributed on npm, what gets written below comes
      // from the npm registry rather than the url and version in latest.json
      let config_dir = config_path.parent();
      let npm_options = |force_checksum: bool| ResolveNpmLatestOptions {
        force_checksum,
        base_dir: config_dir.clone(),
        minimum_dependency_age: minimum_dependency_age.cloned(),
      };

      for (config_plugin_reference, config_plugin) in get_config_file_plugins(plugin_resolver, config_plugins.to_vec()).await {
        if let Ok(config_plugin) = config_plugin
          && let Some(update_url) = &config_plugin.info().update_url
          && let Ok(update_url) = Url::parse(update_url)
          && let Ok(Some(config_plugin_latest)) = read_update_url(&cached_downloader, &update_url).await
        {
          // if two plugins have the same URL to be updated to then they're the same plugin
          if config_plugin_latest.url == plugin.url {
            let file_text = environment.read_file(config_path)?;
            // a user who pinned a checksum on the entry being replaced keeps one
            let keep_checksum = checksum || config_plugin_reference.checksum.is_some();
            let npm_resolution = plugin.resolve_npm(plugin_resolver.downloader(), npm_options(keep_checksum)).await.transpose()?;
            // re-adding should never take the user backwards, which the
            // minimum dependency age can do by holding a newer release back
            if let Some(resolved) = &npm_resolution
              && let PathSource::Npm(existing) = &config_plugin_reference.path_source
              && let Some(existing_version) = existing.specifier.version.as_deref()
              && is_version_downgrade(existing_version, &resolved.version)
            {
              log_warn!(
                environment,
                "Skipping {}. The version resolved ({}) is older than the {} in use.",
                config_plugin.info().name,
                resolved.version,
                existing_version,
              );
              return Ok(None);
            }
            let (new_version, new_reference) = match npm_resolution {
              Some(resolved) => (resolved.version.clone(), resolved.as_source_reference()),
              None => (plugin.version.clone(), plugin.as_source_reference()?),
            };
            let file_text = update_plugin_in_config(
              &file_text,
              &PluginUpdateInfo {
                name: config_plugin.info().name.to_string(),
                old_version: config_plugin.info().version.to_string(),
                old_reference: config_plugin_reference,
                new_version,
                new_reference,
              },
            );
            environment.write_file(config_path, &file_text)?;
            return Ok(None);
          }
        }
      }
      match plugin.resolve_npm(plugin_resolver.downloader(), npm_options(checksum)).await.transpose()? {
        Some(resolved) => Ok(Some(resolved.config_file_entry())),
        None if checksum => Ok(Some(ensure_url_checksum(plugin.full_url(), plugin_resolver).await?)),
        None => Ok(Some(plugin.full_url_no_wasm_checksum())),
      }
    }
  }
}

/// Ensures a resolved plugin URL carries a checksum. When one isn't already
/// present, the plugin is downloaded and set up via the resolver (warming the
/// cache so the first `dprint fmt` is a hit) and the computed checksum is
/// appended. Only wasm/json plugin URLs can be checksummed; any other URL is
/// returned unchanged.
async fn ensure_url_checksum<TEnvironment: Environment>(url: String, plugin_resolver: &Rc<PluginResolver<TEnvironment>>) -> Result<String, ConfigCommandError> {
  let parsed = crate::utils::parse_checksum_path_or_url(&url);
  if parsed.checksum.is_some() {
    return Ok(url);
  }
  let lower = parsed.path_or_url.to_lowercase();
  if !(lower.ends_with(".wasm") || lower.ends_with(".json")) {
    return Ok(url); // not a plugin file we can checksum
  }
  let reference = PluginSourceReference {
    path_source: PathSource::new_remote(Url::parse(&parsed.path_or_url)?),
    checksum: None,
  };
  let checksum = plugin_resolver.resolve_remote_for_add(&reference).await?;
  Ok(format!("{}@{}", parsed.path_or_url, checksum))
}

struct ResolveNpmAddOptions<'a> {
  text: &'a str,
  config_path: &'a CanonicalizedPathBuf,
  no_version: bool,
  update_package_json: bool,
  /// Force a checksum onto the written entry even for Wasm plugins. Process
  /// plugins always carry one regardless.
  checksum: bool,
  /// Don't resolve a version published more recently than this. Ignored when
  /// the specifier already names a version — that's the user's own choice.
  minimum_dependency_age: Option<&'a DependencyAgeCutoff>,
}

/// Resolves an `npm:` specifier from `dprint add` into the string to write
/// into the config's `plugins` array, plus the devDependencies entry to
/// queue when `--package-json` was set.
///
/// When the user didn't write an explicit plugin path, dprint inspects the
/// package to detect whether it's a wasm (`plugin.wasm`) or process
/// (`plugin.json`) plugin and writes the matching form — for the pinned forms
/// it downloads the tarball; for the unversioned forms it reads `node_modules`.
///
/// With `--checksum` (mutually exclusive with `--no-version` / `--package-json`)
/// a checksum is forced onto the written entry even for Wasm plugins, and an
/// otherwise-deferred unversioned add is pinned instead (since a checksum
/// requires a version).
///
/// - `npm:foo@1.2.3/plugin.json[@sha]` (explicit path) → pass through verbatim
///   (unless `--checksum` and it has none, in which case one is computed).
/// - `npm:foo@1.2.3` (versioned, no path) → set the package up to detect the
///   kind and pin the matching form (with checksum for process / `--checksum`).
/// - `npm:foo` with `--no-version` or `--package-json` → keep unversioned. With
///   `--package-json`, also return a `devDependencies` entry for the nearest
///   `package.json` (caret range pinning the resolved latest). The kind for the
///   written path is read from `node_modules` if the package is installed.
/// - `npm:foo` (unversioned) and the package is in a nearby `package.json`'s
///   `devDependencies` → keep unversioned (defer to npm/node_modules).
/// - `npm:foo` (unversioned) otherwise → resolve `dist-tags.latest`, set the
///   package up (detecting the kind), and write the pinned form.
///
/// Whenever the package is set up here (to detect the kind and/or compute a
/// checksum), the plugin cache is warmed as a side effect, so the first
/// `dprint fmt` is a cache hit with no re-download — see
/// [`PluginCache::resolve_npm_for_add`].
async fn resolve_npm_plugin_to_add<TEnvironment: Environment>(
  options: ResolveNpmAddOptions<'_>,
  environment: &TEnvironment,
  plugin_resolver: &Rc<PluginResolver<TEnvironment>>,
) -> Result<ResolvedNpmPluginAdd, ConfigCommandError> {
  let ResolveNpmAddOptions {
    text,
    config_path,
    no_version,
    update_package_json,
    checksum,
    minimum_dependency_age,
  } = options;
  let parsed = crate::utils::parse_npm_specifier(text)?;
  // when the user wrote an explicit plugin path, enforce the same .wasm/.json
  // constraint parse_plugin_source_reference applies, since `dprint add` writes
  // the result straight into the plugins array. When the path was defaulted we
  // detect the real kind below, so there's nothing to validate yet.
  let explicit_path = parsed.path_was_explicit;
  if explicit_path {
    crate::utils::validate_plugin_extension(&parsed.specifier, text)?;
  }

  // a config path with no parent shouldn't happen — `resolve_config_from_args`
  // hands us a canonicalized file path. Treat it as a hard bug rather than a
  // soft fall-through that silently skips the package.json walk.
  let start_dir = config_path
    .parent()
    .ok_or_else(|| ConfigCommandError::ConfigPathHasNoParent(config_path.as_ref().to_path_buf()))?;
  let start_dir_ref: &Path = start_dir.as_ref();
  let name = parsed.specifier.name.clone();

  if let Some(version) = &parsed.specifier.version {
    if no_version {
      return Err(ConfigCommandError::NoVersionWithVersionedSpecifier(text.to_string()));
    }
    // pass the user's spec through verbatim when there's nothing to add: it
    // already carries a checksum, or it names a plugin file and we aren't
    // forcing one.
    if parsed.checksum.is_some() || (explicit_path && !checksum) {
      return Ok(ResolvedNpmPluginAdd {
        url: text.to_string(),
        package_name: name,
        package_json_addition: None,
      });
    }
    // otherwise set the package up to compute the checksum (and, for a
    // defaulted path, detect the plugin kind), then write the matching entry.
    let resolution = plugin_resolver.resolve_npm_for_add(&parsed.specifier, explicit_path, Some(&start_dir)).await?;
    let pinned = crate::utils::NpmSpecifier {
      name: name.clone(),
      version: Some(version.clone()),
      path: resolution.path,
    };
    return Ok(ResolvedNpmPluginAdd {
      url: npm_add_url(&pinned, resolution.plugin_kind, &resolution.checksum, checksum),
      package_name: name,
      package_json_addition: None,
    });
  }

  if no_version {
    // Look up the latest version so we can write a caret range. If the
    // registry is unreachable we still write the unversioned spec to
    // dprint.json but bail on the package.json update so the user notices
    // (rather than ending up with an out-of-sync state). The written path's
    // kind is detected from node_modules (these forms resolve from there).
    let package_json_addition = if update_package_json {
      let info = fetch_npm_latest_info(
        FetchNpmLatestInfo {
          specifier: &parsed.specifier,
          start_dir: Some(start_dir_ref),
          want_tarball_sha: false,
          minimum_dependency_age,
        },
        plugin_resolver.downloader(),
      )
      .await
      .map_err(|err| ConfigCommandError::ResolveLatestForPackageJson { name: name.clone(), err })?;
      Some((name.clone(), format!("^{}", info.version)))
    } else {
      None
    };
    return Ok(ResolvedNpmPluginAdd {
      url: unversioned_npm_add_url(&parsed, explicit_path, start_dir_ref, environment),
      package_name: name,
      package_json_addition,
    });
  }

  // `--checksum` forces a pinned, checksummed entry, so don't defer to the
  // unversioned node_modules form when it's set.
  if !checksum && is_in_package_json_deps(&name, start_dir_ref, environment) {
    log_stderr_info!(environment, "Found {} in package.json — adding unversioned npm specifier.", name);
    return Ok(ResolvedNpmPluginAdd {
      url: unversioned_npm_add_url(&parsed, explicit_path, start_dir_ref, environment),
      package_name: name,
      package_json_addition: None,
    });
  }

  // resolve the latest version, then pin it. We only set the package up (a
  // download) when there's actually something to compute: a pathless specifier
  // (to detect the kind), a process plugin, or `--checksum`. A wasm plugin with
  // an explicit path and no `--checksum` just needs the version.
  let version = resolve_npm_latest_version(&name, Some(start_dir_ref), minimum_dependency_age, plugin_resolver.downloader()).await?;
  let needs_setup = !explicit_path || checksum || parsed.specifier.plugin_kind() == PluginKind::Process;
  if !needs_setup {
    let pinned = crate::utils::NpmSpecifier {
      name: name.clone(),
      version: Some(version),
      path: parsed.specifier.path.clone(),
    };
    return Ok(ResolvedNpmPluginAdd {
      url: pinned.display(),
      package_name: name,
      package_json_addition: None,
    });
  }
  let versioned = crate::utils::NpmSpecifier {
    name: name.clone(),
    version: Some(version.clone()),
    path: parsed.specifier.path.clone(),
  };
  let resolution = plugin_resolver.resolve_npm_for_add(&versioned, explicit_path, Some(&start_dir)).await?;
  let pinned = crate::utils::NpmSpecifier {
    name: name.clone(),
    version: Some(version),
    path: resolution.path,
  };
  Ok(ResolvedNpmPluginAdd {
    url: npm_add_url(&pinned, resolution.plugin_kind, &resolution.checksum, checksum),
    package_name: name,
    package_json_addition: None,
  })
}

/// Joins a resolved npm specifier with its tarball checksum when one should be
/// written: process plugins always require it; wasm plugins only when the user
/// passed `--checksum` (`force_checksum`).
fn npm_add_url(specifier: &crate::utils::NpmSpecifier, plugin_kind: PluginKind, tarball_sha256: &str, force_checksum: bool) -> String {
  let display = specifier.display();
  if force_checksum || plugin_kind == PluginKind::Process {
    format!("{}@{}", display, tarball_sha256)
  } else {
    display
  }
}

/// Picks the unversioned specifier string to write for an npm plugin we aren't
/// pinning (deferring to node_modules / package.json). When the user didn't
/// give a path, inspect `node_modules` so an installed process plugin gets
/// `/plugin.json`; otherwise keep the bare form.
fn unversioned_npm_add_url(parsed: &crate::utils::ParsedNpmSpecifier, explicit_path: bool, start_dir: &Path, environment: &impl Environment) -> String {
  if explicit_path {
    return parsed.specifier.display();
  }
  let path = match detect_npm_plugin_kind_in_node_modules(&parsed.specifier.name, start_dir, environment) {
    Some(PluginKind::Process) => "plugin.json".to_string(),
    _ => parsed.specifier.path.clone(),
  };
  crate::utils::NpmSpecifier {
    name: parsed.specifier.name.clone(),
    version: None,
    path,
  }
  .display()
}

/// Writes new `devDependencies` entries into the nearest `package.json`
/// (walking up from the dprint config). Updates an existing entry in place;
/// appends new ones. Warns and skips the update if no `package.json` is
/// anywhere along the walk — the dprint.json change is still saved so the
/// user only has to add a `package.json` (or rerun with no `--package-json`)
/// to recover; bailing would leave them with a partially-applied add.
fn apply_package_json_additions(
  config_path: &CanonicalizedPathBuf,
  additions: &[(String, String)],
  environment: &impl Environment,
) -> Result<(), ConfigCommandError> {
  use jsonc_parser::cst::CstRootNode;
  use jsonc_parser::json;

  let start_dir = config_path
    .parent()
    .ok_or_else(|| ConfigCommandError::ConfigPathHasNoParent(config_path.as_ref().to_path_buf()))?;
  let mut pkg_path = None;
  for dir in start_dir.as_ref().ancestors() {
    let candidate = dir.join("package.json");
    if environment.path_exists(&candidate) {
      pkg_path = Some(candidate);
      break;
    }
  }
  let Some(pkg_path) = pkg_path else {
    log_warn!(
      environment,
      "Skipped package.json update: no package.json was found at or above {}. Run `npm init -y` and re-run `dprint add --package-json` to record {} entr{}.",
      start_dir.display(),
      additions.len(),
      if additions.len() == 1 { "y" } else { "ies" },
    );
    return Ok(());
  };

  let text = environment.read_file(&pkg_path)?;
  let root = CstRootNode::parse(&text, &Default::default()).map_err(|err| ConfigCommandError::ParsePackageJson { path: pkg_path.clone(), err })?;
  let root_obj = root.object_value_or_set();
  let dev_deps = root_obj.object_value_or_set("devDependencies");
  dev_deps.ensure_multiline();
  for (name, range) in additions {
    match dev_deps.get(name) {
      Some(existing) => existing.set_value(json!(range.clone())),
      None => {
        dev_deps.append(name, json!(range.clone()));
      }
    }
  }
  environment.write_file(&pkg_path, &root.to_string())?;
  log_stderr_info!(
    environment,
    "Updated {} with {} new devDependencies entr{}. Run `npm install` to install them.",
    pkg_path.display(),
    additions.len(),
    if additions.len() == 1 { "y" } else { "ies" },
  );
  Ok(())
}

/// Returns true if any `package.json` found walking up from `start_dir` lists
/// `package_name` under `dependencies` or `devDependencies`. Monorepos
/// commonly list deps at the workspace root rather than each package, so we
/// keep climbing past package.jsons that don't mention the plugin.
/// Malformed `package.json`s along the way are warned about (it's almost
/// certainly a mistake the user wants to know about) and then skipped.
fn is_in_package_json_deps(package_name: &str, start_dir: &std::path::Path, environment: &impl Environment) -> bool {
  use jsonc_parser::JsonValue;
  use jsonc_parser::parse_to_value;

  for dir in start_dir.ancestors() {
    let pkg_path = dir.join("package.json");
    let Ok(text) = environment.read_file(&pkg_path) else {
      continue;
    };
    let parsed = match parse_to_value(&text, &Default::default()) {
      Ok(Some(JsonValue::Object(obj))) => obj,
      Ok(_) => {
        // not an object (e.g. an array or scalar); skip but warn
        log_warn!(environment, "Skipping {}: top-level value is not an object.", pkg_path.display());
        continue;
      }
      Err(err) => {
        log_warn!(environment, "Skipping {}: failed to parse ({}).", pkg_path.display(), error_to_string(&err));
        continue;
      }
    };
    for field in ["dependencies", "devDependencies"] {
      if let Some(JsonValue::Object(deps)) = parsed.get(field)
        && deps.get(package_name).is_some()
      {
        return true;
      }
    }
  }
  false
}

async fn get_possible_plugins_to_add<TEnvironment: Environment>(
  environment: &TEnvironment,
  plugin_resolver: &Rc<PluginResolver<TEnvironment>>,
  current_plugins: Vec<PluginSourceReference>,
) -> Result<Vec<InfoFilePluginInfo>, ConfigCommandError> {
  let info_file = read_info_file(plugin_resolver.downloader())
    .await
    .map_err(ConfigCommandError::DownloadInfoFile)?;
  let current_plugin_names = get_config_file_plugin_names(environment, plugin_resolver, current_plugins).await;
  Ok(
    info_file
      .latest_plugins
      .into_iter()
      .filter(|p| !current_plugin_names.contains(&p.name))
      .collect(),
  )
}

/// Downloads and sets up the plugins in the configuration file (and in the
/// configuration files of descendant directories with `--recursive`), so
/// they're in the cache and ready to use. Providing `--plugins` installs
/// those plugins instead.
pub async fn install_plugins<TEnvironment: Environment>(
  cmd: &InstallSubCommand,
  args: &CliArgs,
  environment: &TEnvironment,
  plugin_resolver: &Rc<PluginResolver<TEnvironment>>,
) -> Result<(), ConfigCommandError> {
  // resolving the plugins is what downloads and sets them up
  let plugins = if cmd.recursive && args.config_discovery(environment).traverse_descendants() {
    // the directory tree is searched to find the other config files
    let scopes = resolve_plugins_scope_and_paths(
      args,
      &FilePatternArgs::default(),
      environment,
      plugin_resolver,
      ResolvePluginsScopeAndPathsOptions { skip_traversal: false },
    )
    .await?;
    if args.plugins.is_empty() {
      for config in scopes.iter().filter_map(|scope| scope.scope.config.as_ref()) {
        allow_process_plugins_in_editors(environment, config, plugin_resolver).await;
      }
    }
    scopes
      .iter()
      .flat_map(|scope| scope.scope.plugins.values())
      .map(|plugin| plugin.plugin.clone())
      .collect::<Vec<_>>()
  } else {
    // only resolve the plugins, as there's no need to start them up
    let config = resolve_config_from_args(args, plugin_resolver.downloader()).await?;
    let plugins = plugin_resolver
      .resolve_plugins(config.plugins.clone())
      .await
      .map_err(ResolvePluginsError::from)?;
    // the plugins provided as arguments aren't the config file's
    if args.plugins.is_empty() {
      allow_process_plugins_in_editors(environment, &config, plugin_resolver).await;
    }
    plugins
  };

  let mut seen_plugins = HashSet::new();
  for plugin in &plugins {
    let info = plugin.info();
    if seen_plugins.insert((&info.name, &info.version)) {
      if plugin.was_set_up() {
        log_stdout_info!(environment, "Installed {} {}", info.name, info.version);
      } else {
        // less prominent because nothing was done
        log_stdout_info!(environment, "{}", colors::gray(format!("Already installed {} {}", info.name, info.version)));
      }
    }
  }
  if seen_plugins.is_empty() {
    log_stdout_info!(environment, "No plugins to install.");
  }

  Ok(())
}

pub struct UpdatePluginsOptions {
  /// Upgrade process plugins without prompting to confirm their new checksums.
  pub yes_to_prompts: bool,
  /// Print the updates that would be made without modifying any files.
  pub dry_run: bool,
  /// Hold plugins back from npm versions published more recently than this.
  pub minimum_dependency_age: Option<MinimumDependencyAgeArg>,
}

pub async fn update_plugins_config_file<TEnvironment: Environment>(
  args: &CliArgs,
  environment: &TEnvironment,
  plugin_resolver: &Rc<PluginResolver<TEnvironment>>,
  options: UpdatePluginsOptions,
) -> Result<(), ConfigCommandError> {
  let UpdatePluginsOptions {
    yes_to_prompts,
    dry_run,
    minimum_dependency_age,
  } = options;
  if !args.plugins.is_empty() {
    return Err(ConfigCommandError::CannotSpecifyPluginsForUpdate);
  }

  let file_pattern_args = FilePatternArgs {
    include_patterns: None,
    include_pattern_overrides: None,
    exclude_patterns: Vec::new(),
    exclude_pattern_overrides: None,
    allow_node_modules: false,
    no_gitignore: false,
    only_staged: false,
    only_dirty: false,
  };
  let config_discovery = args.config_discovery(environment);
  let scopes = resolve_plugins_scope_and_paths(
    args,
    &file_pattern_args,
    environment,
    plugin_resolver,
    ResolvePluginsScopeAndPathsOptions {
      skip_traversal: config_discovery.is_global(),
    },
  )
  .await?;
  // the plugins the registry says are distributed on npm — their config
  // entries move over to an npm specifier instead of a url
  let npm_info_plugins = Rc::new(get_npm_info_plugins(plugin_resolver.downloader()).await);
  let npm_extends_resolver = NpmExtendsResolver::default();
  let mut plugin_responses = HashMap::new();
  let mut extends_responses = HashMap::new();
  let mut updates_per_scope = HashMap::with_capacity(scopes.len());
  // the config files with an `extends` entry that was updated
  let mut extends_updated_paths = HashSet::new();
  // for `--dry-run`: the would-be config text per scope (plugin urls bumped),
  // kept in memory so the config-update preview can run against it without
  // touching disk.
  let mut dry_run_texts = HashMap::new();
  for (i, scope) in scopes.iter().enumerate() {
    let is_main_config = i == 0;
    let Some(config) = &scope.scope.config else {
      continue;
    };
    let config_path = match &config.source {
      PathSource::Local(source) => &source.path,
      PathSource::Remote(_) | PathSource::Npm(_) => {
        log_warn!(environment, "Skipping non-local configuration file: {}", config.source.display());
        continue;
      }
    };

    let mut file_text = environment.read_file(config_path)?;
    // each config file resolves its own age: the .npmrc that applies is the
    // one nearest it, which differs between scopes
    let config_dir = config_path.parent();
    let age_cutoff = resolve_dependency_age_cutoff(minimum_dependency_age.as_ref(), config_dir.as_ref().map(|dir| dir.as_ref()), environment);
    let in_config = if is_main_config {
      String::new()
    } else {
      format!(" in {}", config_path.display())
    };

    let extends_to_update = get_extends_to_update(
      plugin_resolver.downloader(),
      &npm_extends_resolver,
      config_path,
      &file_text,
      age_cutoff.as_ref(),
    )
    .await?;
    for result in extends_to_update {
      match result {
        Ok(info) => {
          // a checksum makes what's extended trusted to configure process
          // plugins, so confirm the content it's moving to for security reasons
          let should_update = if !info.has_checksum || yes_to_prompts || dry_run {
            true
          } else if let Some(previous_response) = extends_responses.get(&info.new_specifier) {
            *previous_response
          } else {
            log_all!(
              environment,
              "The configuration {} {} extended with a checksum has a new version: {}",
              info.package_name,
              info.old_version,
              info.new_specifier,
            );
            let response = environment.confirm("Do you want to update it?", false)?;
            extends_responses.insert(info.new_specifier.clone(), response);
            response
          };
          if !should_update {
            continue;
          }
          if dry_run {
            log_stderr_info!(
              environment,
              "Would update extended config {} {}{} to {}.",
              colors::bold(&info.package_name),
              info.old_version,
              in_config,
              info.new_version
            );
          } else {
            log_stderr_info!(
              environment,
              "Updating extended config {} {}{} to {}...",
              info.package_name,
              info.old_version,
              in_config,
              info.new_version
            );
          }
          file_text = replace_extends_in_config(&file_text, &info.old_specifier, &info.new_specifier);
          extends_updated_paths.insert(config_path.clone());
        }
        Err(err_info) => {
          log_warn!(
            environment,
            "Failed updating {} in \"extends\": {}",
            err_info.specifier,
            error_to_string(&err_info.error)
          );
        }
      }
    }

    let plugins_to_update = get_plugins_to_update(
      environment,
      plugin_resolver,
      config.plugins.clone(),
      PluginUpdateContext {
        npm_info_plugins: npm_info_plugins.clone(),
        config_dir,
        age_cutoff,
      },
    )
    .await;

    let mut updated_plugins = Vec::with_capacity(plugins_to_update.len());
    for result in plugins_to_update {
      match result {
        Ok(info) => {
          let new_file_text = update_plugin_in_config(&file_text, &info);
          // the plugin may come from an `extends`ed config, in which case there's
          // no entry here to move. A version bump in that situation stops being
          // reported once the extended config updates, but a move to npm never
          // would — the url it's moving away from isn't ours to rewrite.
          if info.is_move_to_npm() && new_file_text == file_text {
            log_debug!(
              environment,
              "Not moving {} to npm — its entry isn't in {} (it likely comes from an extended config).",
              info.name,
              config_path.display()
            );
            continue;
          }

          // in a dry run nothing is written, so don't prompt to confirm
          // process plugin checksums — just report everything that would update
          let should_update = if info.is_wasm() || yes_to_prompts || dry_run {
            true
          } else if let Some(previous_response) = plugin_responses.get(&info.new_reference) {
            *previous_response
          } else {
            // prompt for security reasons
            log_all!(
              environment,
              "The process plugin {} {} {}: {}",
              info.name,
              info.old_version,
              if info.is_move_to_npm() { "is moving to npm" } else { "has a new url" },
              info.get_full_new_config_url(),
            );
            let response = environment.confirm("Do you want to update it?", false)?;
            plugin_responses.insert(info.new_reference.clone(), response);
            response
          };

          if should_update {
            // a move to npm changes where the plugin comes from, not just its
            // version, so show the entry that replaces the url
            let new_target = if info.is_move_to_npm() {
              info.new_reference.display()
            } else {
              info.new_version.clone()
            };
            if dry_run {
              log_stderr_info!(
                environment,
                "Would update {} {}{} to {}.",
                colors::bold(&info.name),
                info.old_version,
                in_config,
                new_target
              );
            } else {
              log_stderr_info!(environment, "Updating {} {}{} to {}...", info.name, info.old_version, in_config, new_target);
            }
            // only record an update that rewrote an entry in this file. a plugin
            // from an `extends`ed config is reported (its version really did
            // move) but has nothing here to rewrite, and running its config
            // updates would be acting on a plugin this file didn't change
            if new_file_text != file_text {
              file_text = new_file_text;
              updated_plugins.push(info);
            }
          }
        }
        Err(err_info) => {
          log_warn!(environment, "Failed updating plugin {}: {}", err_info.name, error_to_string(&err_info.error));
        }
      }
    }

    updates_per_scope.insert(config_path.clone(), updated_plugins);

    if dry_run {
      dry_run_texts.insert(config_path.clone(), file_text);
    } else {
      environment.write_file(config_path, &file_text)?;
    }
  }

  if dry_run {
    preview_plugin_config_updates(environment, plugin_resolver, &updates_per_scope, &extends_updated_paths, &dry_run_texts).await;
    return Ok(());
  }

  // now resolve the plugins again in every scope and run their config updates

  run_plugin_config_updates(environment, args, &file_pattern_args, plugin_resolver, &updates_per_scope)
    .await
    .map_err(|err| ConfigCommandError::RunPluginConfigUpdates(Box::new(err)))?;

  // updating ran the process plugins of each config file, which is the same as choosing to run
  // them, so the editors run them too with the configuration they were updated to
  let scopes = resolve_plugins_scope_and_paths(
    args,
    &file_pattern_args,
    environment,
    plugin_resolver,
    ResolvePluginsScopeAndPathsOptions {
      skip_traversal: config_discovery.is_global(),
    },
  )
  .await?;
  for config in scopes.iter().filter_map(|scope| scope.scope.config.as_ref()) {
    allow_process_plugins_in_editors(environment, config, plugin_resolver).await;
  }

  Ok(())
}

/// Dry-run counterpart of [`run_plugin_config_updates`]: resolves each updated
/// plugin's new reference, asks it what config changes it would make, applies
/// them to the in-memory (already plugin-url-bumped) config text, then prints
/// the resulting file instead of writing it. No files are modified.
async fn preview_plugin_config_updates<TEnvironment: Environment>(
  environment: &TEnvironment,
  plugin_resolver: &Rc<PluginResolver<TEnvironment>>,
  updates_per_scope: &HashMap<CanonicalizedPathBuf, Vec<PluginUpdateInfo>>,
  extends_updated_paths: &HashSet<CanonicalizedPathBuf>,
  dry_run_texts: &HashMap<CanonicalizedPathBuf, String>,
) {
  let mut any_updates = false;
  // sort for deterministic output — `updates_per_scope` is a HashMap
  let mut config_paths = updates_per_scope.keys().collect::<Vec<_>>();
  config_paths.sort_by_key(|p| p.display().to_string());
  for config_path in config_paths {
    let updated_plugins = &updates_per_scope[config_path];
    if updated_plugins.is_empty() && !extends_updated_paths.contains(config_path) {
      continue;
    }
    any_updates = true;
    let Some(mut file_text) = dry_run_texts.get(config_path).cloned() else {
      continue;
    };
    let config_map = match deserialize_config_raw(&file_text) {
      Ok(map) => map,
      Err(err) => {
        log_warn!(
          environment,
          "Failed deserializing config file '{}': {}",
          config_path.display(),
          error_to_string(&err)
        );
        continue;
      }
    };
    let mut all_diagnostics = Vec::new();
    for update_info in updated_plugins {
      let plugin = match plugin_resolver.resolve_plugin(update_info.new_reference.clone()).await {
        Ok(plugin) => plugin,
        Err(err) => {
          log_warn!(environment, "Failed resolving {}. {}", update_info.name, error_to_string(&err));
          continue;
        }
      };
      let config_key = &plugin.info().config_key;
      let Some(plugin_config) = config_map.get(config_key).and_then(|c| c.as_object()).cloned() else {
        continue;
      };
      let initialized_plugin = match plugin.initialize().await {
        Ok(plugin) => plugin,
        Err(err) => {
          log_warn!(environment, "Failed initializing {}. {}", update_info.name, error_to_string(&err));
          continue;
        }
      };

      let changes = match initialized_plugin
        .check_config_updates(plugins::CheckConfigUpdatesMessage {
          old_version: Some(update_info.old_version.clone()),
          config: plugin_config,
        })
        .await
      {
        Ok(changes) => changes,
        Err(err) => {
          log_warn!(
            environment,
            "Failed applying update config changes for {}. {}",
            update_info.name,
            error_to_string(&err)
          );
          continue;
        }
      };

      if changes.is_empty() {
        continue;
      }

      let result = apply_config_changes(&file_text, config_key, &changes);
      all_diagnostics.extend(result.diagnostics);
      file_text = result.new_text;
    }

    if !all_diagnostics.is_empty() {
      log_warn!(environment, "Had diagnostics applying update config changes for {}:", config_path.display());
      for diagnostic in &all_diagnostics {
        log_warn!(environment, "* {}", diagnostic);
      }
    }

    log_stdout_info!(
      environment,
      "\n{}\n{}",
      colors::bold(format!("{} would be updated to:", config_path.display())),
      file_text
    );
  }

  if any_updates {
    log_stderr_info!(environment, "\n{}", colors::gray("This was a dry run. No files were changed."));
  } else {
    log_stderr_info!(environment, "{}", colors::gray("No updates available."));
  }
}

async fn run_plugin_config_updates<TEnvironment: Environment>(
  environment: &TEnvironment,
  args: &CliArgs,
  file_pattern_args: &FilePatternArgs,
  plugin_resolver: &Rc<PluginResolver<TEnvironment>>,
  updates_per_scope: &HashMap<CanonicalizedPathBuf, Vec<PluginUpdateInfo>>,
) -> Result<(), ConfigCommandError> {
  let config_discovery = args.config_discovery(environment);
  let scopes = resolve_plugins_scope_and_paths(
    args,
    file_pattern_args,
    environment,
    plugin_resolver,
    ResolvePluginsScopeAndPathsOptions {
      skip_traversal: config_discovery.is_global(),
    },
  )
  .await?;
  for scope in scopes.into_iter() {
    let Some(config) = &scope.scope.config else {
      continue;
    };
    let config_path = match &config.source {
      PathSource::Local(source) => &source.path,
      PathSource::Remote(_) | PathSource::Npm(_) => {
        continue;
      }
    };
    let updated_plugins = match updates_per_scope.get(config_path) {
      Some(updates) => updates,
      None => {
        continue;
      }
    };
    if updated_plugins.is_empty() {
      continue;
    }
    let mut file_text = environment.read_file(config_path)?;
    let config_map = match deserialize_config_raw(&file_text) {
      Ok(map) => map,
      Err(err) => {
        log_warn!(
          environment,
          "Failed deserializing config file '{}': {}",
          config_path.display(),
          error_to_string(&err)
        );
        continue;
      }
    };
    let mut all_diagnostics = Vec::new();
    for plugin in scope.scope.plugins.values() {
      // matching on name alone is exact: these updates all rewrote an entry in
      // this config file, and a scope holds one plugin per name. the version
      // isn't usable here — an npm entry's version is its package's, which is a
      // different line from the version a plugin reports about itself
      let Some(update_info) = updated_plugins.iter().find(|info| info.name == plugin.info().name) else {
        continue;
      };
      log_debug!(environment, "Updating for {}", plugin.name());
      let config_key = &plugin.info().config_key;
      let Some(plugin_config) = config_map.get(config_key).and_then(|c| c.as_object()).cloned() else {
        continue;
      };
      let initialized_plugin = match plugin.initialize().await {
        Ok(plugin) => plugin,
        Err(err) => {
          log_warn!(environment, "Failed initializing {}. {}", update_info.name, error_to_string(&err));
          continue;
        }
      };

      let changes = match initialized_plugin
        .check_config_updates(plugins::CheckConfigUpdatesMessage {
          old_version: Some(update_info.old_version.clone()),
          config: plugin_config,
        })
        .await
      {
        Ok(changes) => changes,
        Err(err) => {
          log_warn!(
            environment,
            "Failed applying update config changes for {}. {}",
            update_info.name,
            error_to_string(&err)
          );
          continue;
        }
      };

      log_debug!(environment, "Had {} changes.", changes.len());
      if changes.is_empty() {
        continue;
      }

      let result = apply_config_changes(&file_text, config_key, &changes);
      all_diagnostics.extend(result.diagnostics);
      file_text = result.new_text;
    }

    // apply the changes to the config
    if !all_diagnostics.is_empty() {
      log_warn!(environment, "Had diagnostics applying update config changes for {}:", config_path.display());
      for diagnostic in &all_diagnostics {
        log_warn!(environment, "* {}", diagnostic);
      }
    }
    environment.write_file(config_path, &file_text)?;
  }
  Ok(())
}

#[derive(Debug, Error)]
enum ResolvePluginUpdateError {
  #[error(transparent)]
  ResolvePlugin(#[from] ResolvePluginError),
  #[error(transparent)]
  NpmResolution(#[from] NpmResolutionError),
  #[error(transparent)]
  PluginCache(#[from] PluginCacheError),
}

struct PluginUpdateError {
  name: String,
  error: ResolvePluginUpdateError,
}

/// What a config file's plugins may update to beyond their own update urls.
#[derive(Clone)]
struct PluginUpdateContext {
  /// The info file's npm distributed plugins, keyed by plugin name.
  npm_info_plugins: Rc<HashMap<String, InfoFilePluginInfo>>,
  /// The directory the config file being updated lives in, used to resolve the
  /// npm registry and stored on new npm references for later resolution.
  config_dir: Option<CanonicalizedPathBuf>,
  /// Holds a plugin back from a version published more recently than this.
  /// Plugins that aren't distributed on npm have no publish date to check and
  /// so update as they always have.
  age_cutoff: Option<DependencyAgeCutoff>,
}

impl PluginUpdateContext {
  /// `force_checksum` carries a checksum over from the entry being replaced, so
  /// a user who pinned one doesn't silently lose it. Process plugins always get
  /// one regardless.
  fn npm_options(&self, force_checksum: bool) -> ResolveNpmLatestOptions {
    ResolveNpmLatestOptions {
      force_checksum,
      base_dir: self.config_dir.clone(),
      minimum_dependency_age: self.age_cutoff.clone(),
    }
  }
}

async fn get_plugins_to_update<TEnvironment: Environment>(
  environment: &TEnvironment,
  plugin_resolver: &Rc<PluginResolver<TEnvironment>>,
  plugins: Vec<PluginSourceReference>,
  context: PluginUpdateContext,
) -> Vec<Result<PluginUpdateInfo, PluginUpdateError>> {
  async fn resolve_plugin_update_info<TEnvironment: Environment>(
    environment: &TEnvironment,
    plugin_resolver: &Rc<PluginResolver<TEnvironment>>,
    plugin_reference: PluginSourceReference,
    plugin_result: Result<Rc<PluginWrapper>, ResolvePluginError>,
    context: PluginUpdateContext,
  ) -> Option<Result<PluginUpdateInfo, PluginUpdateError>> {
    let plugin = match plugin_result {
      Ok(plugin) => plugin,
      Err(error) => {
        return Some(Err(PluginUpdateError {
          name: plugin_reference.path_source.display(),
          error: error.into(),
        }));
      }
    };
    // a user who pinned a checksum keeps one on the entry that replaces it
    let old_had_checksum = plugin_reference.checksum.is_some();

    // npm specifiers update via the npm registry (dist-tags.latest), not the
    // plugin's update_url which would migrate us off the npm form
    if let PathSource::Npm(npm_source) = &plugin_reference.path_source {
      // the version in the specifier, not the one the plugin reports about
      // itself — those are different version lines whenever a package doesn't
      // version in lockstep with the plugin it ships (ex. one holding several)
      let Some(current_version) = npm_source.specifier.version.as_deref() else {
        // unversioned specifiers track node_modules — versions are managed by npm/package-lock
        log_warn!(
          environment,
          "Skipping {} (unversioned npm specifier — update via your package manager).",
          plugin.info().name
        );
        return None;
      };
      let start_dir = npm_source.base_dir.as_ref().map(|d| d.as_ref());
      let new_version = match resolve_npm_latest_version(&npm_source.specifier.name, start_dir, context.age_cutoff.as_ref(), plugin_resolver.downloader()).await
      {
        Ok(version) => version,
        Err(err) => {
          // being held back by the minimum dependency age isn't a failure to
          // update — the plugin stays where it is until its version ages in
          if let Some(err) = err.as_minimum_dependency_age() {
            log_warn!(environment, "Skipping {}. {}", plugin.info().name, err);
            return None;
          }
          return Some(Err(PluginUpdateError {
            name: plugin_reference.path_source.display(),
            error: err.into(),
          }));
        }
      };
      // an update should never take the user backwards, which the registry's
      // latest tag can do (ex. a version was unpublished) and which the
      // minimum dependency age can do by holding a newer release back (the
      // resolution says so itself when that happens, so this stays neutral)
      if is_version_downgrade(current_version, &new_version) {
        log_warn!(
          environment,
          "Skipping {}. The version resolved ({}) is older than the {} in use.",
          plugin.info().name,
          new_version,
          current_version,
        );
        return None;
      }
      if new_version == current_version {
        return None;
      }
      // the plugin file is detected from the package at the new version rather
      // than carried over from the entry, since a plugin can change kind
      // between versions (ex. a process plugin rewritten as wasm, whose
      // package then ships plugin.wasm instead of plugin.json). a path chosen
      // within the package is the user's and stays. setting the package up
      // here also warms the cache for the config updates that run after
      let path_was_explicit = !npm_source.specifier.has_conventional_path();
      let versioned = crate::utils::NpmSpecifier {
        name: npm_source.specifier.name.clone(),
        version: Some(new_version.clone()),
        path: npm_source.specifier.path.clone(),
      };
      let resolved = match plugin_resolver
        .resolve_npm_for_add(&versioned, path_was_explicit, npm_source.base_dir.as_ref())
        .await
      {
        Ok(resolved) => resolved,
        Err(error) => {
          return Some(Err(PluginUpdateError {
            name: plugin_reference.path_source.display(),
            error: error.into(),
          }));
        }
      };
      // a process plugin always carries the package's checksum. a wasm plugin
      // keeps one only when the user pinned it: the checksum on a process
      // plugin that became wasm was required rather than chosen, so it goes.
      // either way it's the new version's checksum, not the stale one
      let old_kind = npm_source.specifier.plugin_kind();
      let checksum = match resolved.plugin_kind {
        PluginKind::Process => Some(resolved.checksum),
        PluginKind::Wasm if old_had_checksum && old_kind == PluginKind::Wasm => Some(resolved.checksum),
        PluginKind::Wasm => None,
      };
      let new_specifier = crate::utils::NpmSpecifier {
        name: npm_source.specifier.name.clone(),
        version: Some(new_version.clone()),
        path: resolved.path,
      };
      let new_reference = PluginSourceReference {
        path_source: PathSource::new_npm(new_specifier, npm_source.base_dir.clone()),
        checksum,
      };
      return Some(Ok(PluginUpdateInfo {
        name: plugin.info().name.to_string(),
        old_version: current_version.to_string(),
        old_reference: plugin_reference,
        new_version,
        new_reference,
      }));
    }

    let latest = read_plugin_latest_info(plugin_resolver.downloader(), &plugin).await;
    if let Some(latest) = &latest {
      latest.warn_if_deprecated(plugin.info().name.as_str(), environment);
    }

    // the plugin may have moved to npm, in which case the entry goes to its
    // package at the registry's latest version instead of following its url
    if let Some((npm, plugin_kind)) = npm_package_for_update(&plugin_reference, plugin.info().name.as_str(), latest.as_ref(), &context) {
      match npm
        .resolve_latest(plugin_resolver.downloader(), plugin_kind, context.npm_options(old_had_checksum))
        .await
      {
        // a package lagging the plugin's releases isn't checked for here: there's
        // no package version in the config yet, so the only comparison available
        // is the plugin's own version against the package's, and those are
        // different version lines whenever a package doesn't version in lockstep
        // with what it ships. the entry moves to whatever the registry publishes
        // as latest, the same as `init` and `add` write
        Ok(resolved) => {
          let new_reference = resolved.as_source_reference();
          return Some(Ok(PluginUpdateInfo {
            name: plugin.info().name.to_string(),
            old_version: plugin.info().version.to_string(),
            old_reference: plugin_reference,
            new_version: resolved.version,
            new_reference,
          }));
        }
        // keep the plugin on its url, which still works
        Err(err) if err.is_minimum_dependency_age() => {
          log_warn!(environment, "Not moving {} to npm yet. {}", plugin.info().name, err)
        }
        Err(err) => log_warn!(
          environment,
          "Failed resolving the npm package for {}. Keeping its url. {}",
          plugin.info().name,
          error_to_string(&err)
        ),
      }
    }

    let Some(latest) = latest else {
      if plugin.info().update_url.is_none() {
        log_warn!(
          environment,
          "Skipping {} as it did not specify an update url. Please update manually.",
          plugin.info().name
        );
      }
      return None;
    };
    match latest.as_source_reference() {
      Ok(new_reference) => Some(Ok(PluginUpdateInfo {
        name: plugin.info().name.to_string(),
        old_reference: plugin_reference,
        old_version: plugin.info().version.to_string(),
        new_version: latest.version,
        new_reference,
      })),
      Err(err) => {
        log_warn!(environment, "Failed reading plugin latest info. {}", error_to_string(&err));
        None
      }
    }
  }

  // a local plugin is managed by the user (ex. built or installed with Nix or
  // installed offline), so it isn't replaced with its plugin's latest release
  let plugins = plugins
    .into_iter()
    .filter(|plugin| {
      let is_local_file = plugin.path_source.is_local();
      if is_local_file {
        log_debug!(environment, "Skipping {} because it's a local file.", plugin.path_source.display());
      }
      !is_local_file
    })
    .collect();
  let config_file_plugins = get_config_file_plugins(plugin_resolver, plugins).await;
  // run each plugin's latest-info lookup in parallel — the network round-trip
  // dominates and serializing them multiplies latency by the plugin count
  let tasks = config_file_plugins
    .into_iter()
    .map(|(plugin_reference, plugin_result)| {
      let environment = environment.clone();
      let plugin_resolver = plugin_resolver.clone();
      let context = context.clone();
      dprint_core::async_runtime::spawn(
        async move { resolve_plugin_update_info(&environment, &plugin_resolver, plugin_reference, plugin_result, context).await },
      )
    })
    .collect::<Vec<_>>();

  let mut final_infos = Vec::with_capacity(tasks.len());
  for result in future::join_all(tasks).await {
    let maybe_info = result.unwrap();
    if let Some(info) = maybe_info
      && info.as_ref().ok().map(|info| info.is_change()).unwrap_or(true)
    {
      final_infos.push(info);
    }
  }
  final_infos
}

/// An `npm:` specifier in the `extends` of a configuration file with a newer
/// version on the npm registry.
struct ExtendsUpdateInfo {
  package_name: String,
  old_version: String,
  new_version: String,
  old_specifier: String,
  new_specifier: String,
  /// Whether the specifier pins the package's tarball with a checksum.
  has_checksum: bool,
}

#[derive(Debug, Error)]
enum ResolveExtendsUpdateError {
  #[error(transparent)]
  ParseNpmSpecifier(#[from] ParseNpmSpecifierError),
  #[error(transparent)]
  NpmResolution(#[from] NpmResolutionError),
  #[error(transparent)]
  ResolveNpmExtends(#[from] ResolveNpmExtendsError),
  #[error(transparent)]
  ResolveConfig(#[from] ResolveConfigError),
  #[error("Failed getting the checksum of the npm package for {specifier}.")]
  MissingChecksum { specifier: String },
  #[error("Failed getting the directory of {}.", path.display())]
  MissingConfigDir { path: PathBuf },
}

struct ExtendsUpdateError {
  specifier: String,
  error: ResolveExtendsUpdateError,
}

/// Gets the updates for the `npm:` specifiers with a version in the `extends`
/// of a configuration file.
///
/// Only the configuration file's own `extends` are updated. What an extended
/// configuration file extends isn't ours to rewrite.
async fn get_extends_to_update(
  downloader: &Downloader<impl Environment>,
  npm_extends_resolver: &NpmExtendsResolver,
  config_path: &CanonicalizedPathBuf,
  file_text: &str,
  age_cutoff: Option<&DependencyAgeCutoff>,
) -> Result<Vec<Result<ExtendsUpdateInfo, ExtendsUpdateError>>, ParseConfigFileError> {
  let mut seen = HashSet::new();
  let specifiers = get_extends_in_config(file_text)?
    .into_iter()
    // the same entry may be specified more than once
    .filter(|specifier| specifier.starts_with("npm:") && seen.insert(specifier.clone()))
    .collect::<Vec<_>>();

  let results = future::join_all(
    specifiers
      .iter()
      .map(|specifier| resolve_extends_update(downloader, npm_extends_resolver, config_path, specifier, age_cutoff)),
  )
  .await;
  Ok(
    specifiers
      .into_iter()
      .zip(results)
      .filter_map(|(specifier, result)| match result {
        Ok(maybe_info) => maybe_info.map(Ok),
        Err(error) => Some(Err(ExtendsUpdateError { specifier, error })),
      })
      .collect(),
  )
}

async fn resolve_extends_update(
  downloader: &Downloader<impl Environment>,
  npm_extends_resolver: &NpmExtendsResolver,
  config_path: &CanonicalizedPathBuf,
  specifier: &str,
  age_cutoff: Option<&DependencyAgeCutoff>,
) -> Result<Option<ExtendsUpdateInfo>, ResolveExtendsUpdateError> {
  let environment = downloader.environment();
  let parsed = parse_npm_specifier(specifier)?;
  let package_name = parsed.specifier.name;
  let Some(current_version) = parsed.specifier.version else {
    // unversioned specifiers resolve from node_modules, so the package manager manages the version
    log_warn!(
      environment,
      "Skipping {} in \"extends\" (unversioned npm specifier — update via your package manager).",
      specifier
    );
    return Ok(None);
  };
  let config_dir = config_path.parent();
  let new_version = match resolve_npm_latest_version(&package_name, config_dir.as_ref().map(|dir| dir.as_ref()), age_cutoff, downloader).await {
    Ok(version) => version,
    Err(err) => {
      // being held back by the minimum dependency age isn't a failure to update
      if let Some(err) = err.as_minimum_dependency_age() {
        log_warn!(environment, "Skipping {}. {}", package_name, err);
        return Ok(None);
      }
      return Err(err.into());
    }
  };
  if is_version_downgrade(&current_version, &new_version) {
    log_warn!(
      environment,
      "Skipping {}. The version resolved ({}) is older than the {} in use.",
      package_name,
      new_version,
      current_version,
    );
    return Ok(None);
  }
  if new_version == current_version {
    return Ok(None);
  }

  let mut new_specifier = format!("npm:{}@{}", package_name, new_version);
  if parsed.path_was_explicit {
    new_specifier.push('/');
    new_specifier.push_str(&parsed.specifier.path);
  }
  // resolving the new version ensures it still has the configuration file and
  // gets the checksum of its tarball
  let resolved = npm_extends_resolver
    .resolve(&new_specifier, &PathSource::new_local(config_path.clone()), RemoteCacheMode::Use, downloader)
    .await?;
  let has_checksum = parsed.checksum.is_some();
  if has_checksum {
    let checksum = match &resolved.source {
      PathSource::Npm(npm_source) => npm_extends_resolver.tarball_checksum(npm_source),
      PathSource::Local(_) | PathSource::Remote(_) => None,
    };
    let Some(checksum) = checksum else {
      return Err(ResolveExtendsUpdateError::MissingChecksum { specifier: new_specifier });
    };
    new_specifier.push('@');
    new_specifier.push_str(&checksum);
  }
  ensure_extends_resolves(&new_specifier, config_path, downloader).await?;

  Ok(Some(ExtendsUpdateInfo {
    package_name,
    old_version: current_version,
    new_version,
    old_specifier: specifier.to_string(),
    new_specifier,
    has_checksum,
  }))
}

/// Resolves what an `extends` specifier extends the same way as when the
/// configuration file is used, so an update that wouldn't resolve (ex. the new
/// version has invalid configuration or extends something without the checksum
/// required of it) is reported instead of breaking the configuration file.
async fn ensure_extends_resolves(
  specifier: &str,
  config_path: &CanonicalizedPathBuf,
  downloader: &Downloader<impl Environment>,
) -> Result<(), ResolveExtendsUpdateError> {
  let Some(base_path) = config_path.parent() else {
    return Err(ResolveExtendsUpdateError::MissingConfigDir {
      path: config_path.as_ref().to_path_buf(),
    });
  };
  let config_file = ResolvedConfigPathWithText {
    source: PathSource::new_local(config_path.clone()),
    is_first_download: false,
    content: serde_json::json!({ "extends": specifier }).to_string(),
    base_path,
    anchored_patterns_base_path: None,
    is_global_config: false,
    found_path: None,
  };
  resolve_config_from_path_with_bytes(&config_file, RemoteCacheMode::Use, downloader).await?;
  Ok(())
}

/// Reads the plugin's own latest.json. Returns `None` when the plugin doesn't
/// declare an update url (the caller decides whether that's worth a warning,
/// since the plugin may still move to npm) or when the read failed, which is
/// warned about here.
async fn read_plugin_latest_info(downloader: &Downloader<impl Environment>, plugin: &PluginWrapper) -> Option<PluginUpdateUrlInfo> {
  let environment = downloader.environment();
  let update_url = plugin.info().update_url.as_ref()?;
  let result = match Url::parse(update_url) {
    Ok(update_url) => match read_update_url(downloader, &update_url).await {
      Ok(Some(info)) => Ok(info),
      Ok(None) => Err(format!("Failed downloading {} - 404 Not Found", update_url)),
      Err(err) => Err(error_to_string(&err)),
    },
    Err(err) => Err(error_to_string(&err)),
  };
  match result {
    Ok(info) => Some(info),
    Err(err) => {
      log_warn!(environment, "Failed reading plugin latest info. {}", err);
      None
    }
  }
}

/// The npm package a config entry should move to, if any.
///
/// Only an entry served from where the registry publishes moves — a local path
/// or a self-hosted copy of a plugin stays where the user put it. The plugin's
/// own latest.json is preferred over the info file, which covers plugins whose
/// latest.json doesn't name the package (or that declare no update url).
fn npm_package_for_update<'a>(
  plugin_reference: &PluginSourceReference,
  plugin_name: &str,
  latest: Option<&'a PluginUpdateUrlInfo>,
  context: &'a PluginUpdateContext,
) -> Option<(&'a PluginNpmInfo, PluginKind)> {
  let PathSource::Remote(remote_source) = &plugin_reference.path_source else {
    return None;
  };
  if let Some(latest) = latest
    && let Some(npm) = &latest.npm
    && is_same_origin(&remote_source.url, &latest.url)
  {
    return Some((npm, latest.plugin_kind()));
  }
  let info_plugin = context.npm_info_plugins.get(plugin_name)?;
  let npm = info_plugin.npm.as_ref()?;
  is_same_origin(&remote_source.url, &info_plugin.url).then_some((npm, info_plugin.plugin_kind()))
}

/// The info file's plugins that are distributed on npm, keyed by plugin name.
///
/// Failing to read the info file only means no plugin moves to npm — they
/// still update via their own update urls — so it's logged and ignored.
async fn get_npm_info_plugins(downloader: &Downloader<impl Environment>) -> HashMap<String, InfoFilePluginInfo> {
  let environment = downloader.environment();
  match read_info_file(downloader).await {
    Ok(info) => info
      .latest_plugins
      .into_iter()
      .filter(|plugin| plugin.npm.is_some())
      .map(|plugin| (plugin.name.clone(), plugin))
      .collect(),
    Err(err) => {
      log_debug!(environment, "Failed reading the plugin info file. {}", error_to_string(&err));
      HashMap::new()
    }
  }
}

/// Whether going from `old_version` to `new_version` would move backwards.
///
/// The npm registry's `latest` tag decides the version an npm entry updates to,
/// and it can move backwards (ex. a version was unpublished). Both sides must
/// be versions of the same package for this to mean anything, which is why it
/// only guards an entry that already names one — a plugin's own version and its
/// package's are different lines.
///
/// Both are parsed the lenient way npm does, since a package's versions are
/// whatever npm accepted at publish time. One that doesn't parse can't be
/// compared, so it isn't treated as a downgrade — the source of the version
/// stays trusted, as before.
fn is_version_downgrade(old_version: &str, new_version: &str) -> bool {
  match (Version::parse_from_npm(old_version), Version::parse_from_npm(new_version)) {
    (Ok(old_version), Ok(new_version)) => new_version < old_version,
    _ => false,
  }
}

/// Whether a config's plugin url and the info file's url are served from the
/// same place. Plugins are matched to the info file by name, so this keeps a
/// self-hosted build of a plugin from being moved to the registry's npm
/// package.
fn is_same_origin(config_url: &Url, info_url: &str) -> bool {
  match Url::parse(info_url) {
    Ok(info_url) => info_url.origin() == config_url.origin(),
    Err(_) => false,
  }
}

pub async fn output_resolved_config<TEnvironment: Environment>(
  cmd: &OutputResolvedConfigSubCommand,
  args: &CliArgs,
  environment: &TEnvironment,
  plugin_resolver: &Rc<PluginResolver<TEnvironment>>,
) -> Result<(), ConfigCommandError> {
  let config = Rc::new(resolve_config_from_args(args, plugin_resolver.downloader()).await?);
  let plugins_scope = resolve_plugins_scope(config.clone(), environment, plugin_resolver).await?;
  plugins_scope.ensure_no_global_config_diagnostics()?;
  // resolving the configuration of the plugins runs them, and the plugins provided as arguments aren't the config file's
  if args.plugins.is_empty() {
    allow_process_plugins_in_editors(environment, &config, plugin_resolver).await;
  }

  // when a file path is provided, limit the output to only the plugins that
  // would format that file (resolving associations, file names, and extensions
  // the same way `dprint fmt` does). this helps debug why a plugin isn't
  // running on a file (ex. a missing `associations` entry — see issue #794).
  let included_plugin_names = cmd.file_path.as_ref().map(|file_path| {
    let file_path = environment.cwd().join(file_path);
    get_plugin_names_for_file_on_disk(&plugins_scope.plugin_name_maps, &file_path, environment)
      .iter()
      .collect::<HashSet<_>>()
  });

  let mut plugin_jsons = Vec::new();
  for plugin in plugins_scope.plugins.values() {
    if let Some(included_plugin_names) = &included_plugin_names
      && !included_plugin_names.contains(plugin.name())
    {
      continue;
    }
    let config_key = &plugin.info().config_key;

    // output its diagnostics
    let plugin = match plugin.get_or_create_checking_config_diagnostics(environment).await? {
      GetPluginResult::HadDiagnostics(diagnostics) => return Err(ConfigCommandError::PluginHadDiagnostics(diagnostics.len())),
      GetPluginResult::Success(plugin) => plugin,
    };

    let text = plugin.resolved_config().await?;
    let pretty_text = pretty_print_json_text(&text)?;
    plugin_jsons.push(format!("\"{}\": {}", config_key, pretty_text));
  }

  environment.log_machine_readable(
    &if plugin_jsons.is_empty() {
      "{}".to_string()
    } else {
      let text = plugin_jsons.join(",\n").lines().map(|l| format!("  {}", l)).collect::<Vec<_>>().join("\n");
      format!("{{\n{}\n}}", text)
    }
    .into_bytes(),
  );

  Ok(())
}

/// The names of the plugins a config file resolves to, skipping (with a
/// warning) the ones that fail to resolve.
async fn get_config_file_plugin_names<TEnvironment: Environment>(
  environment: &TEnvironment,
  plugin_resolver: &Rc<PluginResolver<TEnvironment>>,
  current_plugins: Vec<PluginSourceReference>,
) -> HashSet<String> {
  get_resolved_config_file_plugins(environment, plugin_resolver, current_plugins)
    .await
    .into_iter()
    .map(|(_, plugin)| plugin.info().name.to_string())
    .collect()
}

/// Resolves the plugins of a config file, leaving out the ones that fail to
/// resolve with a warning.
async fn get_resolved_config_file_plugins<TEnvironment: Environment>(
  environment: &TEnvironment,
  plugin_resolver: &Rc<PluginResolver<TEnvironment>>,
  current_plugins: Vec<PluginSourceReference>,
) -> Vec<(PluginSourceReference, Rc<PluginWrapper>)> {
  get_config_file_plugins(plugin_resolver, current_plugins)
    .await
    .into_iter()
    .filter_map(|(plugin_reference, plugin_result)| match plugin_result {
      Ok(plugin) => Some((plugin_reference, plugin)),
      Err(err) => {
        log_warn!(
          environment,
          "Failed resolving plugin: {}\n\n{}",
          plugin_reference.path_source.display(),
          error_to_string(&err)
        );
        None
      }
    })
    .collect()
}

async fn get_config_file_plugins<TEnvironment: Environment>(
  plugin_resolver: &Rc<PluginResolver<TEnvironment>>,
  current_plugins: Vec<PluginSourceReference>,
) -> Vec<(PluginSourceReference, Result<Rc<PluginWrapper>, ResolvePluginError>)> {
  let tasks = current_plugins
    .into_iter()
    .map(|plugin_reference| {
      let plugin_resolver = plugin_resolver.clone();
      dprint_core::async_runtime::spawn(async move {
        let resolve_result = plugin_resolver.resolve_plugin(plugin_reference.clone()).await;
        (plugin_reference, resolve_result)
      })
    })
    .collect::<Vec<_>>();

  let mut results = Vec::with_capacity(tasks.len());
  for result in future::join_all(tasks).await {
    results.push(result.unwrap());
  }
  results
}

fn select_editor_args(env: &impl Environment) -> Vec<String> {
  fn try_parse_env_var(env: &impl Environment, name: &str) -> Option<Vec<String>> {
    let var = env.env_var(name).filter(|v| !v.is_empty()).and_then(|v| v.into_string().ok())?;
    match crate::utils::parse_command_line(&var) {
      Ok(value) => Some(value),
      Err(err) => {
        log_warn!(env, "Failed resolving '{}' env var: {}", name, error_to_string(&err));
        None
      }
    }
  }
  if let Some(value) = try_parse_env_var(env, "DPRINT_EDITOR") {
    return value;
  }
  if let Some(value) = try_parse_env_var(env, "VISUAL") {
    return value;
  }
  if let Some(value) = try_parse_env_var(env, "EDITOR") {
    return value;
  }
  if cfg!(windows) {
    Vec::from(["notepad".to_string()])
  } else {
    // I prefer vim, but this is probably more friendly for people
    Vec::from(["nano".to_string()])
  }
}

#[cfg(test)]
mod test {
  use crate::utils::Downloader;
  use crate::utils::PromptError;
  use std::path::Path;

  use deno_terminal::colors;
  use once_cell::sync::Lazy;
  use pretty_assertions::assert_eq;
  use serde_json::json;

  use crate::assert_contains;
  use crate::configuration::*;
  use crate::environment::CanonicalizedPathBuf;
  use crate::environment::Environment;
  use crate::environment::TestEnvironment;
  use crate::environment::TestEnvironmentBuilder;
  use crate::environment::TestInfoFilePlugin;
  use crate::test_helpers::TestProcessPluginFile;
  use crate::test_helpers::TestProcessPluginFileBuilder;
  use crate::test_helpers::get_test_wasm_plugin_checksum;
  use crate::test_helpers::run_test_cli;

  #[test]
  fn should_initialize() {
    let environment = TestEnvironmentBuilder::new()
      .with_info_file(|info| {
        info
          .add_plugin(TestInfoFilePlugin {
            name: "dprint-plugin-typescript".to_string(),
            version: "0.17.2".to_string(),
            url: "https://plugins.dprint.dev/typescript-0.17.2.wasm".to_string(),
            config_key: Some("typescript".to_string()),
            file_extensions: vec!["ts".to_string()],
            config_excludes: vec![],
            ..Default::default()
          })
          .add_plugin(TestInfoFilePlugin {
            name: "dprint-plugin-jsonc".to_string(),
            version: "0.2.3".to_string(),
            url: "https://plugins.dprint.dev/json-0.2.3.wasm".to_string(),
            config_key: Some("json".to_string()),
            file_extensions: vec!["json".to_string()],
            config_excludes: vec![],
            ..Default::default()
          });
      })
      .build();
    // once for the expected text and once for the command
    environment.set_prompt_keys(&["enter", "enter"], None).unwrap();
    let expected_text = environment.clone().run_in_runtime({
      let environment = environment.clone();
      async move {
        let expected_text = get_init_config_file_text(&Downloader::for_testing(&environment), Default::default())
          .await
          .unwrap();
        environment.clear_logs();
        expected_text
      }
    });
    run_test_cli(vec!["init"], &environment).unwrap();
    assert!(environment.take_stderr_messages().is_empty());
    assert_eq!(
      environment.take_stdout_messages(),
      vec![
        "\nCreated dprint.json",
        "\nIf you are working in a commercial environment please consider sponsoring dprint: https://dprint.dev/sponsor"
      ]
    );
    assert_eq!(environment.read_file("./dprint.json").unwrap(), expected_text);
  }

  #[test]
  fn should_initialize_with_yes_flag_without_prompt() {
    let environment = TestEnvironmentBuilder::new()
      .with_info_file(|info| {
        info
          .add_plugin(TestInfoFilePlugin {
            name: "dprint-plugin-typescript".to_string(),
            version: "0.17.2".to_string(),
            url: "https://plugins.dprint.dev/typescript-0.17.2.wasm".to_string(),
            config_key: Some("typescript".to_string()),
            file_extensions: vec!["ts".to_string()],
            config_excludes: vec![],
            ..Default::default()
          })
          .add_plugin(TestInfoFilePlugin {
            name: "dprint-plugin-jsonc".to_string(),
            version: "0.2.3".to_string(),
            url: "https://plugins.dprint.dev/json-0.2.3.wasm".to_string(),
            config_key: Some("json".to_string()),
            file_extensions: vec!["json".to_string()],
            config_excludes: vec![],
            ..Default::default()
          });
      })
      .write_file("./file.ts", "")
      .build();
    run_test_cli(vec!["init", "--yes"], &environment).unwrap();
    // no plugin selection prompt should be shown
    assert_eq!(environment.take_stderr_messages(), Vec::<String>::new());
    assert_eq!(
      environment.take_stdout_messages(),
      vec![
        "\nCreated dprint.json",
        "\nIf you are working in a commercial environment please consider sponsoring dprint: https://dprint.dev/sponsor"
      ]
    );
    // the typescript plugin is selected based on the .ts file and the json
    // plugin based on the config file being created
    let created = environment.read_file("./dprint.json").unwrap();
    assert!(created.contains("typescript-0.17.2.wasm"));
    assert!(created.contains("json-0.2.3.wasm"));
  }

  #[test]
  fn should_initialize_with_minimum_dependency_age() {
    // the version init writes is held back the same way `add` and `update` are
    let mut builder = TestEnvironmentBuilder::new();
    let packument = aged_test_plugin_packument("2099-12-31T00:00:00Z");
    let environment = add_aged_test_plugin_tarballs(&mut builder)
      .add_remote_file_bytes("https://registry.npmjs.org/@dprint/test-plugin", packument.to_string().into_bytes())
      .with_info_file(|info| {
        info.add_plugin(TestInfoFilePlugin {
          name: "test-plugin".to_string(),
          version: "0.2.0".to_string(),
          url: "https://plugins.dprint.dev/test-plugin.wasm".to_string(),
          config_key: Some("test-plugin".to_string()),
          file_extensions: vec!["ts".to_string()],
          npm: Some(crate::environment::TestInfoFileNpm {
            name: "@dprint/test-plugin".to_string(),
            ..Default::default()
          }),
          ..Default::default()
        });
      })
      .write_file("./file.ts", "")
      .build();
    environment.set_fs_time(AGE_TEST_NOW);

    run_test_cli(vec!["init", "--yes", "--minimum-dependency-age", "P3D"], &environment).unwrap();

    let created = environment.read_file("./dprint.json").unwrap();
    assert!(created.contains("\"npm:@dprint/test-plugin@0.2.0\""), "got: {created}");
    let stderr = environment.take_stderr_messages();
    assert!(
      stderr
        .iter()
        .any(|m| m.contains("Using @dprint/test-plugin 0.2.0 instead of 0.3.0, which is newer than the minimum dependency age")),
      "got: {stderr:?}"
    );
    environment.take_stdout_messages();
  }

  #[test]
  fn should_show_the_options_of_the_version_the_minimum_dependency_age_allows() {
    use crate::test_helpers::WASM_PLUGIN_BYTES;
    use crate::test_helpers::create_test_npm_tarball;
    let packument = aged_test_plugin_packument("2099-12-31T00:00:00Z");
    // only the version that's old enough can be downloaded, so the options
    // aren't there when it's any other that's asked for
    let environment = TestEnvironmentBuilder::new()
      .add_remote_file_bytes(
        "https://registry.npmjs.org/@dprint/test-plugin/-/test-plugin-0.2.0.tgz",
        create_test_npm_tarball(&[("package/plugin.wasm", WASM_PLUGIN_BYTES)]),
      )
      .add_remote_file_bytes("https://registry.npmjs.org/@dprint/test-plugin", packument.to_string().into_bytes())
      .with_info_file(|info| {
        info.add_plugin(TestInfoFilePlugin {
          name: "test-plugin".to_string(),
          version: "0.3.0".to_string(),
          url: "https://plugins.dprint.dev/test-plugin.wasm".to_string(),
          config_key: Some("test-plugin".to_string()),
          file_extensions: vec!["ts".to_string()],
          npm: Some(crate::environment::TestInfoFileNpm {
            name: "@dprint/test-plugin".to_string(),
            ..Default::default()
          }),
          ..Default::default()
        });
      })
      .write_file("./file.ts", "")
      .build();
    environment.set_fs_time(AGE_TEST_NOW);
    environment.set_prompt_keys(&["right", "wait", "left", "enter"], None).unwrap();

    run_test_cli(vec!["init", "--minimum-dependency-age", "P3D"], &environment).unwrap();

    let screens = environment.take_prompt_screens();
    assert_eq!(screens[2].step, "wait");
    let options_screen = screens[2].lines.join("\n");
    assert!(options_screen.contains("ending: formatted"), "got: {options_screen}");
    let created = environment.read_file("./dprint.json").unwrap();
    assert!(created.contains("\"npm:@dprint/test-plugin@0.2.0\""), "got: {created}");
    environment.take_stderr_messages();
    environment.take_stdout_messages();
  }

  #[test]
  fn should_initialize_reading_min_release_age_from_the_config_file_directory_npmrc() {
    // with no flag the age comes from the .npmrc nearest where the config
    // file is written, which isn't the cwd when --config points elsewhere
    let mut builder = TestEnvironmentBuilder::new();
    let packument = aged_test_plugin_packument("2099-12-31T00:00:00Z");
    let environment = add_aged_test_plugin_tarballs(&mut builder)
      .add_remote_file_bytes("https://registry.npmjs.org/@dprint/test-plugin", packument.to_string().into_bytes())
      .with_info_file(|info| {
        info.add_plugin(TestInfoFilePlugin {
          name: "test-plugin".to_string(),
          version: "0.2.0".to_string(),
          url: "https://plugins.dprint.dev/test-plugin.wasm".to_string(),
          config_key: Some("test-plugin".to_string()),
          file_extensions: vec!["ts".to_string()],
          npm: Some(crate::environment::TestInfoFileNpm {
            name: "@dprint/test-plugin".to_string(),
            ..Default::default()
          }),
          ..Default::default()
        });
      })
      .write_file("./file.ts", "")
      // the cwd's .npmrc doesn't apply to a config file written elsewhere
      .write_file("./.npmrc", "min-release-age=0")
      .write_file("/other/.npmrc", "min-release-age=3")
      .build();
    environment.set_fs_time(AGE_TEST_NOW);

    run_test_cli(vec!["init", "--yes", "--config", "/other/dprint.json"], &environment).unwrap();

    let created = environment.read_file("/other/dprint.json").unwrap();
    assert!(created.contains("\"npm:@dprint/test-plugin@0.2.0\""), "got: {created}");
    let stderr = environment.take_stderr_messages();
    assert!(
      stderr.iter().any(|m| m
        .contains("Using @dprint/test-plugin 0.2.0 instead of 0.3.0, which is newer than the minimum dependency age allows (min-release-age=3 in .npmrc). Pass --minimum-dependency-age=0 to use the latest version.")),
      "got: {stderr:?}"
    );
    environment.take_stdout_messages();
  }

  #[test]
  fn should_use_dprint_config_init_as_alias() {
    let environment = TestEnvironment::new();
    let expected_text = environment.clone().run_in_runtime({
      let environment = environment.clone();
      async move {
        let expected_text = get_init_config_file_text(&Downloader::for_testing(&environment), Default::default())
          .await
          .unwrap();
        environment.clear_logs();
        expected_text
      }
    });

    run_test_cli(vec!["config", "init"], &environment).unwrap();
    environment.take_stderr_messages();
    environment.take_stdout_messages();
    assert_eq!(environment.read_file("./dprint.json").unwrap(), expected_text);
  }

  #[test]
  fn should_initialize_with_specified_config_path() {
    let environment = TestEnvironmentBuilder::new()
      .with_info_file(|info| {
        info.add_plugin(TestInfoFilePlugin {
          name: "dprint-plugin-typescript".to_string(),
          version: "0.17.2".to_string(),
          url: "https://plugins.dprint.dev/typescript-0.17.2.wasm".to_string(),
          config_key: Some("typescript".to_string()),
          file_extensions: vec!["ts".to_string()],
          config_excludes: vec![],
          ..Default::default()
        });
      })
      .build();
    // once for the expected text and once for the command
    environment.set_prompt_keys(&["enter", "enter"], None).unwrap();
    let expected_text = environment.clone().run_in_runtime({
      let environment = environment.clone();
      async move {
        let expected_text = get_init_config_file_text(&Downloader::for_testing(&environment), Default::default())
          .await
          .unwrap();
        environment.clear_logs();
        expected_text
      }
    });
    run_test_cli(vec!["init", "--config", "./test.config.json"], &environment).unwrap();
    assert!(environment.take_stderr_messages().is_empty());
    assert_eq!(
      environment.take_stdout_messages(),
      vec![
        "\nCreated ./test.config.json",
        "\nIf you are working in a commercial environment please consider sponsoring dprint: https://dprint.dev/sponsor"
      ]
    );
    assert_eq!(environment.read_file("./test.config.json").unwrap(), expected_text);
  }

  #[test]
  fn should_error_when_config_file_exists_on_initialize() {
    let environment = TestEnvironmentBuilder::new()
      .with_default_config(|c| {
        c.add_includes("**/*.txt");
      })
      .build();
    // there's nothing to prompt with, so it says the file is already there
    let error_message = run_test_cli(vec!["init", "--yes"], &environment).err().unwrap();
    assert_eq!(error_message.to_string(), "Configuration file 'dprint.json' already exists.");
    environment.set_terminal_interactive(false);
    let error_message = run_test_cli(vec!["init"], &environment).err().unwrap();
    assert_eq!(error_message.to_string(), "Configuration file 'dprint.json' already exists.");
  }

  #[test]
  fn should_error_when_config_file_exists_in_dot_config_dir_on_initialize() {
    let environment = TestEnvironmentBuilder::new()
      .with_local_config("/.config/dprint.json", |c| {
        c.add_includes("**/*.txt");
      })
      .build();
    let error_message = run_test_cli(vec!["init", "--yes"], &environment).err().unwrap();
    assert_eq!(
      error_message.to_string(),
      format!("Configuration file '{}' already exists.", Path::new(".config").join("dprint.json").display())
    );
    assert!(!environment.path_exists("/dprint.json"));
  }

  #[test]
  fn should_initialize_in_existing_dot_config_dir() {
    for (dot_config_file_path, expected_path) in [
      // the project already has a `.config` directory
      ("/.config/dotnet-tools.json", Path::new(".config").join("dprint.json")),
      // a `.config` file isn't a directory to put it in
      ("/.config", std::path::PathBuf::from("dprint.json")),
    ] {
      let environment = TestEnvironmentBuilder::new()
        .with_info_file(|info| {
          info.add_plugin(TestInfoFilePlugin {
            name: "dprint-plugin-typescript".to_string(),
            version: "0.17.2".to_string(),
            url: "https://plugins.dprint.dev/typescript-0.17.2.wasm".to_string(),
            config_key: Some("typescript".to_string()),
            file_extensions: vec!["ts".to_string()],
            config_excludes: vec![],
            ..Default::default()
          });
        })
        .write_file(dot_config_file_path, "{}")
        .write_file("/file.ts", "")
        .build();
      run_test_cli(vec!["init", "--yes"], &environment).unwrap();
      assert_eq!(environment.take_stderr_messages(), Vec::<String>::new());
      assert_eq!(
        environment.take_stdout_messages()[0],
        format!(
          "
Created {}",
          expected_path.display()
        )
      );
      let created = environment.read_file(Path::new("/").join(&expected_path)).unwrap();
      assert!(created.contains("typescript-0.17.2.wasm"));
    }
  }

  #[test]
  fn should_not_find_config_file_in_home_dot_config_dir_on_initialize() {
    // the home directory's `.config` isn't searched as part of it
    let environment = TestEnvironmentBuilder::new()
      .with_info_file(|info| {
        info.add_plugin(TestInfoFilePlugin {
          name: "dprint-plugin-typescript".to_string(),
          version: "0.17.2".to_string(),
          url: "https://plugins.dprint.dev/typescript-0.17.2.wasm".to_string(),
          config_key: Some("typescript".to_string()),
          file_extensions: vec!["ts".to_string()],
          config_excludes: vec![],
          ..Default::default()
        });
      })
      .with_local_config("/home/.config/dprint.json", |c| {
        c.add_includes("**/*.txt");
      })
      .write_file("/home/file.ts", "")
      .build();
    environment.set_cwd("/home");
    run_test_cli(vec!["init", "--yes"], &environment).unwrap();
    assert_eq!(environment.take_stderr_messages(), Vec::<String>::new());
    assert_eq!(environment.take_stdout_messages()[0], "\nCreated dprint.json");
    assert!(environment.path_exists("/home/dprint.json"));
  }

  #[test]
  fn should_add_plugins_to_existing_config_file_on_initialize() {
    let environment = get_setup_env(SetupEnvOptions {
      config_has_wasm: true,
      config_has_wasm_checksum: false,
      config_has_process: false,
      remote_has_wasm_checksum: false,
      remote_has_process_checksum: false,
    });
    // the plugin the config file already has isn't selectable
    environment.set_prompt_keys(&["space", "enter"], None).unwrap();
    run_test_cli(vec!["init"], &environment).unwrap();
    assert_eq!(
      environment.take_prompt_screens()[0].lines[2..],
      ["  [x] test-plugin — already in config", "> [ ] test-process-plugin"]
    );
    assert!(environment.take_stderr_messages().is_empty());
    assert_eq!(
      environment.take_stdout_messages(),
      vec![format!("\nAdded 1 plugin to {}", Path::new("/").join("dprint.json").display())]
    );
    assert_eq!(
      environment.read_file("./dprint.json").unwrap(),
      r#"{
  "plugins": [
    "https://plugins.dprint.dev/test-plugin-0.1.0.wasm",
    "https://plugins.dprint.dev/test-plugin-3.json"
  ]
}"#
    );
  }

  #[test]
  fn should_add_a_plugin_above_one_the_info_file_does_not_know_about_on_initialize() {
    let environment = TestEnvironmentBuilder::new()
      .add_remote_wasm_plugin()
      .add_remote_process_plugin()
      .with_info_file(|info| {
        info.add_plugin(TestInfoFilePlugin {
          name: "test-process-plugin".to_string(),
          version: "0.1.0".to_string(),
          url: "https://plugins.dprint.dev/test-plugin-3.json".to_string(),
          config_key: Some("test-process-plugin".to_string()),
          ..Default::default()
        });
      })
      .with_default_config(|config| {
        config.add_remote_wasm_plugin();
      })
      .build();
    environment.set_prompt_keys(&["space", "shift+up", "enter"], None).unwrap();
    run_test_cli(vec!["init"], &environment).unwrap();
    assert_eq!(
      environment.take_prompt_screens()[0].lines[2..],
      ["  [x] test-plugin — already in config", "> [ ] test-process-plugin"]
    );
    assert_eq!(
      environment.take_stderr_messages(),
      vec!["Compiling https://plugins.dprint.dev/test-plugin.wasm"]
    );
    environment.take_stdout_messages();
    assert_eq!(
      environment.read_file("./dprint.json").unwrap(),
      r#"{
  "plugins": [
    "https://plugins.dprint.dev/test-plugin-3.json",
    "https://plugins.dprint.dev/test-plugin.wasm"
  ]
}"#
    );
  }

  #[test]
  fn should_not_offer_a_plugin_of_an_inherited_config_file_on_initialize() {
    let environment = TestEnvironmentBuilder::new()
      .add_remote_wasm_plugin()
      .add_remote_process_plugin()
      .with_info_file(|info| {
        for (name, url) in [
          ("test-plugin", "https://plugins.dprint.dev/test-plugin.wasm"),
          ("test-process-plugin", "https://plugins.dprint.dev/test-plugin-3.json"),
        ] {
          info.add_plugin(TestInfoFilePlugin {
            name: name.to_string(),
            version: "0.1.0".to_string(),
            url: url.to_string(),
            config_key: Some(name.to_string()),
            ..Default::default()
          });
        }
      })
      .with_default_config(|config| {
        config.add_remote_wasm_plugin();
      })
      .with_local_config("/sub_dir/dprint.json", |config| {
        config.set_inherit(true);
      })
      .set_cwd("/sub_dir")
      .build();
    let original_text = environment.read_file("/sub_dir/dprint.json").unwrap();
    environment.set_prompt_keys(&["enter"], None).unwrap();
    run_test_cli(vec!["init"], &environment).unwrap();
    assert_eq!(
      environment.take_prompt_screens()[0].lines[2..],
      ["  [x] test-plugin — already in config", "> [ ] test-process-plugin"]
    );
    assert_eq!(
      environment.take_stderr_messages(),
      vec!["Compiling https://plugins.dprint.dev/test-plugin.wasm"]
    );
    assert_eq!(environment.take_stdout_messages(), vec!["\nNo plugins were added."]);
    assert_eq!(environment.read_file("/sub_dir/dprint.json").unwrap(), original_text);
  }

  #[test]
  fn should_not_change_existing_config_file_on_initialize_when_nothing_selected() {
    let environment = get_setup_env(SetupEnvOptions {
      config_has_wasm: true,
      config_has_wasm_checksum: false,
      config_has_process: false,
      remote_has_wasm_checksum: false,
      remote_has_process_checksum: false,
    });
    let original_text = environment.read_file("./dprint.json").unwrap();
    environment.set_prompt_keys(&["enter"], None).unwrap();
    run_test_cli(vec!["init"], &environment).unwrap();
    assert!(environment.take_stderr_messages().is_empty());
    assert_eq!(environment.take_stdout_messages(), vec!["\nNo plugins were added."]);
    assert_eq!(environment.read_file("./dprint.json").unwrap(), original_text);
  }

  #[test]
  fn should_not_prompt_on_initialize_when_config_file_has_every_plugin() {
    let environment = get_setup_env(SetupEnvOptions {
      config_has_wasm: true,
      config_has_wasm_checksum: false,
      config_has_process: true,
      remote_has_wasm_checksum: false,
      remote_has_process_checksum: false,
    });
    run_test_cli(vec!["init"], &environment).unwrap();
    assert_eq!(
      environment.take_stdout_messages(),
      vec![format!(
        "{} already has every plugin dprint knows about.",
        Path::new("/").join("dprint.json").display()
      )]
    );
  }

  #[test]
  fn should_initialize_global_config() {
    let environment = TestEnvironmentBuilder::new()
      .with_info_file(|info| {
        info
          .add_plugin(TestInfoFilePlugin {
            name: "dprint-plugin-typescript".to_string(),
            version: "0.17.2".to_string(),
            url: "https://plugins.dprint.dev/typescript-0.17.2.wasm".to_string(),
            config_key: Some("typescript".to_string()),
            file_extensions: vec!["ts".to_string()],
            config_excludes: vec![],
            ..Default::default()
          })
          .add_plugin(TestInfoFilePlugin {
            name: "dprint-plugin-jsonc".to_string(),
            version: "0.2.3".to_string(),
            url: "https://plugins.dprint.dev/json-0.2.3.wasm".to_string(),
            config_key: Some("json".to_string()),
            file_extensions: vec!["json".to_string()],
            config_excludes: vec![],
            ..Default::default()
          });
      })
      .build();
    // once for the expected text and once for the command
    environment.set_prompt_keys(&["enter", "enter"], None).unwrap();
    let expected_text = environment.clone().run_in_runtime({
      let environment = environment.clone();
      async move {
        let expected_text = get_init_config_file_text(&Downloader::for_testing(&environment), Default::default())
          .await
          .unwrap();
        environment.clear_logs();
        expected_text
      }
    });
    run_test_cli(vec!["init", "--global"], &environment).unwrap();
    assert!(environment.take_stderr_messages().is_empty());
    let config_path = if std::env::consts::OS == "macos" {
      Path::new("/home/.config/dprint")
    } else {
      Path::new("/config/dprint")
    }
    .join("dprint.jsonc");
    assert_eq!(
      environment.take_stdout_messages(),
      vec![
        format!("\nCreated {}", config_path.display()),
        "\nRun `dprint config edit --global` to modify this file in the future.".to_string(),
        "\nIf you are working in a commercial environment please consider sponsoring dprint: https://dprint.dev/sponsor".to_string()
      ]
    );
    assert_eq!(environment.read_file(config_path).unwrap(), expected_text);
  }

  #[test]
  fn should_initialize_global_config_via_env_var() {
    let environment = TestEnvironmentBuilder::new()
      .with_info_file(|info| {
        info.add_plugin(TestInfoFilePlugin {
          name: "dprint-plugin-typescript".to_string(),
          version: "0.17.2".to_string(),
          url: "https://plugins.dprint.dev/typescript-0.17.2.wasm".to_string(),
          config_key: Some("typescript".to_string()),
          file_extensions: vec!["ts".to_string()],
          config_excludes: vec![],
          ..Default::default()
        });
      })
      .build();
    // once for the expected text and once for the command
    environment.set_prompt_keys(&["enter", "enter"], None).unwrap();
    environment.set_env_var("DPRINT_CONFIG_DIR", Some("/custom/config"));
    let expected_text = environment.clone().run_in_runtime({
      let environment = environment.clone();
      async move {
        let expected_text = get_init_config_file_text(&Downloader::for_testing(&environment), Default::default())
          .await
          .unwrap();
        environment.clear_logs();
        expected_text
      }
    });
    run_test_cli(vec!["init", "--global"], &environment).unwrap();
    assert!(environment.take_stderr_messages().is_empty());
    assert_eq!(
      environment.take_stdout_messages(),
      vec![
        format!("\nCreated {}", Path::new("/custom/config").join("dprint.jsonc").display()),
        "\nRun `dprint config edit --global` to modify this file in the future.".to_string(),
        "\nIf you are working in a commercial environment please consider sponsoring dprint: https://dprint.dev/sponsor".to_string()
      ]
    );
    assert_eq!(environment.read_file("/custom/config/dprint.jsonc").unwrap(), expected_text);
  }

  #[test]
  fn should_error_when_global_config_file_already_exists() {
    let environment = TestEnvironmentBuilder::new().write_file("/config/dprint/dprint.json", "{}").build();
    let error_message = run_test_cli(vec!["config", "init", "--global", "--yes"], &environment).err().unwrap();
    assert_eq!(
      error_message.to_string(),
      format!(
        "Configuration file '{}' already exists.",
        Path::new("/config/dprint").join("dprint.json").display()
      )
    );
  }

  #[test]
  fn config_add() {
    let old_wasm_url = "https://plugins.dprint.dev/test-plugin-0.1.0.wasm".to_string();
    let new_wasm_url = "https://plugins.dprint.dev/test-plugin.wasm".to_string();
    let old_ps_checksum = OLD_PROCESS_PLUGIN_FILE.checksum();
    let old_ps_url = format!("https://plugins.dprint.dev/test-process.json@{}", old_ps_checksum);
    let new_ps_url = "https://plugins.dprint.dev/test-plugin-3.json".to_string();
    let new_ps_url_with_checksum = format!("{}@{}", new_ps_url, NEW_PROCESS_PLUGIN_FILE.checksum());
    let select_plugin_msg = "Select a plugin to add:".to_string();

    // no plugins specified
    test_add(TestAddOptions {
      add_arg: None,
      config_has_wasm: false,
      config_has_process: false,
      remote_has_checksums: false,
      expected_error: None,
      expected_logs: vec![select_plugin_msg.clone()],
      expected_urls: vec![new_wasm_url.clone()],
      selection_result: Some(0),
    });

    // process plugin specified
    test_add(TestAddOptions {
      add_arg: None,
      config_has_wasm: false,
      config_has_process: false,
      remote_has_checksums: true,
      expected_error: None,
      expected_logs: vec![select_plugin_msg.clone()],
      expected_urls: vec![new_ps_url_with_checksum.clone()],
      selection_result: Some(1),
    });

    // process plugin specified no checksum in info
    test_add(TestAddOptions {
      add_arg: None,
      config_has_wasm: false,
      config_has_process: false,
      remote_has_checksums: false,
      expected_error: None,
      expected_logs: vec![select_plugin_msg.clone()],
      expected_urls: vec![new_ps_url.clone()],
      selection_result: Some(1),
    });

    // wasm exists, no process
    test_add(TestAddOptions {
      add_arg: None,
      config_has_wasm: true,
      config_has_process: false,
      remote_has_checksums: false,
      expected_error: None,
      expected_logs: vec![select_plugin_msg.clone()],
      expected_urls: vec![old_wasm_url.clone(), new_ps_url.clone()],
      selection_result: Some(0),
    });

    // process exists, no wasm
    test_add(TestAddOptions {
      add_arg: None,
      config_has_wasm: false,
      config_has_process: true,
      remote_has_checksums: false,
      expected_error: None,
      expected_logs: vec![select_plugin_msg.clone()],
      expected_urls: vec![old_ps_url.clone(), new_wasm_url.clone()],
      selection_result: Some(0),
    });

    // all plugins already specified in config
    test_add(TestAddOptions {
      add_arg: None,
      config_has_wasm: true,
      config_has_process: true,
      remote_has_checksums: false,
      expected_error: Some("Could not find any plugins to add. Please provide one by specifying `dprint add <plugin-url>`."),
      expected_logs: vec![],
      expected_urls: vec![],
      selection_result: Some(0),
    });

    // using arg
    test_add(TestAddOptions {
      add_arg: Some("test-plugin"),
      config_has_wasm: false,
      config_has_process: false,
      remote_has_checksums: false,
      expected_error: None,
      expected_logs: vec![],
      expected_urls: vec![new_wasm_url.clone()],
      selection_result: None,
    });

    // using arg and no existing plugin
    test_add(TestAddOptions {
      add_arg: Some("my-plugin"),
      config_has_wasm: false,
      config_has_process: false,
      remote_has_checksums: false,
      expected_error: Some(
        "Could not find plugin with name 'my-plugin'. Please fix the name or try a url instead.\n\nPlugins:\n * test-plugin\n * test-process-plugin",
      ),
      expected_logs: vec![],
      expected_urls: vec![],
      selection_result: None,
    });

    // using and already exists
    test_add(TestAddOptions {
      add_arg: Some("test-plugin"),
      config_has_wasm: true,
      config_has_process: false,
      remote_has_checksums: false,
      expected_error: None,
      expected_logs: vec![],
      expected_urls: vec![
        // upgrades to the latest
        new_wasm_url,
      ],
      selection_result: None,
    });

    // using url
    test_add(TestAddOptions {
      add_arg: Some("https://plugins.dprint.dev/my-plugin.wasm"),
      config_has_wasm: false,
      config_has_process: false,
      remote_has_checksums: false,
      expected_error: None,
      expected_logs: vec![],
      expected_urls: vec!["https://plugins.dprint.dev/my-plugin.wasm".to_string()],
      selection_result: None,
    });
  }

  #[test]
  fn config_add_says_why_it_cant_list_the_plugins() {
    let environment = get_setup_env(SetupEnvOptions {
      config_has_wasm: false,
      config_has_wasm_checksum: false,
      config_has_process: false,
      remote_has_wasm_checksum: false,
      remote_has_process_checksum: false,
    });
    environment.add_remote_file_error(crate::plugins::REMOTE_INFO_URL, "Connection refused");
    let err = run_test_cli(vec!["config", "add", "my-plugin"], &environment).err().unwrap();
    assert_eq!(
      err.to_string(),
      "Could not find plugin with name 'my-plugin'. Please fix the name or try a url instead."
    );
    assert_eq!(
      environment.take_stderr_messages(),
      vec!["Failed getting the plugins that could be added. Failed downloading info file: Connection refused"]
    );
  }

  #[derive(Debug)]
  struct TestAddOptions {
    add_arg: Option<&'static str>,
    config_has_wasm: bool,
    config_has_process: bool,
    remote_has_checksums: bool,
    selection_result: Option<usize>,
    expected_error: Option<&'static str>,
    expected_logs: Vec<String>,
    expected_urls: Vec<String>,
  }

  #[track_caller]
  fn test_add(options: TestAddOptions) {
    let expected_logs = options.expected_logs.clone();
    let expected_urls = options.expected_urls.clone();
    let environment = get_setup_env(SetupEnvOptions {
      config_has_wasm: options.config_has_wasm,
      config_has_wasm_checksum: false,
      config_has_process: options.config_has_process,
      remote_has_wasm_checksum: options.remote_has_checksums,
      remote_has_process_checksum: options.remote_has_checksums,
    });
    if let Some(selection_result) = options.selection_result {
      environment.set_selection_result(selection_result);
    }
    let mut args = vec!["config", "add"];
    if let Some(add_arg) = options.add_arg {
      args.push(add_arg);
    }
    match run_test_cli(args, &environment) {
      Ok(()) => {
        assert!(options.expected_error.is_none());
      }
      Err(err) => {
        assert_eq!(Some(err.to_string()), options.expected_error.map(ToOwned::to_owned));
      }
    }
    assert_eq!(environment.take_stderr_messages(), expected_logs);

    if options.expected_error.is_none() {
      let expected_text = format!(
        r#"{{
  "plugins": [
{}
  ]
}}"#,
        expected_urls.into_iter().map(|u| format!("    \"{}\"", u)).collect::<Vec<_>>().join(",\n")
      );
      assert_eq!(environment.read_file("./dprint.json").unwrap(), expected_text);
    }
  }

  #[test]
  fn config_add_multiple() {
    let new_wasm_url = "https://plugins.dprint.dev/test-plugin.wasm";
    let new_ps_url = "https://plugins.dprint.dev/test-plugin-3.json";
    let environment = get_setup_env(SetupEnvOptions {
      config_has_wasm: false,
      config_has_wasm_checksum: false,
      config_has_process: false,
      remote_has_wasm_checksum: false,
      remote_has_process_checksum: false,
    });
    run_test_cli(vec!["add", "test-plugin", "test-process-plugin"], &environment).unwrap();
    let expected_text = format!(
      r#"{{
  "plugins": [
    "{}",
    "{}"
  ]
}}"#,
      new_wasm_url, new_ps_url,
    );
    assert_eq!(environment.read_file("./dprint.json").unwrap(), expected_text);
  }

  #[test]
  fn config_add_should_warn_when_plugin_deprecated() {
    let environment = get_setup_env(SetupEnvOptions {
      config_has_wasm: false,
      config_has_wasm_checksum: false,
      config_has_process: false,
      remote_has_wasm_checksum: false,
      remote_has_process_checksum: false,
    });
    environment.add_remote_file_bytes(
      "https://plugins.dprint.dev/dprint/test-plugin/latest.json",
      json!({
        "schemaVersion": 1,
        "url": "https://plugins.dprint.dev/test-plugin.wasm",
        "version": "0.2.0",
        "deprecated": "Use \u{1b}[31mother-plugin\u{1b}[0m instead.",
      })
      .to_string()
      .into_bytes(),
    );
    run_test_cli(vec!["add", "test-plugin"], &environment).unwrap();
    // still added, and the escape sequences in the message are replaced
    assert_eq!(
      environment.take_stderr_messages(),
      vec!["Plugin test-plugin is deprecated: Use \u{FFFD}[31mother-plugin\u{FFFD}[0m instead.".to_string()]
    );
    assert_eq!(
      environment.read_file("./dprint.json").unwrap(),
      r#"{
  "plugins": [
    "https://plugins.dprint.dev/test-plugin.wasm"
  ]
}"#
    );
  }

  #[test]
  fn config_add_should_not_warn_about_other_deprecated_plugins_in_config() {
    let environment = get_setup_env(SetupEnvOptions {
      config_has_wasm: true,
      config_has_wasm_checksum: false,
      config_has_process: false,
      remote_has_wasm_checksum: false,
      remote_has_process_checksum: false,
    });
    // the plugin already in the config is deprecated, but it's not the one being added
    environment.add_remote_file_bytes(
      "https://plugins.dprint.dev/dprint/test-plugin/latest.json",
      json!({
        "schemaVersion": 1,
        "url": "https://plugins.dprint.dev/test-plugin.wasm",
        "version": "0.2.0",
        "deprecated": "Use other-plugin instead.",
      })
      .to_string()
      .into_bytes(),
    );
    run_test_cli(vec!["add", "test-process-plugin"], &environment).unwrap();
    assert!(environment.take_stderr_messages().is_empty());
    assert_eq!(
      environment.read_file("./dprint.json").unwrap(),
      r#"{
  "plugins": [
    "https://plugins.dprint.dev/test-plugin-0.1.0.wasm",
    "https://plugins.dprint.dev/test-plugin-3.json"
  ]
}"#
    );
  }

  #[test]
  fn config_add_checksum_named_wasm_plugin() {
    // `--checksum` makes a named wasm add carry the registry's checksum,
    // which is otherwise omitted for wasm plugins.
    let environment = get_setup_env(SetupEnvOptions {
      config_has_wasm: false,
      config_has_wasm_checksum: false,
      config_has_process: false,
      remote_has_wasm_checksum: true,
      remote_has_process_checksum: false,
    });
    run_test_cli(vec!["config", "add", "--checksum", "test-plugin"], &environment).unwrap();
    let expected = format!("https://plugins.dprint.dev/test-plugin.wasm@{}", get_test_wasm_plugin_checksum());
    let dprint_json = environment.read_file("./dprint.json").unwrap();
    assert!(dprint_json.contains(&expected), "got: {dprint_json}");
    let _ = environment.take_stderr_messages();
  }

  #[test]
  fn config_add_global() {
    let new_wasm_url = "https://plugins.dprint.dev/test-plugin.wasm".to_string();
    let environment = get_setup_env(SetupEnvOptions {
      config_has_wasm: false,
      config_has_wasm_checksum: false,
      config_has_process: false,
      remote_has_wasm_checksum: false,
      remote_has_process_checksum: false,
    });
    // Create a global config file
    environment.mk_dir_all("/config/dprint").unwrap();
    environment
      .write_file(
        "/config/dprint/dprint.json",
        r#"{
  "plugins": [
  ]
}"#,
      )
      .unwrap();

    // Test adding a plugin by name to the global config
    run_test_cli(vec!["config", "add", "--global", "test-plugin"], &environment).unwrap();

    let expected_text = format!(
      r#"{{
  "plugins": [
    "{}"
  ]
}}"#,
      new_wasm_url
    );
    assert_eq!(environment.read_file("/config/dprint/dprint.json").unwrap(), expected_text);
  }

  #[test]
  fn config_update_global() {
    let old_wasm_url = "https://plugins.dprint.dev/test-plugin-0.1.0.wasm".to_string();
    let new_wasm_url = "https://plugins.dprint.dev/test-plugin.wasm".to_string();
    let environment = get_setup_env(SetupEnvOptions {
      config_has_wasm: true,
      config_has_wasm_checksum: false,
      config_has_process: false,
      remote_has_wasm_checksum: false,
      remote_has_process_checksum: false,
    });
    // Create a global config file with an old plugin version
    environment.mk_dir_all("/config/dprint").unwrap();
    environment
      .write_file(
        "/config/dprint/dprint.json",
        &format!(
          r#"{{
  "plugins": [
    "{}"
  ]
}}"#,
          old_wasm_url
        ),
      )
      .unwrap();

    // Test updating the plugin in the global config
    run_test_cli(vec!["config", "update", "--global"], &environment).unwrap();

    assert_eq!(
      environment.take_stderr_messages(),
      vec![
        "Updating test-plugin 0.1.0 to 0.2.0...".to_string(),
        "Compiling https://plugins.dprint.dev/test-plugin.wasm".to_string(),
      ]
    );

    let expected_text = format!(
      r#"{{
  "plugins": [
    "{}"
  ]
}}"#,
      new_wasm_url
    );
    assert_eq!(environment.read_file("/config/dprint/dprint.json").unwrap(), expected_text);
  }

  #[test]
  fn config_update_should_always_upgrade_to_latest_plugins() {
    let new_wasm_url = "https://plugins.dprint.dev/test-plugin.wasm".to_string();
    // test all the process plugin combinations
    let new_ps_url = "https://plugins.dprint.dev/test-plugin-3.json".to_string();
    let new_ps_url_with_checksum = format!("{}@{}", new_ps_url, NEW_PROCESS_PLUGIN_FILE.checksum());
    test_update(TestUpdateOptions {
      config_has_wasm: false,
      config_has_wasm_checksum: false,
      config_has_process: true,
      remote_has_wasm_checksum: true,
      remote_has_process_checksum: true,
      confirm_results: Vec::new(),
      expected_logs: vec![
        "Updating test-process-plugin 0.1.0 to 0.3.0...".to_string(),
        "Extracting zip for test-process-plugin".to_string(),
      ],
      expected_urls: vec![new_ps_url_with_checksum.clone()],
      always_update: true,
      on_error: None,
      exit_code: 0,
    });
    test_update(TestUpdateOptions {
      config_has_wasm: false,
      config_has_wasm_checksum: false,
      config_has_process: true,
      remote_has_wasm_checksum: false,
      remote_has_process_checksum: false,
      confirm_results: Vec::new(),
      expected_logs: vec!["Updating test-process-plugin 0.1.0 to 0.3.0...".to_string()],
      expected_urls: vec![new_ps_url.clone()],
      always_update: true,
      on_error: Some(Box::new(|text| {
        assert_contains!(
          text,
          "Error resolving plugin https://plugins.dprint.dev/test-plugin-3.json: The plugin must have a checksum specified for security reasons since it is not a Wasm plugin."
        );
      })),
      exit_code: 12,
    });
    test_update(TestUpdateOptions {
      config_has_wasm: false,
      config_has_wasm_checksum: false,
      config_has_process: true,
      remote_has_wasm_checksum: false,
      remote_has_process_checksum: true,
      confirm_results: Vec::new(),
      expected_logs: vec![
        "Updating test-process-plugin 0.1.0 to 0.3.0...".to_string(),
        "Extracting zip for test-process-plugin".to_string(),
      ],
      expected_urls: vec![new_ps_url_with_checksum.clone()],
      always_update: true,
      on_error: None,
      exit_code: 0,
    });

    test_update(TestUpdateOptions {
      config_has_wasm: true,
      config_has_wasm_checksum: false,
      config_has_process: true,
      remote_has_wasm_checksum: false,
      remote_has_process_checksum: true,
      confirm_results: Vec::new(),
      expected_logs: vec![
        "Updating test-plugin 0.1.0 to 0.2.0...".to_string(),
        "Updating test-process-plugin 0.1.0 to 0.3.0...".to_string(),
        "Compiling https://plugins.dprint.dev/test-plugin.wasm".to_string(),
        "Extracting zip for test-process-plugin".to_string(),
      ],
      expected_urls: vec![new_wasm_url.clone(), new_ps_url_with_checksum.clone()],
      always_update: true,
      on_error: None,
      exit_code: 0,
    });
  }

  #[test]
  fn config_update_should_upgrade_to_latest_plugins() {
    let new_wasm_url = "https://plugins.dprint.dev/test-plugin.wasm".to_string();
    let new_wasm_url_with_checksum = format!("{}@{}", new_wasm_url, get_test_wasm_plugin_checksum());
    let updating_message = "Updating test-plugin 0.1.0 to 0.2.0...".to_string();
    let compiling_message = "Compiling https://plugins.dprint.dev/test-plugin.wasm".to_string();

    // test all the wasm combinations
    test_update(TestUpdateOptions {
      config_has_wasm: true,
      config_has_wasm_checksum: true,
      config_has_process: false,
      remote_has_wasm_checksum: true,
      remote_has_process_checksum: true,
      confirm_results: Vec::new(),
      expected_logs: vec![updating_message.clone(), compiling_message.clone()],
      expected_urls: vec![new_wasm_url_with_checksum.clone()],
      always_update: false,
      on_error: None,
      exit_code: 0,
    });
    test_update(TestUpdateOptions {
      config_has_wasm: true,
      config_has_wasm_checksum: true,
      config_has_process: false,
      remote_has_wasm_checksum: false,
      remote_has_process_checksum: true,
      confirm_results: Vec::new(),
      expected_logs: vec![updating_message.clone(), compiling_message.clone()],
      expected_urls: vec![new_wasm_url.clone()],
      always_update: false,
      on_error: None,
      exit_code: 0,
    });
    test_update(TestUpdateOptions {
      config_has_wasm: true,
      config_has_wasm_checksum: false,
      config_has_process: false,
      remote_has_wasm_checksum: true,
      remote_has_process_checksum: true,
      confirm_results: Vec::new(),
      expected_logs: vec![updating_message.clone(), compiling_message.clone()],
      expected_urls: vec![new_wasm_url.clone()],
      always_update: false,
      on_error: None,
      exit_code: 0,
    });
    test_update(TestUpdateOptions {
      config_has_wasm: true,
      config_has_wasm_checksum: false,
      config_has_process: false,
      remote_has_wasm_checksum: false,
      remote_has_process_checksum: true,
      confirm_results: Vec::new(),
      expected_logs: vec![updating_message.clone(), compiling_message.clone()],
      expected_urls: vec![new_wasm_url.clone()],
      always_update: false,
      on_error: None,
      exit_code: 0,
    });

    // test all the process plugin combinations
    let old_ps_checksum = TestProcessPluginFile::default().checksum();
    let old_ps_url = format!("https://plugins.dprint.dev/test-process.json@{}", old_ps_checksum);
    let new_ps_url = "https://plugins.dprint.dev/test-plugin-3.json".to_string();
    let new_ps_url_with_checksum = format!("{}@{}", new_ps_url, NEW_PROCESS_PLUGIN_FILE.checksum());
    test_update(TestUpdateOptions {
      config_has_wasm: false,
      config_has_wasm_checksum: false,
      config_has_process: true,
      remote_has_wasm_checksum: true,
      remote_has_process_checksum: true,
      confirm_results: vec![Ok(Some(true))],
      expected_logs: vec![
        format!("The process plugin test-process-plugin 0.1.0 has a new url: {}", new_ps_url_with_checksum),
        "Do you want to update it? Y".to_string(),
        "Updating test-process-plugin 0.1.0 to 0.3.0...".to_string(),
        "Extracting zip for test-process-plugin".to_string(),
      ],
      expected_urls: vec![new_ps_url_with_checksum.clone()],
      always_update: false,
      on_error: None,
      exit_code: 0,
    });
    test_update(TestUpdateOptions {
      config_has_wasm: false,
      config_has_wasm_checksum: false,
      config_has_process: true,
      remote_has_wasm_checksum: false,
      remote_has_process_checksum: false,
      confirm_results: vec![Ok(Some(true))],
      expected_logs: vec![
        format!("The process plugin test-process-plugin 0.1.0 has a new url: {}", new_ps_url),
        "Do you want to update it? Y".to_string(),
        "Updating test-process-plugin 0.1.0 to 0.3.0...".to_string(),
      ],
      expected_urls: vec![new_ps_url.clone()],
      always_update: false,
      on_error: Some(Box::new(|text| {
        assert_contains!(
          text,
          "Error resolving plugin https://plugins.dprint.dev/test-plugin-3.json: The plugin must have a checksum specified for security reasons since it is not a Wasm plugin."
        );
      })),
      exit_code: 12,
    });
    test_update(TestUpdateOptions {
      config_has_wasm: false,
      config_has_wasm_checksum: false,
      config_has_process: true,
      remote_has_wasm_checksum: false,
      remote_has_process_checksum: false,
      confirm_results: vec![Ok(None)],
      expected_logs: vec![
        format!("The process plugin test-process-plugin 0.1.0 has a new url: {}", new_ps_url),
        "Do you want to update it? N".to_string(),
      ],
      expected_urls: vec![old_ps_url.clone()],
      always_update: false,
      on_error: None,
      exit_code: 0,
    });

    // testing both in config, but only updating one
    test_update(TestUpdateOptions {
      config_has_wasm: true,
      config_has_wasm_checksum: false,
      config_has_process: true,
      remote_has_wasm_checksum: false,
      remote_has_process_checksum: true,
      confirm_results: vec![Ok(Some(false))],
      expected_logs: vec![
        "Updating test-plugin 0.1.0 to 0.2.0...".to_string(),
        format!("The process plugin test-process-plugin 0.1.0 has a new url: {}", new_ps_url_with_checksum),
        "Do you want to update it? N".to_string(),
        "Compiling https://plugins.dprint.dev/test-plugin.wasm".to_string(),
      ],
      expected_urls: vec![new_wasm_url.clone(), old_ps_url.clone()],
      always_update: false,
      on_error: None,
      exit_code: 0,
    });
  }

  #[test]
  fn config_update_plugin_config() {
    let mut builder = get_setup_builder(SetupEnvOptions {
      config_has_wasm: true,
      config_has_wasm_checksum: false,
      config_has_process: true,
      remote_has_wasm_checksum: false,
      remote_has_process_checksum: true,
    });
    builder.with_default_config(|config| {
      config.add_config_section(
        "testProcessPlugin",
        r#"{
  "should_add": {
  },
  "should_set": "other",
  "should_remove": {},
  "should_set_past_version": ""
}"#,
      );
      config.add_config_section(
        "test-plugin",
        r#"{
  "should_add": {
  },
  "should_set": "other",
  "should_remove": {},
  "should_set_past_version": ""
}"#,
      );
    });
    builder.with_local_config("/sub_folder/dprint.json", |config| {
      config
        .add_remote_process_plugin()
        .add_remote_wasm_plugin_0_1_0()
        .add_config_section(
          "testProcessPlugin",
          r#"{
  "should_set": "asdf"
}"#,
        )
        .add_config_section(
          "test-plugin",
          r#"{
  "should_set": "asdf"
}"#,
        );
    });
    let environment = builder.initialize().build();
    run_test_cli(vec!["config", "update", "--yes", "--recursive"], &environment).unwrap();
    assert_eq!(
      environment.take_stderr_messages(),
      vec![
        "Updating test-plugin 0.1.0 to 0.2.0...".to_string(),
        "Updating test-process-plugin 0.1.0 to 0.3.0...".to_string(),
        "Updating test-process-plugin 0.1.0 in /sub_folder/dprint.json to 0.3.0...".to_string(),
        "Updating test-plugin 0.1.0 in /sub_folder/dprint.json to 0.2.0...".to_string(),
        "Compiling https://plugins.dprint.dev/test-plugin.wasm".to_string(),
        "Extracting zip for test-process-plugin".to_string()
      ]
    );
    assert_eq!(
      environment.read_file("./dprint.json").unwrap(),
      format!(
        r#"{{
  "testProcessPlugin": {{
    "should_add": "new_value",
    "should_set": "new_value",
    "should_set_past_version": "0.1.0",
    "new_prop1": ["new_value"],
    "new_prop2": {{
      "new_prop": "new_value"
    }}
  }},
  "test-plugin": {{
    "should_add": "new_value_wasm",
    "should_set": "new_value_wasm",
    "should_set_past_version": "0.1.0",
    "new_prop1": ["new_value_wasm"],
    "new_prop2": {{
      "new_prop": "new_value_wasm"
    }}
  }},
  "plugins": [
    "https://plugins.dprint.dev/test-plugin.wasm",
    "https://plugins.dprint.dev/test-plugin-3.json@{}"
  ]
}}"#,
        NEW_PROCESS_PLUGIN_FILE.checksum()
      )
    );
    assert_eq!(
      environment.read_file("./sub_folder/dprint.json").unwrap(),
      format!(
        r#"{{
  "testProcessPlugin": {{
    "should_set": "new_value"
  }},
  "test-plugin": {{
    "should_set": "new_value_wasm"
  }},
  "plugins": [
    "https://plugins.dprint.dev/test-plugin-3.json@{}",
    "https://plugins.dprint.dev/test-plugin.wasm"
  ]
}}"#,
        NEW_PROCESS_PLUGIN_FILE.checksum()
      )
    );
  }

  #[test]
  fn config_update_default_non_recursive() {
    let mut builder = get_setup_builder(SetupEnvOptions {
      config_has_wasm: true,
      config_has_wasm_checksum: false,
      config_has_process: true,
      remote_has_wasm_checksum: false,
      remote_has_process_checksum: true,
    });
    builder.with_default_config(|config| {
      config.add_config_section(
        "testProcessPlugin",
        r#"{
  "should_add": {
  },
  "should_set": "other",
  "should_remove": {},
  "should_set_past_version": ""
}"#,
      );
      config.add_config_section(
        "test-plugin",
        r#"{
  "should_add": {
  },
  "should_set": "other",
  "should_remove": {},
  "should_set_past_version": ""
}"#,
      );
    });
    builder.with_local_config("/sub_folder/dprint.json", |config| {
      config
        .add_remote_process_plugin()
        .add_remote_wasm_plugin_0_1_0()
        .add_config_section(
          "testProcessPlugin",
          r#"{
  "should_set": "asdf"
}"#,
        )
        .add_config_section(
          "test-plugin",
          r#"{
  "should_set": "asdf"
}"#,
        );
    });
    let environment = builder.initialize().build();
    // Without --recursive, should only update the root config
    run_test_cli(vec!["config", "update", "--yes"], &environment).unwrap();
    assert_eq!(
      environment.take_stderr_messages(),
      vec![
        "Updating test-plugin 0.1.0 to 0.2.0...".to_string(),
        "Updating test-process-plugin 0.1.0 to 0.3.0...".to_string(),
        "Compiling https://plugins.dprint.dev/test-plugin.wasm".to_string(),
        "Extracting zip for test-process-plugin".to_string()
      ]
    );
    // Verify the root config was updated
    assert_eq!(
      environment.read_file("./dprint.json").unwrap(),
      format!(
        r#"{{
  "testProcessPlugin": {{
    "should_add": "new_value",
    "should_set": "new_value",
    "should_set_past_version": "0.1.0",
    "new_prop1": ["new_value"],
    "new_prop2": {{
      "new_prop": "new_value"
    }}
  }},
  "test-plugin": {{
    "should_add": "new_value_wasm",
    "should_set": "new_value_wasm",
    "should_set_past_version": "0.1.0",
    "new_prop1": ["new_value_wasm"],
    "new_prop2": {{
      "new_prop": "new_value_wasm"
    }}
  }},
  "plugins": [
    "https://plugins.dprint.dev/test-plugin.wasm",
    "https://plugins.dprint.dev/test-plugin-3.json@{}"
  ]
}}"#,
        NEW_PROCESS_PLUGIN_FILE.checksum()
      )
    );
    // Verify the sub_folder config was NOT updated (should still have old URLs)
    let old_ps_checksum = TestProcessPluginFile::default().checksum();
    assert_eq!(
      environment.read_file("./sub_folder/dprint.json").unwrap(),
      format!(
        r#"{{
  "testProcessPlugin": {{
    "should_set": "asdf"
  }},
  "test-plugin": {{
    "should_set": "asdf"
  }},
  "plugins": [
    "https://plugins.dprint.dev/test-process.json@{}",
    "https://plugins.dprint.dev/test-plugin-0.1.0.wasm"
  ]
}}"#,
        old_ps_checksum
      )
    );
  }

  #[test]
  fn config_update_dry_run_does_not_modify_files() {
    let mut builder = get_setup_builder(SetupEnvOptions {
      config_has_wasm: true,
      config_has_wasm_checksum: false,
      config_has_process: true,
      remote_has_wasm_checksum: false,
      remote_has_process_checksum: true,
    });
    builder.with_default_config(|config| {
      config.add_config_section(
        "testProcessPlugin",
        r#"{
  "should_add": {
  },
  "should_set": "other",
  "should_remove": {},
  "should_set_past_version": ""
}"#,
      );
      config.add_config_section(
        "test-plugin",
        r#"{
  "should_add": {
  },
  "should_set": "other",
  "should_remove": {},
  "should_set_past_version": ""
}"#,
      );
    });
    builder.with_local_config("/sub_folder/dprint.json", |config| {
      config
        .add_remote_process_plugin()
        .add_remote_wasm_plugin_0_1_0()
        .add_config_section(
          "testProcessPlugin",
          r#"{
  "should_set": "asdf"
}"#,
        )
        .add_config_section(
          "test-plugin",
          r#"{
  "should_set": "asdf"
}"#,
        );
    });
    let environment = builder.initialize().build();

    let root_before = environment.read_file("./dprint.json").unwrap();
    let sub_before = environment.read_file("./sub_folder/dprint.json").unwrap();

    run_test_cli(vec!["config", "update", "--recursive", "--dry-run"], &environment).unwrap();

    // it should report what would change, but make no edits to the files
    assert_eq!(
      environment.take_stderr_messages(),
      vec![
        format!("Would update {} 0.1.0 to 0.2.0.", colors::bold("test-plugin")),
        format!("Would update {} 0.1.0 to 0.3.0.", colors::bold("test-process-plugin")),
        format!(
          "Would update {} 0.1.0 in /sub_folder/dprint.json to 0.3.0.",
          colors::bold("test-process-plugin")
        ),
        format!("Would update {} 0.1.0 in /sub_folder/dprint.json to 0.2.0.", colors::bold("test-plugin")),
        "Compiling https://plugins.dprint.dev/test-plugin.wasm".to_string(),
        "Extracting zip for test-process-plugin".to_string(),
        format!("\n{}", colors::gray("This was a dry run. No files were changed.")),
      ]
    );

    // the preview output shows the would-be config (with migrated sections and bumped plugin urls)
    let stdout = environment.take_stdout_messages().join("\n");
    assert_contains!(stdout, &colors::bold("/dprint.json would be updated to:").to_string());
    assert_contains!(stdout, "\"should_add\": \"new_value\"");
    assert_contains!(stdout, "\"should_add\": \"new_value_wasm\"");
    assert_contains!(stdout, "https://plugins.dprint.dev/test-plugin.wasm");
    assert_contains!(
      stdout,
      &format!("https://plugins.dprint.dev/test-plugin-3.json@{}", NEW_PROCESS_PLUGIN_FILE.checksum())
    );

    // the files on disk must be untouched
    assert_eq!(environment.read_file("./dprint.json").unwrap(), root_before);
    assert_eq!(environment.read_file("./sub_folder/dprint.json").unwrap(), sub_before);
  }

  struct TestUpdateOptions {
    config_has_wasm: bool,
    config_has_wasm_checksum: bool,
    config_has_process: bool,
    remote_has_wasm_checksum: bool,
    remote_has_process_checksum: bool,
    confirm_results: Vec<Result<Option<bool>, PromptError>>,
    expected_logs: Vec<String>,
    expected_urls: Vec<String>,
    always_update: bool,
    on_error: Option<Box<dyn FnOnce(&str)>>,
    exit_code: i32,
  }

  #[track_caller]
  fn test_update(options: TestUpdateOptions) {
    let expected_logs = options.expected_logs.clone();
    let expected_urls = options.expected_urls.clone();
    let environment = get_setup_env(SetupEnvOptions {
      config_has_wasm: options.config_has_wasm,
      config_has_wasm_checksum: options.config_has_wasm_checksum,
      config_has_process: options.config_has_process,
      remote_has_wasm_checksum: options.remote_has_wasm_checksum,
      remote_has_process_checksum: options.remote_has_process_checksum,
    });
    environment.set_confirm_results(options.confirm_results);

    let result = run_test_cli(
      if options.always_update {
        vec!["config", "update", "--yes"]
      } else {
        vec!["config", "update"]
      },
      &environment,
    );
    if let Err(err) = result {
      let on_error = match options.on_error {
        Some(on_error) => on_error,
        None => panic!("{:#}", err),
      };
      (on_error)(&err.to_string());
      err.assert_exit_code(options.exit_code);
    } else {
      assert_eq!(options.on_error.is_some(), false);
      assert_eq!(options.exit_code, 0);
    }
    assert_eq!(environment.take_stderr_messages(), expected_logs);

    let expected_text = format!(
      r#"{{
  "plugins": [
{}
  ]
}}"#,
      expected_urls.into_iter().map(|u| format!("    \"{}\"", u)).collect::<Vec<_>>().join(",\n")
    );
    assert_eq!(environment.read_file("./dprint.json").unwrap(), expected_text);
  }

  static OLD_PROCESS_PLUGIN_FILE: Lazy<TestProcessPluginFile> = Lazy::new(|| TestProcessPluginFileBuilder::default().version("0.1.0").build());
  static NEW_PROCESS_PLUGIN_FILE: Lazy<TestProcessPluginFile> = Lazy::new(|| TestProcessPluginFileBuilder::default().version("0.3.0").build());

  #[derive(Debug)]
  struct SetupEnvOptions {
    config_has_wasm: bool,
    config_has_wasm_checksum: bool,
    config_has_process: bool,
    remote_has_wasm_checksum: bool,
    remote_has_process_checksum: bool,
  }

  fn get_setup_env(opts: SetupEnvOptions) -> TestEnvironment {
    get_setup_builder(opts).initialize().build()
  }

  fn get_setup_builder(opts: SetupEnvOptions) -> TestEnvironmentBuilder {
    let mut builder = TestEnvironmentBuilder::new();

    if opts.config_has_wasm {
      builder.add_remote_wasm_plugin();
      builder.add_remote_wasm_0_1_0_plugin();
    }
    if opts.config_has_process {
      builder.add_remote_process_plugin();
      builder.add_remote_process_plugin_at_url("https://plugins.dprint.dev/test-plugin-3.json", &*NEW_PROCESS_PLUGIN_FILE);
    }

    builder
      .with_info_file(|info| {
        info.add_plugin(TestInfoFilePlugin {
          name: "test-plugin".to_string(),
          version: "0.2.0".to_string(),
          url: "https://plugins.dprint.dev/test-plugin.wasm".to_string(),
          config_key: Some("test-plugin".to_string()),
          checksum: if opts.remote_has_wasm_checksum {
            Some(get_test_wasm_plugin_checksum())
          } else {
            None
          },
          ..Default::default()
        });

        info.add_plugin(TestInfoFilePlugin {
          name: "test-process-plugin".to_string(),
          version: "0.3.0".to_string(),
          url: "https://plugins.dprint.dev/test-plugin-3.json".to_string(),
          config_key: Some("test-process-plugin".to_string()),
          checksum: if opts.remote_has_process_checksum {
            Some(NEW_PROCESS_PLUGIN_FILE.checksum())
          } else {
            None
          },
          ..Default::default()
        });
      })
      .with_default_config(|config| {
        config.ensure_plugins_section();
        if opts.config_has_wasm {
          if opts.config_has_wasm_checksum {
            config.add_remote_wasm_plugin_0_1_0_with_checksum();
          } else {
            config.add_remote_wasm_plugin_0_1_0();
          }
        }
        if opts.config_has_process {
          // this will add it with the checksum
          // Don't bother testing this without a checksum because it won't resolve the plugin
          config.add_remote_process_plugin();
        }
      })
      .add_remote_file(
        "https://plugins.dprint.dev/dprint/test-plugin/latest.json",
        &json!({
          "schemaVersion": 1,
          "url": "https://plugins.dprint.dev/test-plugin.wasm",
          "version": "0.2.0",
          "checksum": if opts.remote_has_wasm_checksum { Some(get_test_wasm_plugin_checksum()) } else { None },
        })
        .to_string(),
      )
      .add_remote_file(
        "https://plugins.dprint.dev/dprint/test-process-plugin/latest.json",
        &json!({
          "schemaVersion": 1,
          "url": "https://plugins.dprint.dev/test-plugin-3.json",
          "version": "0.3.0",
          "checksum": if opts.remote_has_process_checksum { Some(NEW_PROCESS_PLUGIN_FILE.checksum()) } else { None },
        })
        .to_string(),
      );
    builder
  }

  #[test]
  fn config_update_should_not_upgrade_when_at_latest_plugins() {
    let environment = TestEnvironmentBuilder::new()
      .add_remote_wasm_plugin()
      .with_info_file(|_| {})
      .with_default_config(|config| {
        config.add_remote_wasm_plugin();
      })
      .add_remote_file(
        "https://plugins.dprint.dev/dprint/test-plugin/latest.json",
        &json!({
          "schemaVersion": 1,
          "url": "https://plugins.dprint.dev/test-plugin.wasm",
          "version": "0.2.0"
        })
        .to_string(),
      )
      .initialize()
      .build();
    run_test_cli(vec!["config", "update"], &environment).unwrap();
    // should be empty because nothing to upgrade
    assert!(environment.take_stderr_messages().is_empty());
  }

  #[test]
  fn config_update_should_warn_when_plugin_deprecated() {
    let environment = TestEnvironmentBuilder::new()
      .add_remote_wasm_plugin()
      .with_info_file(|_| {})
      .with_default_config(|config| {
        config.add_remote_wasm_plugin();
      })
      .add_remote_file(
        "https://plugins.dprint.dev/dprint/test-plugin/latest.json",
        &json!({
          "schemaVersion": 1,
          "url": "https://plugins.dprint.dev/test-plugin.wasm",
          "version": "0.2.0",
          "deprecated": "Use other-plugin instead."
        })
        .to_string(),
      )
      .initialize()
      .build();
    run_test_cli(vec!["config", "update"], &environment).unwrap();
    // warns even though the plugin is already at its latest version
    assert_eq!(
      environment.take_stderr_messages(),
      vec!["Plugin test-plugin is deprecated: Use other-plugin instead.".to_string()]
    );
  }

  #[test]
  fn config_update_should_handle_wasm_to_process_plugin() {
    let environment = TestEnvironmentBuilder::new()
      .add_remote_wasm_plugin()
      .add_remote_wasm_0_1_0_plugin()
      .with_info_file(|_| {})
      .with_default_config(|config| {
        config.add_remote_wasm_plugin_0_1_0();
      })
      .add_remote_file(
        "https://plugins.dprint.dev/dprint/test-plugin/latest.json",
        &json!({
          "schemaVersion": 1,
          "url": "https://plugins.dprint.dev/test-plugin.json",
          "version": "0.2.0",
          "checksum": "checksum",
        })
        .to_string(),
      )
      .initialize()
      .build();
    environment.set_confirm_results(vec![Ok(None)]);
    run_test_cli(vec!["config", "update"], &environment).unwrap();
    assert_eq!(
      environment.take_stderr_messages(),
      vec![
        "The process plugin test-plugin 0.1.0 has a new url: https://plugins.dprint.dev/test-plugin.json@checksum",
        "Do you want to update it? N"
      ]
    );
  }

  #[test]
  fn should_output_resolved_config() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_and_process_plugin().build();
    run_test_cli(vec!["output-resolved-config"], &environment).unwrap();
    assert_eq!(
      environment.take_stdout_messages(),
      vec![concat!(
        "{\n",
        "  \"test-plugin\": {\n",
        "    \"ending\": \"formatted\",\n",
        "    \"lineWidth\": 120\n",
        "  },\n",
        "  \"testProcessPlugin\": {\n",
        "    \"ending\": \"formatted_process\",\n",
        "    \"lineWidth\": 120\n",
        "  }\n",
        "}",
      )]
    );
  }

  #[test]
  fn should_output_resolved_config_for_file_path() {
    // the wasm plugin formats `.txt`, the process plugin formats `.txt_ps` —
    // passing a file path limits the output to the plugin that handles it
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_and_process_plugin().build();
    run_test_cli(vec!["resolved-config", "--file", "file.txt"], &environment).unwrap();
    assert_eq!(
      environment.take_stdout_messages(),
      vec![concat!(
        "{\n",
        "  \"test-plugin\": {\n",
        "    \"ending\": \"formatted\",\n",
        "    \"lineWidth\": 120\n",
        "  }\n",
        "}",
      )]
    );

    run_test_cli(vec!["resolved-config", "--file", "file.txt_ps"], &environment).unwrap();
    assert_eq!(
      environment.take_stdout_messages(),
      vec![concat!(
        "{\n",
        "  \"testProcessPlugin\": {\n",
        "    \"ending\": \"formatted_process\",\n",
        "    \"lineWidth\": 120\n",
        "  }\n",
        "}",
      )]
    );
  }

  #[test]
  fn should_install_plugins() {
    let environment = TestEnvironmentBuilder::new()
      .add_remote_wasm_plugin()
      .add_remote_process_plugin()
      .with_default_config(|config| {
        config.add_remote_wasm_plugin().add_remote_process_plugin();
      })
      .build();
    run_test_cli(vec!["install"], &environment).unwrap();
    assert_eq!(
      environment.take_stdout_messages(),
      vec!["Installed test-plugin 0.2.0", "Installed test-process-plugin 0.1.0"]
    );
    let mut stderr_messages = environment.take_stderr_messages();
    stderr_messages.sort();
    assert_eq!(
      stderr_messages,
      vec![
        "Compiling https://plugins.dprint.dev/test-plugin.wasm",
        "Extracting zip for test-process-plugin"
      ]
    );

    // already set up, so nothing is downloaded or compiled
    run_test_cli(vec!["config", "install"], &environment).unwrap();
    assert_eq!(
      environment.take_stdout_messages(),
      vec![
        colors::gray("Already installed test-plugin 0.2.0").to_string(),
        colors::gray("Already installed test-process-plugin 0.1.0").to_string()
      ]
    );
    assert_eq!(environment.take_stderr_messages(), Vec::<String>::new());

    // and formatting uses what was installed
    environment.write_file("/file.txt", "text").unwrap();
    environment.write_file("/file.txt_ps", "text").unwrap();
    run_test_cli(vec!["fmt", "/file.txt", "/file.txt_ps"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec![crate::test_helpers::get_plural_formatted_text(2)]);
    assert_eq!(environment.take_stderr_messages(), Vec::<String>::new());
    for url in [
      "https://plugins.dprint.dev/test-plugin.wasm",
      "https://plugins.dprint.dev/test-process.json",
      "https://github.com/dprint/test-process-plugin/releases/0.1.0/test-process-plugin.zip",
    ] {
      assert_eq!(environment.remote_file_request_count(url), 1, "{}", url);
    }
  }

  #[test]
  fn should_install_plugins_in_global_config_when_no_local_config() {
    // the config file is found the same way as `dprint add`
    let environment = TestEnvironmentBuilder::new()
      .add_remote_wasm_plugin()
      .add_remote_process_plugin()
      .with_global_config(|config| {
        config.add_remote_process_plugin();
      })
      .build();
    run_test_cli(vec!["install"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec!["Installed test-process-plugin 0.1.0"]);
    assert_eq!(environment.take_stderr_messages(), vec!["Extracting zip for test-process-plugin"]);

    run_test_cli(vec!["install", "https://plugins.dprint.dev/test-plugin.wasm"], &environment).unwrap();
    assert_contains!(
      environment.read_file("/global-config/dprint.json").unwrap(),
      "\"https://plugins.dprint.dev/test-plugin.wasm\""
    );
    assert_eq!(
      environment.take_stdout_messages(),
      vec![
        colors::gray("Already installed test-process-plugin 0.1.0").to_string(),
        "Installed test-plugin 0.2.0".to_string()
      ]
    );
    assert_eq!(
      environment.take_stderr_messages(),
      vec!["Compiling https://plugins.dprint.dev/test-plugin.wasm"]
    );
  }

  #[test]
  fn should_install_plugins_inherited_from_ancestor_config() {
    let environment = TestEnvironmentBuilder::new()
      .add_remote_wasm_plugin()
      .add_remote_process_plugin()
      .with_default_config(|config| {
        config.add_remote_wasm_plugin();
      })
      .with_local_config("/sub_dir/dprint.json", |config| {
        config.set_inherit(true).add_remote_process_plugin();
      })
      .set_cwd("/sub_dir")
      .build();
    run_test_cli(vec!["install"], &environment).unwrap();
    assert_eq!(
      environment.take_stdout_messages(),
      vec!["Installed test-process-plugin 0.1.0", "Installed test-plugin 0.2.0"]
    );
    assert_eq!(
      environment.take_stderr_messages(),
      vec![
        "Extracting zip for test-process-plugin",
        "Compiling https://plugins.dprint.dev/test-plugin.wasm"
      ]
    );
  }

  #[test]
  fn should_error_installing_plugin_that_fails_to_resolve() {
    let environment = TestEnvironmentBuilder::new()
      .add_remote_wasm_plugin()
      .with_default_config(|config| {
        config.add_remote_wasm_plugin_with_checksum("asdf");
      })
      .build();
    let err = run_test_cli(vec!["install"], &environment).err().unwrap();
    err.assert_exit_code(12);
    assert_contains!(err.to_string(), "Error resolving plugin https://plugins.dprint.dev/test-plugin.wasm");
    assert_eq!(environment.take_stdout_messages(), Vec::<String>::new());
  }

  #[test]
  fn should_install_plugins_in_global_config() {
    let environment = TestEnvironmentBuilder::new()
      .add_remote_wasm_plugin()
      .add_remote_process_plugin()
      .with_default_config(|config| {
        config.add_remote_process_plugin();
      })
      .with_global_config(|config| {
        config.add_remote_wasm_plugin();
      })
      .build();
    run_test_cli(vec!["install", "-g"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec!["Installed test-plugin 0.2.0"]);
    assert_eq!(
      environment.take_stderr_messages(),
      vec!["Compiling https://plugins.dprint.dev/test-plugin.wasm"]
    );
  }

  #[test]
  fn should_install_plugins_in_descendant_configs_when_recursive() {
    let environment = TestEnvironmentBuilder::new()
      .add_remote_wasm_plugin()
      .add_remote_process_plugin()
      .with_default_config(|config| {
        config.add_remote_wasm_plugin();
      })
      .with_local_config("/sub/dprint.json", |config| {
        config.add_remote_process_plugin();
      })
      .build();
    // only the main config file by default
    run_test_cli(vec!["install"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec!["Installed test-plugin 0.2.0"]);
    assert_eq!(
      environment.take_stderr_messages(),
      vec!["Compiling https://plugins.dprint.dev/test-plugin.wasm"]
    );

    run_test_cli(vec!["install", "--recursive"], &environment).unwrap();
    assert_eq!(
      environment.take_stdout_messages(),
      vec![
        colors::gray("Already installed test-plugin 0.2.0").to_string(),
        "Installed test-process-plugin 0.1.0".to_string()
      ]
    );
    assert_eq!(environment.take_stderr_messages(), vec!["Extracting zip for test-process-plugin"]);

    run_test_cli(vec!["install", "--recursive"], &environment).unwrap();
    assert_eq!(
      environment.take_stdout_messages(),
      vec![
        colors::gray("Already installed test-plugin 0.2.0").to_string(),
        colors::gray("Already installed test-process-plugin 0.1.0").to_string()
      ]
    );
    assert_eq!(environment.take_stderr_messages(), Vec::<String>::new());
  }

  #[test]
  fn should_install_plugins_arg_instead_of_config_file_plugins() {
    let environment = TestEnvironmentBuilder::new()
      .add_remote_wasm_plugin()
      .add_remote_process_plugin()
      .with_default_config(|config| {
        config.add_remote_process_plugin();
      })
      .build();
    let config_text = environment.read_file("./dprint.json").unwrap();
    run_test_cli(vec!["install", "--plugins", "https://plugins.dprint.dev/test-plugin.wasm"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec!["Installed test-plugin 0.2.0"]);
    assert_eq!(
      environment.take_stderr_messages(),
      vec!["Compiling https://plugins.dprint.dev/test-plugin.wasm"]
    );
    // the config file's plugin is not installed and the config file is left alone
    assert_eq!(environment.remote_file_request_count("https://plugins.dprint.dev/test-process.json"), 0);
    assert_eq!(environment.read_file("./dprint.json").unwrap(), config_text);
  }

  #[test]
  fn should_install_plugins_arg_without_config_file() {
    let environment = TestEnvironmentBuilder::new().add_remote_wasm_plugin().build();
    run_test_cli(vec!["install", "--plugins", "https://plugins.dprint.dev/test-plugin.wasm"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec!["Installed test-plugin 0.2.0"]);
    assert_eq!(
      environment.take_stderr_messages(),
      vec!["Compiling https://plugins.dprint.dev/test-plugin.wasm"]
    );
    // no config file gets created
    assert!(environment.read_file("/dprint.json").is_err());
  }

  #[test]
  fn should_install_plugins_arg_instead_of_config_file_plugins_when_recursive() {
    let environment = TestEnvironmentBuilder::new()
      .add_remote_wasm_plugin()
      .add_remote_process_plugin()
      .with_default_config(|config| {
        config.add_remote_process_plugin();
      })
      .with_local_config("/sub/dprint.json", |config| {
        config.add_remote_process_plugin();
      })
      .build();
    run_test_cli(
      vec!["install", "--recursive", "--plugins", "https://plugins.dprint.dev/test-plugin.wasm"],
      &environment,
    )
    .unwrap();
    // the override applies to the descendant config files as well
    assert_eq!(environment.take_stdout_messages(), vec!["Installed test-plugin 0.2.0"]);
    assert_eq!(
      environment.take_stderr_messages(),
      vec!["Compiling https://plugins.dprint.dev/test-plugin.wasm"]
    );
    assert_eq!(environment.remote_file_request_count("https://plugins.dprint.dev/test-process.json"), 0);
  }

  #[test]
  fn should_add_and_install_plugin_when_install_provided_plugin() {
    let environment = TestEnvironmentBuilder::new()
      .add_remote_wasm_plugin()
      .add_remote_process_plugin()
      .with_default_config(|config| {
        config.add_remote_process_plugin();
      })
      .build();
    let expected_text = environment
      .read_file("./dprint.json")
      .unwrap()
      .replace("\"\n  ]", "\",\n    \"https://plugins.dprint.dev/test-plugin.wasm\"\n  ]");
    run_test_cli(vec!["install", "https://plugins.dprint.dev/test-plugin.wasm"], &environment).unwrap();
    assert_eq!(environment.read_file("./dprint.json").unwrap(), expected_text);
    // installs everything in the config file and not only what was added
    assert_eq!(
      environment.take_stdout_messages(),
      vec!["Installed test-process-plugin 0.1.0", "Installed test-plugin 0.2.0"]
    );
    let mut stderr_messages = environment.take_stderr_messages();
    stderr_messages.sort();
    assert_eq!(
      stderr_messages,
      vec![
        "Compiling https://plugins.dprint.dev/test-plugin.wasm",
        "Extracting zip for test-process-plugin"
      ]
    );
  }

  #[test]
  fn should_handle_no_plugins_to_install() {
    let environment = TestEnvironmentBuilder::new().with_default_config(|_| {}).build();
    run_test_cli(vec!["install"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec!["No plugins to install."]);
  }

  #[test]
  fn should_error_installing_without_config_file() {
    let environment = TestEnvironmentBuilder::new().build();
    let err = run_test_cli(vec!["install"], &environment).err().unwrap();
    err.assert_exit_code(11);
    assert_contains!(err.to_string(), "No config file found at /dprint.json.");
  }

  #[test]
  fn should_output_empty_resolved_config_for_unhandled_file_path() {
    // a file no plugin handles outputs an empty object rather than every plugin
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_and_process_plugin().build();
    run_test_cli(vec!["resolved-config", "--file", "file.unknown_ext"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec!["{}"]);
  }

  #[test]
  fn should_output_resolved_config_for_file_path_with_associations() {
    // associations are additive, so the plugin keeps matching its default `.txt`
    // extension and also matches the associated `.special` files (issues #794, #841)
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_default_config(|c| {
        c.add_remote_wasm_plugin().add_config_section(
          "test-plugin",
          r#"{
            "associations": ["**/*.special"]
          }"#,
        );
      })
      .build();

    let expected_handled = vec![concat!(
      "{\n",
      "  \"test-plugin\": {\n",
      "    \"ending\": \"formatted\",\n",
      "    \"lineWidth\": 120\n",
      "  }\n",
      "}",
    )];

    // a file matching neither the defaults nor the associations is unhandled
    run_test_cli(vec!["resolved-config", "--file", "file.asdf"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec!["{}"]);

    // the plugin still formats its default `.txt` extension
    run_test_cli(vec!["resolved-config", "--file", "file.txt"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), expected_handled.clone());

    // and also the associated `.special` files
    run_test_cli(vec!["resolved-config", "--file", "file.special"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), expected_handled);
  }

  #[test]
  fn should_output_resolved_config_for_file_path_with_shebang() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_default_config(|c| {
        c.add_remote_wasm_plugin().add_config_section(
          "shebangs",
          r##"{
            "#!/bin/sh": "txt"
          }"##,
        );
      })
      .write_file(
        "/scripts/build",
        "#!/bin/sh
text",
      )
      .write_file("/scripts/notes", "text")
      .build();

    // resolved by the shebang line
    run_test_cli(vec!["resolved-config", "--file", "/scripts/build"], &environment).unwrap();
    assert_eq!(
      environment.take_stdout_messages(),
      vec![concat!(
        "{
",
        "  \"test-plugin\": {
",
        "    \"ending\": \"formatted\",
",
        "    \"lineWidth\": 120
",
        "  }
",
        "}",
      )]
    );

    // no shebang, so it's unhandled
    run_test_cli(vec!["resolved-config", "--file", "/scripts/notes"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec!["{}"]);

    // a file that doesn't exist is unhandled too
    run_test_cli(vec!["resolved-config", "--file", "/scripts/missing"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec!["{}"]);
  }

  #[test]
  fn should_output_base_resolved_config_when_overrides_exist() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_default_config(|c| {
        c.add_remote_wasm_plugin().add_config_section(
          "test-plugin",
          r#"{
            "ending": "base",
            "overrides": {
              "files": "**/package.json",
              "ending": "package"
            }
          }"#,
        );
      })
      .build();

    run_test_cli(vec!["output-resolved-config"], &environment).unwrap();
    assert_eq!(
      environment.take_stdout_messages(),
      vec![concat!(
        "{\n",
        "  \"test-plugin\": {\n",
        "    \"ending\": \"base\",\n",
        "    \"lineWidth\": 120\n",
        "  }\n",
        "}",
      )]
    );
  }

  #[test]
  fn should_error_for_override_config_diagnostics() {
    let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_plugin()
      .with_default_config(|c| {
        c.add_remote_wasm_plugin().add_config_section(
          "test-plugin",
          r#"{
            "overrides": {
              "files": "**/package.json",
              "unknownProperty": true
            }
          }"#,
        );
      })
      .build();

    let err = run_test_cli(vec!["output-resolved-config"], &environment).err().unwrap();
    assert_eq!(err.to_string(), "Plugin had 1 diagnostic(s)");
    assert_eq!(
      environment.take_stderr_messages(),
      vec![
        "[test-plugin]: Unknown property in configuration (unknownProperty)",
        "[test-plugin]: Error initializing from configuration file. Had 1 diagnostic(s)."
      ]
    );
  }

  #[test]
  fn should_output_resolved_config_no_plugins() {
    let environment = TestEnvironmentBuilder::new().with_default_config(|_| {}).build();
    run_test_cli(vec!["output-resolved-config"], &environment).unwrap();
    assert_eq!(environment.take_stdout_messages(), vec!["{}"]);
  }

  #[test]
  fn config_edit_should_open_editor_with_local_config() {
    let environment = TestEnvironmentBuilder::new()
      .with_default_config(|config| {
        config.add_includes("**/*.txt");
      })
      .build();
    environment.set_run_command_result(Ok(Some(0)));

    run_test_cli(vec!["config", "edit"], &environment).unwrap();

    let commands = environment.take_run_commands();
    assert_eq!(commands.len(), 1);
    let (args, _) = &commands[0];

    // Should use the default editor (nano on non-Windows)
    #[cfg(not(windows))]
    {
      assert_eq!(args.len(), 2);
      assert_eq!(args[0], "nano");
      assert_eq!(args[1], "/dprint.json");
    }

    #[cfg(windows)]
    {
      assert_eq!(args.len(), 2);
      assert_eq!(args[0], "notepad");
      assert_eq!(args[1], "/dprint.json");
    }
  }

  #[test]
  fn config_edit_should_use_dprint_editor_env_var() {
    let environment = TestEnvironmentBuilder::new()
      .with_default_config(|config| {
        config.add_includes("**/*.txt");
      })
      .build();
    environment.set_env_var("DPRINT_EDITOR", Some("vim"));
    environment.set_run_command_result(Ok(Some(0)));

    run_test_cli(vec!["config", "edit"], &environment).unwrap();

    let commands = environment.take_run_commands();
    assert_eq!(commands.len(), 1);
    let (args, _) = &commands[0];
    assert_eq!(args.len(), 2);
    assert_eq!(args[0], "vim");
    assert_eq!(args[1], "/dprint.json");
  }

  #[test]
  fn config_edit_should_use_visual_env_var() {
    let environment = TestEnvironmentBuilder::new()
      .with_default_config(|config| {
        config.add_includes("**/*.txt");
      })
      .build();
    environment.set_env_var("VISUAL", Some("emacs"));
    environment.set_run_command_result(Ok(Some(0)));

    run_test_cli(vec!["config", "edit"], &environment).unwrap();

    let commands = environment.take_run_commands();
    assert_eq!(commands.len(), 1);
    let (args, _) = &commands[0];
    assert_eq!(args.len(), 2);
    assert_eq!(args[0], "emacs");
    assert_eq!(args[1], "/dprint.json");
  }

  #[test]
  fn config_edit_should_use_editor_env_var() {
    let environment = TestEnvironmentBuilder::new()
      .with_default_config(|config| {
        config.add_includes("**/*.txt");
      })
      .build();
    environment.set_env_var("EDITOR", Some("vi"));
    environment.set_run_command_result(Ok(Some(0)));

    run_test_cli(vec!["config", "edit"], &environment).unwrap();

    let commands = environment.take_run_commands();
    assert_eq!(commands.len(), 1);
    let (args, _) = &commands[0];
    assert_eq!(args.len(), 2);
    assert_eq!(args[0], "vi");
    assert_eq!(args[1], "/dprint.json");
  }

  #[test]
  fn config_edit_should_prioritize_dprint_editor_over_others() {
    let environment = TestEnvironmentBuilder::new()
      .with_default_config(|config| {
        config.add_includes("**/*.txt");
      })
      .build();
    environment.set_env_var("DPRINT_EDITOR", Some("vim"));
    environment.set_env_var("VISUAL", Some("emacs"));
    environment.set_env_var("EDITOR", Some("vi"));
    environment.set_run_command_result(Ok(Some(0)));

    run_test_cli(vec!["config", "edit"], &environment).unwrap();

    let commands = environment.take_run_commands();
    let (args, _) = &commands[0];
    assert_eq!(args[0], "vim");
  }

  #[test]
  fn config_edit_should_handle_editor_with_args() {
    let environment = TestEnvironmentBuilder::new()
      .with_default_config(|config| {
        config.add_includes("**/*.txt");
      })
      .build();
    environment.set_env_var("DPRINT_EDITOR", Some("code --wait"));
    environment.set_run_command_result(Ok(Some(0)));

    run_test_cli(vec!["config", "edit"], &environment).unwrap();

    let commands = environment.take_run_commands();
    let (args, _) = &commands[0];
    assert_eq!(args.len(), 3);
    assert_eq!(args[0], "code");
    assert_eq!(args[1], "--wait");
    assert_eq!(args[2], "/dprint.json");
  }

  #[test]
  fn config_edit_should_open_global_config() {
    let environment = TestEnvironmentBuilder::new().write_file("/config/dprint/dprint.json", "{}").build();
    environment.set_run_command_result(Ok(Some(0)));

    run_test_cli(vec!["config", "edit", "--global"], &environment).unwrap();

    let commands = environment.take_run_commands();
    let (args, _) = &commands[0];

    assert_eq!(
      args[args.len() - 1].to_string_lossy(),
      Path::new("/config/dprint").join("dprint.json").to_string_lossy()
    );
  }

  #[test]
  fn config_edit_should_error_when_no_config_found() {
    let environment = TestEnvironment::new();

    let error = run_test_cli(vec!["config", "edit"], &environment).err().unwrap();
    assert_eq!(error.to_string(), "Could not find a configuration file. Create one with `dprint init`");
  }

  #[test]
  fn config_edit_should_error_when_no_global_config_found() {
    let environment = TestEnvironment::new();

    let error = run_test_cli(vec!["config", "edit", "--global"], &environment).err().unwrap();
    assert_eq!(
      error.to_string(),
      "Could not find global dprint.json file. Create one with `dprint init --global`"
    );
  }

  #[test]
  fn config_edit_should_error_on_remote_config() {
    let environment = TestEnvironmentBuilder::new()
      .with_remote_config("https://example.com/dprint.json", |config| {
        config.add_includes("**/*.txt");
      })
      .build();

    let error = run_test_cli(vec!["config", "edit", "-c", "https://example.com/dprint.json"], &environment)
      .err()
      .unwrap();
    assert_eq!(error.to_string(), "Cannot edit a remote configuration file 'https://example.com/dprint.json'");
  }

  #[test]
  fn config_edit_should_error_when_editor_exits_with_non_zero() {
    let environment = TestEnvironmentBuilder::new()
      .with_default_config(|config| {
        config.add_includes("**/*.txt");
      })
      .build();
    environment.set_run_command_result(Ok(Some(1)));

    let error = run_test_cli(vec!["config", "edit"], &environment).err().unwrap();
    assert_eq!(error.to_string(), "Editor exited with code: 1");
  }

  #[test]
  fn config_edit_should_work_with_custom_config_path() {
    let environment = TestEnvironmentBuilder::new()
      .with_local_config("custom.config.json", |config| {
        config.add_includes("**/*.txt");
      })
      .build();
    environment.set_run_command_result(Ok(Some(0)));

    run_test_cli(vec!["config", "edit", "-c", "custom.config.json"], &environment).unwrap();

    let commands = environment.take_run_commands();
    let (args, _) = &commands[0];
    assert_eq!(args[args.len() - 1], "/custom.config.json");
  }

  fn get_allowed_process_plugins(environment: &TestEnvironment) -> Vec<String> {
    crate::configuration::read_editor_approvals(environment)
      .unwrap()
      .process_plugin_decisions
      .into_iter()
      .filter(|decision| decision.allowed)
      .map(|decision| decision.approval.plugin)
      .collect()
  }

  /// Gets the environment of `get_setup_env` where the process plugin that's
  /// added isn't in the config file yet but can be set up.
  fn get_process_plugin_to_add_env(config_has_wasm: bool) -> TestEnvironment {
    get_setup_builder(SetupEnvOptions {
      config_has_wasm,
      config_has_wasm_checksum: false,
      config_has_process: false,
      remote_has_wasm_checksum: false,
      remote_has_process_checksum: true,
    })
    .add_remote_process_plugin_at_url("https://plugins.dprint.dev/test-plugin-3.json", &*NEW_PROCESS_PLUGIN_FILE)
    .initialize()
    .build()
  }

  #[test]
  fn should_allow_process_plugins_in_editors_when_adding() {
    let environment = get_process_plugin_to_add_env(false);
    run_test_cli(vec!["config", "add", "test-process-plugin"], &environment).unwrap();
    environment.take_stderr_messages();
    let plugins = get_allowed_process_plugins(&environment);
    assert_eq!(plugins.len(), 1, "{:?}", plugins);
    assert!(plugins[0].starts_with("https://plugins.dprint.dev/test-plugin-3.json@"), "{}", plugins[0]);
  }

  #[test]
  fn should_allow_process_plugins_in_editors_when_initializing() {
    let environment = get_process_plugin_to_add_env(true);
    // the plugin the config file already has isn't selectable
    environment.set_prompt_keys(&["space", "enter"], None).unwrap();
    run_test_cli(vec!["init"], &environment).unwrap();
    environment.take_prompt_screens();
    environment.take_stdout_messages();
    environment.take_stderr_messages();
    let plugins = get_allowed_process_plugins(&environment);
    assert_eq!(plugins.len(), 1, "{:?}", plugins);
    assert!(plugins[0].starts_with("https://plugins.dprint.dev/test-plugin-3.json@"), "{}", plugins[0]);
  }

  #[test]
  fn should_allow_process_plugins_in_editors_when_outputting_what_runs_them() {
    for args in [
      vec!["output-resolved-config"],
      vec!["output-file-paths"],
      vec!["incremental-state"],
      vec!["output-format-times"],
    ] {
      let environment = TestEnvironmentBuilder::with_initialized_remote_wasm_and_process_plugin()
        .write_file("/file.txt_ps", "text")
        .build();
      run_test_cli(args.clone(), &environment).unwrap();
      environment.take_stdout_messages();
      environment.take_stderr_messages();
      assert_eq!(get_allowed_process_plugins(&environment).len(), 1, "{:?}", args);
    }
  }

  #[test]
  fn should_allow_process_plugins_in_editors_when_updating() {
    let environment = get_setup_env(SetupEnvOptions {
      config_has_wasm: false,
      config_has_wasm_checksum: false,
      config_has_process: true,
      remote_has_wasm_checksum: false,
      remote_has_process_checksum: true,
    });
    run_test_cli(vec!["config", "update", "--yes"], &environment).unwrap();
    environment.take_stderr_messages();
    let approvals = crate::configuration::read_editor_approvals(&environment)
      .unwrap()
      .process_plugin_decisions
      .into_iter()
      .filter(|decision| decision.allowed)
      .map(|decision| decision.approval)
      .collect::<Vec<_>>();
    // the plugin it was updated to is allowed
    assert_eq!(approvals.len(), 1, "{:?}", approvals);
    assert_eq!(approvals[0].config_file, "/dprint.json");
    assert!(
      approvals[0].plugin.starts_with("https://plugins.dprint.dev/test-plugin-3.json@"),
      "{}",
      approvals[0].plugin
    );
  }

  #[test]
  fn should_not_allow_process_plugins_in_editors_on_a_dry_run_update() {
    let environment = get_setup_env(SetupEnvOptions {
      config_has_wasm: false,
      config_has_wasm_checksum: false,
      config_has_process: true,
      remote_has_wasm_checksum: false,
      remote_has_process_checksum: true,
    });
    run_test_cli(vec!["config", "update", "--dry-run"], &environment).unwrap();
    environment.take_stdout_messages();
    environment.take_stderr_messages();
    assert_eq!(
      crate::configuration::read_editor_approvals(&environment).unwrap().process_plugin_decisions,
      Vec::new()
    );
  }

  #[test]
  fn should_allow_process_plugins_in_editors_when_installing() {
    let environment = TestEnvironmentBuilder::new()
      .add_remote_process_plugin()
      .with_default_config(|config| {
        config.add_remote_process_plugin();
      })
      .build();
    let get_approvals = || {
      crate::configuration::read_editor_approvals(&environment)
        .unwrap()
        .process_plugin_decisions
        .into_iter()
        .filter(|decision| decision.allowed)
        .map(|decision| decision.approval)
        .collect::<Vec<_>>()
    };

    run_test_cli(vec!["config", "install"], &environment).unwrap();
    let approvals = get_approvals();
    assert_eq!(approvals.len(), 1);
    assert_eq!(approvals[0].config_file, "/dprint.json");
    assert!(
      approvals[0].plugin.starts_with("https://plugins.dprint.dev/test-process.json@"),
      "{}",
      approvals[0].plugin
    );

    // the plugin is allowed with its configuration
    environment
      .write_file(
        "/dprint.json",
        &environment
          .read_file("/dprint.json")
          .unwrap()
          .replacen('{', r#"{ "testProcessPlugin": { "ending": "custom" }, "#, 1),
      )
      .unwrap();
    run_test_cli(vec!["config", "install"], &environment).unwrap();
    let new_approvals = get_approvals();
    assert_eq!(new_approvals.len(), 1);
    assert_eq!(new_approvals[0].plugin, approvals[0].plugin);
    assert_ne!(new_approvals[0].config_hash, approvals[0].config_hash);

    // the global configuration isn't part of it
    environment
      .write_file(
        "/dprint.json",
        &environment.read_file("/dprint.json").unwrap().replacen('{', r#"{ "lineWidth": 10, "#, 1),
      )
      .unwrap();
    run_test_cli(vec!["config", "install"], &environment).unwrap();
    assert_eq!(get_approvals(), new_approvals);
    environment.take_stdout_messages();
    environment.take_stderr_messages();
  }

  fn test_plugin_resolver(environment: &TestEnvironment) -> std::rc::Rc<crate::plugins::PluginResolver<TestEnvironment>> {
    let plugin_cache = crate::plugins::PluginCache::new(Downloader::for_testing(environment));
    std::rc::Rc::new(crate::plugins::PluginResolver::new(environment.clone(), plugin_cache, Default::default()))
  }

  /// Builds a self-contained npm process-plugin tarball (a `plugin.json` that
  /// references an in-package `bin.zip`) so `dprint add` can actually set it up.
  fn process_plugin_npm_tarball() -> Vec<u8> {
    use crate::test_helpers::PROCESS_PLUGIN_ZIP_BYTES;
    use crate::test_helpers::create_test_npm_tarball;
    let zip: &[u8] = &PROCESS_PLUGIN_ZIP_BYTES;
    let zip_checksum = crate::utils::get_sha256_checksum(zip);
    let plugin_json = format!(
      r#"{{
  "schemaVersion": 2,
  "name": "test-process-plugin",
  "version": "0.1.0",
  "linux-x86_64":    {{ "reference": "./bin.zip", "checksum": "{0}" }},
  "linux-aarch64":   {{ "reference": "./bin.zip", "checksum": "{0}" }},
  "darwin-x86_64":   {{ "reference": "./bin.zip", "checksum": "{0}" }},
  "darwin-aarch64":  {{ "reference": "./bin.zip", "checksum": "{0}" }},
  "windows-x86_64":  {{ "reference": "./bin.zip", "checksum": "{0}" }},
  "windows-aarch64": {{ "reference": "./bin.zip", "checksum": "{0}" }}
}}"#,
      zip_checksum
    );
    create_test_npm_tarball(&[("package/plugin.json", plugin_json.as_bytes()), ("package/bin.zip", zip)])
  }

  /// Convenience for tests: most calls only vary the spec text and the
  /// two flags, so wrap the struct-building boilerplate here.
  async fn call_resolve_npm_plugin_to_add(
    text: &str,
    config_path: &CanonicalizedPathBuf,
    no_version: bool,
    update_package_json: bool,
    environment: &TestEnvironment,
  ) -> Result<super::ResolvedNpmPluginAdd, super::ConfigCommandError> {
    call_resolve_npm_plugin_to_add_checksum(text, config_path, no_version, update_package_json, false, environment).await
  }

  /// Like [`call_resolve_npm_plugin_to_add`] but lets a test set `--checksum`.
  async fn call_resolve_npm_plugin_to_add_checksum(
    text: &str,
    config_path: &CanonicalizedPathBuf,
    no_version: bool,
    update_package_json: bool,
    checksum: bool,
    environment: &TestEnvironment,
  ) -> Result<super::ResolvedNpmPluginAdd, super::ConfigCommandError> {
    let plugin_resolver = test_plugin_resolver(environment);
    let result = super::resolve_npm_plugin_to_add(
      super::ResolveNpmAddOptions {
        minimum_dependency_age: None,
        text,
        config_path,
        no_version,
        update_package_json,
        checksum,
      },
      environment,
      &plugin_resolver,
    )
    .await;
    // resolving warms the plugin cache (compiling wasm / extracting process
    // plugins), which logs progress — drain it so the test only asserts the url.
    let _ = environment.take_stderr_messages();
    let _ = environment.take_stdout_messages();
    result
  }

  /// 2100-01-01T00:00:00Z — the "now" the minimum dependency age tests run at.
  /// Far enough ahead of any real clock that pinning it never moves the
  /// in-memory filesystem's time backwards.
  const AGE_TEST_NOW: u64 = 4102444800;

  /// A packument for `foo` with two wasm releases: 1.0.0 published long ago and
  /// 1.1.0 published the day before [`AGE_TEST_NOW`].
  fn aged_foo_packument() -> serde_json::Value {
    json!({
      "dist-tags": { "latest": "1.1.0" },
      "versions": {
        "1.0.0": { "dist": { "tarball": "https://registry.npmjs.org/foo/-/foo-1.0.0.tgz" } },
        "1.1.0": { "dist": { "tarball": "https://registry.npmjs.org/foo/-/foo-1.1.0.tgz" } },
      },
      "time": {
        "1.0.0": "2099-01-01T00:00:00Z",
        "1.1.0": "2099-12-31T00:00:00Z",
      }
    })
  }

  /// Like [`call_resolve_npm_plugin_to_add`] but with a minimum dependency age.
  /// `package_json` is the `--package-json` form, which implies `--no-version`.
  async fn call_resolve_npm_plugin_to_add_age(
    text: &str,
    config_path: &CanonicalizedPathBuf,
    age: &str,
    package_json: bool,
    environment: &TestEnvironment,
  ) -> Result<super::ResolvedNpmPluginAdd, super::ConfigCommandError> {
    use std::str::FromStr;
    let age = crate::utils::MinimumDependencyAgeArg::from_str(age).unwrap();
    let cutoff = crate::plugins::resolve_dependency_age_cutoff(Some(&age), None, environment);
    let plugin_resolver = test_plugin_resolver(environment);
    let result = super::resolve_npm_plugin_to_add(
      super::ResolveNpmAddOptions {
        minimum_dependency_age: cutoff.as_ref(),
        text,
        config_path,
        no_version: package_json,
        update_package_json: package_json,
        checksum: false,
      },
      environment,
      &plugin_resolver,
    )
    .await;
    let _ = environment.take_stderr_messages();
    let _ = environment.take_stdout_messages();
    result
  }

  #[tokio::test]
  async fn npm_add_minimum_dependency_age_pins_the_newest_version_old_enough() {
    use crate::test_helpers::WASM_PLUGIN_BYTES;
    use crate::test_helpers::create_test_npm_tarball;
    let environment = TestEnvironment::new();
    environment.set_fs_time(AGE_TEST_NOW);
    environment.write_file("/dprint.json", "{}").unwrap();
    environment.add_remote_file_bytes("https://registry.npmjs.org/foo", aged_foo_packument().to_string().into_bytes());
    environment.add_remote_file_bytes(
      "https://registry.npmjs.org/foo/-/foo-1.0.0.tgz",
      create_test_npm_tarball(&[("package/plugin.wasm", WASM_PLUGIN_BYTES)]),
    );
    let config_path = environment.canonicalize("/dprint.json").unwrap();

    let result = call_resolve_npm_plugin_to_add_age("npm:foo", &config_path, "P3D", false, &environment)
      .await
      .unwrap();

    // 1.1.0 is a day old, so the add settles on the release before it
    assert_eq!(result.url, "npm:foo@1.0.0");
  }

  #[tokio::test]
  async fn npm_add_package_json_caret_range_respects_the_minimum_dependency_age() {
    // `--package-json` writes the unversioned spec to dprint.json and a caret
    // range to package.json, and that range is held back the same way a pin is
    let environment = TestEnvironment::new();
    environment.set_fs_time(AGE_TEST_NOW);
    environment.write_file("/dprint.json", "{}").unwrap();
    environment.add_remote_file_bytes("https://registry.npmjs.org/foo", aged_foo_packument().to_string().into_bytes());
    let config_path = environment.canonicalize("/dprint.json").unwrap();

    let result = call_resolve_npm_plugin_to_add_age("npm:foo", &config_path, "P3D", true, &environment)
      .await
      .unwrap();

    assert_eq!(result.url, "npm:foo");
    assert_eq!(result.package_json_addition, Some(("foo".to_string(), "^1.0.0".to_string())));
  }

  #[tokio::test]
  async fn npm_add_package_json_errors_when_nothing_is_old_enough() {
    // the dprint.json entry would be unversioned, but leaving package.json out
    // of sync is worse than failing the whole add
    let environment = TestEnvironment::new();
    environment.set_fs_time(AGE_TEST_NOW);
    environment.write_file("/dprint.json", "{}").unwrap();
    environment.add_remote_file_bytes("https://registry.npmjs.org/foo", aged_foo_packument().to_string().into_bytes());
    let config_path = environment.canonicalize("/dprint.json").unwrap();

    let err = call_resolve_npm_plugin_to_add_age("npm:foo", &config_path, "P400D", true, &environment)
      .await
      .unwrap_err();

    let message = dprint_core::plugins::error_to_string(&err);
    assert!(message.contains("Resolving latest version for package.json entry of foo"), "got: {message}");
    assert!(
      message.contains("No version of foo at or below 1.1.0 is old enough for the minimum dependency age"),
      "got: {message}"
    );
  }

  #[tokio::test]
  async fn npm_add_minimum_dependency_age_leaves_an_explicit_version_alone() {
    // the age only governs versions dprint picks — one the user wrote out is
    // a deliberate choice and gets written as-is
    use crate::test_helpers::WASM_PLUGIN_BYTES;
    use crate::test_helpers::create_test_npm_tarball;
    let environment = TestEnvironment::new();
    environment.set_fs_time(AGE_TEST_NOW);
    environment.write_file("/dprint.json", "{}").unwrap();
    environment.add_remote_file_bytes("https://registry.npmjs.org/foo", aged_foo_packument().to_string().into_bytes());
    environment.add_remote_file_bytes(
      "https://registry.npmjs.org/foo/-/foo-1.1.0.tgz",
      create_test_npm_tarball(&[("package/plugin.wasm", WASM_PLUGIN_BYTES)]),
    );
    let config_path = environment.canonicalize("/dprint.json").unwrap();

    let result = call_resolve_npm_plugin_to_add_age("npm:foo@1.1.0", &config_path, "P3D", false, &environment)
      .await
      .unwrap();

    assert_eq!(result.url, "npm:foo@1.1.0");
  }

  #[tokio::test]
  async fn npm_add_minimum_dependency_age_errors_when_nothing_is_old_enough() {
    let environment = TestEnvironment::new();
    environment.set_fs_time(AGE_TEST_NOW);
    environment.write_file("/dprint.json", "{}").unwrap();
    environment.add_remote_file_bytes("https://registry.npmjs.org/foo", aged_foo_packument().to_string().into_bytes());
    let config_path = environment.canonicalize("/dprint.json").unwrap();

    let err = call_resolve_npm_plugin_to_add_age("npm:foo", &config_path, "P400D", false, &environment)
      .await
      .unwrap_err();

    assert_eq!(
      err.to_string(),
      "No version of foo at or below 1.1.0 is old enough for the minimum dependency age (--minimum-dependency-age P400D)."
    );
  }

  #[tokio::test]
  async fn npm_add_pinned_wasm_keeps_bare_form() {
    // a pinned version without a path inspects that version's tarball to learn
    // the kind; a wasm package keeps the bare `name@version` form.
    use crate::test_helpers::create_test_npm_tarball;
    let environment = TestEnvironment::new();
    environment.write_file("/dprint.json", "{}").unwrap();
    let packument = serde_json::json!({
      "dist-tags": { "latest": "0.95.15" },
      "versions": { "0.95.15": { "dist": { "tarball": "https://registry.npmjs.org/@dprint/typescript/-/typescript-0.95.15.tgz" } } }
    });
    environment.add_remote_file_bytes("https://registry.npmjs.org/@dprint/typescript", packument.to_string().into_bytes());
    environment.add_remote_file_bytes(
      "https://registry.npmjs.org/@dprint/typescript/-/typescript-0.95.15.tgz",
      create_test_npm_tarball(&[("package/plugin.wasm", crate::test_helpers::WASM_PLUGIN_BYTES)]),
    );
    let config_path = environment.canonicalize("/dprint.json").unwrap();
    let result = call_resolve_npm_plugin_to_add("npm:@dprint/typescript@0.95.15", &config_path, false, false, &environment)
      .await
      .unwrap();
    assert_eq!(result.url, "npm:@dprint/typescript@0.95.15");
    assert!(result.package_json_addition.is_none());
  }

  #[tokio::test]
  async fn npm_add_pinned_with_explicit_path_passes_through() {
    // an explicit plugin file is taken at face value and passed through
    // verbatim without touching the registry.
    let environment = TestEnvironment::new();
    environment.write_file("/dprint.json", "{}").unwrap();
    let config_path = environment.canonicalize("/dprint.json").unwrap();
    let result = call_resolve_npm_plugin_to_add("npm:@dprint/typescript@0.95.15/plugin.wasm", &config_path, false, false, &environment)
      .await
      .unwrap();
    assert_eq!(result.url, "npm:@dprint/typescript@0.95.15/plugin.wasm");
    assert!(result.package_json_addition.is_none());
  }

  #[tokio::test]
  async fn npm_add_checksum_forces_wasm_checksum_for_unversioned() {
    // `--checksum` makes an otherwise checksum-free wasm add carry one.
    use crate::test_helpers::create_test_npm_tarball;
    let environment = TestEnvironment::new();
    environment.write_file("/dprint.json", "{}").unwrap();
    let packument = serde_json::json!({
      "dist-tags": { "latest": "1.2.3" },
      "versions": { "1.2.3": { "dist": { "tarball": "https://registry.npmjs.org/foo/-/foo-1.2.3.tgz" } } }
    });
    environment.add_remote_file_bytes("https://registry.npmjs.org/foo", packument.to_string().into_bytes());
    let tarball_bytes = create_test_npm_tarball(&[("package/plugin.wasm", crate::test_helpers::WASM_PLUGIN_BYTES)]);
    let expected = crate::utils::get_sha256_checksum(&tarball_bytes);
    environment.add_remote_file_bytes("https://registry.npmjs.org/foo/-/foo-1.2.3.tgz", tarball_bytes);
    let config_path = environment.canonicalize("/dprint.json").unwrap();
    let result = call_resolve_npm_plugin_to_add_checksum("npm:foo", &config_path, false, false, true, &environment)
      .await
      .unwrap();
    assert_eq!(result.url, format!("npm:foo@1.2.3@{}", expected));
  }

  #[tokio::test]
  async fn npm_add_checksum_forces_wasm_checksum_for_versioned() {
    // a pinned wasm add that would otherwise pass through verbatim gets a
    // checksum appended.
    use crate::test_helpers::create_test_npm_tarball;
    let environment = TestEnvironment::new();
    environment.write_file("/dprint.json", "{}").unwrap();
    let packument = serde_json::json!({
      "dist-tags": { "latest": "9.9.9" },
      "versions": { "1.2.3": { "dist": { "tarball": "https://registry.npmjs.org/foo/-/foo-1.2.3.tgz" } } }
    });
    environment.add_remote_file_bytes("https://registry.npmjs.org/foo", packument.to_string().into_bytes());
    let tarball_bytes = create_test_npm_tarball(&[("package/plugin.wasm", crate::test_helpers::WASM_PLUGIN_BYTES)]);
    let expected = crate::utils::get_sha256_checksum(&tarball_bytes);
    environment.add_remote_file_bytes("https://registry.npmjs.org/foo/-/foo-1.2.3.tgz", tarball_bytes);
    let config_path = environment.canonicalize("/dprint.json").unwrap();
    let result = call_resolve_npm_plugin_to_add_checksum("npm:foo@1.2.3", &config_path, false, false, true, &environment)
      .await
      .unwrap();
    assert_eq!(result.url, format!("npm:foo@1.2.3@{}", expected));
  }

  #[tokio::test]
  async fn npm_add_checksum_explicit_non_root_path_does_not_inspect_package() {
    // an explicit plugin path that isn't at the tarball root must not trigger
    // kind detection (which only looks for a root plugin.wasm/plugin.json and
    // would bail). We just download to compute the checksum.
    use crate::test_helpers::create_test_npm_tarball;
    let environment = TestEnvironment::new();
    environment.write_file("/dprint.json", "{}").unwrap();
    let packument = serde_json::json!({
      "dist-tags": { "latest": "1.0.0" },
      "versions": { "1.0.0": { "dist": { "tarball": "https://registry.npmjs.org/foo/-/foo-1.0.0.tgz" } } }
    });
    environment.add_remote_file_bytes("https://registry.npmjs.org/foo", packument.to_string().into_bytes());
    // tarball ships the plugin in a subdirectory, with no root plugin file
    let tarball_bytes = create_test_npm_tarball(&[("package/sub/foo.wasm", crate::test_helpers::WASM_PLUGIN_BYTES)]);
    let expected = crate::utils::get_sha256_checksum(&tarball_bytes);
    environment.add_remote_file_bytes("https://registry.npmjs.org/foo/-/foo-1.0.0.tgz", tarball_bytes);
    let config_path = environment.canonicalize("/dprint.json").unwrap();
    let result = call_resolve_npm_plugin_to_add_checksum("npm:foo@1.0.0/sub/foo.wasm", &config_path, false, false, true, &environment)
      .await
      .unwrap();
    assert_eq!(result.url, format!("npm:foo@1.0.0/sub/foo.wasm@{}", expected));
  }

  #[tokio::test]
  async fn npm_add_explicit_path_in_multi_plugin_package_uses_path_kind() {
    // a package shipping several plugins: an explicit path picks its own file
    // and derives the kind from the extension, ignoring a sibling plugin.json.
    use crate::test_helpers::create_test_npm_tarball;
    let environment = TestEnvironment::new();
    environment.write_file("/dprint.json", "{}").unwrap();
    let packument = serde_json::json!({
      "dist-tags": { "latest": "1.0.0" },
      "versions": { "1.0.0": { "dist": { "tarball": "https://registry.npmjs.org/plugins/-/plugins-1.0.0.tgz" } } }
    });
    environment.add_remote_file_bytes("https://registry.npmjs.org/plugins", packument.to_string().into_bytes());
    // the package ships a wasm plugin AND a (sibling) plugin.json
    let tarball_bytes = create_test_npm_tarball(&[
      ("package/typescript.wasm", crate::test_helpers::WASM_PLUGIN_BYTES),
      ("package/plugin.json", b"{}"),
    ]);
    let expected = crate::utils::get_sha256_checksum(&tarball_bytes);
    environment.add_remote_file_bytes("https://registry.npmjs.org/plugins/-/plugins-1.0.0.tgz", tarball_bytes);
    let config_path = environment.canonicalize("/dprint.json").unwrap();
    let result = call_resolve_npm_plugin_to_add_checksum("npm:plugins@1.0.0/typescript.wasm", &config_path, false, false, true, &environment)
      .await
      .unwrap();
    assert_eq!(result.url, format!("npm:plugins@1.0.0/typescript.wasm@{}", expected));
  }

  #[tokio::test]
  async fn npm_add_explicit_process_path_after_wasm_add_derives_kind_from_path() {
    // regression: a second add of a *different* plugin file in the same package
    // hits the cached tarball checksum but must derive the kind from its own
    // path — not the kind cached for the first plugin. Here the first (wasm) add
    // seeds the sidecar; the second names the process plugin and must still get
    // a checksum (process plugins require one).
    use crate::test_helpers::create_test_npm_tarball;
    let environment = TestEnvironment::new();
    environment.write_file("/dprint.json", "{}").unwrap();
    let packument = serde_json::json!({
      "dist-tags": { "latest": "1.0.0" },
      "versions": { "1.0.0": { "dist": { "tarball": "https://registry.npmjs.org/plugins/-/plugins-1.0.0.tgz" } } }
    });
    environment.add_remote_file_bytes("https://registry.npmjs.org/plugins", packument.to_string().into_bytes());
    let tarball_bytes = create_test_npm_tarball(&[
      ("package/typescript.wasm", crate::test_helpers::WASM_PLUGIN_BYTES),
      ("package/config.json", b"{}"),
    ]);
    let expected = crate::utils::get_sha256_checksum(&tarball_bytes);
    environment.add_remote_file_bytes("https://registry.npmjs.org/plugins/-/plugins-1.0.0.tgz", tarball_bytes);
    let config_path = environment.canonicalize("/dprint.json").unwrap();

    // first add (wasm, --checksum) sets the wasm plugin up and writes the sidecar
    call_resolve_npm_plugin_to_add_checksum("npm:plugins/typescript.wasm", &config_path, false, false, true, &environment)
      .await
      .unwrap();

    // second add (process, no --checksum) reuses the cached checksum but derives
    // Process from `config.json`, so a checksum is still written.
    let result = call_resolve_npm_plugin_to_add("npm:plugins/config.json", &config_path, false, false, &environment)
      .await
      .unwrap();
    assert_eq!(result.url, format!("npm:plugins@1.0.0/config.json@{}", expected));
  }

  #[tokio::test]
  async fn npm_add_checksum_pins_instead_of_deferring_to_devdep() {
    // `--checksum` requires a pinned version, so it overrides the usual
    // deferral to an unversioned spec when the package is in package.json.
    use crate::test_helpers::create_test_npm_tarball;
    let environment = TestEnvironment::new();
    environment.write_file("/dprint.json", "{}").unwrap();
    environment.write_file("/package.json", r#"{"devDependencies": {"foo": "^1.0.0"}}"#).unwrap();
    let packument = serde_json::json!({
      "dist-tags": { "latest": "1.2.3" },
      "versions": { "1.2.3": { "dist": { "tarball": "https://registry.npmjs.org/foo/-/foo-1.2.3.tgz" } } }
    });
    environment.add_remote_file_bytes("https://registry.npmjs.org/foo", packument.to_string().into_bytes());
    let tarball_bytes = create_test_npm_tarball(&[("package/plugin.wasm", crate::test_helpers::WASM_PLUGIN_BYTES)]);
    let expected = crate::utils::get_sha256_checksum(&tarball_bytes);
    environment.add_remote_file_bytes("https://registry.npmjs.org/foo/-/foo-1.2.3.tgz", tarball_bytes);
    let config_path = environment.canonicalize("/dprint.json").unwrap();
    let result = call_resolve_npm_plugin_to_add_checksum("npm:foo", &config_path, false, false, true, &environment)
      .await
      .unwrap();
    assert_eq!(result.url, format!("npm:foo@1.2.3@{}", expected));
  }

  #[tokio::test]
  async fn ensure_url_checksum_appends_for_plugin_url_without_one() {
    let environment = TestEnvironment::new();
    environment.set_cpu_arch("aarch64");
    environment.add_remote_file("https://plugins.dprint.dev/test.wasm", crate::test_helpers::WASM_PLUGIN_BYTES);
    let expected = crate::utils::get_sha256_checksum(crate::test_helpers::WASM_PLUGIN_BYTES);
    let resolver = test_plugin_resolver(&environment);
    let url = super::ensure_url_checksum("https://plugins.dprint.dev/test.wasm".to_string(), &resolver)
      .await
      .unwrap();
    assert_eq!(url, format!("https://plugins.dprint.dev/test.wasm@{}", expected));
    let _ = environment.take_stderr_messages();
  }

  #[tokio::test]
  async fn ensure_url_checksum_preserves_existing_and_ignores_non_plugin_urls() {
    let environment = TestEnvironment::new();
    let resolver = test_plugin_resolver(&environment);
    // already has a checksum → returned unchanged, no download attempted
    let url = super::ensure_url_checksum("https://example.com/plugin.wasm@abc123".to_string(), &resolver)
      .await
      .unwrap();
    assert_eq!(url, "https://example.com/plugin.wasm@abc123");
    // not a plugin file → returned unchanged
    let url = super::ensure_url_checksum("https://example.com/readme.txt".to_string(), &resolver)
      .await
      .unwrap();
    assert_eq!(url, "https://example.com/readme.txt");
  }

  #[tokio::test]
  async fn npm_add_defers_to_devdep_when_present() {
    let environment = TestEnvironment::new();
    environment.write_file("/dprint.json", "{}").unwrap();
    environment
      .write_file("/package.json", r#"{"devDependencies": {"@dprint/typescript": "^0.95.0"}}"#)
      .unwrap();
    let config_path = environment.canonicalize("/dprint.json").unwrap();
    let result = call_resolve_npm_plugin_to_add("npm:@dprint/typescript", &config_path, false, false, &environment)
      .await
      .unwrap();
    assert_eq!(result.url, "npm:@dprint/typescript");
    let _ = environment.take_stderr_messages();
  }

  #[tokio::test]
  async fn npm_add_defers_to_regular_dependency_when_present() {
    let environment = TestEnvironment::new();
    environment.write_file("/dprint.json", "{}").unwrap();
    environment
      .write_file("/package.json", r#"{"dependencies": {"@dprint/typescript": "^0.95.0"}}"#)
      .unwrap();
    let config_path = environment.canonicalize("/dprint.json").unwrap();
    let result = call_resolve_npm_plugin_to_add("npm:@dprint/typescript", &config_path, false, false, &environment)
      .await
      .unwrap();
    assert_eq!(result.url, "npm:@dprint/typescript");
    let _ = environment.take_stderr_messages();
  }

  #[tokio::test]
  async fn npm_add_defers_to_dep_listed_in_a_parent_package_json() {
    // monorepo layout: deps are listed at the workspace root, not in the
    // child workspace's package.json. Walk past the child package.json and
    // find the dep at the root.
    let environment = TestEnvironment::new();
    environment.mk_dir_all("/repo/packages/web").unwrap();
    environment.write_file("/repo/packages/web/dprint.json", "{}").unwrap();
    // child package.json doesn't mention the plugin
    environment.write_file("/repo/packages/web/package.json", r#"{"name": "web"}"#).unwrap();
    // root package.json does
    environment
      .write_file("/repo/package.json", r#"{"devDependencies": {"@dprint/typescript": "^0.95.0"}}"#)
      .unwrap();

    let config_path = environment.canonicalize("/repo/packages/web/dprint.json").unwrap();
    let result = call_resolve_npm_plugin_to_add("npm:@dprint/typescript", &config_path, false, false, &environment)
      .await
      .unwrap();
    assert_eq!(result.url, "npm:@dprint/typescript");
    let _ = environment.take_stderr_messages();
  }

  #[tokio::test]
  async fn npm_add_resolves_latest_without_devdep() {
    use crate::test_helpers::create_test_npm_tarball;
    let environment = TestEnvironment::new();
    environment.write_file("/dprint.json", "{}").unwrap();
    let packument = serde_json::json!({
      "dist-tags": { "latest": "1.2.3" },
      "versions": { "1.2.3": { "dist": { "tarball": "https://registry.npmjs.org/foo/-/foo-1.2.3.tgz" } } }
    });
    environment.add_remote_file_bytes("https://registry.npmjs.org/foo", packument.to_string().into_bytes());
    // detection downloads the tarball to learn the plugin kind — ship a wasm one
    let tarball_bytes = create_test_npm_tarball(&[("package/plugin.wasm", crate::test_helpers::WASM_PLUGIN_BYTES)]);
    environment.add_remote_file_bytes("https://registry.npmjs.org/foo/-/foo-1.2.3.tgz", tarball_bytes);
    let config_path = environment.canonicalize("/dprint.json").unwrap();
    let result = call_resolve_npm_plugin_to_add("npm:foo", &config_path, false, false, &environment)
      .await
      .unwrap();
    assert_eq!(result.url, "npm:foo@1.2.3");
  }

  #[tokio::test]
  async fn npm_add_resolves_latest_with_checksum_for_process_plugin() {
    let environment = TestEnvironment::new();
    environment.write_file("/dprint.json", "{}").unwrap();
    let packument = serde_json::json!({
      "dist-tags": { "latest": "2.0.0" },
      "versions": { "2.0.0": { "dist": { "tarball": "https://registry.npmjs.org/foo/-/foo-2.0.0.tgz" } } }
    });
    environment.add_remote_file_bytes("https://registry.npmjs.org/foo", packument.to_string().into_bytes());
    let tarball_bytes = process_plugin_npm_tarball();
    let expected = crate::utils::get_sha256_checksum(&tarball_bytes);
    environment.add_remote_file_bytes("https://registry.npmjs.org/foo/-/foo-2.0.0.tgz", tarball_bytes);
    let config_path = environment.canonicalize("/dprint.json").unwrap();
    let result = call_resolve_npm_plugin_to_add("npm:foo/plugin.json", &config_path, false, false, &environment)
      .await
      .unwrap();
    assert_eq!(result.url, format!("npm:foo@2.0.0/plugin.json@{}", expected));
  }

  #[tokio::test]
  async fn npm_add_autodetects_process_plugin_without_path() {
    // `dprint add npm:foo` (no path) should inspect the package, discover it
    // ships a plugin.json, and write the pinned process form with a checksum.
    let environment = TestEnvironment::new();
    environment.write_file("/dprint.json", "{}").unwrap();
    let packument = serde_json::json!({
      "dist-tags": { "latest": "2.0.0" },
      "versions": { "2.0.0": { "dist": { "tarball": "https://registry.npmjs.org/foo/-/foo-2.0.0.tgz" } } }
    });
    environment.add_remote_file_bytes("https://registry.npmjs.org/foo", packument.to_string().into_bytes());
    let tarball_bytes = process_plugin_npm_tarball();
    let expected = crate::utils::get_sha256_checksum(&tarball_bytes);
    environment.add_remote_file_bytes("https://registry.npmjs.org/foo/-/foo-2.0.0.tgz", tarball_bytes);
    let config_path = environment.canonicalize("/dprint.json").unwrap();
    let result = call_resolve_npm_plugin_to_add("npm:foo", &config_path, false, false, &environment)
      .await
      .unwrap();
    assert_eq!(result.url, format!("npm:foo@2.0.0/plugin.json@{}", expected));
  }

  #[tokio::test]
  async fn npm_add_autodetects_wasm_plugin_without_path() {
    // `dprint add npm:foo` for a wasm package keeps the bare pinned form
    // (no checksum), even though we now download the tarball to detect.
    use crate::test_helpers::create_test_npm_tarball;
    let environment = TestEnvironment::new();
    environment.write_file("/dprint.json", "{}").unwrap();
    let packument = serde_json::json!({
      "dist-tags": { "latest": "2.0.0" },
      "versions": { "2.0.0": { "dist": { "tarball": "https://registry.npmjs.org/foo/-/foo-2.0.0.tgz" } } }
    });
    environment.add_remote_file_bytes("https://registry.npmjs.org/foo", packument.to_string().into_bytes());
    let tarball_bytes = create_test_npm_tarball(&[("package/plugin.wasm", crate::test_helpers::WASM_PLUGIN_BYTES)]);
    environment.add_remote_file_bytes("https://registry.npmjs.org/foo/-/foo-2.0.0.tgz", tarball_bytes);
    let config_path = environment.canonicalize("/dprint.json").unwrap();
    let result = call_resolve_npm_plugin_to_add("npm:foo", &config_path, false, false, &environment)
      .await
      .unwrap();
    assert_eq!(result.url, "npm:foo@2.0.0");
  }

  #[tokio::test]
  async fn npm_add_autodetects_process_plugin_for_versioned_without_path() {
    // a pinned version without a path still inspects that version's tarball
    // rather than passing through verbatim as wasm.
    let environment = TestEnvironment::new();
    environment.write_file("/dprint.json", "{}").unwrap();
    let packument = serde_json::json!({
      "dist-tags": { "latest": "9.9.9" },
      "versions": { "1.2.3": { "dist": { "tarball": "https://registry.npmjs.org/foo/-/foo-1.2.3.tgz" } } }
    });
    environment.add_remote_file_bytes("https://registry.npmjs.org/foo", packument.to_string().into_bytes());
    let tarball_bytes = process_plugin_npm_tarball();
    let expected = crate::utils::get_sha256_checksum(&tarball_bytes);
    environment.add_remote_file_bytes("https://registry.npmjs.org/foo/-/foo-1.2.3.tgz", tarball_bytes);
    let config_path = environment.canonicalize("/dprint.json").unwrap();
    let result = call_resolve_npm_plugin_to_add("npm:foo@1.2.3", &config_path, false, false, &environment)
      .await
      .unwrap();
    assert_eq!(result.url, format!("npm:foo@1.2.3/plugin.json@{}", expected));
  }

  #[tokio::test]
  async fn npm_add_defers_to_devdep_detects_process_path_from_node_modules() {
    // when deferring to an unversioned spec, detect from node_modules so a
    // process plugin still gets `/plugin.json`.
    let environment = TestEnvironment::new();
    environment.write_file("/dprint.json", "{}").unwrap();
    environment.write_file("/package.json", r#"{"devDependencies": {"foo": "^1.0.0"}}"#).unwrap();
    environment.mk_dir_all("/node_modules/foo").unwrap();
    environment.write_file("/node_modules/foo/plugin.json", "{}").unwrap();
    let config_path = environment.canonicalize("/dprint.json").unwrap();
    let result = call_resolve_npm_plugin_to_add("npm:foo", &config_path, false, false, &environment)
      .await
      .unwrap();
    assert_eq!(result.url, "npm:foo/plugin.json");
    let _ = environment.take_stderr_messages();
  }

  #[tokio::test]
  async fn npm_add_no_version_detects_process_path_from_node_modules() {
    // --no-version writes the unversioned form but should still pick up
    // `/plugin.json` for a process plugin installed in node_modules.
    let environment = TestEnvironment::new();
    environment.write_file("/dprint.json", "{}").unwrap();
    environment.mk_dir_all("/node_modules/foo").unwrap();
    environment.write_file("/node_modules/foo/plugin.json", "{}").unwrap();
    let config_path = environment.canonicalize("/dprint.json").unwrap();
    let result = call_resolve_npm_plugin_to_add("npm:foo", &config_path, true, false, &environment)
      .await
      .unwrap();
    assert_eq!(result.url, "npm:foo/plugin.json");
  }

  #[tokio::test]
  async fn npm_add_no_version_skips_pinning_and_skips_registry() {
    // --no-version writes the unversioned spec without ever touching the
    // registry (the user explicitly asked us not to pin a version).
    let environment = TestEnvironment::new();
    environment.write_file("/dprint.json", "{}").unwrap();
    // intentionally no packument mock — verifies we don't fetch it
    let config_path = environment.canonicalize("/dprint.json").unwrap();
    let result = call_resolve_npm_plugin_to_add("npm:@dprint/typescript", &config_path, true, false, &environment)
      .await
      .unwrap();
    assert_eq!(result.url, "npm:@dprint/typescript");
    assert!(result.package_json_addition.is_none());
  }

  #[tokio::test]
  async fn npm_add_no_version_errors_on_already_versioned_specifier() {
    // pinning is what --no-version turns off, so combining it with an
    // already-pinned specifier is a contradiction worth surfacing.
    let environment = TestEnvironment::new();
    environment.write_file("/dprint.json", "{}").unwrap();
    let config_path = environment.canonicalize("/dprint.json").unwrap();
    let err = call_resolve_npm_plugin_to_add("npm:@dprint/typescript@1.0.0", &config_path, true, false, &environment)
      .await
      .unwrap_err();
    let msg = dprint_core::plugins::error_to_string(&err);
    assert!(msg.contains("--no-version cannot be combined with a versioned specifier"), "got: {msg}");
  }

  #[tokio::test]
  async fn npm_add_package_json_returns_dev_dependency_with_caret_range() {
    // --package-json pulls dist-tags.latest, writes the unversioned spec
    // to dprint.json, and returns a caret-pinned devDependency entry the
    // caller queues for the package.json update.
    use crate::test_helpers::create_test_npm_tarball;
    let environment = TestEnvironment::new();
    environment.write_file("/dprint.json", "{}").unwrap();
    let packument = serde_json::json!({
      "dist-tags": { "latest": "0.99.0" },
      "versions": { "0.99.0": { "dist": { "tarball": "https://registry.npmjs.org/@dprint/typescript/-/typescript-0.99.0.tgz" } } }
    });
    environment.add_remote_file_bytes("https://registry.npmjs.org/@dprint/typescript", packument.to_string().into_bytes());
    environment.add_remote_file_bytes(
      "https://registry.npmjs.org/@dprint/typescript/-/typescript-0.99.0.tgz",
      create_test_npm_tarball(&[("package/plugin.wasm", crate::test_helpers::WASM_PLUGIN_BYTES)]),
    );

    let config_path = environment.canonicalize("/dprint.json").unwrap();
    let result = call_resolve_npm_plugin_to_add("npm:@dprint/typescript", &config_path, true, true, &environment)
      .await
      .unwrap();
    assert_eq!(result.url, "npm:@dprint/typescript");
    assert_eq!(result.package_json_addition, Some(("@dprint/typescript".to_string(), "^0.99.0".to_string())),);
  }

  #[tokio::test]
  async fn npm_add_package_json_detects_process_path_from_node_modules() {
    // `--package-json` writes the unversioned form (resolved from node_modules),
    // so a process plugin's `/plugin.json` is picked up when it's installed.
    let environment = TestEnvironment::new();
    environment.write_file("/dprint.json", "{}").unwrap();
    environment.mk_dir_all("/node_modules/foo").unwrap();
    environment.write_file("/node_modules/foo/plugin.json", "{}").unwrap();
    let packument = serde_json::json!({
      "dist-tags": { "latest": "1.0.0" },
      "versions": { "1.0.0": { "dist": { "tarball": "https://registry.npmjs.org/foo/-/foo-1.0.0.tgz" } } }
    });
    environment.add_remote_file_bytes("https://registry.npmjs.org/foo", packument.to_string().into_bytes());

    let config_path = environment.canonicalize("/dprint.json").unwrap();
    let result = call_resolve_npm_plugin_to_add("npm:foo", &config_path, true, true, &environment).await.unwrap();
    assert_eq!(result.url, "npm:foo/plugin.json");
    assert_eq!(result.package_json_addition, Some(("foo".to_string(), "^1.0.0".to_string())));
  }

  #[tokio::test]
  async fn apply_package_json_additions_appends_to_devdependencies() {
    // baseline: an existing package.json without devDependencies grows a
    // new section with the queued entries.
    let environment = TestEnvironment::new();
    environment.write_file("/dprint.json", "{}").unwrap();
    environment.write_file("/package.json", "{\n  \"name\": \"app\"\n}\n").unwrap();
    let config_path = environment.canonicalize("/dprint.json").unwrap();

    super::apply_package_json_additions(&config_path, &[("@dprint/typescript".to_string(), "^0.99.0".to_string())], &environment).unwrap();

    let pkg = environment.read_file("/package.json").unwrap();
    assert!(pkg.contains("\"devDependencies\""), "got: {pkg}");
    assert!(pkg.contains("\"@dprint/typescript\": \"^0.99.0\""), "got: {pkg}");
    let _ = environment.take_stderr_messages();
  }

  #[tokio::test]
  async fn apply_package_json_additions_overwrites_existing_entry() {
    // if the package is already listed (different version), the entry
    // is updated rather than duplicated.
    let environment = TestEnvironment::new();
    environment.write_file("/dprint.json", "{}").unwrap();
    environment
      .write_file(
        "/package.json",
        "{\n  \"devDependencies\": {\n    \"@dprint/typescript\": \"^0.50.0\"\n  }\n}\n",
      )
      .unwrap();
    let config_path = environment.canonicalize("/dprint.json").unwrap();

    super::apply_package_json_additions(&config_path, &[("@dprint/typescript".to_string(), "^0.99.0".to_string())], &environment).unwrap();

    let pkg = environment.read_file("/package.json").unwrap();
    assert!(pkg.contains("\"@dprint/typescript\": \"^0.99.0\""), "got: {pkg}");
    assert!(!pkg.contains("\"^0.50.0\""), "old version should be replaced, got: {pkg}");
    let _ = environment.take_stderr_messages();
  }

  #[tokio::test]
  async fn apply_package_json_additions_walks_up_to_workspace_root() {
    // monorepo: dprint.json sits in a child workspace, package.json is at
    // the repo root. We should land the entry at the root rather than
    // demand a per-workspace package.json.
    let environment = TestEnvironment::new();
    environment.mk_dir_all("/repo/packages/web").unwrap();
    environment.write_file("/repo/packages/web/dprint.json", "{}").unwrap();
    environment.write_file("/repo/package.json", "{\n  \"name\": \"root\"\n}\n").unwrap();
    let config_path = environment.canonicalize("/repo/packages/web/dprint.json").unwrap();

    super::apply_package_json_additions(&config_path, &[("@dprint/typescript".to_string(), "^0.99.0".to_string())], &environment).unwrap();

    let pkg = environment.read_file("/repo/package.json").unwrap();
    assert!(pkg.contains("\"@dprint/typescript\": \"^0.99.0\""), "got: {pkg}");
    // child workspace package.json wasn't created
    assert!(environment.read_file("/repo/packages/web/package.json").is_err());
    let _ = environment.take_stderr_messages();
  }

  #[tokio::test]
  async fn apply_package_json_additions_warns_when_no_package_json_anywhere() {
    // dprint.json was still updated by the caller before we ran, so
    // bailing here would leave the user with a half-applied add. Warn
    // and continue so they can recover by adding a package.json and
    // re-running.
    let environment = TestEnvironment::new();
    environment.write_file("/dprint.json", "{}").unwrap();
    let config_path = environment.canonicalize("/dprint.json").unwrap();
    super::apply_package_json_additions(&config_path, &[("@dprint/typescript".to_string(), "^0.99.0".to_string())], &environment).unwrap();
    let stderr = environment.take_stderr_messages();
    assert!(
      stderr.iter().any(|m| m.contains("no package.json was found") && m.contains("npm init")),
      "expected warn, got: {stderr:?}"
    );
  }

  #[test]
  fn config_add_npm_specifier_pins_the_newest_version_old_enough() {
    let mut builder = TestEnvironmentBuilder::new();
    let packument = aged_test_plugin_packument("2099-12-31T00:00:00Z");
    let environment = add_aged_test_plugin_tarballs(&mut builder)
      .add_remote_file_bytes("https://registry.npmjs.org/@dprint/test-plugin", packument.to_string().into_bytes())
      .with_local_config("/dprint.json", |config| {
        config.ensure_plugins_section();
      })
      .build();
    environment.set_fs_time(AGE_TEST_NOW);

    run_test_cli(
      vec!["config", "add", "npm:@dprint/test-plugin", "--minimum-dependency-age", "P3D"],
      &environment,
    )
    .unwrap();

    let dprint_json = environment.read_file("/dprint.json").unwrap();
    assert!(dprint_json.contains("\"npm:@dprint/test-plugin@0.2.0\""), "got: {dprint_json}");
    let _ = environment.take_stdout_messages();
    let _ = environment.take_stderr_messages();
  }

  #[test]
  fn config_add_npm_specifier_reads_min_release_age_from_an_npmrc() {
    // with no flag the age comes from the .npmrc nearest the config file
    let mut builder = TestEnvironmentBuilder::new();
    let packument = aged_test_plugin_packument("2099-12-31T00:00:00Z");
    let environment = add_aged_test_plugin_tarballs(&mut builder)
      .add_remote_file_bytes("https://registry.npmjs.org/@dprint/test-plugin", packument.to_string().into_bytes())
      .with_local_config("/dprint.json", |config| {
        config.ensure_plugins_section();
      })
      .write_file("/.npmrc", "min-release-age=3")
      .build();
    environment.set_fs_time(AGE_TEST_NOW);

    run_test_cli(vec!["config", "add", "npm:@dprint/test-plugin"], &environment).unwrap();

    let dprint_json = environment.read_file("/dprint.json").unwrap();
    assert!(dprint_json.contains("\"npm:@dprint/test-plugin@0.2.0\""), "got: {dprint_json}");
    let stderr = environment.take_stderr_messages();
    assert!(
      stderr.iter().any(|m| m
        .contains("Using @dprint/test-plugin 0.2.0 instead of 0.3.0, which is newer than the minimum dependency age allows (min-release-age=3 in .npmrc). Pass --minimum-dependency-age=0 to use the latest version.")),
      "got: {stderr:?}"
    );
    let _ = environment.take_stdout_messages();
  }

  #[test]
  fn config_add_npm_replaces_existing_entry_for_same_package() {
    // re-adding a package that's already present should replace the existing
    // entry (any version) rather than append a duplicate. A versioned add
    // without a path inspects the package to detect its kind, so mock the
    // registry with a wasm tarball.
    use crate::test_helpers::create_test_npm_tarball;
    let packument = serde_json::json!({
      "dist-tags": { "latest": "2.0.0" },
      "versions": { "2.0.0": { "dist": { "tarball": "https://registry.npmjs.org/test-plugin/-/test-plugin-2.0.0.tgz" } } }
    });
    let environment = TestEnvironmentBuilder::new()
      .with_local_config("/dprint.json", |c| {
        c.add_plugin("npm:test-plugin@1.0.0");
        c.add_plugin("npm:other@1.0.0");
      })
      .add_remote_file_bytes("https://registry.npmjs.org/test-plugin", packument.to_string().into_bytes())
      .add_remote_file_bytes(
        "https://registry.npmjs.org/test-plugin/-/test-plugin-2.0.0.tgz",
        create_test_npm_tarball(&[("package/plugin.wasm", crate::test_helpers::WASM_PLUGIN_BYTES)]),
      )
      .build();

    run_test_cli(vec!["config", "add", "npm:test-plugin@2.0.0"], &environment).unwrap();

    let dprint_json = environment.read_file("/dprint.json").unwrap();
    assert!(dprint_json.contains("npm:test-plugin@2.0.0"), "new version added, got: {dprint_json}");
    assert!(!dprint_json.contains("npm:test-plugin@1.0.0"), "old entry removed, got: {dprint_json}");
    assert!(dprint_json.contains("npm:other@1.0.0"), "unrelated entry kept, got: {dprint_json}");
    assert_eq!(
      dprint_json.matches("npm:test-plugin").count(),
      1,
      "exactly one entry for the package, got: {dprint_json}"
    );
    let _ = environment.take_stdout_messages();
    let _ = environment.take_stderr_messages();
  }

  /// A tarball for version `version` of the `my-dprint-config` package, whose
  /// configuration files differ between versions so their checksums do too.
  fn npm_config_package_tarball(version: &str) -> Vec<u8> {
    let config = format!(r#"{{ "lineWidth": {} }}"#, if version == "1.0.0" { 80 } else { 100 });
    crate::test_helpers::create_test_npm_tarball(&[("package/dprint.json", config.as_bytes()), ("package/other.json", config.as_bytes())])
  }

  /// Serves versions 1.0.0 and 1.1.0 of the `my-dprint-config` package on the
  /// npm registry, with 1.1.0 published the day before [`AGE_TEST_NOW`].
  fn npm_config_package_env(config_text: &str) -> TestEnvironment {
    npm_config_package_env_with_new_tarball(config_text, npm_config_package_tarball("1.1.0"))
  }

  /// Like [`npm_config_package_env`] with the tarball of version 1.1.0 provided.
  fn npm_config_package_env_with_new_tarball(config_text: &str, new_tarball: Vec<u8>) -> TestEnvironment {
    let tarball_url = |version: &str| format!("https://registry.npmjs.org/my-dprint-config/-/my-dprint-config-{version}.tgz");
    let packument = json!({
      "dist-tags": { "latest": "1.1.0" },
      "versions": {
        "1.0.0": { "dist": { "tarball": tarball_url("1.0.0") } },
        "1.1.0": { "dist": { "tarball": tarball_url("1.1.0") } },
      },
      "time": {
        "1.0.0": "2099-01-01T00:00:00Z",
        "1.1.0": "2099-12-31T00:00:00Z",
      }
    });
    let environment = TestEnvironmentBuilder::new()
      .add_remote_file_bytes("https://registry.npmjs.org/my-dprint-config", packument.to_string().into_bytes())
      .add_remote_file_bytes(&tarball_url("1.0.0"), npm_config_package_tarball("1.0.0"))
      .add_remote_file_bytes(&tarball_url("1.1.0"), new_tarball)
      .with_info_file(|_| {})
      .write_file("/dprint.json", config_text)
      .build();
    environment.set_fs_time(AGE_TEST_NOW);
    environment
  }

  #[test]
  fn config_update_updates_npm_extends() {
    let environment = npm_config_package_env(r#"{ "extends": "npm:my-dprint-config@1.0.0", "plugins": [] }"#);

    run_test_cli(vec!["config", "update"], &environment).unwrap();

    assert_eq!(
      environment.read_file("/dprint.json").unwrap(),
      r#"{ "extends": "npm:my-dprint-config@1.1.0", "plugins": [] }"#
    );
    assert_eq!(
      environment.take_stderr_messages(),
      vec!["Updating extended config my-dprint-config 1.0.0 to 1.1.0..."]
    );
  }

  #[test]
  fn config_update_updates_npm_extends_in_array_keeping_path_and_checksum() {
    let old_checksum = crate::utils::get_sha256_checksum(&npm_config_package_tarball("1.0.0"));
    let new_checksum = crate::utils::get_sha256_checksum(&npm_config_package_tarball("1.1.0"));
    let environment = npm_config_package_env(&format!(
      r#"{{
  "extends": [
    "./base.json",
    "npm:my-dprint-config@1.0.0/other.json@{old_checksum}",
    "npm:my-dprint-config@1.0.0"
  ]
}}"#
    ));
    environment.write_file("/base.json", "{}").unwrap();

    // a checksum makes the configuration trusted, so its update is confirmed
    environment.set_confirm_results(vec![Ok(Some(true))]);
    run_test_cli(vec!["config", "update"], &environment).unwrap();

    assert_eq!(
      environment.read_file("/dprint.json").unwrap(),
      format!(
        r#"{{
  "extends": [
    "./base.json",
    "npm:my-dprint-config@1.1.0/other.json@{new_checksum}",
    "npm:my-dprint-config@1.1.0"
  ]
}}"#
      )
    );
    assert_eq!(
      environment.take_stderr_messages(),
      vec![
        format!("The configuration my-dprint-config 1.0.0 extended with a checksum has a new version: npm:my-dprint-config@1.1.0/other.json@{new_checksum}"),
        "Do you want to update it? Y".to_string(),
        "Updating extended config my-dprint-config 1.0.0 to 1.1.0...".to_string(),
        "Updating extended config my-dprint-config 1.0.0 to 1.1.0...".to_string(),
      ]
    );
  }

  #[test]
  fn config_update_does_not_update_npm_extends_with_checksum_when_denied() {
    let old_checksum = crate::utils::get_sha256_checksum(&npm_config_package_tarball("1.0.0"));
    let config_text = format!(r#"{{ "extends": "npm:my-dprint-config@1.0.0@{old_checksum}" }}"#);
    let environment = npm_config_package_env(&config_text);

    environment.set_confirm_results(vec![Ok(Some(false))]);
    run_test_cli(vec!["config", "update"], &environment).unwrap();

    assert_eq!(environment.read_file("/dprint.json").unwrap(), config_text);
    environment.take_stderr_messages();
  }

  #[test]
  fn config_update_updates_npm_extends_with_checksum_without_prompting_with_yes() {
    let old_checksum = crate::utils::get_sha256_checksum(&npm_config_package_tarball("1.0.0"));
    let new_checksum = crate::utils::get_sha256_checksum(&npm_config_package_tarball("1.1.0"));
    let environment = npm_config_package_env(&format!(r#"{{ "extends": "npm:my-dprint-config@1.0.0@{old_checksum}" }}"#));

    run_test_cli(vec!["config", "update", "--yes"], &environment).unwrap();

    assert_eq!(
      environment.read_file("/dprint.json").unwrap(),
      format!(r#"{{ "extends": "npm:my-dprint-config@1.1.0@{new_checksum}" }}"#)
    );
    assert_eq!(
      environment.take_stderr_messages(),
      vec!["Updating extended config my-dprint-config 1.0.0 to 1.1.0..."]
    );
  }

  #[test]
  fn config_update_keeps_npm_extends_when_the_new_version_does_not_resolve() {
    // the new version extends a url without the checksum required of
    // everything configuration extended with a checksum extends
    let old_checksum = crate::utils::get_sha256_checksum(&npm_config_package_tarball("1.0.0"));
    let config_text = format!(r#"{{ "extends": "npm:my-dprint-config@1.0.0@{old_checksum}" }}"#);
    let new_tarball = crate::test_helpers::create_test_npm_tarball(&[("package/dprint.json", br#"{ "extends": "https://dprint.dev/other.json" }"#)]);
    let environment = npm_config_package_env_with_new_tarball(&config_text, new_tarball);

    run_test_cli(vec!["config", "update", "--yes"], &environment).unwrap();

    assert_eq!(environment.read_file("/dprint.json").unwrap(), config_text);
    let stderr = environment.take_stderr_messages();
    assert!(
      stderr
        .iter()
        .any(|m| m.starts_with("Failed updating npm:my-dprint-config@1.0.0@") && m.contains("Expected a checksum for 'https://dprint.dev/other.json'")),
      "got: {stderr:?}"
    );
  }

  #[test]
  fn config_update_npm_extends_respects_minimum_dependency_age() {
    let config_text = r#"{ "extends": "npm:my-dprint-config@1.0.0" }"#;
    let environment = npm_config_package_env(config_text);

    run_test_cli(vec!["config", "update", "--minimum-dependency-age", "P3D"], &environment).unwrap();

    assert_eq!(environment.read_file("/dprint.json").unwrap(), config_text);
    environment.take_stderr_messages();
  }

  #[test]
  fn config_update_dry_run_previews_npm_extends() {
    let config_text = r#"{ "extends": "npm:my-dprint-config@1.0.0" }"#;
    let environment = npm_config_package_env(config_text);

    run_test_cli(vec!["config", "update", "--dry-run"], &environment).unwrap();

    assert_eq!(environment.read_file("/dprint.json").unwrap(), config_text);
    let stderr = environment.take_stderr_messages();
    assert!(
      stderr.contains(&format!("Would update extended config {} 1.0.0 to 1.1.0.", colors::bold("my-dprint-config"))),
      "got: {stderr:?}"
    );
    let stdout = environment.take_stdout_messages();
    assert!(
      stdout.iter().any(|m| m.contains(r#"{ "extends": "npm:my-dprint-config@1.1.0" }"#)),
      "got: {stdout:?}"
    );
  }

  #[test]
  fn config_update_skips_unversioned_npm_extends() {
    let config_text = r#"{ "extends": "npm:my-dprint-config" }"#;
    let environment = TestEnvironmentBuilder::new()
      .with_info_file(|_| {})
      .write_file("/dprint.json", config_text)
      .write_file("/node_modules/my-dprint-config/dprint.json", "{}")
      .build();

    run_test_cli(vec!["config", "update"], &environment).unwrap();

    assert_eq!(environment.read_file("/dprint.json").unwrap(), config_text);
    assert_eq!(
      environment.take_stderr_messages(),
      vec!["Skipping npm:my-dprint-config in \"extends\" (unversioned npm specifier — update via your package manager)."]
    );
  }

  #[test]
  fn config_update_skips_unversioned_npm_specifiers() {
    // unversioned npm specifiers track node_modules; their versions are
    // managed by npm/package-lock.json, so `dprint config update` shouldn't
    // try to bump them. Surface that with a warn so the user knows we saw
    // the entry and intentionally skipped it.
    use crate::test_helpers::WASM_PLUGIN_BYTES;

    let environment = TestEnvironmentBuilder::new()
      .with_local_config("/dprint.json", |c| {
        c.add_plugin("npm:test-plugin");
      })
      .write_file("/node_modules/test-plugin/plugin.wasm", WASM_PLUGIN_BYTES)
      .build();

    run_test_cli(vec!["config", "update"], &environment).unwrap();
    let stderr = environment.take_stderr_messages();
    assert!(
      stderr
        .iter()
        .any(|m| m.contains("unversioned npm specifier") && m.contains("update via your package manager")),
      "expected skip warning, got: {stderr:?}"
    );

    // dprint.json should still carry the unversioned form (skipped, not rewritten)
    let dprint_json = environment.read_file("/dprint.json").unwrap();
    assert!(dprint_json.contains("npm:test-plugin"), "got: {dprint_json}");
    // and no version pin snuck in
    assert!(!dprint_json.contains("npm:test-plugin@"), "got: {dprint_json}");
  }

  /// Serves the test wasm plugin as `@dprint/test-plugin` on the npm registry
  /// at `npm_version`, which is where the version written to a config file
  /// comes from (deliberately different from the registry files' version).
  fn add_npm_test_plugin_package<'a>(builder: &'a mut TestEnvironmentBuilder, npm_version: &str) -> &'a mut TestEnvironmentBuilder {
    use crate::test_helpers::WASM_PLUGIN_BYTES;
    use crate::test_helpers::create_test_npm_tarball;

    let tarball_url = format!("https://registry.npmjs.org/@dprint/test-plugin/-/test-plugin-{}.tgz", npm_version);
    let packument = json!({
      "dist-tags": { "latest": npm_version },
      "versions": { npm_version: { "dist": { "tarball": tarball_url } } }
    });
    builder
      .add_remote_file_bytes("https://registry.npmjs.org/@dprint/test-plugin", packument.to_string().into_bytes())
      .add_remote_file_bytes(&tarball_url, create_test_npm_tarball(&[("package/plugin.wasm", WASM_PLUGIN_BYTES)]))
  }

  /// The checksum of the npm package `add_npm_test_plugin_package` serves.
  fn npm_test_plugin_tarball_checksum() -> String {
    crate::utils::get_sha256_checksum(&crate::test_helpers::create_test_npm_tarball(&[(
      "package/plugin.wasm",
      crate::test_helpers::WASM_PLUGIN_BYTES,
    )]))
  }

  /// A latest.json for `test-plugin`, optionally saying it's distributed on
  /// npm. Its version is behind the npm registry's, since the registry is what
  /// decides the version that gets written.
  fn test_plugin_latest_json(npm: bool) -> String {
    let mut value = json!({
      "schemaVersion": 1,
      "url": "https://plugins.dprint.dev/test-plugin.wasm",
      "version": "0.2.0",
    });
    if npm {
      value["npm"] = json!({ "name": "@dprint/test-plugin" });
    }
    value.to_string()
  }

  /// Sets up an environment where the info file says `test-plugin` is
  /// distributed on npm (while its latest.json doesn't yet), with the registry
  /// serving the package at 0.3.0.
  fn npm_info_file_builder(config_plugin_urls: &[&str]) -> TestEnvironmentBuilder {
    let mut builder = TestEnvironmentBuilder::new();
    add_npm_test_plugin_package(&mut builder, "0.3.0")
      .add_remote_wasm_plugin()
      .add_remote_wasm_0_1_0_plugin()
      .add_remote_file("https://plugins.dprint.dev/dprint/test-plugin/latest.json", &test_plugin_latest_json(false))
      .with_info_file(|info| {
        info.add_plugin(TestInfoFilePlugin {
          name: "test-plugin".to_string(),
          version: "0.2.0".to_string(),
          url: "https://plugins.dprint.dev/test-plugin.wasm".to_string(),
          config_key: Some("test-plugin".to_string()),
          npm: Some(crate::environment::TestInfoFileNpm {
            name: "@dprint/test-plugin".to_string(),
            ..Default::default()
          }),
          ..Default::default()
        });
      })
      .with_local_config("/dprint.json", |config| {
        config.ensure_plugins_section();
        for url in config_plugin_urls {
          config.add_plugin(url);
        }
      });
    builder
  }

  #[test]
  fn config_add_writes_npm_specifier_from_info_file() {
    // picking a plugin from the info file adds it as an npm specifier when
    // that's where it's distributed, at the version the npm registry has
    let environment = npm_info_file_builder(&[]).initialize().build();
    environment.set_selection_result(0);

    run_test_cli(vec!["config", "add"], &environment).unwrap();

    let dprint_json = environment.read_file("/dprint.json").unwrap();
    assert!(dprint_json.contains("\"npm:@dprint/test-plugin@0.3.0\""), "got: {dprint_json}");
    assert_eq!(environment.take_stderr_messages(), vec!["Select a plugin to add:"]);
  }

  #[test]
  fn config_add_checksum_uses_the_npm_packages_checksum() {
    // `--checksum` on an npm plugin means the package's tarball checksum,
    // which a wasm plugin is otherwise written without
    let environment = npm_info_file_builder(&[]).initialize().build();
    environment.set_selection_result(0);

    run_test_cli(vec!["config", "add", "--checksum"], &environment).unwrap();

    let dprint_json = environment.read_file("/dprint.json").unwrap();
    assert!(
      dprint_json.contains(&format!("\"npm:@dprint/test-plugin@0.3.0@{}\"", npm_test_plugin_tarball_checksum())),
      "got: {dprint_json}"
    );
    assert_eq!(environment.take_stderr_messages(), vec!["Select a plugin to add:"]);
  }

  #[test]
  fn config_add_errors_when_the_npm_registry_is_unreachable() {
    // an explicit add shouldn't quietly fall back to a url the user didn't ask for
    let environment = TestEnvironmentBuilder::new()
      .add_remote_wasm_plugin()
      .with_info_file(|info| {
        info.add_plugin(TestInfoFilePlugin {
          name: "test-plugin".to_string(),
          version: "0.2.0".to_string(),
          url: "https://plugins.dprint.dev/test-plugin.wasm".to_string(),
          config_key: Some("test-plugin".to_string()),
          npm: Some(crate::environment::TestInfoFileNpm {
            name: "@dprint/test-plugin".to_string(),
            ..Default::default()
          }),
          ..Default::default()
        });
      })
      .with_local_config("/dprint.json", |config| {
        config.ensure_plugins_section();
      })
      .initialize()
      .build();
    environment.set_selection_result(0);

    let err = run_test_cli(vec!["config", "add"], &environment).err().unwrap();
    assert_contains!(err.to_string(), "Failed to fetch npm packument for @dprint/test-plugin");
    let _ = environment.take_stderr_messages();
  }

  #[test]
  fn config_add_by_name_writes_npm_specifier_from_latest_json() {
    // `dprint add <name>` resolves through the plugin's latest.json, so that's
    // where it learns the plugin is distributed on npm
    let mut builder = TestEnvironmentBuilder::new();
    let environment = add_npm_test_plugin_package(&mut builder, "0.3.0")
      .add_remote_wasm_plugin()
      .with_info_file(|_| {})
      .with_local_config("/dprint.json", |config| {
        config.ensure_plugins_section();
      })
      .add_remote_file("https://plugins.dprint.dev/dprint/test-plugin/latest.json", &test_plugin_latest_json(true))
      .initialize()
      .build();

    run_test_cli(vec!["config", "add", "test-plugin"], &environment).unwrap();

    let dprint_json = environment.read_file("/dprint.json").unwrap();
    // 0.3.0 from the registry, not 0.2.0 from latest.json
    assert!(dprint_json.contains("\"npm:@dprint/test-plugin@0.3.0\""), "got: {dprint_json}");
    assert_eq!(environment.take_stderr_messages(), Vec::<String>::new());
  }

  #[test]
  fn config_add_by_name_moves_existing_url_entry_to_npm() {
    // re-adding a plugin that's already in the config updates it in place, which
    // moves it to the npm package and keeps the checksum it was pinned with
    let mut builder = get_setup_builder(SetupEnvOptions {
      config_has_wasm: true,
      config_has_wasm_checksum: true,
      config_has_process: false,
      remote_has_wasm_checksum: false,
      remote_has_process_checksum: false,
    });
    let environment = add_npm_test_plugin_package(&mut builder, "0.3.0")
      .add_remote_file("https://plugins.dprint.dev/dprint/test-plugin/latest.json", &test_plugin_latest_json(true))
      .initialize()
      .build();

    run_test_cli(vec!["config", "add", "test-plugin"], &environment).unwrap();

    let dprint_json = environment.read_file("/dprint.json").unwrap();
    assert!(
      dprint_json.contains(&format!("\"npm:@dprint/test-plugin@0.3.0@{}\"", npm_test_plugin_tarball_checksum())),
      "got: {dprint_json}"
    );
    assert!(!dprint_json.contains("test-plugin-0.1.0.wasm"), "got: {dprint_json}");
    let _ = environment.take_stderr_messages();
  }

  #[test]
  fn config_add_by_name_does_not_downgrade_an_existing_npm_entry() {
    // re-adding a plugin that's already on a newer npm version than the
    // minimum dependency age allows leaves it where it is
    let mut builder = TestEnvironmentBuilder::new();
    let packument = aged_test_plugin_packument("2099-12-31T00:00:00Z");
    let environment = add_aged_test_plugin_tarballs(&mut builder)
      .add_remote_file_bytes("https://registry.npmjs.org/@dprint/test-plugin", packument.to_string().into_bytes())
      .with_info_file(|info| {
        info.add_plugin(TestInfoFilePlugin {
          name: "test-plugin".to_string(),
          version: "0.3.0".to_string(),
          url: "https://plugins.dprint.dev/test-plugin.wasm".to_string(),
          config_key: Some("test-plugin".to_string()),
          file_extensions: vec!["ts".to_string()],
          npm: Some(crate::environment::TestInfoFileNpm {
            name: "@dprint/test-plugin".to_string(),
            ..Default::default()
          }),
          ..Default::default()
        });
      })
      .add_remote_file("https://plugins.dprint.dev/dprint/test-plugin/latest.json", &test_plugin_latest_json(true))
      .with_local_config("/dprint.json", |config| {
        config.add_plugin("npm:@dprint/test-plugin@0.3.0");
      })
      .initialize()
      .build();
    environment.set_fs_time(AGE_TEST_NOW);
    let before = environment.read_file("/dprint.json").unwrap();

    run_test_cli(vec!["config", "add", "test-plugin", "--minimum-dependency-age", "P3D"], &environment).unwrap();

    assert_eq!(environment.read_file("/dprint.json").unwrap(), before);
    let stderr = environment.take_stderr_messages();
    assert!(
      stderr
        .iter()
        .any(|m| m.contains("Skipping test-plugin. The version resolved (0.2.0) is older than the 0.3.0 in use.")),
      "got: {stderr:?}"
    );
    let _ = environment.take_stdout_messages();
  }

  #[test]
  fn config_update_moves_url_plugin_to_npm() {
    // the info file says the plugin is distributed on npm, so the url entry
    // moves to its package at the npm registry's version
    let environment = npm_info_file_builder(&["https://plugins.dprint.dev/test-plugin-0.1.0.wasm"])
      .initialize()
      .build();

    run_test_cli(vec!["config", "update"], &environment).unwrap();

    let dprint_json = environment.read_file("/dprint.json").unwrap();
    assert!(dprint_json.contains("\"npm:@dprint/test-plugin@0.3.0\""), "got: {dprint_json}");
    assert!(!dprint_json.contains("plugins.dprint.dev"), "got: {dprint_json}");
    assert_eq!(
      environment.take_stderr_messages(),
      vec![
        "Updating test-plugin 0.1.0 to npm:@dprint/test-plugin@0.3.0...",
        "Compiling /cache/npm/registry.npmjs.org/@dprint/test-plugin@0.3.0/plugin.wasm",
      ]
    );
  }

  #[test]
  fn config_update_moves_url_plugin_to_npm_from_latest_json() {
    // the plugin's own latest.json names the package, so no info file entry is
    // needed for the move
    let mut builder = TestEnvironmentBuilder::new();
    let environment = add_npm_test_plugin_package(&mut builder, "0.3.0")
      .add_remote_wasm_0_1_0_plugin()
      .with_info_file(|_| {})
      .add_remote_file("https://plugins.dprint.dev/dprint/test-plugin/latest.json", &test_plugin_latest_json(true))
      .with_local_config("/dprint.json", |config| {
        config.add_plugin("https://plugins.dprint.dev/test-plugin-0.1.0.wasm");
      })
      .initialize()
      .build();

    run_test_cli(vec!["config", "update"], &environment).unwrap();

    let dprint_json = environment.read_file("/dprint.json").unwrap();
    assert!(dprint_json.contains("\"npm:@dprint/test-plugin@0.3.0\""), "got: {dprint_json}");
    assert_eq!(
      environment.take_stderr_messages(),
      vec![
        "Updating test-plugin 0.1.0 to npm:@dprint/test-plugin@0.3.0...",
        "Compiling /cache/npm/registry.npmjs.org/@dprint/test-plugin@0.3.0/plugin.wasm",
      ]
    );
  }

  #[test]
  fn config_update_keeps_a_pinned_checksum_when_moving_to_npm() {
    // the entry being replaced carried a checksum, so the npm entry gets the
    // package's checksum rather than silently dropping the pin
    let old_entry = format!(
      "https://plugins.dprint.dev/test-plugin-0.1.0.wasm@{}",
      crate::utils::get_sha256_checksum(crate::test_helpers::WASM_PLUGIN_0_1_0_BYTES)
    );
    let environment = npm_info_file_builder(&[&old_entry]).initialize().build();

    run_test_cli(vec!["config", "update"], &environment).unwrap();

    let dprint_json = environment.read_file("/dprint.json").unwrap();
    assert!(
      dprint_json.contains(&format!("\"npm:@dprint/test-plugin@0.3.0@{}\"", npm_test_plugin_tarball_checksum())),
      "got: {dprint_json}"
    );
    let _ = environment.take_stderr_messages();
  }

  #[test]
  fn config_update_moves_url_plugin_to_npm_at_same_version() {
    // nothing to upgrade, but the entry still moves to npm — otherwise anyone
    // already on the latest version would never make the move
    let mut builder = TestEnvironmentBuilder::new();
    let environment = add_npm_test_plugin_package(&mut builder, "0.2.0")
      .add_remote_wasm_plugin()
      .add_remote_file("https://plugins.dprint.dev/dprint/test-plugin/latest.json", &test_plugin_latest_json(true))
      .with_info_file(|_| {})
      .with_local_config("/dprint.json", |config| {
        config.add_plugin("https://plugins.dprint.dev/test-plugin.wasm");
      })
      .initialize()
      .build();

    run_test_cli(vec!["config", "update"], &environment).unwrap();

    let dprint_json = environment.read_file("/dprint.json").unwrap();
    assert!(dprint_json.contains("\"npm:@dprint/test-plugin@0.2.0\""), "got: {dprint_json}");
    assert_eq!(
      environment.take_stderr_messages(),
      vec![
        "Updating test-plugin 0.2.0 to npm:@dprint/test-plugin@0.2.0...",
        "Compiling /cache/npm/registry.npmjs.org/@dprint/test-plugin@0.2.0/plugin.wasm",
      ]
    );
  }

  #[test]
  fn config_update_dry_run_previews_an_npm_move() {
    let environment = npm_info_file_builder(&["https://plugins.dprint.dev/test-plugin-0.1.0.wasm"])
      .initialize()
      .build();
    let before = environment.read_file("/dprint.json").unwrap();

    run_test_cli(vec!["config", "update", "--dry-run"], &environment).unwrap();

    // nothing written, and the preview shows the npm entry
    assert_eq!(environment.read_file("/dprint.json").unwrap(), before);
    let stdout = environment.take_stdout_messages().join("\n");
    assert_contains!(stdout, "npm:@dprint/test-plugin@0.3.0");
    let stderr = environment.take_stderr_messages();
    assert!(
      stderr
        .iter()
        .any(|m| m.contains("Would update") && m.contains("0.1.0 to npm:@dprint/test-plugin@0.3.0.")),
      "got: {stderr:?}"
    );
  }

  #[test]
  fn config_update_keeps_the_url_when_the_npm_registry_is_unreachable() {
    // npm being unavailable shouldn't stop the plugin from updating
    let environment = TestEnvironmentBuilder::new()
      .add_remote_wasm_plugin()
      .add_remote_wasm_0_1_0_plugin()
      .with_info_file(|_| {})
      .add_remote_file("https://plugins.dprint.dev/dprint/test-plugin/latest.json", &test_plugin_latest_json(true))
      .with_local_config("/dprint.json", |config| {
        config.add_plugin("https://plugins.dprint.dev/test-plugin-0.1.0.wasm");
      })
      .initialize()
      .build();

    run_test_cli(vec!["config", "update"], &environment).unwrap();

    let dprint_json = environment.read_file("/dprint.json").unwrap();
    assert!(dprint_json.contains("\"https://plugins.dprint.dev/test-plugin.wasm\""), "got: {dprint_json}");
    let stderr = environment.take_stderr_messages();
    assert!(
      stderr
        .iter()
        .any(|m| m.contains("Failed resolving the npm package for test-plugin. Keeping its url.")),
      "got: {stderr:?}"
    );
    assert!(stderr.contains(&"Updating test-plugin 0.1.0 to 0.2.0...".to_string()), "got: {stderr:?}");
  }

  #[test]
  fn config_update_does_not_move_a_plugin_from_an_extends_ed_config() {
    // the entry lives in the extended config, so there's nothing in this file to
    // move. Reporting it would repeat on every run, since updating this file
    // can never make it go away
    let mut builder = TestEnvironmentBuilder::new();
    let environment = add_npm_test_plugin_package(&mut builder, "0.2.0")
      .add_remote_wasm_plugin()
      .add_remote_file("https://plugins.dprint.dev/dprint/test-plugin/latest.json", &test_plugin_latest_json(true))
      .with_info_file(|_| {})
      .with_local_config("/base.json", |config| {
        config.add_plugin("https://plugins.dprint.dev/test-plugin.wasm");
      })
      .with_local_config("/dprint.json", |config| {
        config.add_config_section("extends", r#""./base.json""#);
      })
      .initialize()
      .build();
    let before = environment.read_file("/dprint.json").unwrap();

    run_test_cli(vec!["config", "update"], &environment).unwrap();

    assert_eq!(environment.read_file("/dprint.json").unwrap(), before);
    assert!(
      environment
        .read_file("/base.json")
        .unwrap()
        .contains("https://plugins.dprint.dev/test-plugin.wasm"),
      "the extended config isn't this run's to rewrite"
    );
    let stderr = environment.take_stderr_messages();
    assert!(!stderr.iter().any(|m| m.contains("Updating")), "got: {stderr:?}");
  }

  #[test]
  fn config_update_moves_to_npm_even_when_the_package_version_is_behind() {
    // the package's version and the plugin's own are different lines, so a
    // package numbered below the plugin it ships says nothing about whether the
    // move goes backwards — the entry takes whatever the registry publishes,
    // the same as `init` and `add` write
    let mut builder = TestEnvironmentBuilder::new();
    let environment = add_npm_test_plugin_package(&mut builder, "0.1.0")
      .add_remote_wasm_plugin()
      .add_remote_file("https://plugins.dprint.dev/dprint/test-plugin/latest.json", &test_plugin_latest_json(true))
      .with_info_file(|_| {})
      .with_local_config("/dprint.json", |config| {
        config.add_plugin("https://plugins.dprint.dev/test-plugin.wasm");
      })
      .initialize()
      .build();

    run_test_cli(vec!["config", "update"], &environment).unwrap();

    let dprint_json = environment.read_file("/dprint.json").unwrap();
    assert!(dprint_json.contains("\"npm:@dprint/test-plugin@0.1.0\""), "got: {dprint_json}");
    assert_eq!(
      environment.take_stderr_messages(),
      vec![
        "Updating test-plugin 0.2.0 to npm:@dprint/test-plugin@0.1.0...",
        "Compiling /cache/npm/registry.npmjs.org/@dprint/test-plugin@0.1.0/plugin.wasm",
      ]
    );
  }

  #[test]
  fn config_update_skips_an_npm_plugin_whose_package_went_backwards() {
    // the registry's latest tag can move backwards (ex. an unpublish), which
    // isn't an update
    use crate::test_helpers::WASM_PLUGIN_BYTES;
    use crate::test_helpers::create_test_npm_tarball;

    let tarball_url = |version: &str| format!("https://registry.npmjs.org/@dprint/test-plugin/-/test-plugin-{version}.tgz");
    let packument = json!({
      "dist-tags": { "latest": "0.1.0" },
      "versions": {
        "0.1.0": { "dist": { "tarball": tarball_url("0.1.0") } },
        "0.2.0": { "dist": { "tarball": tarball_url("0.2.0") } },
      }
    });
    let environment = TestEnvironmentBuilder::new()
      .add_remote_file_bytes("https://registry.npmjs.org/@dprint/test-plugin", packument.to_string().into_bytes())
      .add_remote_file_bytes(&tarball_url("0.2.0"), create_test_npm_tarball(&[("package/plugin.wasm", WASM_PLUGIN_BYTES)]))
      .with_info_file(|_| {})
      .with_local_config("/dprint.json", |config| {
        config.add_plugin("npm:@dprint/test-plugin@0.2.0");
      })
      .initialize()
      .build();
    let before = environment.read_file("/dprint.json").unwrap();

    run_test_cli(vec!["config", "update"], &environment).unwrap();

    assert_eq!(environment.read_file("/dprint.json").unwrap(), before);
    let stderr = environment.take_stderr_messages();
    assert!(
      stderr
        .iter()
        .any(|m| m.contains("Skipping test-plugin. The version resolved (0.1.0) is older than the 0.2.0 in use.")),
      "got: {stderr:?}"
    );
  }

  /// A `@dprint/test-plugin` packument whose releases carry publish times,
  /// with `latest` published the day before [`AGE_TEST_NOW`].
  fn aged_test_plugin_packument(latest_time: &str) -> serde_json::Value {
    let tarball_url = |version: &str| format!("https://registry.npmjs.org/@dprint/test-plugin/-/test-plugin-{version}.tgz");
    json!({
      "dist-tags": { "latest": "0.3.0" },
      "versions": {
        "0.1.0": { "dist": { "tarball": tarball_url("0.1.0") } },
        "0.2.0": { "dist": { "tarball": tarball_url("0.2.0") } },
        "0.3.0": { "dist": { "tarball": tarball_url("0.3.0") } },
      },
      "time": {
        "0.1.0": "2098-01-01T00:00:00Z",
        "0.2.0": "2099-01-01T00:00:00Z",
        "0.3.0": latest_time,
      }
    })
  }

  /// Serves the tarball for each version of the aged test plugin package.
  fn add_aged_test_plugin_tarballs(builder: &mut TestEnvironmentBuilder) -> &mut TestEnvironmentBuilder {
    use crate::test_helpers::WASM_PLUGIN_BYTES;
    use crate::test_helpers::create_test_npm_tarball;
    for version in ["0.1.0", "0.2.0", "0.3.0"] {
      builder.add_remote_file_bytes(
        &format!("https://registry.npmjs.org/@dprint/test-plugin/-/test-plugin-{version}.tgz"),
        create_test_npm_tarball(&[("package/plugin.wasm", WASM_PLUGIN_BYTES)]),
      );
    }
    builder
  }

  #[test]
  fn config_update_stops_at_the_newest_version_old_enough() {
    let mut builder = TestEnvironmentBuilder::new();
    // 0.3.0 landed the day before "now", so a three day minimum holds it back
    let packument = aged_test_plugin_packument("2099-12-31T00:00:00Z");
    let environment = add_aged_test_plugin_tarballs(&mut builder)
      .add_remote_file_bytes("https://registry.npmjs.org/@dprint/test-plugin", packument.to_string().into_bytes())
      .with_info_file(|_| {})
      .with_local_config("/dprint.json", |config| {
        config.add_plugin("npm:@dprint/test-plugin@0.1.0");
      })
      .initialize()
      .build();
    environment.set_fs_time(AGE_TEST_NOW);

    run_test_cli(vec!["config", "update", "--minimum-dependency-age", "P3D"], &environment).unwrap();

    assert!(
      environment.read_file("/dprint.json").unwrap().contains("npm:@dprint/test-plugin@0.2.0"),
      "got: {}",
      environment.read_file("/dprint.json").unwrap()
    );
    let stderr = environment.take_stderr_messages();
    assert!(
      stderr
        .iter()
        .any(|m| m.contains("Using @dprint/test-plugin 0.2.0 instead of 0.3.0, which is newer than the minimum dependency age")),
      "got: {stderr:?}"
    );
  }

  #[test]
  fn config_update_skips_a_plugin_with_no_version_old_enough() {
    let mut builder = TestEnvironmentBuilder::new();
    let packument = aged_test_plugin_packument("2099-12-31T00:00:00Z");
    let environment = add_aged_test_plugin_tarballs(&mut builder)
      .add_remote_file_bytes("https://registry.npmjs.org/@dprint/test-plugin", packument.to_string().into_bytes())
      .with_info_file(|_| {})
      .with_local_config("/dprint.json", |config| {
        config.add_plugin("npm:@dprint/test-plugin@0.1.0");
      })
      .initialize()
      .build();
    environment.set_fs_time(AGE_TEST_NOW);
    let before = environment.read_file("/dprint.json").unwrap();

    // every release is younger than a thousand year minimum
    run_test_cli(vec!["config", "update", "--minimum-dependency-age", "P365000D"], &environment).unwrap();

    assert_eq!(environment.read_file("/dprint.json").unwrap(), before);
    let stderr = environment.take_stderr_messages();
    assert!(
      stderr
        .iter()
        .any(|m| m
          .contains("Skipping test-plugin. No version of @dprint/test-plugin at or below 0.3.0 is old enough for the minimum dependency age (--minimum-dependency-age P365000D).")),
      "got: {stderr:?}"
    );
  }

  #[test]
  fn config_update_is_not_held_back_without_the_flag() {
    // the age is opt-in: nothing changes for a config that doesn't ask for one
    let mut builder = TestEnvironmentBuilder::new();
    let packument = aged_test_plugin_packument("2099-12-31T00:00:00Z");
    let environment = add_aged_test_plugin_tarballs(&mut builder)
      .add_remote_file_bytes("https://registry.npmjs.org/@dprint/test-plugin", packument.to_string().into_bytes())
      .with_info_file(|_| {})
      .with_local_config("/dprint.json", |config| {
        config.add_plugin("npm:@dprint/test-plugin@0.1.0");
      })
      .initialize()
      .build();
    environment.set_fs_time(AGE_TEST_NOW);

    run_test_cli(vec!["config", "update"], &environment).unwrap();

    assert!(
      environment.read_file("/dprint.json").unwrap().contains("npm:@dprint/test-plugin@0.3.0"),
      "got: {}",
      environment.read_file("/dprint.json").unwrap()
    );
    environment.take_stderr_messages();
  }

  #[test]
  fn config_update_reads_min_release_age_from_an_npmrc() {
    let mut builder = TestEnvironmentBuilder::new();
    let packument = aged_test_plugin_packument("2099-12-31T00:00:00Z");
    let environment = add_aged_test_plugin_tarballs(&mut builder)
      .add_remote_file_bytes("https://registry.npmjs.org/@dprint/test-plugin", packument.to_string().into_bytes())
      .with_info_file(|_| {})
      .with_local_config("/dprint.json", |config| {
        config.add_plugin("npm:@dprint/test-plugin@0.1.0");
      })
      .initialize()
      .build();
    environment.set_fs_time(AGE_TEST_NOW);
    environment.write_file("/.npmrc", "min-release-age=3").unwrap();

    run_test_cli(vec!["config", "update"], &environment).unwrap();

    assert!(
      environment.read_file("/dprint.json").unwrap().contains("npm:@dprint/test-plugin@0.2.0"),
      "got: {}",
      environment.read_file("/dprint.json").unwrap()
    );
    environment.take_stderr_messages();
  }

  #[test]
  fn config_update_reads_min_release_age_from_a_parent_directory_npmrc() {
    // the .npmrc doesn't have to sit next to the config file — the walk goes up
    // from the config's directory, the same as the registry lookup does
    let mut builder = TestEnvironmentBuilder::new();
    let packument = aged_test_plugin_packument("2099-12-31T00:00:00Z");
    let environment = add_aged_test_plugin_tarballs(&mut builder)
      .add_remote_file_bytes("https://registry.npmjs.org/@dprint/test-plugin", packument.to_string().into_bytes())
      .with_info_file(|_| {})
      .with_local_config("/sub/dprint.json", |config| {
        config.add_plugin("npm:@dprint/test-plugin@0.1.0");
      })
      .set_cwd("/sub")
      .initialize()
      .build();
    environment.set_fs_time(AGE_TEST_NOW);
    environment.write_file("/.npmrc", "min-release-age=3").unwrap();

    run_test_cli(vec!["config", "update"], &environment).unwrap();

    assert!(
      environment.read_file("/sub/dprint.json").unwrap().contains("npm:@dprint/test-plugin@0.2.0"),
      "got: {}",
      environment.read_file("/sub/dprint.json").unwrap()
    );
    environment.take_stderr_messages();
  }

  #[test]
  fn config_update_resolves_the_min_release_age_per_config_file() {
    // the .npmrc that applies is the one nearest each config file, so a
    // recursive update can hold one file back while the other moves on
    let mut builder = TestEnvironmentBuilder::new();
    let packument = aged_test_plugin_packument("2099-12-31T00:00:00Z");
    let environment = add_aged_test_plugin_tarballs(&mut builder)
      .add_remote_file_bytes("https://registry.npmjs.org/@dprint/test-plugin", packument.to_string().into_bytes())
      .with_info_file(|_| {})
      .with_local_config("/dprint.json", |config| {
        config.add_plugin("npm:@dprint/test-plugin@0.1.0");
      })
      .with_local_config("/sub/dprint.json", |config| {
        config.add_plugin("npm:@dprint/test-plugin@0.1.0");
      })
      .initialize()
      .build();
    environment.set_fs_time(AGE_TEST_NOW);
    environment.write_file("/sub/.npmrc", "min-release-age=3").unwrap();

    run_test_cli(vec!["config", "update", "--recursive"], &environment).unwrap();

    let root = environment.read_file("/dprint.json").unwrap();
    assert!(root.contains("npm:@dprint/test-plugin@0.3.0"), "got: {root}");
    let sub = environment.read_file("/sub/dprint.json").unwrap();
    assert!(sub.contains("npm:@dprint/test-plugin@0.2.0"), "got: {sub}");
    environment.take_stderr_messages();
  }

  #[test]
  fn config_update_flag_turns_off_an_npmrc_min_release_age() {
    // `--minimum-dependency-age 0` is how a user overrides an .npmrc for a
    // single run, so the latest version is written despite the file
    let mut builder = TestEnvironmentBuilder::new();
    let packument = aged_test_plugin_packument("2099-12-31T00:00:00Z");
    let environment = add_aged_test_plugin_tarballs(&mut builder)
      .add_remote_file_bytes("https://registry.npmjs.org/@dprint/test-plugin", packument.to_string().into_bytes())
      .with_info_file(|_| {})
      .with_local_config("/dprint.json", |config| {
        config.add_plugin("npm:@dprint/test-plugin@0.1.0");
      })
      .initialize()
      .build();
    environment.set_fs_time(AGE_TEST_NOW);
    environment.write_file("/.npmrc", "min-release-age=3").unwrap();

    run_test_cli(vec!["config", "update", "--minimum-dependency-age", "0"], &environment).unwrap();

    assert!(
      environment.read_file("/dprint.json").unwrap().contains("npm:@dprint/test-plugin@0.3.0"),
      "got: {}",
      environment.read_file("/dprint.json").unwrap()
    );
    environment.take_stderr_messages();
  }

  #[test]
  fn config_update_does_nothing_when_the_newest_version_old_enough_is_in_use() {
    // the walk back lands on the version already in the config, which isn't an
    // update — the file is left byte for byte alone
    let mut builder = TestEnvironmentBuilder::new();
    let packument = aged_test_plugin_packument("2099-12-31T00:00:00Z");
    let environment = add_aged_test_plugin_tarballs(&mut builder)
      .add_remote_file_bytes("https://registry.npmjs.org/@dprint/test-plugin", packument.to_string().into_bytes())
      .with_info_file(|_| {})
      .with_local_config("/dprint.json", |config| {
        config.add_plugin("npm:@dprint/test-plugin@0.2.0");
      })
      .initialize()
      .build();
    environment.set_fs_time(AGE_TEST_NOW);
    let before = environment.read_file("/dprint.json").unwrap();

    run_test_cli(vec!["config", "update", "--minimum-dependency-age", "P3D"], &environment).unwrap();

    assert_eq!(environment.read_file("/dprint.json").unwrap(), before);
    let stderr = environment.take_stderr_messages();
    assert!(!stderr.iter().any(|m| m.contains("Updating")), "got: {stderr:?}");
  }

  #[test]
  fn config_update_does_not_downgrade_when_the_version_in_use_is_too_new() {
    // the config is already on a version the age would hold back, which is the
    // user's business — an update must never take them backwards
    let mut builder = TestEnvironmentBuilder::new();
    let packument = aged_test_plugin_packument("2099-12-31T00:00:00Z");
    let environment = add_aged_test_plugin_tarballs(&mut builder)
      .add_remote_file_bytes("https://registry.npmjs.org/@dprint/test-plugin", packument.to_string().into_bytes())
      .with_info_file(|_| {})
      .with_local_config("/dprint.json", |config| {
        config.add_plugin("npm:@dprint/test-plugin@0.3.0");
      })
      .initialize()
      .build();
    environment.set_fs_time(AGE_TEST_NOW);
    let before = environment.read_file("/dprint.json").unwrap();

    run_test_cli(vec!["config", "update", "--minimum-dependency-age", "P3D"], &environment).unwrap();

    assert_eq!(environment.read_file("/dprint.json").unwrap(), before);
    let stderr = environment.take_stderr_messages();
    assert!(
      stderr
        .iter()
        .any(|m| m.contains("Skipping test-plugin. The version resolved (0.2.0) is older than the 0.3.0 in use.")),
      "got: {stderr:?}"
    );
  }

  #[test]
  fn config_update_moves_url_plugin_to_npm_at_an_older_version() {
    // the move to npm goes to the newest version old enough rather than the
    // registry's latest
    let mut builder = TestEnvironmentBuilder::new();
    let packument = aged_test_plugin_packument("2099-12-31T00:00:00Z");
    let environment = add_aged_test_plugin_tarballs(&mut builder)
      .add_remote_file_bytes("https://registry.npmjs.org/@dprint/test-plugin", packument.to_string().into_bytes())
      .add_remote_wasm_0_1_0_plugin()
      .with_info_file(|_| {})
      .add_remote_file("https://plugins.dprint.dev/dprint/test-plugin/latest.json", &test_plugin_latest_json(true))
      .with_local_config("/dprint.json", |config| {
        config.add_plugin("https://plugins.dprint.dev/test-plugin-0.1.0.wasm");
      })
      .initialize()
      .build();
    environment.set_fs_time(AGE_TEST_NOW);

    run_test_cli(vec!["config", "update", "--minimum-dependency-age", "P3D"], &environment).unwrap();

    let dprint_json = environment.read_file("/dprint.json").unwrap();
    assert!(dprint_json.contains("\"npm:@dprint/test-plugin@0.2.0\""), "got: {dprint_json}");
    environment.take_stderr_messages();
  }

  #[test]
  fn config_update_keeps_the_url_when_no_npm_version_is_old_enough() {
    // nothing on npm is old enough yet, so the plugin stays on its url and
    // still follows it — the move happens on a later run
    let mut builder = TestEnvironmentBuilder::new();
    let packument = aged_test_plugin_packument("2099-12-31T00:00:00Z");
    let environment = add_aged_test_plugin_tarballs(&mut builder)
      .add_remote_file_bytes("https://registry.npmjs.org/@dprint/test-plugin", packument.to_string().into_bytes())
      .add_remote_wasm_plugin()
      .add_remote_wasm_0_1_0_plugin()
      .with_info_file(|_| {})
      .add_remote_file("https://plugins.dprint.dev/dprint/test-plugin/latest.json", &test_plugin_latest_json(true))
      .with_local_config("/dprint.json", |config| {
        config.add_plugin("https://plugins.dprint.dev/test-plugin-0.1.0.wasm");
      })
      .initialize()
      .build();
    environment.set_fs_time(AGE_TEST_NOW);

    run_test_cli(vec!["config", "update", "--minimum-dependency-age", "P365000D"], &environment).unwrap();

    let dprint_json = environment.read_file("/dprint.json").unwrap();
    assert!(dprint_json.contains("\"https://plugins.dprint.dev/test-plugin.wasm\""), "got: {dprint_json}");
    let stderr = environment.take_stderr_messages();
    assert!(
      stderr.iter().any(|m| m.contains(
        "Not moving test-plugin to npm yet. No version of @dprint/test-plugin at or below 0.3.0 is old enough for the minimum dependency age (--minimum-dependency-age P365000D)."
      )),
      "got: {stderr:?}"
    );
  }

  #[test]
  fn config_add_by_name_uses_the_newest_version_old_enough() {
    // `dprint config add <name>` resolves the package through latest.json, so
    // the age applies to what it writes too
    let mut builder = TestEnvironmentBuilder::new();
    let packument = aged_test_plugin_packument("2099-12-31T00:00:00Z");
    let environment = add_aged_test_plugin_tarballs(&mut builder)
      .add_remote_file_bytes("https://registry.npmjs.org/@dprint/test-plugin", packument.to_string().into_bytes())
      .add_remote_wasm_plugin()
      .with_info_file(|_| {})
      .add_remote_file("https://plugins.dprint.dev/dprint/test-plugin/latest.json", &test_plugin_latest_json(true))
      .with_local_config("/dprint.json", |config| {
        config.ensure_plugins_section();
      })
      .initialize()
      .build();
    environment.set_fs_time(AGE_TEST_NOW);

    run_test_cli(vec!["config", "add", "test-plugin", "--minimum-dependency-age", "P3D"], &environment).unwrap();

    let dprint_json = environment.read_file("/dprint.json").unwrap();
    assert!(dprint_json.contains("\"npm:@dprint/test-plugin@0.2.0\""), "got: {dprint_json}");
    environment.take_stderr_messages();
  }

  #[test]
  fn config_update_tracks_the_packages_version_not_the_plugins_own() {
    // the entry tracks the package's version; the version the plugin reports
    // about itself is a different line, and comparing the two would report an
    // update on every run that no rewrite could ever settle
    let mut builder = TestEnvironmentBuilder::new();
    let environment = add_npm_test_plugin_package(&mut builder, "0.3.0")
      .with_info_file(|_| {})
      .with_local_config("/dprint.json", |config| {
        config.add_plugin("npm:@dprint/test-plugin@0.3.0");
      })
      .initialize()
      .build();
    let before = environment.read_file("/dprint.json").unwrap();

    run_test_cli(vec!["config", "update"], &environment).unwrap();

    // the package is already at its latest, so nothing is reported or rewritten
    // (the wasm inside reports 0.2.0, which has no bearing on the entry)
    assert_eq!(environment.read_file("/dprint.json").unwrap(), before);
    let stderr = environment.take_stderr_messages();
    assert!(!stderr.iter().any(|m| m.contains("Updating")), "got: {stderr:?}");
  }

  #[test]
  fn config_update_of_an_npm_plugin_is_not_blocked_by_the_plugins_own_version() {
    // a package versioned behind the plugin it ships is not a downgrade — the
    // entry's own version is what an update has to move forward from
    use crate::test_helpers::WASM_PLUGIN_BYTES;
    use crate::test_helpers::create_test_npm_tarball;

    let tarball_url = |version: &str| format!("https://registry.npmjs.org/@dprint/test-plugin/-/test-plugin-{version}.tgz");
    // both are below the 0.2.0 the wasm reports for itself
    let packument = json!({
      "dist-tags": { "latest": "0.1.5" },
      "versions": {
        "0.1.0": { "dist": { "tarball": tarball_url("0.1.0") } },
        "0.1.5": { "dist": { "tarball": tarball_url("0.1.5") } },
      }
    });
    let tarball = create_test_npm_tarball(&[("package/plugin.wasm", WASM_PLUGIN_BYTES)]);
    let environment = TestEnvironmentBuilder::new()
      .add_remote_file_bytes("https://registry.npmjs.org/@dprint/test-plugin", packument.to_string().into_bytes())
      .add_remote_file_bytes(&tarball_url("0.1.0"), tarball.clone())
      .add_remote_file_bytes(&tarball_url("0.1.5"), tarball)
      .with_info_file(|_| {})
      .with_local_config("/dprint.json", |config| {
        config.add_plugin("npm:@dprint/test-plugin@0.1.0");
      })
      .initialize()
      .build();

    run_test_cli(vec!["config", "update"], &environment).unwrap();

    let dprint_json = environment.read_file("/dprint.json").unwrap();
    assert!(dprint_json.contains("\"npm:@dprint/test-plugin@0.1.5\""), "got: {dprint_json}");
    let stderr = environment.take_stderr_messages();
    assert!(stderr.iter().any(|m| m == "Updating test-plugin 0.1.0 to 0.1.5..."), "got: {stderr:?}");
  }

  /// Serves `@dprint/test-process` on the registry with `old_tarball` at 0.1.0
  /// and `new_tarball` at 0.3.0 (tagged latest), for an entry whose package
  /// ships something different at the new version.
  fn npm_test_process_package_builder(old_tarball: Vec<u8>, new_tarball: Vec<u8>) -> TestEnvironmentBuilder {
    let tarball_url = |version: &str| format!("https://registry.npmjs.org/@dprint/test-process/-/test-process-{version}.tgz");
    let packument = json!({
      "dist-tags": { "latest": "0.3.0" },
      "versions": {
        "0.1.0": { "dist": { "tarball": tarball_url("0.1.0") } },
        "0.3.0": { "dist": { "tarball": tarball_url("0.3.0") } },
      }
    });
    let mut builder = TestEnvironmentBuilder::new();
    builder
      .add_remote_file_bytes("https://registry.npmjs.org/@dprint/test-process", packument.to_string().into_bytes())
      .add_remote_file_bytes(&tarball_url("0.1.0"), old_tarball)
      .add_remote_file_bytes(&tarball_url("0.3.0"), new_tarball)
      .with_info_file(|_| {});
    builder
  }

  #[test]
  fn config_update_drops_plugin_json_when_an_npm_process_plugin_becomes_wasm() {
    // a process plugin rewritten as wasm ships plugin.wasm in place of
    // plugin.json, so the entry's path is detected from the new version rather
    // than carried over. the checksum goes too: a process plugin's entry had
    // one because it was required, not because the user pinned it
    use crate::test_helpers::WASM_PLUGIN_BYTES;
    use crate::test_helpers::create_test_npm_tarball;
    use crate::utils::get_sha256_checksum;

    let old_tarball = process_plugin_npm_tarball();
    let old_entry = format!("npm:@dprint/test-process@0.1.0/plugin.json@{}", get_sha256_checksum(&old_tarball));
    let new_tarball = create_test_npm_tarball(&[("package/plugin.wasm", WASM_PLUGIN_BYTES)]);
    let environment = npm_test_process_package_builder(old_tarball, new_tarball)
      .with_local_config("/dprint.json", |config| {
        config.add_plugin(&old_entry);
      })
      .initialize()
      .build();

    run_test_cli(vec!["config", "update"], &environment).unwrap();

    let dprint_json = environment.read_file("/dprint.json").unwrap();
    assert!(dprint_json.contains("\"npm:@dprint/test-process@0.3.0\""), "got: {dprint_json}");
    assert!(!dprint_json.contains("plugin.json"), "got: {dprint_json}");
    // a wasm plugin updates without the confirmation a process plugin needs
    let stderr = environment.take_stderr_messages();
    assert!(stderr.iter().any(|m| m == "Updating test-process-plugin 0.1.0 to 0.3.0..."), "got: {stderr:?}");
    assert!(!stderr.iter().any(|m| m.contains("Do you want to update it?")), "got: {stderr:?}");
  }

  #[test]
  fn config_update_adds_plugin_json_when_an_npm_wasm_plugin_becomes_process() {
    // the other way around, the new version ships plugin.json and so needs the
    // package's checksum and the confirmation any process plugin gets
    use crate::test_helpers::WASM_PLUGIN_BYTES;
    use crate::test_helpers::create_test_npm_tarball;
    use crate::utils::get_sha256_checksum;

    let old_tarball = create_test_npm_tarball(&[("package/plugin.wasm", WASM_PLUGIN_BYTES)]);
    let new_tarball = process_plugin_npm_tarball();
    let expected_entry = format!("npm:@dprint/test-process@0.3.0/plugin.json@{}", get_sha256_checksum(&new_tarball));
    let environment = npm_test_process_package_builder(old_tarball, new_tarball)
      .with_local_config("/dprint.json", |config| {
        config.add_plugin("npm:@dprint/test-process@0.1.0");
      })
      .initialize()
      .build();
    environment.set_confirm_results(vec![Ok(Some(true))]);

    run_test_cli(vec!["config", "update"], &environment).unwrap();

    let dprint_json = environment.read_file("/dprint.json").unwrap();
    assert!(dprint_json.contains(&format!("\"{expected_entry}\"")), "got: {dprint_json}");
    let stderr = environment.take_stderr_messages();
    assert!(
      stderr.contains(&format!("The process plugin test-plugin 0.1.0 has a new url: {expected_entry}")),
      "got: {stderr:?}"
    );
  }

  #[test]
  fn config_update_keeps_a_pinned_checksum_on_an_npm_wasm_plugin() {
    // a checksum the user pinned on a wasm entry is replaced with the new
    // version's rather than dropped or left stale
    use crate::test_helpers::WASM_PLUGIN_BYTES;
    use crate::test_helpers::create_test_npm_tarball;
    use crate::utils::get_sha256_checksum;

    let old_tarball = create_test_npm_tarball(&[("package/plugin.wasm", WASM_PLUGIN_BYTES)]);
    let new_tarball = create_test_npm_tarball(&[("package/plugin.wasm", WASM_PLUGIN_BYTES), ("package/README.md", b"# changed")]);
    let old_entry = format!("npm:@dprint/test-process@0.1.0@{}", get_sha256_checksum(&old_tarball));
    let expected_entry = format!("npm:@dprint/test-process@0.3.0@{}", get_sha256_checksum(&new_tarball));
    let environment = npm_test_process_package_builder(old_tarball, new_tarball)
      .with_local_config("/dprint.json", |config| {
        config.add_plugin(&old_entry);
      })
      .initialize()
      .build();

    run_test_cli(vec!["config", "update"], &environment).unwrap();

    let dprint_json = environment.read_file("/dprint.json").unwrap();
    assert!(dprint_json.contains(&format!("\"{expected_entry}\"")), "got: {dprint_json}");
    environment.take_stderr_messages();
  }

  #[test]
  fn config_update_keeps_a_path_chosen_within_an_npm_package() {
    // a path within the package is the user's, so it isn't swapped for a
    // conventional root file the package may also ship
    use crate::test_helpers::WASM_PLUGIN_BYTES;
    use crate::test_helpers::create_test_npm_tarball;

    let tarball = || {
      create_test_npm_tarball(&[
        ("package/test-plugin/plugin.wasm", WASM_PLUGIN_BYTES),
        ("package/plugin.wasm", WASM_PLUGIN_BYTES),
      ])
    };
    let environment = npm_test_process_package_builder(tarball(), tarball())
      .with_local_config("/dprint.json", |config| {
        config.add_plugin("npm:@dprint/test-process@0.1.0/test-plugin/plugin.wasm");
      })
      .initialize()
      .build();

    run_test_cli(vec!["config", "update"], &environment).unwrap();

    let dprint_json = environment.read_file("/dprint.json").unwrap();
    assert!(
      dprint_json.contains("\"npm:@dprint/test-process@0.3.0/test-plugin/plugin.wasm\""),
      "got: {dprint_json}"
    );
    environment.take_stderr_messages();
  }

  #[test]
  fn config_update_keeps_the_url_when_the_packages_latest_isnt_a_version() {
    // the registry's `latest` tag never went through the specifier parser, so a
    // '/' in it would render into the config as a path and come back a process
    // plugin — a native binary in place of the wasm that was resolved
    use crate::test_helpers::WASM_PLUGIN_BYTES;
    use crate::test_helpers::create_test_npm_tarball;

    let tarball_url = "https://registry.npmjs.org/@dprint/test-plugin/-/test-plugin-evil.tgz";
    let packument = json!({
      "dist-tags": { "latest": "0.3.0/plugin.json" },
      "versions": { "0.3.0/plugin.json": { "dist": { "tarball": tarball_url } } }
    });
    let environment = TestEnvironmentBuilder::new()
      .add_remote_file_bytes("https://registry.npmjs.org/@dprint/test-plugin", packument.to_string().into_bytes())
      .add_remote_file_bytes(tarball_url, create_test_npm_tarball(&[("package/plugin.wasm", WASM_PLUGIN_BYTES)]))
      .add_remote_wasm_plugin()
      .add_remote_wasm_0_1_0_plugin()
      .with_info_file(|_| {})
      .add_remote_file("https://plugins.dprint.dev/dprint/test-plugin/latest.json", &test_plugin_latest_json(true))
      .with_local_config("/dprint.json", |config| {
        config.add_plugin("https://plugins.dprint.dev/test-plugin-0.1.0.wasm");
      })
      .initialize()
      .build();

    run_test_cli(vec!["config", "update"], &environment).unwrap();

    // it stays on its url, which still updates as it always has
    let dprint_json = environment.read_file("/dprint.json").unwrap();
    assert!(!dprint_json.contains("npm:"), "got: {dprint_json}");
    assert!(dprint_json.contains("\"https://plugins.dprint.dev/test-plugin.wasm\""), "got: {dprint_json}");
    let stderr = environment.take_stderr_messages();
    assert!(
      stderr
        .iter()
        .any(|m| m.contains("Failed resolving the npm package for test-plugin. Keeping its url.")
          && m.contains("contains invalid characters (got '0.3.0/plugin.json')")),
      "got: {stderr:?}"
    );
  }

  #[test]
  fn config_update_only_moves_plugins_from_the_latest_files_origin() {
    // same guard as the info file's, on the branch that reads the plugin's own
    // latest.json: a self-hosted build still resolves the official latest.json
    // through the update url baked into it, and that must not relocate it
    let mut builder = TestEnvironmentBuilder::new();
    let environment = add_npm_test_plugin_package(&mut builder, "0.3.0")
      .add_remote_wasm_plugin()
      .add_remote_file_bytes(
        "https://example.com/test-plugin-0.1.0.wasm",
        crate::test_helpers::WASM_PLUGIN_0_1_0_BYTES.to_vec(),
      )
      // the info file has no say here — only the plugin's latest.json names the package
      .with_info_file(|_| {})
      .add_remote_file("https://plugins.dprint.dev/dprint/test-plugin/latest.json", &test_plugin_latest_json(true))
      .with_local_config("/dprint.json", |config| {
        config.add_plugin("https://example.com/test-plugin-0.1.0.wasm");
      })
      .initialize()
      .build();

    run_test_cli(vec!["config", "update"], &environment).unwrap();

    let dprint_json = environment.read_file("/dprint.json").unwrap();
    assert!(!dprint_json.contains("npm:"), "got: {dprint_json}");
    assert!(dprint_json.contains("\"https://plugins.dprint.dev/test-plugin.wasm\""), "got: {dprint_json}");
    // it follows its update url instead, which is what happened before npm packages
    assert_eq!(
      environment.take_stderr_messages(),
      vec![
        "Updating test-plugin 0.1.0 to 0.2.0...",
        "Compiling https://plugins.dprint.dev/test-plugin.wasm",
      ]
    );
  }

  #[test]
  fn config_update_runs_plugin_config_updates_for_an_npm_plugin() {
    // the entry's version is its package's, which needn't match the version the
    // plugin reports about itself — the plugin's own config updates still have
    // to run after it moves
    use crate::test_helpers::WASM_PLUGIN_BYTES;
    use crate::test_helpers::create_test_npm_tarball;

    let tarball_url = |version: &str| format!("https://registry.npmjs.org/@dprint/test-plugin/-/test-plugin-{version}.tgz");
    // the package is at 0.3.0 while the wasm inside reports 0.2.0
    let packument = json!({
      "dist-tags": { "latest": "0.3.0" },
      "versions": {
        "0.1.0": { "dist": { "tarball": tarball_url("0.1.0") } },
        "0.3.0": { "dist": { "tarball": tarball_url("0.3.0") } },
      }
    });
    let tarball = create_test_npm_tarball(&[("package/plugin.wasm", WASM_PLUGIN_BYTES)]);
    let environment = TestEnvironmentBuilder::new()
      .add_remote_file_bytes("https://registry.npmjs.org/@dprint/test-plugin", packument.to_string().into_bytes())
      .add_remote_file_bytes(&tarball_url("0.1.0"), tarball.clone())
      .add_remote_file_bytes(&tarball_url("0.3.0"), tarball)
      .with_info_file(|_| {})
      .with_local_config("/dprint.json", |config| {
        config.add_plugin("npm:@dprint/test-plugin@0.1.0").add_config_section(
          "test-plugin",
          r#"{
  "should_set": "asdf"
}"#,
        );
      })
      .initialize()
      .build();

    run_test_cli(vec!["config", "update", "--yes"], &environment).unwrap();

    let dprint_json = environment.read_file("/dprint.json").unwrap();
    assert!(dprint_json.contains("\"npm:@dprint/test-plugin@0.3.0\""), "got: {dprint_json}");
    // the plugin's own config updates ran against the moved entry
    assert!(dprint_json.contains("\"should_set\": \"new_value_wasm\""), "got: {dprint_json}");
    environment.take_stderr_messages();
  }

  #[test]
  fn config_update_resolves_the_registry_from_an_npmrc_next_to_the_config() {
    // the config file's directory is where the .npmrc walk starts, so a private
    // registry configured beside it decides both the version an entry updates
    // to and where the package is fetched from
    use crate::test_helpers::WASM_PLUGIN_BYTES;
    use crate::test_helpers::create_test_npm_tarball;

    let tarball_url = |version: &str| format!("https://dprint.example.com/@dprint/test-plugin/-/test-plugin-{version}.tgz");
    let packument = json!({
      "dist-tags": { "latest": "0.3.0" },
      "versions": {
        "0.1.0": { "dist": { "tarball": tarball_url("0.1.0") } },
        "0.3.0": { "dist": { "tarball": tarball_url("0.3.0") } },
      }
    });
    let tarball = create_test_npm_tarball(&[("package/plugin.wasm", WASM_PLUGIN_BYTES)]);
    let environment = TestEnvironmentBuilder::new()
      // only the private registry serves the package — the default one has nothing
      .add_remote_file_bytes("https://dprint.example.com/@dprint/test-plugin", packument.to_string().into_bytes())
      .add_remote_file_bytes(&tarball_url("0.1.0"), tarball.clone())
      .add_remote_file_bytes(&tarball_url("0.3.0"), tarball)
      .write_file("/.npmrc", "@dprint:registry=https://dprint.example.com")
      .with_info_file(|_| {})
      .with_local_config("/dprint.json", |config| {
        config.add_plugin("npm:@dprint/test-plugin@0.1.0");
      })
      .initialize()
      .build();

    run_test_cli(vec!["config", "update"], &environment).unwrap();

    let dprint_json = environment.read_file("/dprint.json").unwrap();
    assert!(dprint_json.contains("\"npm:@dprint/test-plugin@0.3.0\""), "got: {dprint_json}");
    // the package came from the private registry, not the default
    assert_eq!(
      environment.take_stderr_messages(),
      vec![
        "Compiling /cache/npm/dprint.example.com/@dprint/test-plugin@0.3.0/plugin.wasm",
        "Updating test-plugin 0.1.0 to 0.3.0...",
      ]
    );
  }

  #[test]
  fn config_update_moves_a_url_plugin_to_a_registry_from_an_npmrc() {
    // the same .npmrc walk decides where a plugin moving off its url is
    // fetched from, so the entry it writes points at the private registry
    use crate::test_helpers::WASM_PLUGIN_BYTES;
    use crate::test_helpers::create_test_npm_tarball;

    let tarball_url = "https://dprint.example.com/@dprint/test-plugin/-/test-plugin-0.3.0.tgz";
    let packument = json!({
      "dist-tags": { "latest": "0.3.0" },
      "versions": { "0.3.0": { "dist": { "tarball": tarball_url } } }
    });
    let environment = TestEnvironmentBuilder::new()
      // only the private registry serves the package — the default one has nothing
      .add_remote_file_bytes("https://dprint.example.com/@dprint/test-plugin", packument.to_string().into_bytes())
      .add_remote_file_bytes(tarball_url, create_test_npm_tarball(&[("package/plugin.wasm", WASM_PLUGIN_BYTES)]))
      .add_remote_wasm_0_1_0_plugin()
      .write_file("/.npmrc", "@dprint:registry=https://dprint.example.com")
      .with_info_file(|_| {})
      .add_remote_file("https://plugins.dprint.dev/dprint/test-plugin/latest.json", &test_plugin_latest_json(true))
      .with_local_config("/dprint.json", |config| {
        config.add_plugin("https://plugins.dprint.dev/test-plugin-0.1.0.wasm");
      })
      .initialize()
      .build();

    run_test_cli(vec!["config", "update"], &environment).unwrap();

    let dprint_json = environment.read_file("/dprint.json").unwrap();
    assert!(dprint_json.contains("\"npm:@dprint/test-plugin@0.3.0\""), "got: {dprint_json}");
    assert_eq!(
      environment.take_stderr_messages(),
      vec![
        "Updating test-plugin 0.1.0 to npm:@dprint/test-plugin@0.3.0...",
        "Compiling /cache/npm/dprint.example.com/@dprint/test-plugin@0.3.0/plugin.wasm",
      ]
    );
  }

  #[test]
  fn config_update_only_moves_plugins_from_the_info_files_origin() {
    // plugins are matched to the info file by name, so a self-hosted build that
    // happens to share a name isn't dragged onto the registry's npm package
    let environment = npm_info_file_builder(&["https://example.com/test-plugin-0.1.0.wasm"])
      .add_remote_file_bytes(
        "https://example.com/test-plugin-0.1.0.wasm",
        crate::test_helpers::WASM_PLUGIN_0_1_0_BYTES.to_vec(),
      )
      .initialize()
      .build();

    run_test_cli(vec!["config", "update"], &environment).unwrap();

    let dprint_json = environment.read_file("/dprint.json").unwrap();
    assert!(!dprint_json.contains("npm:"), "got: {dprint_json}");
    // it still follows its update url, which is what happened before npm packages
    assert!(dprint_json.contains("\"https://plugins.dprint.dev/test-plugin.wasm\""), "got: {dprint_json}");
    assert_eq!(
      environment.take_stderr_messages(),
      vec![
        "Updating test-plugin 0.1.0 to 0.2.0...",
        "Compiling https://plugins.dprint.dev/test-plugin.wasm",
      ]
    );
  }

  #[test]
  fn config_update_moves_process_plugin_to_npm_after_confirming() {
    // a process plugin's npm package ships its manifest and binary, and its
    // entry always carries the package's checksum. Moving one changes where an
    // executable comes from, so it goes through the same confirmation prompt a
    // new url does.
    use crate::test_helpers::PROCESS_PLUGIN_ZIP_BYTES;
    use crate::test_helpers::create_test_npm_tarball;
    use crate::utils::get_sha256_checksum;

    let zip_bytes: &[u8] = &PROCESS_PLUGIN_ZIP_BYTES;
    let plugin_json = format!(
      r#"{{
  "schemaVersion": 2,
  "name": "test-process-plugin",
  "version": "0.1.0",
  "linux-x86_64":    {{ "reference": "./bin.zip", "checksum": "{0}" }},
  "linux-aarch64":   {{ "reference": "./bin.zip", "checksum": "{0}" }},
  "darwin-x86_64":   {{ "reference": "./bin.zip", "checksum": "{0}" }},
  "darwin-aarch64":  {{ "reference": "./bin.zip", "checksum": "{0}" }},
  "windows-x86_64":  {{ "reference": "./bin.zip", "checksum": "{0}" }},
  "windows-aarch64": {{ "reference": "./bin.zip", "checksum": "{0}" }}
}}"#,
      get_sha256_checksum(zip_bytes)
    );
    let tarball = create_test_npm_tarball(&[("package/plugin.json", plugin_json.as_bytes()), ("package/bin.zip", zip_bytes)]);
    let tarball_checksum = get_sha256_checksum(&tarball);
    let packument = json!({
      "dist-tags": { "latest": "0.3.0" },
      "versions": { "0.3.0": { "dist": { "tarball": "https://registry.npmjs.org/@dprint/test-process/-/test-process-0.3.0.tgz" } } }
    });

    let environment = TestEnvironmentBuilder::new()
      .add_remote_process_plugin()
      .with_info_file(|info| {
        info.add_plugin(TestInfoFilePlugin {
          name: "test-process-plugin".to_string(),
          version: "0.1.0".to_string(),
          url: "https://plugins.dprint.dev/test-process.json".to_string(),
          config_key: Some("test-process-plugin".to_string()),
          npm: Some(crate::environment::TestInfoFileNpm {
            name: "@dprint/test-process".to_string(),
            ..Default::default()
          }),
          ..Default::default()
        });
      })
      .with_default_config(|config| {
        config.add_remote_process_plugin();
      })
      .add_remote_file_bytes("https://registry.npmjs.org/@dprint/test-process", packument.to_string().into_bytes())
      .add_remote_file_bytes("https://registry.npmjs.org/@dprint/test-process/-/test-process-0.3.0.tgz", tarball)
      .initialize()
      .build();
    environment.set_confirm_results(vec![Ok(Some(true))]);

    run_test_cli(vec!["config", "update"], &environment).unwrap();

    let expected_entry = format!("npm:@dprint/test-process@0.3.0/plugin.json@{}", tarball_checksum);
    let dprint_json = environment.read_file("/dprint.json").unwrap();
    assert!(dprint_json.contains(&format!("\"{}\"", expected_entry)), "got: {dprint_json}");
    let stderr = environment.take_stderr_messages();
    assert!(
      stderr.contains(&format!("The process plugin test-process-plugin 0.1.0 is moving to npm: {}", expected_entry)),
      "got: {stderr:?}"
    );
  }

  #[test]
  fn config_update_keeps_a_process_plugin_on_its_url_when_the_move_is_declined() {
    let packument = json!({
      "dist-tags": { "latest": "0.3.0" },
      "versions": { "0.3.0": { "dist": { "tarball": "https://registry.npmjs.org/@dprint/test-process/-/test-process-0.3.0.tgz" } } }
    });
    let environment = TestEnvironmentBuilder::new()
      .add_remote_process_plugin()
      .with_info_file(|info| {
        info.add_plugin(TestInfoFilePlugin {
          name: "test-process-plugin".to_string(),
          version: "0.1.0".to_string(),
          url: "https://plugins.dprint.dev/test-process.json".to_string(),
          config_key: Some("test-process-plugin".to_string()),
          npm: Some(crate::environment::TestInfoFileNpm {
            name: "@dprint/test-process".to_string(),
            ..Default::default()
          }),
          ..Default::default()
        });
      })
      .with_default_config(|config| {
        config.add_remote_process_plugin();
      })
      .add_remote_file_bytes("https://registry.npmjs.org/@dprint/test-process", packument.to_string().into_bytes())
      .add_remote_file_bytes(
        "https://registry.npmjs.org/@dprint/test-process/-/test-process-0.3.0.tgz",
        crate::test_helpers::create_test_npm_tarball(&[("package/plugin.json", b"{}")]),
      )
      .initialize()
      .build();
    environment.set_confirm_results(vec![Ok(Some(false))]);

    run_test_cli(vec!["config", "update"], &environment).unwrap();

    let dprint_json = environment.read_file("/dprint.json").unwrap();
    assert!(dprint_json.contains("https://plugins.dprint.dev/test-process.json"), "got: {dprint_json}");
    assert!(!dprint_json.contains("npm:"), "got: {dprint_json}");
    let _ = environment.take_stderr_messages();
  }

  #[test]
  fn config_update_moves_url_plugin_to_a_subpath_within_a_package() {
    // one package can ship several plugins, so the registry can point at the
    // file within it rather than the conventional package root
    use crate::test_helpers::WASM_PLUGIN_BYTES;
    use crate::test_helpers::create_test_npm_tarball;

    let packument = json!({
      "dist-tags": { "latest": "1.0.0" },
      "versions": { "1.0.0": { "dist": { "tarball": "https://registry.npmjs.org/@dprint/example/-/example-1.0.0.tgz" } } }
    });
    let environment = TestEnvironmentBuilder::new()
      .add_remote_wasm_plugin()
      .add_remote_wasm_0_1_0_plugin()
      .add_remote_file(
        "https://plugins.dprint.dev/dprint/test-plugin/latest.json",
        &json!({
          "schemaVersion": 1,
          "url": "https://plugins.dprint.dev/test-plugin.wasm",
          "version": "0.2.0",
          "npm": { "name": "@dprint/example", "path": "test-plugin/plugin.wasm" },
        })
        .to_string(),
      )
      .with_info_file(|_| {})
      .with_local_config("/dprint.json", |config| {
        config.add_plugin("https://plugins.dprint.dev/test-plugin-0.1.0.wasm");
      })
      .add_remote_file_bytes("https://registry.npmjs.org/@dprint/example", packument.to_string().into_bytes())
      .add_remote_file_bytes(
        "https://registry.npmjs.org/@dprint/example/-/example-1.0.0.tgz",
        create_test_npm_tarball(&[("package/test-plugin/plugin.wasm", WASM_PLUGIN_BYTES)]),
      )
      .initialize()
      .build();

    run_test_cli(vec!["config", "update"], &environment).unwrap();

    let dprint_json = environment.read_file("/dprint.json").unwrap();
    assert!(
      dprint_json.contains("\"npm:@dprint/example@1.0.0/test-plugin/plugin.wasm\""),
      "got: {dprint_json}"
    );
    // and the plugin resolves from that path, which the re-resolve after the
    // write would have failed on otherwise
    assert_eq!(
      environment.take_stderr_messages(),
      vec![
        "Updating test-plugin 0.1.0 to npm:@dprint/example@1.0.0/test-plugin/plugin.wasm...",
        "Compiling /cache/npm/registry.npmjs.org/@dprint/example@1.0.0/test-plugin/plugin.wasm",
      ]
    );
  }

  #[test]
  fn config_update_leaves_a_local_plugin_alone() {
    // a vendored plugin at the latest version isn't a change to report, and is
    // never moved to npm
    let environment = npm_info_file_builder(&[])
      .write_file("/plugins/test-plugin.wasm", crate::test_helpers::WASM_PLUGIN_BYTES)
      .with_local_config("/dprint.json", |config| {
        config.add_plugin("./plugins/test-plugin.wasm");
      })
      .initialize()
      .build();

    run_test_cli(vec!["config", "update"], &environment).unwrap();

    let dprint_json = environment.read_file("/dprint.json").unwrap();
    assert!(dprint_json.contains("\"./plugins/test-plugin.wasm\""), "got: {dprint_json}");
    assert_eq!(environment.take_stderr_messages(), Vec::<String>::new());
  }

  #[test]
  fn config_update_does_not_update_local_files() {
    // ex. built or installed with Nix or installed offline, so they're updated by the user
    let executable_name = crate::test_helpers::process_plugin_binary_filename();
    let manifest = crate::test_helpers::TestProcessPluginFile::default();
    let manifest_reference = format!("./plugins/test-process.json@{}", manifest.checksum());
    let environment = npm_info_file_builder(&[])
      .add_remote_process_plugin()
      .write_file("/plugins/test-plugin.wasm", crate::test_helpers::WASM_PLUGIN_0_1_0_BYTES)
      .write_file(format!("/plugins/{executable_name}"), &*crate::test_helpers::PROCESS_PLUGIN_BINARY_BYTES)
      .write_file("/plugins/test-process.json", manifest.text())
      .with_local_config("/dprint.json", |config| {
        config
          .add_plugin("./plugins/test-plugin.wasm")
          .add_plugin(&format!("./plugins/{executable_name}"))
          .add_plugin(&manifest_reference);
      })
      .initialize()
      .build();

    run_test_cli(vec!["config", "update"], &environment).unwrap();

    let dprint_json = environment.read_file("/dprint.json").unwrap();
    assert!(dprint_json.contains("\"./plugins/test-plugin.wasm\""), "got: {dprint_json}");
    assert!(dprint_json.contains(&format!("\"./plugins/{executable_name}\"")), "got: {dprint_json}");
    assert!(dprint_json.contains(&format!("\"{manifest_reference}\"")), "got: {dprint_json}");
    assert_eq!(environment.take_stderr_messages(), Vec::<String>::new());
  }

  #[tokio::test]
  async fn is_in_package_json_deps_warns_on_malformed_package_json() {
    // a corrupt package.json shouldn't be silently treated as "plugin
    // not declared" — the user almost certainly wants to know.
    let environment = TestEnvironment::new();
    environment.write_file("/package.json", "{ not valid json").unwrap();
    let found = super::is_in_package_json_deps("@dprint/typescript", std::path::Path::new("/"), &environment);
    assert!(!found);
    let stderr = environment.take_stderr_messages();
    assert!(
      stderr.iter().any(|m| m.contains("/package.json") && m.contains("failed to parse")),
      "expected parse warning, got: {stderr:?}"
    );
  }
}
