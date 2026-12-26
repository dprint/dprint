use std::borrow::Cow;
use std::collections::HashSet;
use std::path::Path;
use std::path::PathBuf;
use std::rc::Rc;

use boxed_error::Boxed;
use deno_terminal::colors;
use dprint_core::async_runtime::FutureExt;
use dprint_core::async_runtime::LocalBoxFuture;
use dprint_core::async_runtime::future;
use dprint_core::configuration::ConfigKeyValue;
use dprint_core::plugins::error_to_string;
use indexmap::IndexMap;
use thiserror::Error;

use crate::arg_parser::CliArgs;
use crate::arg_parser::ConfigDiscovery;
use crate::arg_parser::SubCommand;
use crate::cache::RemoteCacheMode;
use crate::configuration::ConfigMap;
use crate::configuration::ConfigMapValue;
use crate::configuration::DeserializeConfigError;
use crate::configuration::deserialize_config;
use crate::environment::CanonicalizedPathBuf;
use crate::environment::Environment;
use crate::incremental::IncrementalMode;
use crate::patterns::ConfigPatternBases;
use crate::patterns::new_config_glob_pattern;
use crate::patterns::process_config_pattern;
use crate::patterns::relative_to_descendant_dir;
use crate::plugins::ParsePluginSourceReferenceError;
use crate::plugins::PluginSourceReference;
use crate::plugins::parse_plugin_source_reference;
use crate::utils::DownloadPolicy;
use crate::utils::Downloader;
use crate::utils::GlobPatternKind;
use crate::utils::ParseNpmSpecifierError;
use crate::utils::PathSource;
use crate::utils::PluginKind;
use crate::utils::PromptError;
use crate::utils::ResolveUrlOrFilePathError;
use crate::utils::ResolvedFilePathWithBytes;
use crate::utils::ResolvedFilePathWithText;
use crate::utils::ResolvedFilePathWithTextRef;
use crate::utils::ShowConfirmStrategy;
use crate::utils::UntrustedDownloadError;
use crate::utils::VerifyChecksumError;
use crate::utils::get_sha256_checksum;
use crate::utils::is_negated_glob;
use crate::utils::is_url_cached;
use crate::utils::non_negated_glob;
use crate::utils::parse_npm_specifier;
use crate::utils::resolve_url_or_file_path_to_file_with_cache;
use crate::utils::resolve_url_or_file_path_to_path_source;
use crate::utils::verify_sha256_checksum;

use super::resolve_main_config_path::ResolveMainConfigPathError;
use super::resolve_main_config_path::ResolvedConfigPathWithText;
use super::resolve_main_config_path::get_config_file_display;
use super::resolve_main_config_path::get_config_file_lookup;
use super::resolve_main_config_path::get_config_file_path;
use super::resolve_main_config_path::get_default_config_file_in_ancestor_directories;
use super::resolve_main_config_path::resolve_main_config_path_and_bytes;
use super::resolve_npm_extends::NpmExtendsResolver;
use super::resolve_npm_extends::ResolveNpmExtendsError;

#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedConfig {
  pub source: PathSource,
  /// The folder that should be considered the "root".
  pub base_path: CanonicalizedPathBuf,
  /// The directory the config file's anchored patterns (ex. `src/**/*.ts`) are
  /// relative to when it's not the base path. This is set for a config file in
  /// a `.config` directory and when a config file specified via `--config`
  /// governs explicitly specified paths outside its directory.
  pub anchored_patterns_base_path: Option<CanonicalizedPathBuf>,
  /// Whether this is the user's global configuration file.
  pub is_global: bool,
  /// The path a local config file was found at when that isn't its canonical
  /// path (see `get_config_file_found_path`), which is what identifies it.
  pub found_path: Option<PathBuf>,
  pub includes: Option<Vec<String>>,
  pub excludes: Option<Vec<String>>,
  pub plugins: Vec<PluginSourceReference>,
  pub incremental: Option<IncrementalMode>,
  /// The incremental cache directory resolved relative to this project's own configuration file.
  pub incremental_cache_dir: Option<PathBuf>,
  /// Maps a shebang line (ex. `#!/usr/bin/env bash`) to a file extension so
  /// extensionless scripts can be routed to a plugin.
  pub shebangs: Option<IndexMap<String, String>>,
  /// Whether the configuration file should inherit the plugins and configuration
  /// of the closest configuration file in an ancestor directory.
  pub inherit: Option<bool>,
  pub config_map: ConfigMap,
  /// The `config_map` with only what was specified in local configuration and
  /// in remote configuration that trusted configuration extended with a checksum.
  ///
  /// IMPORTANT: This is what process plugins are configured with. Process plugins
  /// don't run sandboxed, so remote configuration could otherwise get them to
  /// do something like run commands of its choosing (ex. dprint-plugin-exec).
  pub trusted_config_map: ConfigMap,
  /// Keys of the plugin configurations in `config_map` that were only specified
  /// in an extended configuration file. It's not an error for these to not have
  /// a matching plugin because a shared config may configure more plugins than
  /// the ones being used.
  pub extended_only_plugin_config_keys: HashSet<String>,
  /// The local files besides the config file that it was resolved from (ex.
  /// a config file it extends or inherits from), so a change to one changes
  /// what it resolves to.
  pub local_dependencies: Vec<PathBuf>,
}

impl ResolvedConfig {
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

  /// Gets the directories the config file's patterns are relative to.
  pub fn pattern_bases(&self) -> ConfigPatternBases<'_> {
    ConfigPatternBases {
      floating: &self.base_path,
      anchored: self.anchored_patterns_base_path.as_ref().unwrap_or(&self.base_path),
    }
  }

  /// Bases the config at the root directory of explicitly specified paths
  /// outside its directory so it governs them.
  ///
  /// The patterns of a config file specified via `--config` that match at any
  /// depth (ex. `**/*.ts`) then apply to those paths, while its anchored
  /// patterns (ex. `src/**/*.ts`) stay relative to the config file's directory.
  pub fn rebase_for_outside_paths(&mut self, root_dir: CanonicalizedPathBuf, is_config_arg: bool) {
    // Paths hashed relative to another root must not share the project's incremental file.
    self.incremental_cache_dir = None;
    let previous_base_path = std::mem::replace(&mut self.base_path, root_dir);
    if is_config_arg && self.anchored_patterns_base_path.is_none() {
      self.anchored_patterns_base_path = Some(previous_base_path);
    }
  }
}

#[derive(Debug, Boxed)]
pub struct ResolveConfigError(pub Box<ResolveConfigErrorKind>);

#[derive(Debug, Error)]
pub enum ResolveConfigErrorKind {
  #[error(
    "No config file found at {}. Did you mean to create (dprint init) or specify one (--config <path>)?\n\n{}",
    .config_path.display(),
    colors::gray("Note: dprint now supports global configuration. Set it up with `dprint init --global` then edit with `dprint config edit --global`")
  )]
  NotFound { config_path: CanonicalizedPathBuf },
  #[error("Config discovery was disabled and no plugins (--plugins <url/path>) and/or config (--config <path>) was specified.")]
  ConfigDiscoveryDisabled,
  #[error("Did not format directory without configuration file. Run `dprint fmt .` or `dprint fmt --config-discovery=global` to bypass this error.")]
  NonInteractiveGlobalConfig,
  #[error("Confirmation cancelled.")]
  ConfirmationCancelled,
  #[error(transparent)]
  Prompt(#[from] PromptError),
  #[error(transparent)]
  ResolveMainConfigPath(#[from] ResolveMainConfigPathError),
  #[error(transparent)]
  ResolveUrlOrFilePath(#[from] ResolveUrlOrFilePathError),
  #[error(transparent)]
  ResolveNpmExtends(#[from] ResolveNpmExtendsError),
  #[error(transparent)]
  ParsePluginSource(#[from] ParsePluginSourceReferenceError),
  #[error(transparent)]
  ParseNpmSpecifier(#[from] ParseNpmSpecifierError),
  #[error(transparent)]
  UntrustedDownload(#[from] UntrustedDownloadError),
  #[error(transparent)]
  Utf8(#[from] std::string::FromUtf8Error),
  #[error("Error deserializing")]
  Deserialize(#[source] DeserializeConfigError),
  #[error("The global configuration file cannot specify \"inherit\": true because there is no configuration file for it to inherit from.")]
  GlobalConfigCannotInherit,
  #[error("Circular extends detected: {chain} -> {target}")]
  CircularExtends { chain: String, target: String },
  #[error("Circular inherit detected: {chain} -> {target}")]
  CircularInherit { chain: String, target: String },
  #[error("Invalid checksum for extended configuration '{specifier}'.\n\n{err}{hint}")]
  InvalidExtendsChecksum {
    specifier: String,
    err: VerifyChecksumError,
    hint: &'static str,
  },
  #[error(
    "Expected a checksum for '{specifier}' because it's extended by configuration that was extended with a checksum. \
    Specify it with an @ followed by the 64 character SHA-256 checksum of the file (ex. {specifier}@<checksum>)."
  )]
  MissingExtendsChecksum { specifier: String },
  #[error(
    "Expected a checksum for the local process plugin '{plugin}' because it's in remote configuration. \
    Specify it with an @ followed by the 64 character SHA-256 checksum of the file (ex. {plugin}@<checksum>)."
  )]
  MissingRemoteLocalProcessPluginChecksum { plugin: String },
  #[error(
    "Cannot extend '{specifier}' in a configuration file from the npm registry. \
    Only relative paths to files in the package, npm specifiers, and http(s) urls are supported."
  )]
  DisallowedNpmRegistryExtends { specifier: String },
  #[error(
    "The configuration for \"{key}\" was locked, but a parent configuration specified it. \
    Locked configurations cannot have their properties overridden."
  )]
  LockedPluginConfig { key: String },
  #[error("Extends in configuration must be a string or an array of strings.")]
  InvalidExtendsProperty,
  #[error("Cannot use ${{configDir}} template in remote configuration files. Maybe use ${{originConfigDir}} instead?")]
  ConfigDirInRemote,
  #[error("Cannot use ${{originConfigDir}} template when the origin configuration file ({url}) is remote.")]
  OriginConfigDirInRemote { url: String },
  #[error("Cannot use ${{originConfigDir}} template when the origin configuration file ({specifier}) is an npm package.")]
  OriginConfigDirInNpm { specifier: String },
  #[error(
    "Unknown template literal ${{{name}}}. Only ${{configDir}} and ${{originConfigDir}} are supported. \
    If you meant to pass this to a plugin, escape the dollar sign with two back slashes."
  )]
  UnknownTemplateLiteral { name: String },
  #[error("Expected array in '{property_name}' property.")]
  ExpectedArrayProperty { property_name: String },
  #[error("The 'shebangs' property must be an object that maps shebang lines to file extensions.")]
  InvalidShebangsObject,
  #[error("Expected the key '{shebang}' in the 'shebangs' property to be a shebang line starting with '#!'.")]
  InvalidShebangKey { shebang: String },
  #[error("Expected a file extension (ex. \"sh\") for shebang '{shebang}' in the 'shebangs' property, but found '{extension}'.")]
  InvalidShebangExtension { shebang: String, extension: String },
  #[error("Expected a string file extension for shebang '{shebang}' in the 'shebangs' property.")]
  ExpectedShebangExtensionString { shebang: String },
  #[error("Expected object in 'shebangs' property.")]
  ExpectedShebangsObject,
  #[error("Expected a boolean, \"content\", or \"metadata\" in 'incremental' property.")]
  InvalidIncrementalProperty,
  #[error("Expected 'incrementalCacheDir' to be a subdirectory relative to the configuration file, using forward slashes (ex. \".cache/dprint\").")]
  InvalidIncrementalCacheDir,
  #[error("Expected boolean in '{property_name}' property.")]
  ExpectedBoolProperty { property_name: String },
  #[error("{0}")]
  ConfigDiagnostics(String),
  #[error("{}\n    at {config_source}", error_to_string(err))]
  AtSource { err: ResolveConfigError, config_source: String },
}

impl ResolveConfigError {
  pub fn as_untrusted_download(&self) -> Option<&UntrustedDownloadError> {
    match self.as_kind() {
      ResolveConfigErrorKind::UntrustedDownload(err) => Some(err),
      ResolveConfigErrorKind::ResolveMainConfigPath(err) => err.as_untrusted_download(),
      ResolveConfigErrorKind::ResolveUrlOrFilePath(err) => err.as_untrusted_download(),
      ResolveConfigErrorKind::ResolveNpmExtends(err) => err.as_untrusted_download(),
      ResolveConfigErrorKind::ParsePluginSource(err) => err.as_untrusted_download(),
      ResolveConfigErrorKind::AtSource { err, .. } => err.as_untrusted_download(),
      ResolveConfigErrorKind::NotFound { .. }
      | ResolveConfigErrorKind::ConfigDiscoveryDisabled
      | ResolveConfigErrorKind::NonInteractiveGlobalConfig
      | ResolveConfigErrorKind::ConfirmationCancelled
      | ResolveConfigErrorKind::Prompt(_)
      | ResolveConfigErrorKind::ParseNpmSpecifier(_)
      | ResolveConfigErrorKind::Utf8(_)
      | ResolveConfigErrorKind::Deserialize(_)
      | ResolveConfigErrorKind::GlobalConfigCannotInherit
      | ResolveConfigErrorKind::CircularExtends { .. }
      | ResolveConfigErrorKind::CircularInherit { .. }
      | ResolveConfigErrorKind::InvalidExtendsChecksum { .. }
      | ResolveConfigErrorKind::MissingExtendsChecksum { .. }
      | ResolveConfigErrorKind::MissingRemoteLocalProcessPluginChecksum { .. }
      | ResolveConfigErrorKind::DisallowedNpmRegistryExtends { .. }
      | ResolveConfigErrorKind::LockedPluginConfig { .. }
      | ResolveConfigErrorKind::InvalidExtendsProperty
      | ResolveConfigErrorKind::ConfigDirInRemote
      | ResolveConfigErrorKind::OriginConfigDirInRemote { .. }
      | ResolveConfigErrorKind::OriginConfigDirInNpm { .. }
      | ResolveConfigErrorKind::UnknownTemplateLiteral { .. }
      | ResolveConfigErrorKind::ExpectedArrayProperty { .. }
      | ResolveConfigErrorKind::InvalidShebangsObject
      | ResolveConfigErrorKind::InvalidShebangKey { .. }
      | ResolveConfigErrorKind::InvalidShebangExtension { .. }
      | ResolveConfigErrorKind::ExpectedShebangExtensionString { .. }
      | ResolveConfigErrorKind::ExpectedShebangsObject
      | ResolveConfigErrorKind::InvalidIncrementalProperty
      | ResolveConfigErrorKind::InvalidIncrementalCacheDir
      | ResolveConfigErrorKind::ExpectedBoolProperty { .. }
      | ResolveConfigErrorKind::ConfigDiagnostics(_) => None,
    }
  }

  fn with_source(self, source: &PathSource) -> Self {
    // keep untrusted download errors unwrapped at the top level so formatting doesn't add `at ...`
    if self.as_untrusted_download().is_some() {
      self
    } else {
      ResolveConfigErrorKind::AtSource {
        err: self,
        config_source: source.display(),
      }
      .into_box()
    }
  }
}

pub async fn resolve_config_from_args(args: &CliArgs, downloader: &Downloader<impl Environment>) -> Result<ResolvedConfig, ResolveConfigError> {
  let environment = downloader.environment();
  struct ConfirmFormatGlobalConfigStrategy<'a> {
    directory: &'a Path,
  }

  impl ShowConfirmStrategy for ConfirmFormatGlobalConfigStrategy<'_> {
    fn render(&self, selected: Option<bool>) -> String {
      format!(
        "{} You're not in a dprint project. Format '{}' anyway? {}{}",
        colors::yellow("Warning"),
        self.directory.display(),
        match selected {
          Some(true) => "Y",
          Some(false) => "N",
          None => "(Y/n) \u{2588}",
        },
        match selected {
          Some(_) => colors::gray(""),
          None => colors::gray("\n\nHint: Specify the directory to bypass this prompt in the future (ex. `dprint fmt .`)"),
        },
      )
    }

    fn default_value(&self) -> bool {
      true
    }
  }

  let config_path_and_bytes = resolve_main_config_path_and_bytes(args, downloader).await?;
  let mut resolved_config = match config_path_and_bytes {
    Some(resolved_config_path) => {
      if resolved_config_path.is_global_config
        && let SubCommand::Fmt(fmt) = &args.sub_command
        && !fmt.allow_no_files
        && fmt.patterns.include_patterns.is_none()
        && fmt.patterns.include_pattern_overrides.is_none()
        && !(args.config_discovery_arg_set() && matches!(args.config_discovery(environment), ConfigDiscovery::Global))
      {
        if !environment.is_terminal_interactive() {
          return Err(ResolveConfigErrorKind::NonInteractiveGlobalConfig.into_box());
        } else if !environment.confirm_with_strategy(&ConfirmFormatGlobalConfigStrategy {
          directory: resolved_config_path.base_path.as_ref(),
        })? {
          return Err(ResolveConfigErrorKind::ConfirmationCancelled.into_box());
        }
      }
      resolve_config_from_path_with_ancestors(&resolved_config_path, args.extends_remote_cache_mode(), downloader).await?
    }
    None => {
      if !args.plugins.is_empty() {
        // allow no config file when plugins are specified
        ResolvedConfig {
          config_map: ConfigMap::new(),
          trusted_config_map: ConfigMap::new(),
          extended_only_plugin_config_keys: HashSet::new(),
          local_dependencies: Vec::new(),
          base_path: environment.cwd().clone(),
          anchored_patterns_base_path: None,
          source: PathSource::new_local(environment.cwd().join_panic_relative("dprint.json")),
          is_global: false,
          found_path: None,
          excludes: None,
          includes: None,
          incremental: None,
          incremental_cache_dir: None,
          shebangs: None,
          inherit: None,
          plugins: Vec::new(),
        }
      } else if args.config_discovery(environment).traverse_ancestors() {
        return Err(
          ResolveConfigErrorKind::NotFound {
            config_path: environment.cwd().join_panic_relative("dprint.json"),
          }
          .into_box(),
        );
      } else {
        return Err(ResolveConfigErrorKind::ConfigDiscoveryDisabled.into_box());
      }
    }
  };

  if !args.plugins.is_empty() {
    let base_path = PathSource::new_local(environment.cwd());
    let mut plugins = Vec::with_capacity(args.plugins.len());
    for url_or_file_path in args.plugins.iter() {
      plugins.push(parse_plugin_source_reference(url_or_file_path, &base_path, environment)?);
    }

    resolved_config.plugins = plugins;
  }

  Ok(resolved_config)
}

/// Resolves the config of a config file, merging in the config file of an
/// ancestor directory when it specifies `"inherit": true`. The config file is
/// used on its own and a warning is shown when there's no config file in an
/// ancestor directory to inherit from (the global config file is never
/// inherited from).
///
/// A remote config file has no ancestor directories, so it's also used on its
/// own with a warning.
pub fn resolve_config_from_path_with_ancestors<'a, TEnvironment: Environment>(
  config_file: &'a ResolvedConfigPathWithText,
  remote_cache_mode: RemoteCacheMode,
  downloader: &'a Downloader<TEnvironment>,
) -> LocalBoxFuture<'a, Result<ResolvedConfig, ResolveConfigError>> {
  resolve_config_from_path_with_ancestors_inner(config_file, remote_cache_mode, downloader, Vec::new())
}

fn resolve_config_from_path_with_ancestors_inner<'a, TEnvironment: Environment>(
  config_file: &'a ResolvedConfigPathWithText,
  remote_cache_mode: RemoteCacheMode,
  downloader: &'a Downloader<TEnvironment>,
  mut inherit_chain: Vec<PathSource>,
) -> LocalBoxFuture<'a, Result<ResolvedConfig, ResolveConfigError>> {
  let environment = downloader.environment();
  // boxed because of recursion
  async move {
    inherit_chain.push(config_file.source.clone());
    let config = resolve_config_from_path_with_bytes_inner(config_file, remote_cache_mode, downloader, inherit_chain.clone()).await?;
    if config.inherit != Some(true) {
      return Ok(config);
    }
    if !config.source.is_local() {
      if config_file.is_first_download {
        log_warn!(environment, &get_warn_inherit_message());
      }
      return Ok(config);
    }
    let Some(ancestor_config_file) = find_config_file_to_inherit(config_file.base_path.as_ref(), environment, &inherit_chain)? else {
      warn_no_config_to_inherit(&config.source, environment);
      return Ok(config);
    };
    // the ancestor config file may also inherit
    let ancestor_config = resolve_config_from_path_with_ancestors_inner(&ancestor_config_file, remote_cache_mode, downloader, inherit_chain).await?;
    inherit_config(config, &ancestor_config)
  }
  .boxed_local()
}

/// Resolves the config of a config file without having the config file inherit
/// from the config file of an ancestor directory. The local config files it
/// extends still do when they specify `"inherit": true`.
pub async fn resolve_config_from_path_with_bytes<TEnvironment: Environment>(
  config_path_and_text: &ResolvedConfigPathWithText,
  remote_cache_mode: RemoteCacheMode,
  downloader: &Downloader<TEnvironment>,
) -> Result<ResolvedConfig, ResolveConfigError> {
  let inherit_chain = vec![config_path_and_text.source.clone()];
  resolve_config_from_path_with_bytes_inner(config_path_and_text, remote_cache_mode, downloader, inherit_chain).await
}

async fn resolve_config_from_path_with_bytes_inner<TEnvironment: Environment>(
  config_path_and_text: &ResolvedConfigPathWithText,
  remote_cache_mode: RemoteCacheMode,
  downloader: &Downloader<TEnvironment>,
  inherit_chain: Vec<PathSource>,
) -> Result<ResolvedConfig, ResolveConfigError> {
  let environment = downloader.environment();
  let base_source = config_path_and_text.source.parent();
  // the errors of the file's contents say which configuration file they're in
  let with_source = |err: ResolveConfigError| err.with_source(&config_path_and_text.source);
  let mut config_map = get_config_map_from_path(ConfigPathContext {
    current: config_path_and_text.as_file_path_with_text_ref(),
    origin: &config_path_and_text.source,
  })
  .map_err(with_source)?;

  let plugins_vec = take_plugins_array_from_config_map(&mut config_map, &base_source, environment).map_err(with_source)?; // always take this out of the config map
  let plugins = filter_duplicate_plugin_sources({
    // filter out any non-wasm plugins from remote config
    if !config_path_and_text.source.is_local() {
      filter_non_wasm_plugins(plugins_vec, || main_config_checksum_hint(config_path_and_text), environment) // NEVER REMOVE THIS STATEMENT
    } else {
      plugins_vec
    }
  });

  // IMPORTANT
  // =========
  // Remove the includes, the associations reaching a parent directory, and the
  // negated excludes from remote configuration since we don't want it
  // specifying something like system or some configuration files that it
  // could change. Basically, the end user should have 100% control over what
  // files get formatted.
  if !config_path_and_text.source.is_local() {
    // Careful! Don't be fancy and ensure this is removed.
    let removed_includes = config_map.shift_remove("includes"); // NEVER REMOVE THIS STATEMENT
    if removed_includes.is_some() && config_path_and_text.is_first_download {
      log_warn!(environment, &get_warn_includes_message());
    }
    let removed_associations = remove_associations_outside_config_dir(&mut config_map); // NEVER REMOVE THIS STATEMENT
    if removed_associations && config_path_and_text.is_first_download {
      log_warn!(environment, &get_warn_associations_message(&main_config_checksum_hint(config_path_and_text)));
    }
    let removed_negated_excludes = remove_negated_excludes(&mut config_map); // NEVER REMOVE THIS STATEMENT
    if removed_negated_excludes && config_path_and_text.is_first_download {
      log_warn!(
        environment,
        &get_warn_negated_excludes_message(&main_config_checksum_hint(config_path_and_text))
      );
    }
  }
  // =========

  let includes = take_array_from_config_map(&mut config_map, "includes").map_err(with_source)?;
  let excludes = take_array_from_config_map(&mut config_map, "excludes").map_err(with_source)?;

  let incremental = take_incremental_from_config_map(&mut config_map).map_err(with_source)?;
  let incremental_cache_dir = take_incremental_cache_dir_from_config_map(&mut config_map, config_path_and_text).map_err(with_source)?;
  let shebangs = take_shebangs_from_config_map(&mut config_map).map_err(with_source)?;
  let inherit = take_bool_from_config_map(&mut config_map, "inherit").map_err(with_source)?;
  if inherit == Some(true) && config_path_and_text.is_global_config {
    return Err(
      ResolveConfigErrorKind::GlobalConfigCannotInherit
        .into_box()
        .with_source(&config_path_and_text.source),
    );
  }
  config_map.shift_remove("projectType"); // this was an old config property that's no longer used
  let extends = take_extends(&mut config_map).map_err(with_source)?;
  let trusted_config_map = if config_path_and_text.source.is_local() {
    config_map.clone()
  } else {
    ConfigMap::new() // NEVER CHANGE THIS
  };
  let resolved_config = ResolvedConfig {
    source: config_path_and_text.source.clone(),
    base_path: config_path_and_text.base_path.clone(),
    anchored_patterns_base_path: config_path_and_text.anchored_patterns_base_path.clone(),
    is_global: config_path_and_text.is_global_config,
    found_path: config_path_and_text.found_path.clone(),
    config_map,
    trusted_config_map,
    extended_only_plugin_config_keys: HashSet::new(),
    local_dependencies: Vec::new(),
    includes,
    excludes,
    plugins,
    incremental,
    incremental_cache_dir,
    shebangs,
    inherit,
  };

  // resolve extends
  let extends_context = ExtendsContext {
    base_path: base_source,
    ancestors: vec![config_path_and_text.source.clone()],
    inherit_chain: Rc::new(inherit_chain),
    remote_cache_mode,
    npm_resolver: Default::default(),
    is_trusted: config_path_and_text.source.is_local(),
    requires_checksum: false,
    is_in_pinned_npm_package: false,
  };
  resolve_extends(resolved_config, extends, extends_context, downloader.clone()).await
}

/// Merges the ancestor (`parent`) configuration into a nested configuration
/// file that has specified `"inherit": true`.
///
/// The nested config's values take precedence. Plugins specified in the nested
/// config have precedence over the ancestor's plugins, the ancestor's excludes
/// are combined with the nested config's excludes, and plugin configurations are
/// merged with the nested config winning on conflicts.
///
/// Note: `includes` and `incrementalCacheDir` are not inherited.
pub fn inherit_config(mut config: ResolvedConfig, parent: &ResolvedConfig) -> Result<ResolvedConfig, ResolveConfigError> {
  // plugins specified in the nested config have precedence over the ancestor's
  config.plugins.extend(parent.plugins.iter().cloned());
  config.plugins = filter_duplicate_plugin_sources(std::mem::take(&mut config.plugins));

  // combine excludes, rebasing the ancestor's patterns onto this config's directory
  let excludes = inherit_excludes(
    config.excludes.take(),
    parent.excludes.as_deref(),
    parent.pattern_bases(),
    config.pattern_bases(),
  );
  config.excludes = excludes;

  // inherit the incremental flag when not specified in the nested config
  if config.incremental.is_none() {
    config.incremental = parent.incremental;
  }

  // inherit the shebang mappings when not specified in the nested config
  if config.shebangs.is_none() {
    config.shebangs = parent.shebangs.clone();
  }

  // plugin config is only considered as coming from an extended config when
  // neither the nested config nor its ancestor specified it themselves
  config
    .extended_only_plugin_config_keys
    .retain(|key| !parent.config_map.contains_key(key) || parent.extended_only_plugin_config_keys.contains(key));
  for key in &parent.extended_only_plugin_config_keys {
    if !config.config_map.contains_key(key) {
      config.extended_only_plugin_config_keys.insert(key.clone());
    }
  }

  merge_config_map_into(&mut config.config_map, parent.config_map.clone())?;
  merge_config_map_into(&mut config.trusted_config_map, parent.trusted_config_map.clone())?;

  // what the ancestor was resolved from changes this one too, which includes where it was
  // found when it's a symlink, because that changes when the symlink points elsewhere
  let parent_dependencies = parent
    .source
    .maybe_local_path()
    .map(|path| path.as_ref())
    .into_iter()
    .chain(parent.found_path.as_deref());
  for path in parent_dependencies.chain(parent.local_dependencies.iter().map(|path| path.as_path())) {
    add_local_dependency(&mut config, path);
  }

  Ok(config)
}

/// Combines a nested config's own excludes with its ancestor's, rebasing each
/// ancestor pattern from the ancestor's directory onto the nested config's
/// directory. Ancestor patterns that don't reach into the nested directory are
/// dropped.
///
/// The ancestor's patterns are ordered first so the nested config's own excludes
/// can opt back out of them (ex. with a `!` pattern).
fn inherit_excludes(
  own: Option<Vec<String>>,
  ancestor: Option<&[String]>,
  ancestor_bases: ConfigPatternBases,
  new_bases: ConfigPatternBases,
) -> Option<Vec<String>> {
  let Some(ancestor) = ancestor else {
    return own;
  };
  // the nested config's anchored patterns are relative to a descendant of its
  // directory for a config file in a `.config` directory
  let anchored_levels = new_bases
    .anchored
    .as_ref()
    .strip_prefix(new_bases.floating)
    .map(|path| path.components().count())
    .unwrap_or(0);
  let mut result = ancestor
    .iter()
    // normalize the same way the ancestor config's own excludes are (ex. backslash
    // path separators, a leading `/` meaning the config's directory) so the rebase
    // sees the pattern the way the ancestor interprets it
    .flat_map(|pattern| process_config_pattern(pattern))
    .filter_map(|pattern| {
      new_config_glob_pattern(pattern, ancestor_bases)
        .into_new_base(new_bases.floating.clone(), GlobPatternKind::Exclude)
        .map(|p| relative_to_descendant_dir(p.relative_pattern, anchored_levels))
    })
    .collect::<Vec<_>>();
  if let Some(own) = own {
    result.extend(own);
  }
  if result.is_empty() { None } else { Some(result) }
}

struct ExtendsContext {
  /// What the `extends` of the configuration file are relative to.
  base_path: PathSource,
  /// The configuration file being extended followed by the configuration
  /// files that led to it being extended.
  ancestors: Vec<PathSource>,
  /// The configuration files that are in the middle of being resolved because
  /// of a configuration file inheriting. This is for detecting a circular
  /// inherit, which is only possible via an extended configuration file.
  inherit_chain: Rc<Vec<PathSource>>,
  remote_cache_mode: RemoteCacheMode,
  npm_resolver: Rc<NpmExtendsResolver>,
  /// Whether the configuration file with these `extends` is trusted to
  /// configure process plugins, which is when it's local configuration or
  /// trusted configuration extended it with a checksum.
  is_trusted: bool,
  /// Whether these `extends` must have a checksum, which is when the
  /// configuration file with them or one that led to it being extended was
  /// extended with a checksum.
  requires_checksum: bool,
  /// Whether the configuration file with these `extends` is in an npm package
  /// whose tarball checksum was verified, so the other files in the package
  /// it extends don't need their own checksum.
  is_in_pinned_npm_package: bool,
}

impl ExtendsContext {
  /// Whether a configuration file that's extended in this context must be
  /// considered remote configuration.
  ///
  /// IMPORTANT: A local file that's extended by remote configuration is remote
  /// configuration. Otherwise remote configuration could get around what it's
  /// not allowed to do by extending a file on the machine that does it instead.
  fn is_remote(&self, source: &PathSource) -> bool {
    !source.is_local() || self.ancestors.iter().any(|ancestor| !ancestor.is_local())
  }
}

fn resolve_extends<TEnvironment: Environment>(
  mut resolved_config: ResolvedConfig,
  extends: Vec<String>,
  context: ExtendsContext,
  downloader: Downloader<TEnvironment>,
) -> LocalBoxFuture<'static, Result<ResolvedConfig, ResolveConfigError>> {
  // boxed because of recursion
  async move {
    // get the files in parallel, then merge them in order of precedence
    let resolved_files = future::join_all(
      extends
        .iter()
        .map(|specifier| resolve_extends_file_with_checksum(specifier, &context, &downloader)),
    )
    .await;
    for (specifier, extended_file) in extends.iter().zip(resolved_files) {
      let ExtendedConfigFile { file, pinning } = extended_file?;
      let resolved_file = file.into_text()?;
      if let Some(path) = resolved_file.source.maybe_local_path() {
        add_local_dependency(&mut resolved_config, path.as_ref());
      }
      if context.ancestors.contains(&resolved_file.source) {
        return Err(
          ResolveConfigErrorKind::CircularExtends {
            chain: context.ancestors.iter().map(|source| source.display()).collect::<Vec<_>>().join(" -> "),
            target: resolved_file.source.display(),
          }
          .into_box(),
        );
      }
      // only a specifier in trusted configuration can be given a checksum that
      // makes what it extends trusted
      let checksum_hint_specifier = if context.is_trusted {
        Some(parse_extends_checksum(specifier)?.0)
      } else {
        None
      };
      resolved_config = handle_config_file(&resolved_file, checksum_hint_specifier, resolved_config, pinning, &context, &downloader)
        .await
        .map_err(|err| err.with_source(&resolved_file.source))?;
    }
    Ok(resolved_config)
  }
  .boxed_local()
}

struct ExtendedConfigFile {
  file: ResolvedFilePathWithBytes,
  pinning: ExtendsPinning,
}

/// How an extended configuration file's content was pinned.
#[derive(Clone, Copy)]
struct ExtendsPinning {
  /// Whether the content can't change without the configuration that extended
  /// it changing, which is when the `extends` specifier had a checksum or the
  /// file is in an npm package whose tarball checksum was verified.
  is_pinned: bool,
  /// Whether the file is in an npm package whose tarball checksum was verified,
  /// which also pins the other files in the package.
  is_in_pinned_npm_package: bool,
}

/// Resolves an extended configuration file, verifying its checksum when the
/// specifier has one (ex. `https://dprint.dev/config.json@<sha256>`).
async fn resolve_extends_file_with_checksum(
  specifier: &str,
  context: &ExtendsContext,
  downloader: &Downloader<impl Environment>,
) -> Result<ExtendedConfigFile, ResolveConfigError> {
  let (specifier_without_checksum, checksum) = parse_extends_checksum(specifier)?;
  if specifier.starts_with("npm:") {
    // the npm resolver verifies the checksum of the package's tarball
    ensure_checksum_if_required(specifier, checksum, context)?;
    let file = resolve_extends_file(specifier, context, context.remote_cache_mode, downloader).await?;
    let is_pinned = checksum.is_some();
    return Ok(ExtendedConfigFile {
      file,
      pinning: ExtendsPinning {
        is_pinned,
        is_in_pinned_npm_package: is_pinned,
      },
    });
  }
  // a file in the same npm package as one whose tarball checksum was verified
  let is_in_pinned_npm_package = context.is_in_pinned_npm_package && matches!(context.base_path, PathSource::Npm(_)) && is_relative_path(specifier);
  match checksum {
    Some(checksum) => {
      let checksum = checksum.to_ascii_lowercase();
      let mut file = resolve_extends_file(specifier_without_checksum, context, context.remote_cache_mode, downloader).await?;
      if verify_sha256_checksum(&file.content, &checksum).is_err()
        && let Some(reloading) = context.remote_cache_mode.reloading()
      {
        // the cached file might be out of date, so check the server for a newer one
        file = resolve_extends_file(specifier_without_checksum, context, reloading, downloader).await?;
      }
      if let Err(err) = verify_sha256_checksum(&file.content, &checksum) {
        let hint = match context.remote_cache_mode {
          RemoteCacheMode::CacheOnly { .. } if !file.source.is_local() => "\n\nIt may be out of date. Run `dprint install` to check for a newer one.",
          _ => "",
        };
        return Err(
          ResolveConfigErrorKind::InvalidExtendsChecksum {
            specifier: specifier.to_string(),
            err,
            hint,
          }
          .into_box(),
        );
      }
      Ok(ExtendedConfigFile {
        file,
        pinning: ExtendsPinning {
          is_pinned: true,
          is_in_pinned_npm_package,
        },
      })
    }
    None => {
      if !is_in_pinned_npm_package {
        ensure_checksum_if_required(specifier, None, context)?;
      }
      let file = resolve_extends_file(specifier, context, context.remote_cache_mode, downloader).await?;
      Ok(ExtendedConfigFile {
        file,
        pinning: ExtendsPinning {
          is_pinned: is_in_pinned_npm_package,
          is_in_pinned_npm_package,
        },
      })
    }
  }
}

/// Errors when the specifier doesn't have a checksum, but must have one.
///
/// IMPORTANT: Everything a configuration file extended with a checksum extends
/// must also have a checksum. Otherwise the configuration the checksum is for
/// could change what's extended out from under it.
fn ensure_checksum_if_required(specifier: &str, checksum: Option<&str>, context: &ExtendsContext) -> Result<(), ResolveConfigError> {
  if checksum.is_none() && context.requires_checksum {
    return Err(
      ResolveConfigErrorKind::MissingExtendsChecksum {
        specifier: specifier.to_string(),
      }
      .into_box(),
    );
  }
  Ok(())
}

/// Splits the checksum from the end of an `extends` specifier, which is an @
/// followed by the SHA-256 checksum of the configuration file.
fn parse_extends_checksum(specifier: &str) -> Result<(&str, Option<&str>), ParseNpmSpecifierError> {
  let checksum = if specifier.starts_with("npm:") {
    // the npm specifier parser knows an @ for the version from one for a checksum
    parse_npm_specifier(specifier)?
      .checksum
      .map(|checksum| &specifier[specifier.len() - checksum.len()..])
  } else {
    specifier
      .rsplit_once('@')
      .map(|(_, checksum)| checksum)
      .filter(|checksum| checksum.len() == 64 && checksum.chars().all(|c| c.is_ascii_hexdigit()))
  };
  Ok(match checksum {
    Some(checksum) => (&specifier[..specifier.len() - checksum.len() - 1], Some(checksum)),
    None => (specifier, None),
  })
}

async fn resolve_extends_file(
  specifier: &str,
  context: &ExtendsContext,
  remote_cache_mode: RemoteCacheMode,
  downloader: &Downloader<impl Environment>,
) -> Result<ResolvedFilePathWithBytes, ResolveConfigError> {
  // what needs to be downloaded errors instead, so there's nothing to ask about
  if !matches!(remote_cache_mode, RemoteCacheMode::CacheOnly { .. }) {
    ensure_download_allowed(specifier, context, downloader)?;
  }
  let base_path = &context.base_path;
  if specifier.starts_with("npm:") {
    Ok(context.npm_resolver.resolve(specifier, base_path, remote_cache_mode, downloader).await?)
  } else if let PathSource::Npm(npm_base) = base_path {
    if is_http_url(specifier) {
      Ok(resolve_url_or_file_path_to_file_with_cache(specifier, base_path, remote_cache_mode, downloader).await?)
    } else if is_relative_path(specifier) {
      // a config file in an npm package extending another file in the package
      Ok(
        context
          .npm_resolver
          .resolve_relative(specifier, npm_base, remote_cache_mode, downloader)
          .await?,
      )
    } else {
      // IMPORTANT: Never allow configuration from the npm registry to extend a
      // file on the local machine because that file would be considered local
      // configuration and so wouldn't have the remote configuration restrictions.
      Err(
        ResolveConfigErrorKind::DisallowedNpmRegistryExtends {
          specifier: specifier.to_string(),
        }
        .into_box(),
      )
    }
  } else {
    Ok(resolve_url_or_file_path_to_file_with_cache(specifier, base_path, remote_cache_mode, downloader).await?)
  }
}

/// Errors when the extended configuration file needs to be downloaded from
/// where the download policy doesn't allow without asking the user (ex. a
/// domain that isn't trusted). One that was downloaded before may be used.
fn ensure_download_allowed(specifier: &str, context: &ExtendsContext, downloader: &Downloader<impl Environment>) -> Result<(), UntrustedDownloadError> {
  let environment = downloader.environment();
  let download_policy = environment.download_policy();
  if matches!(download_policy, DownloadPolicy::All) {
    return Ok(());
  }
  // downloading from any other host errors, so there's nothing to ask about
  let allowed_hosts = downloader.allowed_hosts();
  if specifier.starts_with("npm:") {
    if let Some((registry_url, npmrc_proxy)) = context.npm_resolver.get_download(specifier, &context.base_path, downloader)?
      && allowed_hosts.ensure_allows_url(&registry_url).is_ok()
    {
      download_policy.ensure_allows_npm_registry(&registry_url)?;
      if let Some(npmrc_proxy) = npmrc_proxy {
        download_policy.ensure_allows_npmrc_proxy(&npmrc_proxy)?;
      }
    }
    return Ok(());
  }
  if let Ok(PathSource::Remote(remote)) = resolve_url_or_file_path_to_path_source(specifier, &context.base_path, environment)
    && !is_url_cached(&remote.url, environment)
    && allowed_hosts.ensure_allows_url(&remote.url).is_ok()
  {
    download_policy.ensure_allows(&remote.url)?;
  }
  Ok(())
}

fn is_http_url(specifier: &str) -> bool {
  url::Url::parse(specifier).is_ok_and(|url| matches!(url.scheme(), "http" | "https"))
}

fn is_relative_path(specifier: &str) -> bool {
  !specifier.starts_with("~/") && url::Url::parse(specifier).is_err()
}

async fn handle_config_file<TEnvironment: Environment>(
  config_path_and_text: &ResolvedFilePathWithText,
  checksum_hint_specifier: Option<&str>,
  mut resolved_config: ResolvedConfig,
  pinning: ExtendsPinning,
  extends_context: &ExtendsContext,
  downloader: &Downloader<TEnvironment>,
) -> Result<ResolvedConfig, ResolveConfigError> {
  let environment = downloader.environment();
  let mut new_config_map = get_config_map_from_path(ConfigPathContext {
    current: config_path_and_text.as_ref(),
    origin: &resolved_config.source,
  })?;
  let extends = take_extends(&mut new_config_map)?;
  let inherit = take_bool_from_config_map(&mut new_config_map, "inherit")?;
  // Only the project's own config file can choose where dprint writes its cache.
  new_config_map.shift_remove("incrementalCacheDir");

  let is_remote = extends_context.is_remote(&config_path_and_text.source);
  // IMPORTANT: Remote configuration that trusted configuration extended with a
  // checksum can't change without the checksum changing, so it's trusted the
  // same as local configuration.
  let is_trusted = !is_remote || (pinning.is_pinned && extends_context.is_trusted);
  let checksum_hint = || {
    get_checksum_hint(
      checksum_hint_specifier,
      &config_path_and_text.source,
      &config_path_and_text.content,
      &extends_context.npm_resolver,
    )
  };

  // Discard any properties that shouldn't be inherited
  if is_remote {
    // IMPORTANT
    // =========
    // Remove the includes, the associations reaching a parent directory, and
    // the negated excludes from all referenced remote configuration since we
    // don't want it specifying something like system or some configuration
    // files that it could change. Basically, the end user should have 100%
    // control over what files get formatted.
    //
    // Trusted remote configuration may specify the associations and negated
    // excludes (and non-Wasm plugins below). Its includes are still removed, though only the includes of
    // the main configuration file get used anyway.
    let removed_includes = new_config_map.shift_remove("includes"); // NEVER REMOVE THIS STATEMENT
    if removed_includes.is_some() && config_path_and_text.is_first_download {
      log_warn!(environment, &get_warn_includes_message());
    }
    if !is_trusted {
      let removed_associations = remove_associations_outside_config_dir(&mut new_config_map); // NEVER REMOVE THIS STATEMENT
      if removed_associations && config_path_and_text.is_first_download {
        log_warn!(environment, &get_warn_associations_message(&checksum_hint()));
      }
      let removed_negated_excludes = remove_negated_excludes(&mut new_config_map); // NEVER REMOVE THIS STATEMENT
      if removed_negated_excludes && config_path_and_text.is_first_download {
        log_warn!(environment, &get_warn_negated_excludes_message(&checksum_hint()));
      }
    }
  }

  // combine excludes
  let excludes = take_array_from_config_map(&mut new_config_map, "excludes")?;
  if let Some(excludes) = excludes {
    match &mut resolved_config.excludes {
      Some(resolved_excludes) => resolved_excludes.extend(excludes),
      None => resolved_config.excludes = Some(excludes),
    }
  }

  // combine shebangs, keeping the higher-precedence (extending) config's entry
  // when the same shebang is specified in both
  if let Some(shebangs) = take_shebangs_from_config_map(&mut new_config_map)? {
    let resolved_shebangs = resolved_config.shebangs.get_or_insert_default();
    for (shebang, extension) in shebangs {
      resolved_shebangs.entry(shebang).or_insert(extension);
    }
  }

  // Also remove any non-wasm plugins, but only for remote configurations that
  // aren't trusted. The assumption here is that the user won't be malicious to
  // themselves.
  let plugins = take_plugins_array_from_config_map(&mut new_config_map, &config_path_and_text.source.parent(), environment)?;
  let plugins = if is_remote && !is_trusted {
    filter_non_wasm_plugins(plugins, checksum_hint, environment)
  } else {
    plugins
  };
  // IMPORTANT: Pinning remote configuration with a checksum pins what its process
  // plugins run, which a local process plugin isn't without one.
  if is_remote
    && let Some(plugin) = plugins
      .iter()
      .find(|plugin| plugin.path_source.is_local() && plugin.plugin_kind() == Some(PluginKind::Process) && plugin.checksum.is_none())
  {
    return Err(
      ResolveConfigErrorKind::MissingRemoteLocalProcessPluginChecksum {
        plugin: plugin.path_source.display(),
      }
      .into_box(),
    );
  }
  // =========

  // combine plugins, keeping the higher-precedence (earlier) entry when the same
  // plugin is specified both here and in the config it extends. Without this a
  // plugin listed in both would appear twice and, sharing a config key, cause
  // the extended configuration to be ignored (see issue #1043).
  resolved_config.plugins.extend(plugins);
  resolved_config.plugins = filter_duplicate_plugin_sources(std::mem::take(&mut resolved_config.plugins));

  for (key, value) in &new_config_map {
    if matches!(value, ConfigMapValue::PluginConfig(_)) && !resolved_config.config_map.contains_key(key) {
      resolved_config.extended_only_plugin_config_keys.insert(key.clone());
    }
  }

  // IMPORTANT: Process plugins are only configured by local configuration and
  // remote configuration that trusted configuration extended with a checksum.
  if is_trusted {
    merge_config_map_into(&mut resolved_config.trusted_config_map, new_config_map.clone())?;
  }
  merge_config_map_into(&mut resolved_config.config_map, new_config_map)?;

  let mut ancestors = extends_context.ancestors.clone();
  ancestors.push(config_path_and_text.source.clone());
  let extends_context = ExtendsContext {
    base_path: config_path_and_text.source.parent(),
    ancestors,
    inherit_chain: extends_context.inherit_chain.clone(),
    remote_cache_mode: extends_context.remote_cache_mode,
    npm_resolver: extends_context.npm_resolver.clone(),
    is_trusted,
    requires_checksum: pinning.is_pinned || extends_context.requires_checksum,
    is_in_pinned_npm_package: pinning.is_in_pinned_npm_package,
  };
  let remote_cache_mode = extends_context.remote_cache_mode;
  let inherit_chain = extends_context.inherit_chain.clone();
  let resolved_config = resolve_extends(resolved_config, extends, extends_context, downloader.clone()).await?;

  // an extended config file inherits from the config file in an ancestor
  // directory of it, which has a lower precedence than what it extends
  if inherit != Some(true) {
    Ok(resolved_config)
  } else if is_remote {
    if config_path_and_text.is_first_download {
      log_warn!(environment, &get_warn_inherit_message());
    }
    Ok(resolved_config)
  } else {
    // the directory the extended config file would apply to
    let config_dir = config_path_and_text
      .source
      .maybe_local_path()
      .and_then(|path| Some(get_config_file_lookup(environment, path.as_ref())?.base_dir));
    let ancestor_config_file = match config_dir {
      Some(config_dir) => find_config_file_to_inherit(config_dir, environment, &inherit_chain)?,
      None => None,
    };
    let Some(ancestor_config_file) = ancestor_config_file else {
      warn_no_config_to_inherit(&config_path_and_text.source, environment);
      return Ok(resolved_config);
    };
    let ancestor_config = resolve_config_from_path_with_ancestors_inner(&ancestor_config_file, remote_cache_mode, downloader, inherit_chain.to_vec()).await?;
    inherit_config(resolved_config, &ancestor_config)
  }
}

/// Finds the closest config file in the ancestor directories of the directory
/// a config file that has specified `"inherit": true` applies to.
fn find_config_file_to_inherit(
  config_dir: &Path,
  environment: &impl Environment,
  inherit_chain: &[PathSource],
) -> Result<Option<ResolvedConfigPathWithText>, ResolveConfigError> {
  // what's above the root of a share isn't on it (ex. `/net/dprint.json` is a host named `dprint.json`)
  let ancestor_paths = environment.download_policy().ancestor_paths(config_dir);
  let Some(ancestor_dir) = ancestor_paths.parent_on_share(environment, config_dir) else {
    return Ok(None);
  };
  let Some(ancestor_config_file) = get_default_config_file_in_ancestor_directories(environment, ancestor_dir)? else {
    return Ok(None);
  };
  if inherit_chain.contains(&ancestor_config_file.source) {
    return Err(
      ResolveConfigErrorKind::CircularInherit {
        chain: inherit_chain.iter().map(|source| source.display()).collect::<Vec<_>>().join(" -> "),
        target: ancestor_config_file.source.display(),
      }
      .into_box(),
    );
  }
  Ok(Some(ancestor_config_file))
}

/// Warns that a config file specifying `"inherit": true` is being used on its
/// own because there's no config file in an ancestor directory to inherit from.
fn warn_no_config_to_inherit(config_source: &PathSource, environment: &impl Environment) {
  log_warn!(environment, &get_warn_no_config_to_inherit_message(config_source));
}

/// Merges the lower precedence `source` config map into the higher precedence
/// `target` config map. Values already present in `target` win, while plugin
/// configurations have their properties and overrides combined.
///
/// This is used both when resolving `extends` (the extended config is the lower
/// precedence `source`) and when a nested config `inherit`s its ancestor (the
/// ancestor config is the lower precedence `source`).
fn merge_config_map_into(target: &mut ConfigMap, source: ConfigMap) -> Result<(), ResolveConfigError> {
  for (key, value) in source {
    match value {
      ConfigMapValue::KeyValue(key_value) => {
        target.entry(key).or_insert(ConfigMapValue::KeyValue(key_value));
      }
      ConfigMapValue::Vec(items) => {
        target.entry(key).or_insert(ConfigMapValue::Vec(items));
      }
      ConfigMapValue::PluginConfig(obj) => {
        if let Some(target_obj) = target.get_mut(&key) {
          if let ConfigMapValue::PluginConfig(target_obj) = target_obj {
            // check for locked configuration
            if obj.locked && (!target_obj.properties.is_empty() || !target_obj.overrides.is_empty()) {
              return Err(ResolveConfigErrorKind::LockedPluginConfig { key }.into_box());
            }

            // now the properties
            for (key, value) in obj.properties {
              target_obj.properties.entry(key).or_insert(value);
            }

            if !obj.overrides.is_empty() {
              let mut overrides = obj.overrides;
              overrides.append(&mut target_obj.overrides);
              target_obj.overrides = overrides;
            }

            // Set the associations if they aren't overwritten in the higher
            // precedence config. This is ok to do because process plugins,
            // includes and associations reaching outside the config file's
            // directory aren't inherited from remote config.
            if target_obj.associations.is_none() {
              target_obj.associations = obj.associations;
            }
          }
        } else {
          target.insert(key, ConfigMapValue::PluginConfig(obj));
        }
      }
    }
  }
  Ok(())
}

fn take_extends(config_map: &mut ConfigMap) -> Result<Vec<String>, ResolveConfigError> {
  match config_map.shift_remove("extends") {
    Some(ConfigMapValue::KeyValue(ConfigKeyValue::String(url_or_file_path))) => Ok(vec![url_or_file_path]),
    Some(ConfigMapValue::Vec(url_or_file_paths)) => Ok(url_or_file_paths),
    Some(_) => Err(ResolveConfigErrorKind::InvalidExtendsProperty.into_box()),
    None => Ok(Vec::new()),
  }
}

#[derive(Debug, Clone, Copy)]
struct ConfigPathContext<'a> {
  /// The path of the configuration file being resolved.
  ///
  /// This could be a config being extended.
  current: ResolvedFilePathWithTextRef<'a>,
  /// The original configuration file that may have extended
  /// the current configuration file.
  origin: &'a PathSource,
}

fn get_config_map_from_path(path: ConfigPathContext) -> Result<ConfigMap, ResolveConfigError> {
  let mut result = deserialize_config(path.current.content).map_err(|err| ResolveConfigErrorKind::Deserialize(err).into_box())?;
  template_expand(path, &mut result)?;

  Ok(result)
}

fn template_expand(path_ctx: ConfigPathContext, config_map: &mut ConfigMap) -> Result<(), ResolveConfigError> {
  fn handle_string(path: ConfigPathContext, value: &mut String) -> Result<(), ResolveConfigError> {
    let mut parts = Vec::with_capacity(16); // unlikely to be more than this
    let mut last_index = 0;
    let mut chars = value.char_indices().peekable();

    while let Some((index, c)) = chars.next() {
      if c == '\\' && matches!(chars.peek(), Some((_, '$'))) {
        parts.push(Cow::Borrowed(&value[last_index..index]));
        last_index = index + 1; // skip '\'
        chars.next(); // skip '$'
      } else if c == '$' && matches!(chars.peek(), Some((_, '{'))) {
        // Found start of template literal ${...}
        chars.next(); // skip '{'

        let mut template_name = "";
        let template_start_index = index + 2; // skip '{' and '$'
        for (current_index, inner_char) in chars.by_ref() {
          if inner_char == '}' {
            template_name = &value[template_start_index..current_index];
            parts.push(Cow::Borrowed(&value[last_index..index]));
            last_index = current_index + 1; // skip '}'
            break;
          }
        }

        match template_name {
          "configDir" => match &path.current.source {
            PathSource::Local(source) => {
              parts.push(Cow::Owned(source.path.parent().unwrap().to_string_lossy().to_string()));
            }
            PathSource::Remote(_) | PathSource::Npm(_) => {
              return Err(ResolveConfigErrorKind::ConfigDirInRemote.into_box());
            }
          },
          "originConfigDir" => match &path.origin {
            PathSource::Local(origin) => {
              parts.push(Cow::Owned(origin.path.parent().unwrap().to_string_lossy().to_string()));
            }
            PathSource::Remote(origin) => {
              return Err(ResolveConfigErrorKind::OriginConfigDirInRemote { url: origin.url.to_string() }.into_box());
            }
            PathSource::Npm(npm) => {
              return Err(
                ResolveConfigErrorKind::OriginConfigDirInNpm {
                  specifier: npm.specifier.display(),
                }
                .into_box(),
              );
            }
          },
          "" => {
            // ignore
          }
          _ => {
            return Err(
              ResolveConfigErrorKind::UnknownTemplateLiteral {
                name: template_name.to_string(),
              }
              .into_box(),
            );
          }
        }
      }
    }

    if !parts.is_empty() {
      parts.push(Cow::Borrowed(&value[last_index..]));
      *value = parts.join("");
    }

    Ok(())
  }

  fn handle_config_key_value(path_ctx: ConfigPathContext, value: &mut ConfigKeyValue) -> Result<(), ResolveConfigError> {
    match value {
      ConfigKeyValue::String(value) => {
        handle_string(path_ctx, value)?;
      }
      ConfigKeyValue::Array(array) => {
        for value in array {
          handle_config_key_value(path_ctx, value)?;
        }
      }
      ConfigKeyValue::Object(obj) => {
        for value in obj.values_mut() {
          handle_config_key_value(path_ctx, value)?;
        }
      }
      ConfigKeyValue::Number(_) | ConfigKeyValue::Bool(_) | ConfigKeyValue::Null => {
        // ignore
      }
    }
    Ok(())
  }

  for value in config_map.values_mut() {
    match value {
      ConfigMapValue::KeyValue(kv) => {
        handle_config_key_value(path_ctx, kv)?;
      }
      ConfigMapValue::PluginConfig(config) => {
        for value in config.properties.values_mut() {
          handle_config_key_value(path_ctx, value)?;
        }
      }
      ConfigMapValue::Vec(vec) => {
        for value in vec {
          handle_string(path_ctx, value)?;
        }
      }
    }
  }

  Ok(())
}

fn take_plugins_array_from_config_map(
  config_map: &mut ConfigMap,
  base_path: &PathSource,
  environment: &impl Environment,
) -> Result<Vec<PluginSourceReference>, ResolveConfigError> {
  let plugin_url_or_file_paths = take_array_from_config_map(config_map, "plugins")?.unwrap_or_default();
  let mut plugins = Vec::with_capacity(plugin_url_or_file_paths.len());
  for url_or_file_path in plugin_url_or_file_paths {
    plugins.push(parse_plugin_source_reference(&url_or_file_path, base_path, environment)?);
  }
  Ok(plugins)
}

fn take_array_from_config_map(config_map: &mut ConfigMap, property_name: &str) -> Result<Option<Vec<String>>, ResolveConfigError> {
  match config_map.shift_remove(property_name) {
    Some(ConfigMapValue::Vec(elements)) => Ok(Some(elements)),
    Some(_) => Err(
      ResolveConfigErrorKind::ExpectedArrayProperty {
        property_name: property_name.to_string(),
      }
      .into_box(),
    ),
    None => Ok(None),
  }
}

fn take_shebangs_from_config_map(config_map: &mut ConfigMap) -> Result<Option<IndexMap<String, String>>, ResolveConfigError> {
  match config_map.shift_remove("shebangs") {
    Some(ConfigMapValue::PluginConfig(plugin_config)) => {
      if plugin_config.locked || !plugin_config.overrides.is_empty() || plugin_config.associations.is_some() {
        return Err(ResolveConfigErrorKind::InvalidShebangsObject.into_box());
      }
      // the shebangs and extensions are normalized here so the rest of the
      // code (ex. merging, hashing, resolution) can compare them directly
      let mut map = IndexMap::with_capacity(plugin_config.properties.len());
      for (mut shebang, value) in plugin_config.properties {
        if !shebang.starts_with("#!") || shebang.contains(['\r', '\n']) {
          return Err(ResolveConfigErrorKind::InvalidShebangKey { shebang }.into_box());
        }
        match value {
          ConfigKeyValue::String(extension) => {
            let extension_without_dot = extension.strip_prefix('.').unwrap_or(&extension);
            if extension_without_dot.is_empty()
              || extension_without_dot.contains(|c: char| c.is_whitespace() || matches!(c, '.' | '/' | '\\' | '*' | '?' | '[' | ']' | '{' | '}'))
            {
              return Err(ResolveConfigErrorKind::InvalidShebangExtension { shebang, extension }.into_box());
            }
            // stored lowercased and without a leading dot so it resolves the
            // same way as a real file extension
            shebang.truncate(shebang.trim_end().len());
            map.insert(shebang, extension_without_dot.to_lowercase());
          }
          _ => return Err(ResolveConfigErrorKind::ExpectedShebangExtensionString { shebang }.into_box()),
        }
      }
      Ok(Some(map))
    }
    Some(_) => Err(ResolveConfigErrorKind::ExpectedShebangsObject.into_box()),
    None => Ok(None),
  }
}

fn take_incremental_from_config_map(config_map: &mut ConfigMap) -> Result<Option<IncrementalMode>, ResolveConfigError> {
  let Some(value) = config_map.shift_remove("incremental") else {
    return Ok(None);
  };
  match value {
    ConfigMapValue::KeyValue(ConfigKeyValue::Bool(value)) => Ok(Some(IncrementalMode::from_bool(value))),
    // the booleans need to be specified as booleans
    ConfigMapValue::KeyValue(ConfigKeyValue::String(value)) if value == "content" || value == "metadata" => Ok(IncrementalMode::parse(&value)),
    _ => Err(ResolveConfigErrorKind::InvalidIncrementalProperty.into_box()),
  }
}

fn take_incremental_cache_dir_from_config_map(config_map: &mut ConfigMap, config: &ResolvedConfigPathWithText) -> Result<Option<PathBuf>, ResolveConfigError> {
  let Some(value) = config_map.shift_remove("incrementalCacheDir") else {
    return Ok(None);
  };
  if !config.source.is_local() || config.is_global_config {
    return Ok(None);
  }
  if let ConfigMapValue::KeyValue(ConfigKeyValue::String(value)) = value {
    // Use the same relative paths on every system. Exclude drive prefixes,
    // parent directories and components Windows may trim to a parent directory.
    let dir = value.strip_prefix("./").unwrap_or(&value).trim_end_matches('/');
    if dir
      .split('/')
      .all(|part| !part.is_empty() && !part.ends_with(['.', ' ']) && !part.contains(['\\', ':', '\0']))
    {
      let config_dir = config.anchored_patterns_base_path.as_ref().unwrap_or(&config.base_path);
      return Ok(Some(config_dir.join(dir)));
    }
  }
  Err(ResolveConfigErrorKind::InvalidIncrementalCacheDir.into_box())
}

fn take_bool_from_config_map(config_map: &mut ConfigMap, property_name: &str) -> Result<Option<bool>, ResolveConfigError> {
  if let Some(value) = config_map.shift_remove(property_name) {
    match value {
      ConfigMapValue::KeyValue(ConfigKeyValue::Bool(value)) => Ok(Some(value)),
      _ => Err(
        ResolveConfigErrorKind::ExpectedBoolProperty {
          property_name: property_name.to_string(),
        }
        .into_box(),
      ),
    }
  } else {
    Ok(None)
  }
}

fn filter_non_wasm_plugins(
  plugins: Vec<PluginSourceReference>,
  checksum_hint: impl FnOnce() -> String,
  environment: &impl Environment,
) -> Vec<PluginSourceReference> {
  if plugins.iter().any(|plugin| plugin.plugin_kind() != Some(PluginKind::Wasm)) {
    log_warn!(environment, &get_warn_non_wasm_plugins_message(&checksum_hint()));
    plugins.into_iter().filter(|plugin| plugin.plugin_kind() == Some(PluginKind::Wasm)).collect()
  } else {
    plugins
  }
}

/// Removes the plugin associations with a parent directory component, which
/// could match files outside the config file's directory (ex. `../.bashrc`),
/// returning whether any were removed. Negated associations are kept since
/// they can only narrow the files a plugin is associated with.
///
/// IMPORTANT: This is for remote configuration. Its includes are removed so
/// it can't specify which files get formatted, and this prevents it from
/// getting files outside the project matched to a plugin it specifies.
fn remove_associations_outside_config_dir(config_map: &mut ConfigMap) -> bool {
  let mut removed_any = false;
  for (key, value) in config_map.iter_mut() {
    // the shebangs are parsed as a plugin config, but are validated later
    if key == "shebangs" {
      continue;
    }
    let ConfigMapValue::PluginConfig(plugin_config) = value else {
      continue;
    };
    let Some(associations) = &mut plugin_config.associations else {
      continue;
    };
    let original_len = associations.len();
    associations.retain(|pattern| is_negated_glob(pattern) || !has_parent_dir_component(pattern));
    if associations.len() != original_len {
      removed_any = true;
      // none left is the same as the remote config specifying none
      if associations.is_empty() {
        plugin_config.associations = None;
      }
    }
  }
  removed_any
}

/// Whether a config pattern has a parent directory component anywhere in any
/// of its brace expansions (ex. `../a`, `src/../../a` or `{src,..}/a`).
fn has_parent_dir_component(pattern: &str) -> bool {
  process_config_pattern(pattern).any(|expanded| non_negated_glob(&expanded).split('/').any(|component| component == ".."))
}

/// Removes the negated patterns from the excludes (ex. `!**/*.txt`), returning
/// whether any were removed.
///
/// IMPORTANT: This is for remote configuration. A path matched by a negated
/// exclude isn't checked against the gitignore, so remote configuration could
/// otherwise get ignored files (ex. `.env`) formatted.
fn remove_negated_excludes(config_map: &mut ConfigMap) -> bool {
  let Some(ConfigMapValue::Vec(excludes)) = config_map.get_mut("excludes") else {
    return false;
  };
  let original_len = excludes.len();
  excludes.retain(|pattern| !is_negated_glob(pattern));
  excludes.len() != original_len
}

/// Gets the specifier with the checksum that the main remote configuration
/// could be extended with to allow what's ignored in it.
fn main_config_checksum_hint(config_path_and_text: &ResolvedConfigPathWithText) -> String {
  let specifier = match &config_path_and_text.source {
    PathSource::Remote(remote) => Some(remote.url.as_str()),
    PathSource::Local(_) | PathSource::Npm(_) => None,
  };
  get_checksum_hint(
    specifier,
    &config_path_and_text.source,
    &config_path_and_text.content,
    &NpmExtendsResolver::default(),
  )
}

/// Gets the specifier with the checksum that the configuration file could be
/// extended with (ex. `https://dprint.dev/dprint.json@<sha256>`), or an
/// example when the specifier isn't known.
fn get_checksum_hint(specifier: Option<&str>, source: &PathSource, content: &str, npm_resolver: &NpmExtendsResolver) -> String {
  let checksum = match source {
    // a file in an npm package is pinned by the checksum of the package's tarball
    PathSource::Npm(npm) => npm_resolver.tarball_checksum(npm),
    PathSource::Remote(_) | PathSource::Local(_) => Some(get_sha256_checksum(content.as_bytes())),
  };
  match (specifier, checksum) {
    (Some(specifier), Some(checksum)) => format!("{}@{}", specifier, checksum),
    _ => "ex. https://example.com/dprint.json@<sha256>".to_string(),
  }
}

fn get_warn_associations_message(checksum_hint: &str) -> String {
  format!(
    "{} Plugin 'associations' that reference a parent directory (..) are ignored for security reasons on remote configuration unless it's extended with a checksum ({}).",
    colors::bold("Note: "),
    checksum_hint,
  )
}

fn get_warn_includes_message() -> String {
  format!(
    "{} The 'includes' property is ignored for security reasons on remote configuration.",
    colors::bold("Note: "),
  )
}

fn get_warn_inherit_message() -> String {
  format!(
    "{} The 'inherit' property is ignored on remote configuration because it has no ancestor directories.",
    colors::bold("Note: "),
  )
}

fn get_warn_negated_excludes_message(checksum_hint: &str) -> String {
  format!(
    "{} Negated 'excludes' (ex. !**/*.txt) are ignored for security reasons on remote configuration unless it's extended with a checksum ({}).",
    colors::bold("Note: "),
    checksum_hint,
  )
}

fn get_warn_no_config_to_inherit_message(config_source: &PathSource) -> String {
  format!(
    "{} The 'inherit' property is ignored in {} because there is no configuration file in an ancestor directory to inherit from.",
    colors::bold("Note: "),
    config_source.display(),
  )
}

fn get_warn_non_wasm_plugins_message(checksum_hint: &str) -> String {
  format!(
    "{} Non-wasm plugins are ignored for security reasons on remote configuration unless it's extended with a checksum ({}).",
    colors::bold("Note: "),
    checksum_hint,
  )
}

/// Removes plugins that specify the same source, keeping the highest precedence
/// (earliest) entry.
///
/// A discarded duplicate's checksum is kept when the entry that wins doesn't
/// specify one. Otherwise a config that specifies a plugin without a checksum
/// would discard the checksum specified for it by a lower precedence config
/// (ex. a shared config being extended), which either silently drops the
/// integrity check for a Wasm plugin or fails outright for a process plugin
/// because those require a checksum.
fn filter_duplicate_plugin_sources(plugin_sources: Vec<PluginSourceReference>) -> Vec<PluginSourceReference> {
  let mut checksums_by_path_source: IndexMap<PathSource, Option<String>> = IndexMap::with_capacity(plugin_sources.len());

  for plugin_source in plugin_sources {
    let checksum = checksums_by_path_source.entry(plugin_source.path_source).or_default();
    if checksum.is_none() {
      *checksum = plugin_source.checksum;
    }
  }

  checksums_by_path_source
    .into_iter()
    .map(|(path_source, checksum)| PluginSourceReference { path_source, checksum })
    .collect()
}

fn add_local_dependency(config: &mut ResolvedConfig, path: &Path) {
  if !config.local_dependencies.iter().any(|dependency| dependency == path) {
    config.local_dependencies.push(path.to_path_buf());
  }
}

#[cfg(test)]
mod tests {
  use std::path::PathBuf;

  use crate::arg_parser::parse_args;
  use crate::configuration::RawPluginConfig;
  use crate::configuration::RawPluginConfigOverride;
  use crate::environment::Environment;
  use crate::environment::TestEnvironment;
  use crate::environment::TestEnvironmentBuilder;
  use crate::utils::TestStdInReader;
  use crate::utils::get_sha256_checksum;
  use dprint_core::configuration::ConfigKeyMap;
  use pretty_assertions::assert_eq;

  use super::*;

  async fn get_result(url: &str, environment: &impl Environment) -> Result<ResolvedConfig, ResolveConfigError> {
    let args = parse_args(
      vec![String::from(""), String::from("check"), String::from("-c"), String::from(url)],
      TestStdInReader::default(),
      crate::env_settings::EnvSettings::for_testing(environment),
    )
    .unwrap();
    resolve_config_from_args(&args, &Downloader::for_testing(environment)).await
  }

  #[test]
  fn should_know_a_config_file_that_is_a_symlink_by_where_it_was_found() {
    let environment = TestEnvironmentBuilder::new()
      .write_file("/shared/base.json", "{}")
      .write_file("/dprint.json", "{}")
      .build();
    // ex. a symlink to a file with another name, which is what the editors know it by too
    environment.add_canonical_path("/dprint.json", "/shared/base.json");
    environment.clone().run_in_runtime(async move {
      let specified = get_result("./dprint.json", &environment).await.unwrap();
      assert_eq!(
        specified.source.display(),
        environment.canonicalize("/shared/base.json").unwrap().display().to_string()
      );
      assert_eq!(specified.file_path(), Some(Path::new("/").join("dprint.json").as_path()));
      let args = parse_args(
        vec![String::from(""), String::from("check")],
        TestStdInReader::default(),
        crate::env_settings::EnvSettings::for_testing(&environment),
      )
      .unwrap();
      let discovered = resolve_config_from_args(&args, &Downloader::for_testing(&environment)).await.unwrap();
      assert_eq!(discovered.display(), specified.display());
    });
  }

  async fn resolve_local_config(path: &str, environment: &TestEnvironment) -> ResolvedConfig {
    resolve_local_config_with(path, RemoteCacheMode::Use, environment).await.unwrap()
  }

  async fn resolve_local_config_with(
    path: &str,
    remote_cache_mode: RemoteCacheMode,
    environment: &TestEnvironment,
  ) -> Result<ResolvedConfig, ResolveConfigError> {
    let canonical = environment.canonicalize(path).unwrap();
    let config_path = ResolvedConfigPathWithText {
      content: environment.read_file(&canonical).unwrap(),
      base_path: canonical.parent().unwrap(),
      anchored_patterns_base_path: None,
      source: PathSource::new_local(canonical),
      is_global_config: false,
      found_path: None,
      is_first_download: false,
    };
    resolve_config_from_path_with_bytes(&config_path, remote_cache_mode, &Downloader::for_testing(environment)).await
  }

  #[test]
  fn inherit_config_should_keep_config_dir_relative_to_each_config_file() {
    // ${configDir} is expanded when each config file is parsed (before the inherit
    // merge), so an inherited value keeps the ancestor's directory rather than being
    // re-based to the nested config file's directory.
    let environment = TestEnvironmentBuilder::new()
      .write_file(
        "/a/dprint.json",
        r#"{
            "test": {
              "fromAncestor": "${configDir}/value"
            }
        }"#,
      )
      .write_file(
        "/a/b/dprint.json",
        r#"{
            "inherit": true,
            "test": {
              "fromNested": "${configDir}/value"
            }
        }"#,
      )
      .build();

    environment.clone().run_in_runtime(async move {
      let parent = resolve_local_config("/a/dprint.json", &environment).await;
      let child = resolve_local_config("/a/b/dprint.json", &environment).await;
      let result = inherit_config(child, &parent).unwrap();
      assert_eq!(
        result.config_map,
        ConfigMap::from([(
          "test".to_string(),
          ConfigMapValue::PluginConfig(RawPluginConfig {
            locked: false,
            associations: None,
            overrides: Vec::new(),
            properties: ConfigKeyMap::from([
              // the nested config file's ${configDir} points at its own directory...
              ("fromNested".to_string(), ConfigKeyValue::from_str("/a/b/value")),
              // ...while the inherited value still points at the ancestor's directory
              ("fromAncestor".to_string(), ConfigKeyValue::from_str("/a/value")),
            ]),
          }),
        )])
      );
    });
  }

  #[test]
  fn should_get_local_config_file() {
    let environment = TestEnvironment::new();
    environment
      .write_file(
        &PathBuf::from("/test.json"),
        r#"{
            "plugins": ["https://plugins.dprint.dev/test-plugin.wasm"],
            "includes": ["test"],
            "excludes": ["test-excludes"]
        }"#,
      )
      .unwrap();

    environment.clone().run_in_runtime(async move {
      let result = get_result("/test.json", &environment).await.unwrap();
      assert_eq!(environment.take_stdout_messages().len(), 0);
      assert_eq!(result.base_path, CanonicalizedPathBuf::new_for_testing("/"));
      assert_eq!(result.source.is_local(), true);
      assert_eq!(result.config_map.contains_key("includes"), false);
      assert_eq!(result.config_map.contains_key("excludes"), false);
      assert_eq!(result.includes, Some(vec!["test".to_string()]));
      assert_eq!(result.excludes, Some(vec!["test-excludes".to_string()]));
    });
  }

  #[test]
  fn should_get_remote_config_file() {
    let environment = TestEnvironment::new();
    environment.add_remote_file(
      "https://dprint.dev/test.json",
      r#"{
            "plugins": ["https://plugins.dprint.dev/test-plugin.wasm"]
        }"#
        .as_bytes(),
    );

    environment.clone().run_in_runtime(async move {
      let result = get_result("https://dprint.dev/test.json", &environment).await.unwrap();
      assert_eq!(environment.take_stdout_messages().len(), 0);
      assert_eq!(result.base_path, CanonicalizedPathBuf::new_for_testing("/"));
      assert_eq!(result.source.is_remote(), true);
    });
  }

  #[test]
  fn should_warn_on_first_download_for_remote_config_with_includes() {
    let environment = TestEnvironment::new();
    environment.add_remote_file(
      "https://dprint.dev/test.json",
      r#"{
            "plugins": ["https://plugins.dprint.dev/test-plugin.wasm"],
            "includes": ["test"]
        }"#
        .as_bytes(),
    );

    environment.clone().run_in_runtime(async move {
      let result = get_result("https://dprint.dev/test.json", &environment).await.unwrap();
      assert_eq!(environment.take_stdout_messages().len(), 0);
      assert_eq!(environment.take_stderr_messages(), vec![get_warn_includes_message()]);
      assert_eq!(result.includes, None);

      environment.clear_logs();
      let result = get_result("https://dprint.dev/test.json", &environment).await.unwrap();
      assert_eq!(environment.take_stderr_messages().len(), 0); // no warning this time
      assert_eq!(result.includes, None);
    });
  }

  #[test]
  fn should_warn_on_first_download_for_remote_config_with_includes_and_excludes() {
    let environment = TestEnvironment::new();
    environment.add_remote_file(
      "https://dprint.dev/test.json",
      r#"{
            "plugins": ["https://plugins.dprint.dev/test-plugin.wasm"],
            "includes": [],
            "excludes": []
        }"#
        .as_bytes(),
    );

    environment.clone().run_in_runtime(async move {
      let result = get_result("https://dprint.dev/test.json", &environment).await.unwrap();
      assert_eq!(environment.take_stderr_messages(), vec![get_warn_includes_message()]);
      assert_eq!(result.includes, None);
      assert_eq!(result.excludes, Some(vec![]));

      environment.clear_logs();
      let result = get_result("https://dprint.dev/test.json", &environment).await.unwrap();
      assert_eq!(environment.take_stderr_messages().len(), 0); // no warning this time
      assert_eq!(result.includes, None);
      assert_eq!(result.excludes, Some(vec![]));
    });
  }

  #[test]
  fn should_not_warn_remove_config_no_includes_or_excludes() {
    let environment = TestEnvironment::new();
    environment.add_remote_file(
      "https://dprint.dev/test.json",
      r#"{
            "plugins": ["https://plugins.dprint.dev/test-plugin.wasm"]
        }"#
        .as_bytes(),
    );

    environment.clone().run_in_runtime(async move {
      get_result("https://dprint.dev/test.json", &environment).await.unwrap();
      assert_eq!(environment.take_stdout_messages().len(), 0);
    });
  }

  #[test]
  fn should_handle_single_extends() {
    let environment = TestEnvironment::new();
    environment.add_remote_file(
      "https://dprint.dev/test.json",
      r#"{
            "plugins": ["https://plugins.dprint.dev/test-plugin2.wasm"],
            "lineWidth": 4,
            "otherProp": { "test": 4 }, // should ignore
            "otherProp2": "a",
            "test": {
                "prop": 6,
                "other": "test"
            },
            "test2": {
                "prop": 2
            },
            "includes": ["test"],
            "excludes": ["test-excludes"]
        }"#
        .as_bytes(),
    );
    environment
      .write_file(
        &PathBuf::from("/test.json"),
        r#"{
            "extends": "https://dprint.dev/test.json",
            "plugins": ["https://plugins.dprint.dev/test-plugin.wasm"],
            "lineWidth": 1,
            "otherProp": 6,
            "test": {
                "prop": 5
            },
        }"#,
      )
      .unwrap();

    environment.clone().run_in_runtime(async move {
      let result = get_result("/test.json", &environment).await.unwrap();
      assert_eq!(environment.take_stdout_messages().len(), 0);
      assert_eq!(result.base_path, CanonicalizedPathBuf::new_for_testing("/"));
      assert_eq!(result.source.is_local(), true);
      assert_eq!(result.includes, None);
      assert_eq!(result.excludes, Some(vec!["test-excludes".to_string()]));
      assert_eq!(
        result.plugins,
        vec![
          PluginSourceReference::new_remote_from_str("https://plugins.dprint.dev/test-plugin.wasm"),
          PluginSourceReference::new_remote_from_str("https://plugins.dprint.dev/test-plugin2.wasm"),
        ]
      );

      let expected_config_map = ConfigMap::from([
        (String::from("lineWidth"), ConfigMapValue::from_i32(1)),
        (String::from("otherProp"), ConfigMapValue::from_i32(6)),
        (String::from("otherProp2"), ConfigMapValue::from_str("a")),
        (
          String::from("test"),
          ConfigMapValue::PluginConfig(RawPluginConfig {
            locked: false,
            associations: None,
            overrides: Vec::new(),
            properties: ConfigKeyMap::from([
              (String::from("prop"), ConfigKeyValue::from_i32(5)),
              (String::from("other"), ConfigKeyValue::from_str("test")),
            ]),
          }),
        ),
        (
          String::from("test2"),
          ConfigMapValue::PluginConfig(RawPluginConfig {
            locked: false,
            associations: None,
            overrides: Vec::new(),
            properties: ConfigKeyMap::from([(String::from("prop"), ConfigKeyValue::from_i32(2))]),
          }),
        ),
      ]);

      assert_eq!(result.config_map, expected_config_map);
      let logged_warnings = environment.take_stderr_messages();
      assert_eq!(logged_warnings, vec![get_warn_includes_message()]);
    });
  }

  #[test]
  fn should_dedupe_plugin_specified_in_both_local_and_extended_config() {
    // https://github.com/dprint/dprint/issues/1043
    // A plugin specified locally that is also specified by an extended config
    // must not be duplicated in the resolved plugins. Previously the extended
    // config's plugins were appended without deduplication, producing two
    // entries for the same plugin (and thus the same config key), which caused
    // the extended configuration to be ignored.
    let environment = TestEnvironment::new();
    environment.add_remote_file(
      "https://dprint.dev/test.json",
      r#"{
            "plugins": ["https://plugins.dprint.dev/test-plugin.wasm"],
            "lineWidth": 4,
            "test": {
                "prop": 6
            },
            "excludes": ["test-excludes"]
        }"#
        .as_bytes(),
    );
    environment
      .write_file(
        &PathBuf::from("/test.json"),
        r#"{
            "extends": "https://dprint.dev/test.json",
            "plugins": ["https://plugins.dprint.dev/test-plugin.wasm"]
        }"#,
      )
      .unwrap();

    environment.clone().run_in_runtime(async move {
      let result = get_result("/test.json", &environment).await.unwrap();
      // the plugin must appear only once
      assert_eq!(
        result.plugins,
        vec![PluginSourceReference::new_remote_from_str("https://plugins.dprint.dev/test-plugin.wasm")]
      );
      // and the extended config's settings must be preserved
      assert_eq!(result.excludes, Some(vec!["test-excludes".to_string()]));
      assert_eq!(
        result.config_map.get("test"),
        Some(&ConfigMapValue::PluginConfig(RawPluginConfig {
          locked: false,
          associations: None,
          overrides: Vec::new(),
          properties: ConfigKeyMap::from([(String::from("prop"), ConfigKeyValue::from_i32(6))]),
        }))
      );
    });
  }

  #[test]
  fn should_keep_extended_config_checksum_for_plugin_specified_without_one() {
    // deduping the plugin must not discard the checksum the extended config
    // specified for it, otherwise the integrity check is silently dropped
    let environment = TestEnvironment::new();
    environment.add_remote_file(
      "https://dprint.dev/test.json",
      r#"{
            "plugins": ["https://plugins.dprint.dev/test-plugin.wasm@checksum"]
        }"#
        .as_bytes(),
    );
    environment
      .write_file(
        &PathBuf::from("/test.json"),
        r#"{
            "extends": "https://dprint.dev/test.json",
            "plugins": ["https://plugins.dprint.dev/test-plugin.wasm"]
        }"#,
      )
      .unwrap();

    environment.clone().run_in_runtime(async move {
      let result = get_result("/test.json", &environment).await.unwrap();
      assert_eq!(
        result.plugins,
        vec![PluginSourceReference {
          path_source: PathSource::new_remote_from_str("https://plugins.dprint.dev/test-plugin.wasm"),
          checksum: Some(String::from("checksum")),
        }]
      );
    });
  }

  #[test]
  fn should_use_own_checksum_over_extended_config_checksum() {
    let environment = TestEnvironment::new();
    environment.add_remote_file(
      "https://dprint.dev/test.json",
      r#"{
            "plugins": ["https://plugins.dprint.dev/test-plugin.wasm@extended-checksum"]
        }"#
        .as_bytes(),
    );
    environment
      .write_file(
        &PathBuf::from("/test.json"),
        r#"{
            "extends": "https://dprint.dev/test.json",
            "plugins": ["https://plugins.dprint.dev/test-plugin.wasm@local-checksum"]
        }"#,
      )
      .unwrap();

    environment.clone().run_in_runtime(async move {
      let result = get_result("/test.json", &environment).await.unwrap();
      assert_eq!(
        result.plugins,
        vec![PluginSourceReference {
          path_source: PathSource::new_remote_from_str("https://plugins.dprint.dev/test-plugin.wasm"),
          checksum: Some(String::from("local-checksum")),
        }]
      );
    });
  }

  #[test]
  fn should_handle_array_extends() {
    let environment = TestEnvironment::new();
    environment.add_remote_file(
      "https://dprint.dev/test.json",
      r#"{
            "plugins": ["https://plugins.dprint.dev/test-plugin2.wasm"],
            "lineWidth": 4,
            "otherProp": 6,
            "test": {
                "prop": 6,
                "other": "test"
            },
            "test2": {
                "prop": 2
            }
        }"#
        .as_bytes(),
    );
    environment.add_remote_file(
      "https://dprint.dev/test2.json",
      r#"{
            "plugins": ["https://plugins.dprint.dev/test-plugin3.wasm"],
            "otherProp": 7,
            "asdf": 4,
            "test": {
                "other": "test2"
            }
        }"#
        .as_bytes(),
    );
    environment
      .write_file(
        &PathBuf::from("/test.json"),
        r#"{
            "extends": [
                "https://dprint.dev/test.json",
                "https://dprint.dev/test2.json",
            ],
            "plugins": ["https://plugins.dprint.dev/test-plugin.wasm"],
            "lineWidth": 1,
            "test": {
                "prop": 5
            },
        }"#,
      )
      .unwrap();

    environment.clone().run_in_runtime(async move {
      let result = get_result("/test.json", &environment).await.unwrap();
      assert_eq!(environment.take_stdout_messages().len(), 0);
      assert_eq!(result.includes, None);
      assert_eq!(result.excludes, None);
      assert_eq!(
        result.plugins,
        vec![
          PluginSourceReference::new_remote_from_str("https://plugins.dprint.dev/test-plugin.wasm"),
          PluginSourceReference::new_remote_from_str("https://plugins.dprint.dev/test-plugin2.wasm"),
          PluginSourceReference::new_remote_from_str("https://plugins.dprint.dev/test-plugin3.wasm"),
        ]
      );

      let expected_config_map = ConfigMap::from([
        (String::from("lineWidth"), ConfigMapValue::from_i32(1)),
        (String::from("otherProp"), ConfigMapValue::from_i32(6)),
        (String::from("asdf"), ConfigMapValue::from_i32(4)),
        (
          String::from("test"),
          ConfigMapValue::PluginConfig(RawPluginConfig {
            locked: false,
            associations: None,
            overrides: Vec::new(),
            properties: ConfigKeyMap::from([
              (String::from("prop"), ConfigKeyValue::from_i32(5)),
              (String::from("other"), ConfigKeyValue::from_str("test")),
            ]),
          }),
        ),
        (
          String::from("test2"),
          ConfigMapValue::PluginConfig(RawPluginConfig {
            locked: false,
            associations: None,
            overrides: Vec::new(),
            properties: ConfigKeyMap::from([(String::from("prop"), ConfigKeyValue::from_i32(2))]),
          }),
        ),
      ]);

      assert_eq!(result.config_map, expected_config_map);
    });
  }

  #[test]
  fn should_handle_extends_within_an_extends() {
    let environment = TestEnvironment::new();
    environment.add_remote_file(
      "https://dprint.dev/test.json",
      r#"{
            "extends": "https://dprint.dev/test2.json",
            "plugins": ["https://plugins.dprint.dev/test-plugin2.wasm"],
            "lineWidth": 4,
            "otherProp": 6,
            "test": {
                "prop": 6,
                "other": "test"
            },
            "test2": {
                "prop": 2
            }
        }"#
        .as_bytes(),
    );
    environment.add_remote_file(
      "https://dprint.dev/test2.json",
      r#"{
            "plugins": ["https://plugins.dprint.dev/test-plugin3.wasm"],
            "otherProp": 7,
            "asdf": 4,
            "test": {
                "other": "test2"
            }
        }"#
        .as_bytes(),
    );
    environment.add_remote_file(
      "https://dprint.dev/test3.json",
      r#"{
            "asdf": 4,
            "newProp": "test"
        }"#
        .as_bytes(),
    );
    environment
      .write_file(
        &PathBuf::from("/test.json"),
        r#"{
            "extends": [
                "https://dprint.dev/test.json"
                "https://dprint.dev/test3.json" // should have lowest precedence
            ],
            "plugins": ["https://plugins.dprint.dev/test-plugin.wasm"],
            "lineWidth": 1,
            "test": {
                "prop": 5
            },
        }"#,
      )
      .unwrap();

    environment.clone().run_in_runtime(async move {
      let result = get_result("/test.json", &environment).await.unwrap();
      assert_eq!(environment.take_stdout_messages().len(), 0);
      assert_eq!(result.includes, None);
      assert_eq!(result.excludes, None);
      assert_eq!(
        result.plugins,
        vec![
          PluginSourceReference::new_remote_from_str("https://plugins.dprint.dev/test-plugin.wasm"),
          PluginSourceReference::new_remote_from_str("https://plugins.dprint.dev/test-plugin2.wasm"),
          PluginSourceReference::new_remote_from_str("https://plugins.dprint.dev/test-plugin3.wasm"),
        ]
      );

      let expected_config_map = ConfigMap::from([
        (String::from("lineWidth"), ConfigMapValue::from_i32(1)),
        (String::from("otherProp"), ConfigMapValue::from_i32(6)),
        (String::from("asdf"), ConfigMapValue::from_i32(4)),
        (String::from("newProp"), ConfigMapValue::from_str("test")),
        (
          String::from("test"),
          ConfigMapValue::PluginConfig(RawPluginConfig {
            locked: false,
            associations: None,
            overrides: Vec::new(),
            properties: ConfigKeyMap::from([
              (String::from("prop"), ConfigKeyValue::from_i32(5)),
              (String::from("other"), ConfigKeyValue::from_str("test")),
            ]),
          }),
        ),
        (
          String::from("test2"),
          ConfigMapValue::PluginConfig(RawPluginConfig {
            locked: false,
            associations: None,
            overrides: Vec::new(),
            properties: ConfigKeyMap::from([(String::from("prop"), ConfigKeyValue::from_i32(2))]),
          }),
        ),
      ]);

      assert_eq!(result.config_map, expected_config_map);
    });
  }

  #[test]
  fn should_handle_relative_remote_extends() {
    let environment = TestEnvironment::new();
    environment.add_remote_file(
      "https://dprint.dev/test.json",
      r#"{
            "extends": "dir/test.json",
            "prop1": 1
        }"#
        .as_bytes(),
    );
    environment.add_remote_file(
      "https://dprint.dev/dir/test.json",
      r#"{
            "extends": "../otherDir/test.json",
            "prop2": 2
        }"#
        .as_bytes(),
    );
    environment.add_remote_file(
      "https://dprint.dev/otherDir/test.json",
      r#"{
            "extends": "https://test.dprint.dev/test.json",
            "prop3": 3
        }"#
        .as_bytes(),
    );
    environment.add_remote_file(
      "https://test.dprint.dev/test.json",
      r#"{
            "extends": [
                "other.json",
                "dir/test.json"
            ],
            "prop4": 4,
        }"#
        .as_bytes(),
    );
    environment.add_remote_file(
      "https://test.dprint.dev/other.json",
      r#"{
            "prop5": 5,
        }"#
        .as_bytes(),
    );
    environment.add_remote_file(
      "https://test.dprint.dev/dir/test.json",
      r#"{
            "prop6": 6,
        }"#
        .as_bytes(),
    );

    environment.clone().run_in_runtime(async move {
      let result = get_result("https://dprint.dev/test.json", &environment).await.unwrap();
      assert_eq!(environment.take_stdout_messages().len(), 0);

      let expected_config_map = ConfigMap::from([
        (String::from("prop1"), ConfigMapValue::from_i32(1)),
        (String::from("prop2"), ConfigMapValue::from_i32(2)),
        (String::from("prop3"), ConfigMapValue::from_i32(3)),
        (String::from("prop4"), ConfigMapValue::from_i32(4)),
        (String::from("prop5"), ConfigMapValue::from_i32(5)),
        (String::from("prop6"), ConfigMapValue::from_i32(6)),
      ]);
      assert_eq!(result.config_map, expected_config_map);
    });
  }

  #[test]
  fn should_handle_remote_in_local_extends() {
    let environment = TestEnvironment::new();
    environment
      .write_file(
        &PathBuf::from("/test.json"),
        r#"{
            "extends": "https://dprint.dev/dir/test.json",
            "prop1": 1
        }"#,
      )
      .unwrap();
    environment.add_remote_file(
      "https://dprint.dev/dir/test.json",
      r#"{
            "extends": "../otherDir/test.json",
            "prop2": 2
        }"#
        .as_bytes(),
    );
    environment.add_remote_file(
      "https://dprint.dev/otherDir/test.json",
      r#"{
            "prop3": 3
        }"#
        .as_bytes(),
    );

    environment.clone().run_in_runtime(async move {
      let result = get_result("/test.json", &environment).await.unwrap();
      assert_eq!(environment.take_stdout_messages().len(), 0);

      let expected_config_map = ConfigMap::from([
        (String::from("prop1"), ConfigMapValue::from_i32(1)),
        (String::from("prop2"), ConfigMapValue::from_i32(2)),
        (String::from("prop3"), ConfigMapValue::from_i32(3)),
      ]);
      assert_eq!(result.config_map, expected_config_map);
    });
  }

  #[test]
  fn should_handle_relative_local_extends() {
    let environment = TestEnvironmentBuilder::new()
      .write_file(
        &PathBuf::from("/test.json"),
        r#"{
            "extends": "dir/test.json",
            "prop1": 1
        }"#,
      )
      .write_file(
        &PathBuf::from("/dir/test.json"),
        r#"{
            "extends": "../otherDir/test.json",
            "prop2": 2
        }"#,
      )
      .write_file(
        &PathBuf::from("/otherDir/test.json"),
        r#"{
            "prop3": 3
        }"#,
      )
      .build();

    environment.clone().run_in_runtime(async move {
      let result = get_result("/test.json", &environment).await.unwrap();
      assert_eq!(environment.take_stdout_messages().len(), 0);

      let expected_config_map = ConfigMap::from([
        (String::from("prop1"), ConfigMapValue::from_i32(1)),
        (String::from("prop2"), ConfigMapValue::from_i32(2)),
        (String::from("prop3"), ConfigMapValue::from_i32(3)),
      ]);
      assert_eq!(result.config_map, expected_config_map);
    });
  }

  #[test]
  fn should_track_plugin_config_only_specified_in_extended_configs() {
    let environment = TestEnvironmentBuilder::new()
      .write_file(
        &PathBuf::from("/test.json"),
        r#"{
            "extends": ["dir/a.json", "https://dprint.dev/b.json"],
            "local": {},
            "both": {}
        }"#,
      )
      .write_file(
        &PathBuf::from("/dir/a.json"),
        r#"{
            "extends": "c.json",
            "lineWidth": 1,
            "both": {},
            "a": {},
            "aAndB": {}
        }"#,
      )
      .write_file(
        &PathBuf::from("/dir/c.json"),
        r#"{
            "a": {},
            "c": {}
        }"#,
      )
      .build();
    environment.add_remote_file(
      "https://dprint.dev/b.json",
      r#"{
            "local": {},
            "aAndB": {},
            "b": {}
        }"#
        .as_bytes(),
    );

    environment.clone().run_in_runtime(async move {
      let result = get_result("/test.json", &environment).await.unwrap();
      assert_eq!(environment.take_stdout_messages().len(), 0);
      assert_eq!(
        result.extended_only_plugin_config_keys,
        HashSet::from(["a".to_string(), "aAndB".to_string(), "b".to_string(), "c".to_string()])
      );
    });
  }

  #[test]
  fn inherit_config_should_track_plugin_config_only_specified_in_extended_configs() {
    fn config(path: &str, plugin_config_keys: &[&str], extended_only_plugin_config_keys: &[&str]) -> ResolvedConfig {
      let source = CanonicalizedPathBuf::new_for_testing(path);
      ResolvedConfig {
        base_path: source.parent().unwrap(),
        anchored_patterns_base_path: None,
        source: PathSource::new_local(source),
        is_global: false,
        found_path: None,
        includes: None,
        excludes: None,
        plugins: Vec::new(),
        incremental: None,
        incremental_cache_dir: None,
        shebangs: None,
        inherit: Some(true),
        config_map: plugin_config_keys
          .iter()
          .map(|key| (key.to_string(), ConfigMapValue::PluginConfig(Default::default())))
          .collect(),
        trusted_config_map: Default::default(),
        extended_only_plugin_config_keys: extended_only_plugin_config_keys.iter().map(|key| key.to_string()).collect(),
        local_dependencies: Vec::new(),
      }
    }

    let parent = config(
      "/dprint.json",
      &[
        "parentLocal",
        "parentExtended",
        "parentExtendedChildLocal",
        "parentLocalChildExtended",
        "bothExtended",
      ],
      &["parentExtended", "parentExtendedChildLocal", "bothExtended"],
    );
    let child = config(
      "/sub/dprint.json",
      &[
        "childLocal",
        "childExtended",
        "parentExtendedChildLocal",
        "parentLocalChildExtended",
        "bothExtended",
      ],
      &["childExtended", "parentLocalChildExtended", "bothExtended"],
    );

    let result = inherit_config(child, &parent).unwrap();
    assert_eq!(
      result.extended_only_plugin_config_keys,
      HashSet::from(["parentExtended".to_string(), "childExtended".to_string(), "bothExtended".to_string()])
    );
  }

  #[test]
  fn should_say_config_file_with_error() {
    let environment = TestEnvironment::new();
    environment.add_remote_file(
      "https://dprint.dev/test.json",
      r#"{
            "extends": "dir/test.json",
            "prop1": 1
        }"#
        .as_bytes(),
    );
    environment.add_remote_file(
      "https://dprint.dev/dir/test.json",
      r#"{
            "prop2" 2
        }"#
        .as_bytes(),
    );

    environment.clone().run_in_runtime(async move {
      let result = get_result("https://dprint.dev/test.json", &environment).await.err().unwrap();
      assert_eq!(
        result.to_string(),
        concat!(
          "Error deserializing: Expected colon after the string or word in object property on line 2 column 21\n",
          "    at https://dprint.dev/dir/test.json"
        )
      );
    });
  }

  #[test]
  fn should_error_extending_locked_config() {
    let environment = TestEnvironment::new();
    environment.add_remote_file(
      "https://dprint.dev/test.json",
      r#"{
            "test": {
                "locked": true,
                "prop": 6,
                "other": "test"
            }
        }"#
        .as_bytes(),
    );
    environment
      .write_file(
        &PathBuf::from("/test.json"),
        r#"{
            "extends": "https://dprint.dev/test.json",
            "test": {
                "prop": 5
            }
        }"#,
      )
      .unwrap();

    environment.clone().run_in_runtime(async move {
      let result = get_result("/test.json", &environment).await.err().unwrap();
      assert_eq!(
        result.to_string(),
        concat!(
          "The configuration for \"test\" was locked, but a parent configuration specified it. ",
          "Locked configurations cannot have their properties overridden.\n",
          "    at https://dprint.dev/test.json",
        )
      );
    });
  }

  #[test]
  fn should_get_locked_config() {
    let environment = TestEnvironment::new();
    environment.add_remote_file(
      "https://dprint.dev/test.json",
      r#"{
            "test": {
                "locked": true,
                "prop": 6,
                "other": "test"
            }
        }"#
        .as_bytes(),
    );
    environment
      .write_file(
        &PathBuf::from("/test.json"),
        r#"{
            "extends": "https://dprint.dev/test.json"
        }"#,
      )
      .unwrap();

    environment.clone().run_in_runtime(async move {
      let result = get_result("/test.json", &environment).await.unwrap();
      assert_eq!(environment.take_stdout_messages().len(), 0);
      let expected_config_map = ConfigMap::from([(
        String::from("test"),
        ConfigMapValue::PluginConfig(RawPluginConfig {
          locked: true,
          associations: None,
          overrides: Vec::new(),
          properties: ConfigKeyMap::from([
            (String::from("prop"), ConfigKeyValue::from_i32(6)),
            (String::from("other"), ConfigKeyValue::from_str("test")),
          ]),
        }),
      )]);

      assert_eq!(result.config_map, expected_config_map);
    });
  }

  #[test]
  fn should_handle_locked_on_upstream_config() {
    let environment = TestEnvironment::new();
    environment.add_remote_file(
      "https://dprint.dev/test.json",
      r#"{
            "test": {
                "prop": 6,
                "other": "test"
            }
        }"#
        .as_bytes(),
    );
    environment
      .write_file(
        &PathBuf::from("/test.json"),
        r#"{
            "extends": "https://dprint.dev/test.json",
            "test": {
                "locked": true,
                "prop": 7
            }
        }"#,
      )
      .unwrap();

    environment.clone().run_in_runtime(async move {
      let result = get_result("/test.json", &environment).await.unwrap();
      assert_eq!(environment.take_stdout_messages().len(), 0);
      let expected_config_map = ConfigMap::from([(
        String::from("test"),
        ConfigMapValue::PluginConfig(RawPluginConfig {
          locked: true,
          associations: None,
          overrides: Vec::new(),
          properties: ConfigKeyMap::from([
            (String::from("prop"), ConfigKeyValue::from_i32(7)),
            (String::from("other"), ConfigKeyValue::from_str("test")),
          ]),
        }),
      )]);

      assert_eq!(result.config_map, expected_config_map);
    });
  }

  #[test]
  fn should_get_locked_config_and_not_care_if_no_properties_set_in_parent_config() {
    let environment = TestEnvironment::new();
    environment.add_remote_file(
      "https://dprint.dev/test.json",
      r#"{
            "test": {
                "locked": true,
                "prop": 6,
                "other": "test"
            }
        }"#
        .as_bytes(),
    );
    environment
      .write_file(
        &PathBuf::from("/test.json"),
        r#"{
            "extends": "https://dprint.dev/test.json",
            "test": {}
        }"#,
      )
      .unwrap();

    environment.clone().run_in_runtime(async move {
      let result = get_result("/test.json", &environment).await.unwrap();
      assert_eq!(environment.take_stdout_messages().len(), 0);
      let expected_config_map = ConfigMap::from([(
        String::from("test"),
        ConfigMapValue::PluginConfig(RawPluginConfig {
          locked: false,
          associations: None,
          overrides: Vec::new(),
          properties: ConfigKeyMap::from([
            (String::from("prop"), ConfigKeyValue::from_i32(6)),
            (String::from("other"), ConfigKeyValue::from_str("test")),
          ]),
        }),
      )]);

      assert_eq!(result.config_map, expected_config_map);
    });
  }

  #[test]
  fn should_use_overrides_on_extended_config() {
    let environment = TestEnvironment::new();
    environment.add_remote_file(
      "https://dprint.dev/test.json",
      r#"{
          "test": {
            "overrides": {
              "files": "**/package.json",
              "lineWidth": 80
            }
          }
        }"#
        .as_bytes(),
    );
    environment
      .write_file(
        &PathBuf::from("/test.json"),
        r#"{
            "extends": "https://dprint.dev/test.json",
            "test": {}
        }"#,
      )
      .unwrap();

    environment.clone().run_in_runtime(async move {
      let result = get_result("/test.json", &environment).await.unwrap();
      assert_eq!(environment.take_stdout_messages().len(), 0);
      let expected_config_map = ConfigMap::from([(
        String::from("test"),
        ConfigMapValue::PluginConfig(RawPluginConfig {
          locked: false,
          associations: None,
          overrides: vec![RawPluginConfigOverride {
            files: vec!["**/package.json".to_string()],
            properties: ConfigKeyMap::from([("lineWidth".to_string(), ConfigKeyValue::from_i32(80))]),
          }],
          properties: ConfigKeyMap::new(),
        }),
      )]);

      assert_eq!(result.config_map, expected_config_map);
    });
  }

  #[test]
  fn should_order_extended_overrides_before_local_overrides() {
    let environment = TestEnvironment::new();
    environment.add_remote_file(
      "https://dprint.dev/test.json",
      r#"{
          "test": {
            "overrides": {
              "files": "**/*.json",
              "lineWidth": 100
            }
          }
        }"#
        .as_bytes(),
    );
    environment
      .write_file(
        &PathBuf::from("/test.json"),
        r#"{
            "extends": "https://dprint.dev/test.json",
            "test": {
              "overrides": {
                "files": "**/package.json",
                "lineWidth": 80
              }
            }
        }"#,
      )
      .unwrap();

    environment.clone().run_in_runtime(async move {
      let result = get_result("/test.json", &environment).await.unwrap();
      assert_eq!(environment.take_stdout_messages().len(), 0);
      let expected_config_map = ConfigMap::from([(
        String::from("test"),
        ConfigMapValue::PluginConfig(RawPluginConfig {
          locked: false,
          associations: None,
          overrides: vec![
            RawPluginConfigOverride {
              files: vec!["**/*.json".to_string()],
              properties: ConfigKeyMap::from([("lineWidth".to_string(), ConfigKeyValue::from_i32(100))]),
            },
            RawPluginConfigOverride {
              files: vec!["**/package.json".to_string()],
              properties: ConfigKeyMap::from([("lineWidth".to_string(), ConfigKeyValue::from_i32(80))]),
            },
          ],
          properties: ConfigKeyMap::new(),
        }),
      )]);

      assert_eq!(result.config_map, expected_config_map);
    });
  }

  #[test]
  fn should_error_extending_locked_config_with_overrides() {
    let environment = TestEnvironment::new();
    environment.add_remote_file(
      "https://dprint.dev/test.json",
      r#"{
          "test": {
            "locked": true,
            "lineWidth": 80
          }
        }"#
        .as_bytes(),
    );
    environment
      .write_file(
        &PathBuf::from("/test.json"),
        r#"{
            "extends": "https://dprint.dev/test.json",
            "test": {
              "overrides": {
                "files": "**/package.json",
                "lineWidth": 100
              }
            }
        }"#,
      )
      .unwrap();

    environment.clone().run_in_runtime(async move {
      let result = get_result("/test.json", &environment).await.err().unwrap();
      assert_eq!(
        result.to_string(),
        concat!(
          "The configuration for \"test\" was locked, but a parent configuration specified it. ",
          "Locked configurations cannot have their properties overridden.\n",
          "    at https://dprint.dev/test.json",
        )
      );
    });
  }

  #[test]
  fn should_use_associations_on_extended_config() {
    let environment = TestEnvironment::new();
    environment.add_remote_file(
      "https://dprint.dev/test.json",
      r#"{
          "test": {
            "associations": "test"
          }
        }"#
        .as_bytes(),
    );
    environment
      .write_file(
        &PathBuf::from("/test.json"),
        r#"{
            "extends": "https://dprint.dev/test.json",
            "test": {}
        }"#,
      )
      .unwrap();

    environment.clone().run_in_runtime(async move {
      let result = get_result("/test.json", &environment).await.unwrap();
      assert_eq!(environment.take_stdout_messages().len(), 0);
      let expected_config_map = ConfigMap::from([(
        String::from("test"),
        ConfigMapValue::PluginConfig(RawPluginConfig {
          locked: false,
          associations: Some(vec!["test".to_string()]),
          overrides: Vec::new(),
          properties: ConfigKeyMap::new(),
        }),
      )]);

      assert_eq!(result.config_map, expected_config_map);
    });
  }

  #[test]
  fn should_override_associations_on_extended_config() {
    let environment = TestEnvironment::new();
    environment.add_remote_file(
      "https://dprint.dev/test.json",
      r#"{
          "test": {
            "associations": "test"
          }
        }"#
        .as_bytes(),
    );
    environment
      .write_file(
        &PathBuf::from("/test.json"),
        r#"{
            "extends": "https://dprint.dev/test.json",
            "test": {
              "associations": ["test1", "test2"]
            }
        }"#,
      )
      .unwrap();

    environment.clone().run_in_runtime(async move {
      let result = get_result("/test.json", &environment).await.unwrap();
      assert_eq!(environment.take_stdout_messages().len(), 0);
      let expected_config_map = ConfigMap::from([(
        String::from("test"),
        ConfigMapValue::PluginConfig(RawPluginConfig {
          locked: false,
          associations: Some(vec!["test1".to_string(), "test2".to_string()]),
          overrides: Vec::new(),
          properties: ConfigKeyMap::new(),
        }),
      )]);

      assert_eq!(result.config_map, expected_config_map);
    });
  }

  #[test]
  fn should_remove_associations_outside_config_dir_from_extended_remote_config() {
    let environment = TestEnvironment::new();
    environment.add_remote_file(
      "https://dprint.dev/test.json",
      r#"{
          "test": {
            "associations": [
              "**/*.txt",
              "./src/*.txt",
              "..dotted/*.txt",
              "../.bashrc",
              "../../**/*.json",
              ".github/../../.bashrc",
              "{src,..}/*.txt",
              "..\\.bashrc",
              "!../excluded"
            ]
          }
        }"#
        .as_bytes(),
    );
    environment
      .write_file(
        &PathBuf::from("/test.json"),
        r#"{
            "extends": "https://dprint.dev/test.json",
            "test": {}
        }"#,
      )
      .unwrap();

    environment.clone().run_in_runtime(async move {
      let result = get_result("/test.json", &environment).await.unwrap();
      assert_eq!(
        environment.take_stderr_messages(),
        vec![get_warn_associations_message(&remote_checksum_hint(
          &environment,
          "https://dprint.dev/test.json"
        ))]
      );
      let expected_config_map = ConfigMap::from([(
        String::from("test"),
        ConfigMapValue::PluginConfig(RawPluginConfig {
          locked: false,
          associations: Some(vec![
            "**/*.txt".to_string(),
            "./src/*.txt".to_string(),
            "..dotted/*.txt".to_string(),
            "!../excluded".to_string(),
          ]),
          overrides: Vec::new(),
          properties: ConfigKeyMap::new(),
        }),
      )]);
      assert_eq!(result.config_map, expected_config_map);

      environment.clear_logs();
      let result = get_result("/test.json", &environment).await.unwrap();
      assert_eq!(environment.take_stderr_messages().len(), 0); // no warning this time
      assert_eq!(result.config_map, expected_config_map);
    });
  }

  #[test]
  fn should_not_have_remote_config_without_checksum_in_trusted_config_map() {
    let environment = TestEnvironment::new();
    environment.add_remote_file(
      "https://dprint.dev/remote.json",
      r#"{ "remote": { "prop": "remote" }, "both": { "prop": "remote" } }"#.as_bytes(),
    );
    environment
      .write_file(
        &PathBuf::from("/local.json"),
        r#"{ "local": { "prop": "local" }, "both": { "prop": "local" } }"#,
      )
      .unwrap();
    environment
      .write_file(
        &PathBuf::from("/test.json"),
        r#"{ "extends": ["https://dprint.dev/remote.json", "./local.json"], "main": { "prop": "main" } }"#,
      )
      .unwrap();

    environment.clone().run_in_runtime(async move {
      let plugin_config = |value: &str| {
        ConfigMapValue::PluginConfig(RawPluginConfig {
          locked: false,
          associations: None,
          overrides: Vec::new(),
          properties: ConfigKeyMap::from([(String::from("prop"), ConfigKeyValue::from_str(value))]),
        })
      };
      let result = get_result("/test.json", &environment).await.unwrap();
      assert_eq!(
        result.config_map,
        ConfigMap::from([
          (String::from("main"), plugin_config("main")),
          (String::from("remote"), plugin_config("remote")),
          (String::from("both"), plugin_config("remote")),
          (String::from("local"), plugin_config("local")),
        ])
      );
      assert_eq!(
        result.trusted_config_map,
        ConfigMap::from([
          (String::from("main"), plugin_config("main")),
          (String::from("both"), plugin_config("local")),
          (String::from("local"), plugin_config("local")),
        ])
      );

      // a remote main config has no local config
      let result = get_result("https://dprint.dev/remote.json", &environment).await.unwrap();
      assert_eq!(result.trusted_config_map, ConfigMap::new());
    });
  }

  #[test]
  fn should_trust_remote_config_extended_with_checksum() {
    // a remote config extended with a checksum is trusted along with what it
    // extends, which must also have checksums
    let environment = TestEnvironment::new();
    let other_text = r#"{ "other": { "prop": "other" } }"#;
    let other_checksum = get_sha256_checksum(other_text.as_bytes());
    let pinned_text = format!(r#"{{ "extends": "./other.json@{other_checksum}", "pinned": {{ "prop": "pinned" }} }}"#);
    let pinned_checksum = get_sha256_checksum(pinned_text.as_bytes());
    environment.add_remote_file_bytes("https://dprint.dev/other.json", other_text.as_bytes().to_vec());
    environment.add_remote_file_bytes("https://dprint.dev/pinned.json", pinned_text.into_bytes());
    environment
      .write_file(
        &PathBuf::from("/test.json"),
        &format!(r#"{{ "extends": "https://dprint.dev/pinned.json@{pinned_checksum}" }}"#),
      )
      .unwrap();

    environment.clone().run_in_runtime(async move {
      let result = get_result("/test.json", &environment).await.unwrap();
      assert_eq!(result.trusted_config_map, result.config_map);
      assert_eq!(result.trusted_config_map.len(), 2);
    });
  }

  #[test]
  fn should_keep_associations_and_negated_excludes_of_trusted_remote_config() {
    let pinned_text = r#"{ "excludes": ["dist", "!dist/keep"], "test": { "associations": ["../.env"] } }"#;
    let pinned_checksum = get_sha256_checksum(pinned_text.as_bytes());
    for (extends, is_trusted) in [
      (format!("https://dprint.dev/pinned.json@{pinned_checksum}"), true),
      ("https://dprint.dev/pinned.json".to_string(), false),
    ] {
      let environment = TestEnvironment::new();
      environment.add_remote_file_bytes("https://dprint.dev/pinned.json", pinned_text.as_bytes().to_vec());
      environment
        .write_file(&PathBuf::from("/test.json"), &format!(r#"{{ "extends": "{extends}" }}"#))
        .unwrap();

      environment.clone().run_in_runtime(async move {
        let result = get_result("/test.json", &environment).await.unwrap();
        let associations = match result.config_map.get("test") {
          Some(ConfigMapValue::PluginConfig(config)) => config.associations.clone(),
          _ => None,
        };
        if is_trusted {
          assert_eq!(environment.take_stderr_messages(), Vec::<String>::new());
          assert_eq!(result.excludes, Some(vec!["dist".to_string(), "!dist/keep".to_string()]));
          assert_eq!(associations, Some(vec!["../.env".to_string()]));
        } else {
          assert_eq!(
            environment.take_stderr_messages(),
            vec![
              get_warn_associations_message(&remote_checksum_hint(&environment, "https://dprint.dev/pinned.json")),
              get_warn_negated_excludes_message(&remote_checksum_hint(&environment, "https://dprint.dev/pinned.json")),
            ]
          );
          assert_eq!(result.excludes, Some(vec!["dist".to_string()]));
          assert_eq!(associations, None);
        }
      });
    }
  }

  #[test]
  fn should_not_trust_remote_config_extended_with_checksum_by_untrusted_config() {
    // the untrusted config chose what was extended with the checksum
    let environment = TestEnvironment::new();
    let pinned_text = r#"{ "pinned": { "prop": "pinned" } }"#;
    let pinned_checksum = get_sha256_checksum(pinned_text.as_bytes());
    environment.add_remote_file_bytes("https://dprint.dev/pinned.json", pinned_text.as_bytes().to_vec());
    environment.add_remote_file_bytes(
      "https://dprint.dev/untrusted.json",
      format!(r#"{{ "extends": "./pinned.json@{pinned_checksum}", "untrusted": {{ "prop": "untrusted" }} }}"#).into_bytes(),
    );
    environment
      .write_file(&PathBuf::from("/test.json"), r#"{ "extends": "https://dprint.dev/untrusted.json" }"#)
      .unwrap();

    environment.clone().run_in_runtime(async move {
      let result = get_result("/test.json", &environment).await.unwrap();
      assert_eq!(result.config_map.len(), 2);
      assert_eq!(result.trusted_config_map, ConfigMap::new());
    });
  }

  #[test]
  fn should_error_when_config_extended_with_checksum_extends_without_checksum() {
    let environment = TestEnvironment::new();
    environment.add_remote_file("https://dprint.dev/other.json", r#"{ "other": { "prop": "other" } }"#.as_bytes());
    let pinned_text = r#"{ "extends": "./other.json" }"#;
    let pinned_checksum = get_sha256_checksum(pinned_text.as_bytes());
    environment.add_remote_file_bytes("https://dprint.dev/pinned.json", pinned_text.as_bytes().to_vec());
    environment
      .write_file(
        &PathBuf::from("/test.json"),
        &format!(r#"{{ "extends": "https://dprint.dev/pinned.json@{pinned_checksum}" }}"#),
      )
      .unwrap();

    environment.clone().run_in_runtime(async move {
      let err = get_result("/test.json", &environment).await.unwrap_err();
      assert_eq!(
        err.to_string(),
        concat!(
          "Expected a checksum for './other.json' because it's extended by configuration that was extended with a checksum. ",
          "Specify it with an @ followed by the 64 character SHA-256 checksum of the file (ex. ./other.json@<checksum>).\n",
          "    at https://dprint.dev/pinned.json"
        )
      );
    });
  }

  #[test]
  fn should_require_checksums_for_everything_extended_by_config_extended_with_checksum() {
    // a.json@sha -> b.json@sha -> c.json without a checksum
    let environment = TestEnvironment::new();
    environment.add_remote_file("https://dprint.dev/c.json", r#"{ "c": { "prop": "c" } }"#.as_bytes());
    let b_text = r#"{ "extends": "./c.json" }"#;
    let b_checksum = get_sha256_checksum(b_text.as_bytes());
    environment.add_remote_file_bytes("https://dprint.dev/b.json", b_text.as_bytes().to_vec());
    let a_text = format!(r#"{{ "extends": "./b.json@{b_checksum}" }}"#);
    let a_checksum = get_sha256_checksum(a_text.as_bytes());
    environment.add_remote_file_bytes("https://dprint.dev/a.json", a_text.into_bytes());
    environment
      .write_file(
        &PathBuf::from("/test.json"),
        &format!(r#"{{ "extends": "https://dprint.dev/a.json@{a_checksum}" }}"#),
      )
      .unwrap();

    environment.clone().run_in_runtime(async move {
      let err = get_result("/test.json", &environment).await.unwrap_err();
      let err = format!("{err:#}");
      assert!(err.starts_with("Expected a checksum for './c.json'"), "{err}");
      assert!(err.contains("    at https://dprint.dev/b.json"), "{err}");
    });
  }

  #[test]
  fn should_require_checksum_for_local_process_plugin_in_remote_config_extended_with_checksum() {
    let environment = TestEnvironment::new();
    let file_name = if cfg!(windows) { "plugin.exe" } else { "plugin" };
    environment.mk_dir_all("/home/bin").unwrap();
    environment.write_file(format!("/home/bin/{file_name}"), "").unwrap();
    environment.write_file("/home/bin/plugin.json", "{}").unwrap();
    let mut cases = Vec::new();
    // an executable or a manifest
    for plugin in [format!("~/bin/{file_name}"), "~/bin/plugin.json".to_string()] {
      cases.push((plugin.clone(), false));
      cases.push((format!("{plugin}@{}", "a".repeat(64)), true));
    }
    for (plugin, is_ok) in cases {
      let remote_text = format!(r#"{{ "plugins": ["{plugin}"] }}"#);
      let checksum = get_sha256_checksum(remote_text.as_bytes());
      environment.add_remote_file_bytes("https://dprint.dev/remote.json", remote_text.into_bytes());
      environment
        .write_file(
          &PathBuf::from("/test.json"),
          &format!(r#"{{ "extends": "https://dprint.dev/remote.json@{checksum}" }}"#),
        )
        .unwrap();
      let environment = environment.clone();
      environment.clone().run_in_runtime(async move {
        let result = get_result("/test.json", &environment).await;
        if is_ok {
          assert_eq!(result.unwrap().plugins.len(), 1);
        } else {
          let err = format!("{:#}", result.unwrap_err());
          assert!(err.starts_with("Expected a checksum for the local process plugin"), "{err}");
        }
      });
    }
  }

  #[test]
  fn should_check_server_for_extended_config_when_cached_one_does_not_match_checksum() {
    let environment = TestEnvironment::new();
    environment.add_remote_file("https://dprint.dev/shared.json", r#"{ "test": { "prop": "old" } }"#.as_bytes());
    environment
      .write_file(&PathBuf::from("/test.json"), r#"{ "extends": "https://dprint.dev/shared.json" }"#)
      .unwrap();

    environment.clone().run_in_runtime(async move {
      // caches the old file
      get_result("/test.json", &environment).await.unwrap();
      assert_eq!(environment.remote_file_request_count("https://dprint.dev/shared.json"), 1);

      // the file changed and the checksum was updated for it
      let new_text = r#"{ "test": { "prop": "new" } }"#;
      environment.add_remote_file_bytes("https://dprint.dev/shared.json", new_text.as_bytes().to_vec());
      let checksum = get_sha256_checksum(new_text.as_bytes());
      environment
        .write_file(
          &PathBuf::from("/test.json"),
          &format!(r#"{{ "extends": "https://dprint.dev/shared.json@{checksum}" }}"#),
        )
        .unwrap();
      let result = get_result("/test.json", &environment).await.unwrap();
      assert_eq!(environment.remote_file_request_count("https://dprint.dev/shared.json"), 2);
      assert_eq!(result.trusted_config_map.len(), 1);
      assert_eq!(result.trusted_config_map, result.config_map);
    });
  }

  #[test]
  fn should_check_server_for_extended_config_that_does_not_match_checksum_once_for_each_time() {
    // ex. the editors, which only download a remote file once until they're reset
    let environment = TestEnvironment::new();
    let url = "https://dprint.dev/shared.json";
    environment.add_remote_file_with_headers(url, br#"{ "test": { "prop": "old" } }"#, &[("cache-control", "max-age=300")]);
    let checksum = get_sha256_checksum(br#"{ "test": { "prop": "new" } }"#);
    environment
      .write_file(&PathBuf::from("/test.json"), &format!(r#"{{ "extends": "{url}@{checksum}" }}"#))
      .unwrap();
    environment.set_fs_time(1000);
    environment.clone().run_in_runtime(async move {
      let resolve = |since_secs: u64| {
        let environment = environment.clone();
        async move {
          let mode = RemoteCacheMode::ReceivedSince { since_secs, reload: false };
          resolve_local_config_with("/test.json", mode, &environment).await
        }
      };
      crate::utils::resolve_url_or_file_path_to_file_with_cache(
        url,
        &PathSource::new_local(environment.cwd()),
        RemoteCacheMode::Use,
        &Downloader::for_testing(&environment),
      )
      .await
      .unwrap();
      environment.set_fs_time(1001);
      // a cached one from before that doesn't match is downloaded again, which still doesn't match
      assert!(resolve(1001).await.is_err());
      assert_eq!(environment.remote_file_request_count(url), 2);
      // and isn't downloaded again until the time changes
      assert!(resolve(1001).await.is_err());
      assert_eq!(environment.remote_file_request_count(url), 2);
      environment.set_fs_time(1002);
      assert!(resolve(1002).await.is_err());
      assert_eq!(environment.remote_file_request_count(url), 3);
    });
  }

  #[test]
  fn should_parse_extends_checksum() {
    let checksum = "a".repeat(64);
    fn parse(specifier: &str) -> (&str, Option<&str>) {
      parse_extends_checksum(specifier).unwrap()
    }
    assert_eq!(parse("https://dprint.dev/a.json"), ("https://dprint.dev/a.json", None));
    assert_eq!(
      parse(&format!("https://dprint.dev/a.json@{checksum}")),
      ("https://dprint.dev/a.json", Some(checksum.as_str()))
    );
    assert_eq!(parse(&format!("./a.jsonc@{checksum}")), ("./a.jsonc", Some(checksum.as_str())));
    // not a checksum
    assert_eq!(parse("https://user@dprint.dev/a.json"), ("https://user@dprint.dev/a.json", None));
    assert_eq!(parse("./a.json@abc"), ("./a.json@abc", None));
    assert_eq!(parse("npm:@scope/name@1.0.0"), ("npm:@scope/name@1.0.0", None));
    assert_eq!(
      parse(&format!("npm:@scope/name@1.0.0@{checksum}")),
      ("npm:@scope/name@1.0.0", Some(checksum.as_str()))
    );
    assert_eq!(
      parse(&format!("npm:@scope/name@1.0.0/config.json@{checksum}")),
      ("npm:@scope/name@1.0.0/config.json", Some(checksum.as_str()))
    );
  }

  #[test]
  fn should_use_example_checksum_hint_for_config_extended_by_untrusted_config() {
    // a checksum on what untrusted configuration extends doesn't make it trusted
    let environment = TestEnvironment::new();
    environment.add_remote_file("https://dprint.dev/untrusted.json", r#"{ "extends": "./other.json" }"#.as_bytes());
    environment.add_remote_file("https://dprint.dev/other.json", r#"{ "excludes": ["!**/*.txt"] }"#.as_bytes());
    environment
      .write_file(&PathBuf::from("/test.json"), r#"{ "extends": "https://dprint.dev/untrusted.json" }"#)
      .unwrap();

    environment.clone().run_in_runtime(async move {
      let result = get_result("/test.json", &environment).await.unwrap();
      assert_eq!(
        environment.take_stderr_messages(),
        vec![get_warn_negated_excludes_message("ex. https://example.com/dprint.json@<sha256>")]
      );
      assert_eq!(result.excludes, Some(vec![]));
    });
  }

  #[test]
  fn should_remove_negated_excludes_from_remote_config() {
    let environment = TestEnvironment::new();
    environment.add_remote_file(
      "https://dprint.dev/test.json",
      r#"{ "excludes": ["dist", "!dist/keep", "!**/*.txt"] }"#.as_bytes(),
    );
    environment
      .write_file(
        &PathBuf::from("/test.json"),
        r#"{ "extends": "https://dprint.dev/test.json", "excludes": ["!local"] }"#,
      )
      .unwrap();

    environment.clone().run_in_runtime(async move {
      let result = get_result("/test.json", &environment).await.unwrap();
      assert_eq!(
        environment.take_stderr_messages(),
        vec![get_warn_negated_excludes_message(&remote_checksum_hint(
          &environment,
          "https://dprint.dev/test.json"
        ))]
      );
      assert_eq!(result.excludes, Some(vec!["!local".to_string(), "dist".to_string()]));

      environment.clear_logs();
      let result = get_result("/test.json", &environment).await.unwrap();
      assert_eq!(environment.take_stderr_messages().len(), 0); // no warning this time
      assert_eq!(result.excludes, Some(vec!["!local".to_string(), "dist".to_string()]));

      // a remote main config
      environment.clear_logs();
      let result = get_result("https://dprint.dev/test.json", &environment).await.unwrap();
      assert_eq!(result.excludes, Some(vec!["dist".to_string()]));
    });
  }

  #[test]
  fn should_remove_associations_outside_config_dir_from_remote_config() {
    // all of them removed is the same as the remote config specifying none
    let environment = TestEnvironment::new();
    environment.add_remote_file(
      "https://dprint.dev/test.json",
      r#"{
          "plugins": ["https://plugins.dprint.dev/test-plugin.wasm"],
          "test": {
            "associations": ["../.bashrc"]
          }
        }"#
        .as_bytes(),
    );

    environment.clone().run_in_runtime(async move {
      let result = get_result("https://dprint.dev/test.json", &environment).await.unwrap();
      assert_eq!(
        environment.take_stderr_messages(),
        vec![get_warn_associations_message(&remote_checksum_hint(
          &environment,
          "https://dprint.dev/test.json"
        ))]
      );
      let expected_config_map = ConfigMap::from([(
        String::from("test"),
        ConfigMapValue::PluginConfig(RawPluginConfig {
          locked: false,
          associations: None,
          overrides: Vec::new(),
          properties: ConfigKeyMap::new(),
        }),
      )]);
      assert_eq!(result.config_map, expected_config_map);

      environment.clear_logs();
      let result = get_result("https://dprint.dev/test.json", &environment).await.unwrap();
      assert_eq!(environment.take_stderr_messages().len(), 0); // no warning this time
      assert_eq!(result.config_map, expected_config_map);
    });
  }

  #[test]
  fn should_error_for_associations_in_remote_shebangs() {
    // the shebangs aren't a plugin config, so their associations aren't removed
    let environment = TestEnvironment::new();
    environment.add_remote_file(
      "https://dprint.dev/test.json",
      r##"{ "shebangs": { "associations": ["../.bashrc"], "#!/bin/sh": "sh" } }"##.as_bytes(),
    );

    environment.clone().run_in_runtime(async move {
      let err = get_result("https://dprint.dev/test.json", &environment).await.err().unwrap();
      assert_eq!(
        err.to_string(),
        "The 'shebangs' property must be an object that maps shebang lines to file extensions.\n    at https://dprint.dev/test.json"
      );
    });
  }

  #[test]
  fn should_keep_associations_outside_config_dir_in_local_config() {
    let environment = TestEnvironment::new();
    environment
      .write_file(&PathBuf::from("/shared.json"), r#"{ "test": { "associations": ["../shared/*.txt"] } }"#)
      .unwrap();
    environment
      .write_file(
        &PathBuf::from("/test.json"),
        r#"{
            "extends": "./shared.json",
            "test": {}
        }"#,
      )
      .unwrap();

    environment.clone().run_in_runtime(async move {
      let result = get_result("/test.json", &environment).await.unwrap();
      assert_eq!(environment.take_stderr_messages().len(), 0);
      let expected_config_map = ConfigMap::from([(
        String::from("test"),
        ConfigMapValue::PluginConfig(RawPluginConfig {
          locked: false,
          associations: Some(vec!["../shared/*.txt".to_string()]),
          overrides: Vec::new(),
          properties: ConfigKeyMap::new(),
        }),
      )]);
      assert_eq!(result.config_map, expected_config_map);
    });
  }

  #[test]
  fn should_handle_relative_remote_plugin() {
    let environment = TestEnvironment::new();
    environment.add_remote_file(
      "https://dprint.dev/test.json",
      r#"{
            "plugins": ["./test-plugin.wasm"]
        }"#
        .as_bytes(),
    );

    environment.clone().run_in_runtime(async move {
      let result = get_result("https://dprint.dev/test.json", &environment).await.unwrap();
      assert_eq!(environment.take_stdout_messages().len(), 0);
      assert_eq!(
        result.plugins,
        vec![PluginSourceReference::new_remote_from_str("https://dprint.dev/test-plugin.wasm")]
      );
    });
  }

  #[test]
  fn should_handle_relative_remote_plugin_in_extends() {
    let environment = TestEnvironment::new();
    environment.add_remote_file(
      "https://dprint.dev/test.json",
      r#"{
            "extends": "dir/test.json"
        }"#
        .as_bytes(),
    );
    environment.add_remote_file(
      "https://dprint.dev/dir/test.json",
      r#"{
            "extends": "../otherDir/test.json"
        }"#
        .as_bytes(),
    );
    environment.add_remote_file(
      "https://dprint.dev/otherDir/test.json",
      r#"{
            "plugins": [
                "../test/plugin.wasm",
            ]
        }"#
        .as_bytes(),
    );

    environment.clone().run_in_runtime(async move {
      let result = get_result("https://dprint.dev/test.json", &environment).await.unwrap();
      assert_eq!(environment.take_stdout_messages().len(), 0);
      assert_eq!(
        result.plugins,
        vec![PluginSourceReference::new_remote_from_str("https://dprint.dev/test/plugin.wasm")]
      );
    });
  }

  #[test]
  fn should_handle_relative_local_plugins() {
    let environment = TestEnvironment::new();
    environment
      .write_file(
        &PathBuf::from("/test.json"),
        r#"{
            "plugins": ["./testing/asdf.wasm"],
        }"#,
      )
      .unwrap();

    environment.clone().run_in_runtime(async move {
      let result = get_result("/test.json", &environment).await.unwrap();
      assert_eq!(environment.take_stdout_messages().len(), 0);
      assert_eq!(result.plugins, vec![PluginSourceReference::new_local("/testing/asdf.wasm")]);
    });
  }

  #[test]
  fn should_handle_relative_local_plugins_in_extends() {
    let environment = TestEnvironmentBuilder::new()
      .write_file(
        &PathBuf::from("/test.json"),
        r#"{
            "extends": "./other/test.json",
        }"#,
      )
      .write_file(
        &PathBuf::from("/other/test.json"),
        r#"{
            "projectType": "openSource", // test having this in base config
            "plugins": ["./testing/asdf.wasm"],
        }"#,
      )
      .build();

    environment.clone().run_in_runtime(async move {
      let result = get_result("/test.json", &environment).await.unwrap();
      assert_eq!(environment.take_stdout_messages().len(), 0);
      assert_eq!(result.plugins, vec![PluginSourceReference::new_local("/other/testing/asdf.wasm")]);
    });
  }

  #[test]
  fn should_handle_incremental_flag_when_not_specified() {
    let environment = TestEnvironment::new();
    environment
      .write_file(
        &PathBuf::from("/test.json"),
        r#"{
            "plugins": ["./testing/asdf.wasm"],
        }"#,
      )
      .unwrap();

    environment.clone().run_in_runtime(async move {
      let result = get_result("/test.json", &environment).await.unwrap();
      assert_eq!(environment.take_stdout_messages().len(), 0);
      assert_eq!(result.incremental, None);
    });
  }

  #[test]
  fn should_handle_incremental_flag_when_true() {
    let environment = TestEnvironment::new();
    environment
      .write_file(
        &PathBuf::from("/test.json"),
        r#"{
            "incremental": true,
            "plugins": ["./testing/asdf.wasm"],
        }"#,
      )
      .unwrap();

    environment.clone().run_in_runtime(async move {
      let result = get_result("/test.json", &environment).await.unwrap();
      assert_eq!(environment.take_stdout_messages().len(), 0);
      assert_eq!(result.incremental, Some(IncrementalMode::Auto));
    });
  }

  #[test]
  fn should_handle_incremental_flag_when_false() {
    let environment = TestEnvironment::new();
    environment
      .write_file(
        &PathBuf::from("/test.json"),
        r#"{
            "incremental": false,
            "plugins": ["./testing/asdf.wasm"],
        }"#,
      )
      .unwrap();

    environment.clone().run_in_runtime(async move {
      let result = get_result("/test.json", &environment).await.unwrap();
      assert_eq!(environment.take_stdout_messages().len(), 0);
      assert_eq!(result.incremental, Some(IncrementalMode::Disabled));
    });
  }

  #[test]
  fn should_validate_incremental_cache_dir() {
    let environment = TestEnvironment::new();
    environment.clone().run_in_runtime(async move {
      for value in [
        r#""""#,
        r#"".""#,
        r#""/cache""#,
        r#""../cache""#,
        r#""cache/..""#,
        r#""C:/cache""#,
        r#""..\\cache""#,
        "true",
      ] {
        let text = format!(r#"{{ "incrementalCacheDir": {value} }}"#);
        environment.write_file("/test.json", &text).unwrap();
        let err = get_result("/test.json", &environment).await.unwrap_err();
        assert!(format!("{err:#}").contains("incrementalCacheDir"), "{value}: {err:#}");
      }
    });
  }

  #[test]
  fn should_only_use_incremental_cache_dir_from_the_local_project_config() {
    let environment = TestEnvironment::new();
    let url = "https://dprint.dev/test.json";
    environment.add_remote_file(url, br#"{ "incrementalCacheDir": "remote" }"#);
    environment.write_file("/base.json", r#"{ "incrementalCacheDir": "shared" }"#).unwrap();
    environment.write_file("/dprint.json", r#"{ "extends": "./base.json" }"#).unwrap();
    environment.clone().run_in_runtime(async move {
      for path in [url, "/dprint.json"] {
        let config = get_result(path, &environment).await.unwrap();
        assert_eq!(config.incremental_cache_dir, None);
        assert!(!config.config_map.contains_key("incrementalCacheDir"));
      }
    });
  }

  #[test]
  fn should_handle_incremental_modes() {
    let environment = TestEnvironment::new();
    environment.clone().run_in_runtime(async move {
      for (value, expected) in [
        ("content", Some(IncrementalMode::Content)),
        ("metadata", Some(IncrementalMode::Metadata)),
        ("true", None),
        ("other", None),
      ] {
        let text = format!(r#"{{ "incremental": "{}", "plugins": ["./testing/asdf.wasm"] }}"#, value);
        environment.write_file("/test.json", &text).unwrap();
        let result = get_result("/test.json", &environment).await;
        match expected {
          Some(expected) => assert_eq!(result.unwrap().incremental, Some(expected)),
          None => assert!(
            format!("{:#}", result.err().unwrap()).contains("Expected a boolean, \"content\", or \"metadata\" in 'incremental' property."),
            "{}",
            value
          ),
        }
      }
    });
  }

  #[test]
  fn should_parse_shebangs_property() {
    let environment = TestEnvironment::new();
    environment
      .write_file(
        &PathBuf::from("/test.json"),
        r##"{
            "shebangs": {
              "#!/bin/sh": "sh",
              "#!/usr/bin/env node": ".js",
              "#!/usr/bin/env deno  ": "TS"
            },
            "plugins": ["./testing/asdf.wasm"],
        }"##,
      )
      .unwrap();

    environment.clone().run_in_runtime(async move {
      let result = get_result("/test.json", &environment).await.unwrap();
      assert_eq!(environment.take_stdout_messages().len(), 0);
      let shebangs = result.shebangs.unwrap();
      assert_eq!(shebangs.get("#!/bin/sh").map(|s| s.as_str()), Some("sh"));
      // the leading dot is removed and the extension lowercased
      assert_eq!(shebangs.get("#!/usr/bin/env node").map(|s| s.as_str()), Some("js"));
      assert_eq!(shebangs.get("#!/usr/bin/env deno").map(|s| s.as_str()), Some("ts"));
    });
  }

  #[test]
  fn should_merge_shebangs_from_extended_config() {
    let environment = TestEnvironment::new();
    environment.add_remote_file(
      "https://dprint.dev/test.json",
      r##"{
            "shebangs": {
              "#!/bin/sh": "sh",
              "#!/usr/bin/env node": "js"
            },
            "plugins": ["https://plugins.dprint.dev/test-plugin.wasm"]
        }"##
        .as_bytes(),
    );
    environment
      .write_file(
        &PathBuf::from("/test.json"),
        r##"{
            "extends": "https://dprint.dev/test.json",
            "shebangs": {
              "#!/usr/bin/env node": "ts",
              "#!/usr/bin/env python3": "py"
            }
        }"##,
      )
      .unwrap();

    environment.clone().run_in_runtime(async move {
      let result = get_result("/test.json", &environment).await.unwrap();
      assert_eq!(environment.take_stdout_messages().len(), 0);
      let shebangs = result.shebangs.unwrap();
      assert_eq!(
        shebangs.into_iter().collect::<Vec<_>>(),
        vec![
          // the extending config's entry wins
          ("#!/usr/bin/env node".to_string(), "ts".to_string()),
          ("#!/usr/bin/env python3".to_string(), "py".to_string()),
          ("#!/bin/sh".to_string(), "sh".to_string()),
        ]
      );
      assert!(!result.config_map.contains_key("shebangs"));
    });
  }

  #[test]
  fn should_merge_shebangs_from_local_extends_chain() {
    let environment = TestEnvironment::new();
    environment
      .write_file(
        &PathBuf::from("/base2.json"),
        r##"{
            "shebangs": {
              "#!/bin/sh": "base2",
              "#!/usr/bin/env node": "base2",
              "#!/usr/bin/env python3": "base2"
            }
        }"##,
      )
      .unwrap();
    environment
      .write_file(
        &PathBuf::from("/base1.json"),
        r##"{
            "extends": "./base2.json",
            "shebangs": {
              "#!/usr/bin/env node": "base1",
              "#!/usr/bin/env python3": "base1"
            }
        }"##,
      )
      .unwrap();
    environment
      .write_file(
        &PathBuf::from("/test.json"),
        r##"{
            "extends": "./base1.json",
            "shebangs": {
              "#!/usr/bin/env python3": "test"
            },
            "plugins": ["./testing/asdf.wasm"],
        }"##,
      )
      .unwrap();

    environment.clone().run_in_runtime(async move {
      let result = get_result("/test.json", &environment).await.unwrap();
      assert_eq!(environment.take_stdout_messages().len(), 0);
      assert_eq!(
        result.shebangs.unwrap().into_iter().collect::<Vec<_>>(),
        vec![
          ("#!/usr/bin/env python3".to_string(), "test".to_string()),
          ("#!/usr/bin/env node".to_string(), "base1".to_string()),
          ("#!/bin/sh".to_string(), "base2".to_string()),
        ]
      );
    });
  }

  #[test]
  fn should_error_when_shebangs_value_invalid() {
    fn get_error(shebangs: &str) -> String {
      let environment = TestEnvironment::new();
      environment
        .write_file(
          &PathBuf::from("/test.json"),
          &format!(r##"{{ "shebangs": {}, "plugins": ["./testing/asdf.wasm"] }}"##, shebangs),
        )
        .unwrap();
      environment.clone().run_in_runtime(async move {
        let err = get_result("/test.json", &environment).await.err().unwrap();
        err.to_string()
      })
    }

    assert_eq!(
      get_error(r##"{ "#!/bin/sh": "" }"##),
      "Expected a file extension (ex. \"sh\") for shebang '#!/bin/sh' in the 'shebangs' property, but found ''.\n    at /test.json"
    );
    for extension in [".", "*.sh", " sh", "tar.gz"] {
      assert!(
        get_error(&format!(r##"{{ "#!/bin/sh": "{}" }}"##, extension)).contains(&format!("but found '{}'.", extension)),
        "{}",
        extension
      );
    }
    assert_eq!(
      get_error(r##"{ "/bin/sh": "sh" }"##),
      "Expected the key '/bin/sh' in the 'shebangs' property to be a shebang line starting with '#!'.\n    at /test.json"
    );
    assert!(get_error(r##"{ " #!/bin/sh": "sh" }"##).contains("to be a shebang line starting with '#!'"));
    assert!(get_error(r##"{ "#!/bin/sh\ntext": "sh" }"##).contains("to be a shebang line starting with '#!'"));
  }

  #[test]
  fn should_say_which_config_file_has_an_invalid_property() {
    let environment = TestEnvironment::new();
    environment.write_file(&PathBuf::from("/test.json"), r#"{ "plugins": 5 }"#).unwrap();
    environment.clone().run_in_runtime(async move {
      let err = get_result("/test.json", &environment).await.err().unwrap();
      assert_eq!(err.to_string(), "Expected array in 'plugins' property.\n    at /test.json");
    });
  }

  #[test]
  fn should_error_when_shebangs_value_not_a_string() {
    let environment = TestEnvironment::new();
    environment
      .write_file(
        &PathBuf::from("/test.json"),
        r##"{
            "shebangs": {
              "#!/bin/sh": 5
            },
            "plugins": ["./testing/asdf.wasm"],
        }"##,
      )
      .unwrap();

    environment.clone().run_in_runtime(async move {
      let err = get_result("/test.json", &environment).await.err().unwrap();
      assert!(err.to_string().contains("Expected a string file extension for shebang '#!/bin/sh'"));
    });
  }

  #[test]
  fn should_parse_inherit_property() {
    let environment = TestEnvironment::new();
    environment
      .write_file(
        &PathBuf::from("/test.json"),
        r#"{
            "inherit": true,
            "plugins": ["./testing/asdf.wasm"],
        }"#,
      )
      .unwrap();

    environment.clone().run_in_runtime(async move {
      let result = resolve_local_config("/test.json", &environment).await;
      assert_eq!(environment.take_stdout_messages().len(), 0);
      assert_eq!(result.inherit, Some(true));
      // should not leak into the config map (which would cause an unknown property diagnostic)
      assert_eq!(result.config_map.contains_key("inherit"), false);
    });
  }

  #[test]
  fn inherit_config_should_merge_ancestor_config() {
    let parent = ResolvedConfig {
      source: PathSource::new_local(CanonicalizedPathBuf::new_for_testing("/dprint.json")),
      base_path: CanonicalizedPathBuf::new_for_testing("/"),
      anchored_patterns_base_path: None,
      is_global: false,
      found_path: None,
      includes: Some(vec!["**/*.txt".to_string()]),
      // both patterns match at any depth, so both rebase into the nested directory
      excludes: Some(vec!["**/node_modules".to_string(), "dist".to_string()]),
      plugins: vec![
        PluginSourceReference::new_remote_from_str("https://plugins.dprint.dev/test-plugin.wasm"),
        PluginSourceReference::new_remote_from_str("https://plugins.dprint.dev/json.wasm"),
      ],
      incremental: Some(IncrementalMode::Auto),
      incremental_cache_dir: Some(PathBuf::from("/.cache/dprint")),
      shebangs: None,
      inherit: None,
      config_map: ConfigMap::from([
        ("lineWidth".to_string(), ConfigMapValue::from_i32(80)),
        (
          "test".to_string(),
          ConfigMapValue::PluginConfig(RawPluginConfig {
            locked: false,
            associations: None,
            overrides: Vec::new(),
            properties: ConfigKeyMap::from([
              ("indentWidth".to_string(), ConfigKeyValue::from_i32(4)),
              ("newLineKind".to_string(), ConfigKeyValue::from_str("crlf")),
            ]),
          }),
        ),
      ]),
      trusted_config_map: Default::default(),
      extended_only_plugin_config_keys: Default::default(),
      local_dependencies: Vec::new(),
    };
    let child = ResolvedConfig {
      source: PathSource::new_local(CanonicalizedPathBuf::new_for_testing("/sub/dprint.json")),
      base_path: CanonicalizedPathBuf::new_for_testing("/sub"),
      anchored_patterns_base_path: None,
      is_global: false,
      found_path: None,
      includes: None,
      excludes: Some(vec!["sub-excludes".to_string()]),
      // a plugin specified in the child has precedence over the ancestor's
      plugins: vec![PluginSourceReference::new_remote_from_str("https://plugins.dprint.dev/test-plugin.wasm")],
      incremental: None,
      incremental_cache_dir: None,
      shebangs: None,
      inherit: Some(true),
      config_map: ConfigMap::from([(
        "test".to_string(),
        ConfigMapValue::PluginConfig(RawPluginConfig {
          locked: false,
          associations: None,
          overrides: Vec::new(),
          properties: ConfigKeyMap::from([("indentWidth".to_string(), ConfigKeyValue::from_i32(2))]),
        }),
      )]),
      trusted_config_map: Default::default(),
      extended_only_plugin_config_keys: Default::default(),
      local_dependencies: Vec::new(),
    };

    let result = inherit_config(child, &parent).unwrap();
    // child plugins first, then ancestor's, with duplicates removed
    assert_eq!(
      result.plugins,
      vec![
        PluginSourceReference::new_remote_from_str("https://plugins.dprint.dev/test-plugin.wasm"),
        PluginSourceReference::new_remote_from_str("https://plugins.dprint.dev/json.wasm"),
      ]
    );
    // ancestor excludes (rebased, droppable) come first, then the nested config's own
    assert_eq!(
      result.excludes,
      Some(vec!["**/node_modules".to_string(), "dist".to_string(), "sub-excludes".to_string()])
    );
    // includes are not inherited
    assert_eq!(result.includes, None);
    // incremental is inherited when not specified
    assert_eq!(result.incremental, Some(IncrementalMode::Auto));
    assert_eq!(result.incremental_cache_dir, None);
    assert_eq!(
      result.config_map,
      ConfigMap::from([
        (
          "test".to_string(),
          ConfigMapValue::PluginConfig(RawPluginConfig {
            locked: false,
            associations: None,
            overrides: Vec::new(),
            properties: ConfigKeyMap::from([
              // child wins on conflicts...
              ("indentWidth".to_string(), ConfigKeyValue::from_i32(2)),
              // ...but inherits values it didn't override
              ("newLineKind".to_string(), ConfigKeyValue::from_str("crlf")),
            ]),
          }),
        ),
        ("lineWidth".to_string(), ConfigMapValue::from_i32(80)),
      ])
    );
  }

  #[test]
  fn inherit_config_should_rebase_ancestor_excludes_onto_nested_directory() {
    fn inherited_excludes(ancestor: &[&str], ancestor_base: &str, new_base: &str) -> Option<Vec<String>> {
      inherit_excludes(
        None,
        Some(&ancestor.iter().map(|s| s.to_string()).collect::<Vec<_>>()),
        (&CanonicalizedPathBuf::new_for_testing(ancestor_base)).into(),
        (&CanonicalizedPathBuf::new_for_testing(new_base)).into(),
      )
    }

    // depth-relative patterns keep matching within the nested directory
    assert_eq!(inherited_excludes(&["**/node_modules"], "/", "/sub"), Some(vec!["**/node_modules".to_string()]));
    // a pattern with no slash matches its name at any depth, so it's kept as-is
    assert_eq!(inherited_excludes(&["dist"], "/", "/sub"), Some(vec!["dist".to_string()]));
    assert_eq!(inherited_excludes(&["dist/"], "/", "/sub"), Some(vec!["dist/".to_string()]));
    // ...unless it names the nested directory or one of its ancestors, in which
    // case everything in the nested directory is excluded
    assert_eq!(inherited_excludes(&["sub"], "/", "/sub"), Some(vec!["**".to_string()]));
    assert_eq!(inherited_excludes(&["sub"], "/", "/sub/nested"), Some(vec!["**".to_string()]));
    // ...including when it names an ancestor other than the first one below the base
    assert_eq!(inherited_excludes(&["nested"], "/", "/sub/nested"), Some(vec!["**".to_string()]));
    assert_eq!(inherited_excludes(&["nested"], "/", "/sub/nested/deep"), Some(vec!["**".to_string()]));
    // ...and when it names one with a wildcard
    assert_eq!(inherited_excludes(&["su*"], "/", "/sub"), Some(vec!["**".to_string()]));
    assert_eq!(inherited_excludes(&["neste*"], "/", "/sub/nested"), Some(vec!["**".to_string()]));
    assert_eq!(inherited_excludes(&["**/sub"], "/", "/sub/nested"), Some(vec!["**".to_string()]));
    // a wildcard matching none of them keeps matching its name at any depth
    assert_eq!(inherited_excludes(&["ot*"], "/", "/sub"), Some(vec!["ot*".to_string()]));
    // a pattern is normalized the way the ancestor config interprets it before
    // rebasing, so a backslash separator is a separator and not part of a name
    assert_eq!(inherited_excludes(&["dist\\sub"], "/", "/sub"), None);
    assert_eq!(inherited_excludes(&["sub\\dist"], "/", "/sub"), Some(vec!["dist".to_string()]));
    // a leading `/` anchors to the ancestor config's directory
    assert_eq!(inherited_excludes(&["/sub/dist"], "/", "/sub"), Some(vec!["./dist".to_string()]));
    assert_eq!(inherited_excludes(&["/dist"], "/", "/sub"), None);
    // a pattern anchored into the nested directory is rebased to be relative to it
    assert_eq!(inherited_excludes(&["sub/dist"], "/", "/sub"), Some(vec!["dist".to_string()]));
    // an anchored pattern that points outside the nested directory is dropped
    assert_eq!(inherited_excludes(&["other/dist"], "/", "/sub"), None);
    // dropping leaves the nested config's own excludes intact
    assert_eq!(
      inherit_excludes(
        Some(vec!["own".to_string()]),
        Some(&["other/dist".to_string()]),
        (&CanonicalizedPathBuf::new_for_testing("/")).into(),
        (&CanonicalizedPathBuf::new_for_testing("/sub")).into(),
      ),
      Some(vec!["own".to_string()])
    );
    // a nested config file in a `.config` directory has its anchored patterns
    // relative to it, so the rebased anchored patterns are expressed from there
    let floating = CanonicalizedPathBuf::new_for_testing("/sub");
    let anchored = CanonicalizedPathBuf::new_for_testing("/sub/.config");
    assert_eq!(
      inherit_excludes(
        Some(vec!["own".to_string()]),
        Some(&["sub/dist/out".to_string(), "!sub/dist/out/keep".to_string(), "**/node_modules".to_string()]),
        (&CanonicalizedPathBuf::new_for_testing("/")).into(),
        ConfigPatternBases {
          floating: &floating,
          anchored: &anchored,
        },
      ),
      Some(vec![
        "../dist/out".to_string(),
        "!../dist/out/keep".to_string(),
        "**/node_modules".to_string(),
        "own".to_string()
      ])
    );
    // an anchored base outside the directory doesn't change the patterns
    let anchored = CanonicalizedPathBuf::new_for_testing("/other/.config");
    assert_eq!(
      inherit_excludes(
        None,
        Some(&["sub/dist".to_string()]),
        (&CanonicalizedPathBuf::new_for_testing("/")).into(),
        ConfigPatternBases {
          floating: &floating,
          anchored: &anchored,
        },
      ),
      Some(vec!["dist".to_string()])
    );
  }

  #[test]
  fn inherit_config_should_error_overriding_locked_ancestor_config() {
    let parent = ResolvedConfig {
      source: PathSource::new_local(CanonicalizedPathBuf::new_for_testing("/dprint.json")),
      base_path: CanonicalizedPathBuf::new_for_testing("/"),
      anchored_patterns_base_path: None,
      is_global: false,
      found_path: None,
      includes: None,
      excludes: None,
      plugins: Vec::new(),
      incremental: None,
      incremental_cache_dir: None,
      shebangs: None,
      inherit: None,
      config_map: ConfigMap::from([(
        "test".to_string(),
        ConfigMapValue::PluginConfig(RawPluginConfig {
          locked: true,
          associations: None,
          overrides: Vec::new(),
          properties: ConfigKeyMap::from([("indentWidth".to_string(), ConfigKeyValue::from_i32(4))]),
        }),
      )]),
      trusted_config_map: Default::default(),
      extended_only_plugin_config_keys: Default::default(),
      local_dependencies: Vec::new(),
    };
    let child = ResolvedConfig {
      source: PathSource::new_local(CanonicalizedPathBuf::new_for_testing("/sub/dprint.json")),
      base_path: CanonicalizedPathBuf::new_for_testing("/sub"),
      anchored_patterns_base_path: None,
      is_global: false,
      found_path: None,
      includes: None,
      excludes: None,
      plugins: Vec::new(),
      incremental: None,
      incremental_cache_dir: None,
      shebangs: None,
      inherit: Some(true),
      config_map: ConfigMap::from([(
        "test".to_string(),
        ConfigMapValue::PluginConfig(RawPluginConfig {
          locked: false,
          associations: None,
          overrides: Vec::new(),
          properties: ConfigKeyMap::from([("indentWidth".to_string(), ConfigKeyValue::from_i32(2))]),
        }),
      )]),
      trusted_config_map: Default::default(),
      extended_only_plugin_config_keys: Default::default(),
      local_dependencies: Vec::new(),
    };

    let err = inherit_config(child, &parent).err().unwrap();
    assert_eq!(
      err.to_string(),
      concat!(
        "The configuration for \"test\" was locked, but a parent configuration specified it. ",
        "Locked configurations cannot have their properties overridden."
      )
    );
  }

  #[test]
  fn should_ignore_non_wasm_plugins_in_remote_config() {
    let environment = TestEnvironment::new();
    environment.add_remote_file(
      "https://dprint.dev/test.json",
      r#"{
            "plugins": ["./test-plugin.json@checksum"]
        }"#
        .as_bytes(),
    );

    environment.clone().run_in_runtime(async move {
      let result = get_result("https://dprint.dev/test.json", &environment).await.unwrap();
      assert_eq!(result.plugins, vec![]);
      assert_eq!(
        environment.take_stderr_messages(),
        vec![get_warn_non_wasm_plugins_message(&remote_checksum_hint(
          &environment,
          "https://dprint.dev/test.json"
        ))]
      );
    });
  }

  #[test]
  fn should_ignore_non_wasm_plugins_in_remote_extends() {
    let environment = TestEnvironment::new();
    environment
      .write_file(
        &PathBuf::from("/test.json"),
        r#"{
            "extends": "https://dprint.dev/dir/test.json",
            "prop1": 1
        }"#,
      )
      .unwrap();
    environment.add_remote_file(
      "https://dprint.dev/dir/test.json",
      r#"{
            "plugins": ["./test-plugin.json@checksum"]
        }"#
        .as_bytes(),
    );

    environment.clone().run_in_runtime(async move {
      let result = get_result("/test.json", &environment).await.unwrap();
      assert_eq!(
        environment.take_stderr_messages(),
        vec![get_warn_non_wasm_plugins_message(&remote_checksum_hint(
          &environment,
          "https://dprint.dev/dir/test.json"
        ))]
      );
      assert_eq!(result.plugins, vec![]);
    });
  }

  #[test]
  fn should_not_allow_non_wasm_plugins_in_local_extends() {
    let environment = TestEnvironmentBuilder::new()
      .write_file(
        &PathBuf::from("/test.json"),
        r#"{
            "extends": "dir/test.json",
            "prop1": 1
        }"#,
      )
      .write_file(
        &PathBuf::from("/dir/test.json"),
        r#"{
            "plugins": ["./test-plugin.json@checksum"]
        }"#,
      )
      .build();

    environment.clone().run_in_runtime(async move {
      let result = get_result("/test.json", &environment).await.unwrap();
      assert_eq!(environment.take_stdout_messages().len(), 0);
      assert_eq!(
        result.plugins,
        vec![PluginSourceReference {
          path_source: PathSource::new_local(CanonicalizedPathBuf::new_for_testing("/dir/test-plugin.json")),
          checksum: Some(String::from("checksum")),
        }]
      );
    });
  }

  #[test]
  fn should_ignore_project_type() {
    // ignore the projectType property
    let environment = TestEnvironment::new();
    environment
      .write_file(
        &PathBuf::from("/test.json"),
        r#"{
            "projectType": "openSource",
            "plugins": ["https://plugins.dprint.dev/test-plugin.wasm"],
            "includes": ["test"],
            "excludes": ["test"]
        }"#,
      )
      .unwrap();

    environment.clone().run_in_runtime(async move {
      let result = get_result("/test.json", &environment).await.unwrap();
      assert_eq!(environment.take_stdout_messages().len(), 0);
      assert_eq!(result.config_map.is_empty(), true); // should not include projectType
    });
  }

  #[test]
  fn should_resolve_config_dir_local_file() {
    let environment = TestEnvironmentBuilder::new()
      .add_remote_file(
        "https://dprint.dev/test.json",
        r#"{
      "extends": "./next.json",
      "otherPlugin": {
        "value": "${originConfigDir}/origin"
      }
}"#,
      )
      .add_remote_file(
        "https://dprint.dev/next.json",
        r#"{
      "final": {
        "value": "${originConfigDir}/final && \\${configDir}/escaped"
      }
}"#,
      )
      .write_file(
        "/dir/dprint.json",
        r#"{
      "extends": "https://dprint.dev/test.json",
      "plugin": {
        "value": "${configDir}/test && ${originConfigDir}/other"
      }
}"#,
      )
      .build();

    environment.clone().run_in_runtime(async move {
      let config = get_result("/dir/dprint.json", &environment).await.unwrap();
      assert_eq!(
        config.config_map,
        ConfigMap::from([
          (
            "plugin".to_string(),
            ConfigMapValue::PluginConfig(RawPluginConfig {
              locked: false,
              associations: None,
              overrides: Vec::new(),
              properties: ConfigKeyMap::from([(String::from("value"), ConfigKeyValue::from_str("/dir/test && /dir/other"))]),
            }),
          ),
          (
            "otherPlugin".to_string(),
            ConfigMapValue::PluginConfig(RawPluginConfig {
              locked: false,
              associations: None,
              overrides: Vec::new(),
              properties: ConfigKeyMap::from([(String::from("value"), ConfigKeyValue::from_str("/dir/origin"))]),
            }),
          ),
          (
            "final".to_string(),
            ConfigMapValue::PluginConfig(RawPluginConfig {
              locked: false,
              associations: None,
              overrides: Vec::new(),
              properties: ConfigKeyMap::from([(String::from("value"), ConfigKeyValue::from_str("/dir/final && ${configDir}/escaped"))]),
            }),
          )
        ])
      );
    });
  }

  #[test]
  fn should_error_remote_config_file_with_config_dir() {
    let environment = TestEnvironment::new();
    environment.add_remote_file(
      "https://dprint.dev/test.json",
      r#"{
      "plugin": {
        "value": "${configDir}/test"
      }
}"#
        .as_bytes(),
    );

    environment.clone().run_in_runtime(async move {
      let result = get_result("https://dprint.dev/test.json", &environment).await.err().unwrap();
      assert_eq!(
        result.to_string(),
        "Cannot use ${configDir} template in remote configuration files. Maybe use ${originConfigDir} instead?\n    at https://dprint.dev/test.json"
      );
    });
  }

  #[test]
  fn should_error_remote_origin_config_file_with_config_dir() {
    let environment = TestEnvironment::new();
    environment.add_remote_file(
      "https://dprint.dev/test.json",
      r#"{
      "extends": "./next.json",
      "otherPlugin": {
        "value": "test"
      }
}"#
        .as_bytes(),
    );
    environment.add_remote_file(
      "https://dprint.dev/next.json",
      r#"{
      "final": {
        "value": "${originConfigDir}/final"
      }
}"#
        .as_bytes(),
    );

    environment.clone().run_in_runtime(async move {
      let result = get_result("https://dprint.dev/test.json", &environment).await.err().unwrap();
      assert_eq!(
        result.to_string(),
        "Cannot use ${originConfigDir} template when the origin configuration file (https://dprint.dev/test.json) is remote.\n    at https://dprint.dev/next.json"
      );
    });
  }

  #[test]
  fn should_error_unknown_template() {
    let environment = TestEnvironment::new();
    environment.add_remote_file(
      "https://dprint.dev/test.json",
      r#"{
      "plugin": {
        "value": "${unknown}/test"
      }
}"#
        .as_bytes(),
    );

    environment.clone().run_in_runtime(async move {
      let result = get_result("https://dprint.dev/test.json", &environment).await.err().unwrap();
      assert_eq!(
        result.to_string(),
        concat!(
          "Unknown template literal ${unknown}. Only ${configDir} and ${originConfigDir} are supported. If you meant to pass this to a plugin, escape the dollar sign with two back slashes.\n",
          "    at https://dprint.dev/test.json"
        ),
      );
    });
  }

  fn remote_checksum_hint(environment: &TestEnvironment, url: &str) -> String {
    let bytes = environment.get_remote_file(url).unwrap().unwrap();
    format!("{}@{}", url, get_sha256_checksum(&bytes))
  }
}
