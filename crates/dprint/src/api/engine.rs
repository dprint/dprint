use std::collections::HashSet;
use std::path::Path;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use dprint_core::communication::AtomicFlag;
use dprint_core::configuration::ConfigKeyMap;
use dprint_core::plugins::FormatError;
use dprint_core::plugins::HostFormatRequest;
use dprint_core::plugins::NullCancellationToken;
use dprint_core::plugins::error_to_string;
use indexmap::IndexMap;
use parking_lot::Mutex;

use crate::configuration::resolve_config;
use crate::environment::CanonicalizedPathBuf;
use crate::environment::Environment;
use crate::format::EnsureStableFormat;
use crate::format::LineRangesByPath;
use crate::format::RunForFilePathError;
use crate::format::get_line_range_byte_range;
use crate::format::merge_line_ranges;
use crate::format::run_parallelized;
use crate::incremental::GetIncrementalFileOptions;
use crate::incremental::get_incremental_file;
use crate::options::FileLineRanges;
use crate::options::FilePatternArgs;
use crate::options::LineRange;
use crate::options::ResolveOptions;
use crate::paths::get_includes_base_dir;
use crate::paths::get_plugin_names_for_file_on_disk;
use crate::patterns::FileMatcher;
use crate::patterns::FileMatcherOptions;
use crate::patterns::get_all_file_patterns;
use crate::plugins::PluginResolver;
use crate::resolution::GetPluginResult;
use crate::resolution::PluginsScope;
use crate::resolution::PluginsScopeAndPathsCollection;
use crate::resolution::ResolvePluginsError;
use crate::resolution::ResolvePluginsScopeAndPathsOptions;
use crate::resolution::get_plugins_scope_for_options;
use crate::resolution::resolve_plugins_scope;
use crate::resolution::resolve_plugins_scope_and_paths_for_options;
use crate::utils::AtomicCounter;
use crate::utils::PathSource;
use crate::utils::pretty_print_json_text;

use super::error::DprintError;
use super::error::DprintErrorKind;
use super::types::*;

/// Core generic dprint operations engine backed by an [`Environment`] and [`PluginResolver`].
pub(crate) struct DprintEngine<TEnvironment: Environment> {
  environment: TEnvironment,
  plugin_resolver: Rc<PluginResolver<TEnvironment>>,
  #[cfg(feature = "cli")]
  record_editor_approvals: bool,
}

impl<TEnvironment: Environment> DprintEngine<TEnvironment> {
  pub fn new(environment: TEnvironment, plugin_resolver: Rc<PluginResolver<TEnvironment>>) -> Self {
    Self {
      environment,
      plugin_resolver,
      #[cfg(feature = "cli")]
      record_editor_approvals: false,
    }
  }

  #[cfg(feature = "cli")]
  pub fn with_editor_approvals(mut self, enabled: bool) -> Self {
    self.record_editor_approvals = enabled;
    self
  }

  pub async fn format(&self, options: FormatOptions, base_resolve_options: &ResolveOptions) -> Result<FormatSummary, DprintError> {
    let mut resolve_options = base_resolve_options.clone();
    resolve_options.allow_no_files = options.allow_no_files;
    resolve_options.allow_skipping_paths = options.allow_no_files;
    resolve_options.include_patterns = options.patterns.include_patterns.clone();

    let scopes = resolve_plugins_scope_and_paths_for_options(
      &resolve_options,
      &options.patterns,
      &self.environment,
      &self.plugin_resolver,
      ResolvePluginsScopeAndPathsOptions { skip_traversal: false },
    )
    .await?;
    scopes.ensure_valid(&resolve_options)?;
    self.maybe_allow_process_plugins_of_scopes(&resolve_options, &scopes).await;

    let line_ranges = Rc::new(resolve_line_ranges_by_path(&options.line_ranges, &scopes, &self.environment)?);
    let formatted_files_count = Arc::new(AtomicCounter::default());
    let formatted_files = Arc::new(Mutex::new(Vec::<FormattedFile>::new()));
    let collect_diffs = options.collect_diffs;
    let on_file = options.on_file;

    for scope_and_paths in scopes.into_iter() {
      let incremental_file = scope_and_paths
        .scope
        .config
        .as_ref()
        // a file that only had some of its lines formatted isn't known to be formatted
        .filter(|_| line_ranges.is_empty())
        .and_then(|config| {
          get_incremental_file(
            GetIncrementalFileOptions {
              incremental_cli_arg: options.incremental,
              incremental_env_var: resolve_options.env_settings.incremental.value,
              is_partial_run: options.patterns.is_partial_run(),
            },
            config,
            &scope_and_paths.scope,
            &self.environment,
          )
        })
        .map(Arc::new);

      run_parallelized(
        scope_and_paths,
        &self.environment,
        incremental_file.clone(),
        EnsureStableFormat(options.enable_stable_format),
        line_ranges.clone(),
        {
          let formatted_files_count = formatted_files_count.clone();
          let formatted_files = formatted_files.clone();
          let incremental_file = incremental_file.clone();
          let on_file = on_file.clone();
          move |file_path, file_bytes, formatted_bytes, _, environment| {
            if let Some(incremental_file) = &incremental_file {
              if formatted_bytes == file_bytes {
                incremental_file.update_unchanged_file(file_path, formatted_bytes);
              } else {
                incremental_file.update_file(file_path, formatted_bytes);
              }
            }

            if formatted_bytes != file_bytes {
              if let Some(on_file) = &on_file {
                on_file(&FormattedFileEvent {
                  file_path,
                  original_bytes: file_bytes,
                  formatted_bytes,
                });
              }

              formatted_files_count.inc();
              environment.write_file_bytes(file_path, formatted_bytes)?;
              formatted_files.lock().push(FormattedFile {
                file_path: file_path.to_path_buf(),
                original_bytes: collect_diffs.then(|| file_bytes.to_vec()),
                formatted_bytes: collect_diffs.then(|| formatted_bytes.to_vec()),
              });
            }

            Ok(())
          }
        },
      )
      .await?;

      if let Some(incremental_file) = &incremental_file {
        incremental_file.write();
      }
    }

    let mut files = std::mem::take(&mut *formatted_files.lock());
    files.sort_by(|a, b| a.file_path.cmp(&b.file_path));
    Ok(FormatSummary {
      formatted_count: formatted_files_count.get(),
      formatted_files: files,
    })
  }

  pub async fn check(&self, options: CheckOptions, base_resolve_options: &ResolveOptions) -> Result<CheckSummary, DprintError> {
    let mut resolve_options = base_resolve_options.clone();
    resolve_options.allow_no_files = options.allow_no_files;
    resolve_options.allow_skipping_paths = options.allow_no_files;
    resolve_options.include_patterns = options.patterns.include_patterns.clone();

    let scopes = resolve_plugins_scope_and_paths_for_options(
      &resolve_options,
      &options.patterns,
      &self.environment,
      &self.plugin_resolver,
      ResolvePluginsScopeAndPathsOptions { skip_traversal: false },
    )
    .await?;
    scopes.ensure_valid(&resolve_options)?;
    self.maybe_allow_process_plugins_of_scopes(&resolve_options, &scopes).await;

    let unformatted_files_count = Arc::new(AtomicCounter::default());
    let unformatted_files = Arc::new(Mutex::new(Vec::<UnformattedFile>::new()));
    let collect_diffs = options.collect_diffs;
    let on_file = options.on_file;
    let fail_fast_flag = options.fail_fast.then(|| Arc::new(AtomicFlag::default()));

    for scope_and_paths in scopes.into_iter() {
      let incremental_file = scope_and_paths
        .scope
        .config
        .as_ref()
        .and_then(|config| {
          get_incremental_file(
            GetIncrementalFileOptions {
              incremental_cli_arg: options.incremental,
              incremental_env_var: resolve_options.env_settings.incremental.value,
              is_partial_run: options.patterns.is_partial_run(),
            },
            config,
            &scope_and_paths.scope,
            &self.environment,
          )
        })
        .map(Arc::new);

      run_parallelized(
        scope_and_paths,
        &self.environment,
        incremental_file.clone(),
        EnsureStableFormat(false),
        Default::default(),
        {
          let unformatted_files_count = unformatted_files_count.clone();
          let unformatted_files = unformatted_files.clone();
          let incremental_file = incremental_file.clone();
          let on_file = on_file.clone();
          let fail_fast_flag = fail_fast_flag.clone();
          move |file_path, file_bytes, formatted_bytes, _, _| {
            if formatted_bytes != file_bytes {
              unformatted_files_count.inc();
              if let Some(on_file) = &on_file {
                on_file(&UnformattedFileEvent {
                  file_path,
                  original_bytes: file_bytes,
                  formatted_bytes,
                });
              }
              unformatted_files.lock().push(UnformattedFile {
                file_path: file_path.to_path_buf(),
                original_bytes: collect_diffs.then(|| file_bytes.to_vec()),
                formatted_bytes: collect_diffs.then(|| formatted_bytes.to_vec()),
              });
              if let Some(fail_fast_flag) = &fail_fast_flag {
                fail_fast_flag.raise();
                return Err(RunForFilePathError::Stop);
              }
            } else if let Some(incremental_file) = &incremental_file {
              incremental_file.update_unchanged_file(file_path, formatted_bytes);
            }
            Ok(())
          }
        },
      )
      .await?;

      if fail_fast_flag.as_ref().is_some_and(|flag| flag.is_raised()) {
        let mut files = std::mem::take(&mut *unformatted_files.lock());
        files.sort_by(|a, b| a.file_path.cmp(&b.file_path));
        return Ok(CheckSummary {
          unformatted_count: unformatted_files_count.get(),
          unformatted_files: files,
          stopped_early: true,
        });
      }

      if let Some(incremental_file) = &incremental_file {
        incremental_file.write();
      }
    }

    let mut files = std::mem::take(&mut *unformatted_files.lock());
    files.sort_by(|a, b| a.file_path.cmp(&b.file_path));
    Ok(CheckSummary {
      unformatted_count: unformatted_files_count.get(),
      unformatted_files: files,
      stopped_early: false,
    })
  }

  pub async fn format_text(&self, options: FormatTextOptions, base_resolve_options: &ResolveOptions) -> Result<FormatTextResult, DprintError> {
    let mut resolve_options = base_resolve_options.clone();
    resolve_options.stdin_file_path = Some(options.file_path.to_string_lossy().into_owned());

    let mut config = resolve_config(&resolve_options, self.plugin_resolver.downloader()).await?;
    let resolved_file_path = if options.apply_exclusions && self.environment.is_absolute_path(&options.file_path) {
      let resolved_file_path = self.environment.canonicalize_maybe_not_exists(&options.file_path)?;
      // an explicitly specified config file governs explicitly specified paths
      // anywhere, so base it at the path's root directory when the path is
      // outside the directory its includes are based at
      if resolve_options.config.is_some() {
        let file_patterns = get_all_file_patterns(&config, &options.patterns, &self.environment.cwd(), &self.environment);
        if !resolved_file_path.starts_with(&get_includes_base_dir(&config.base_path, &file_patterns)) {
          let root_dir = self.environment.canonicalize(resolved_file_path.as_ref().ancestors().last().unwrap())?;
          config.rebase_for_outside_paths(root_dir, /* is config arg */ true);
        }
      }
      Some(resolved_file_path)
    } else {
      None
    };

    let plugins_scope = Rc::new(resolve_plugins_scope(Rc::new(config), &self.environment, &self.plugin_resolver).await?);
    plugins_scope.ensure_plugins_found()?;
    plugins_scope.ensure_no_global_config_diagnostics()?;

    if let Some(resolved_file_path) = resolved_file_path {
      let mut file_matcher = FileMatcher::new(
        self.environment.clone(),
        FileMatcherOptions {
          config: plugins_scope.config.as_ref().unwrap(),
          args: &options.patterns,
          root_dir: &self.environment.cwd(),
          specified_file_path: Some(resolved_file_path.as_ref()),
          detect_gitignore_changes: false,
        },
      )?;
      if !file_matcher.matches_and_dir_not_ignored(resolved_file_path.as_ref()) {
        return Ok(FormatTextResult::Ignored);
      }
    }

    let formatted = if options.line_ranges.is_empty() {
      plugins_scope
        .format_stable(
          HostFormatRequest {
            file_path: options.file_path,
            file_bytes: options.file_bytes,
            range: None,
            override_config: options.override_config,
            token: Arc::new(NullCancellationToken),
          },
          EnsureStableFormat(options.enable_stable_format),
        )
        .await?
    } else {
      format_line_ranges(
        &options.file_path,
        &options.file_bytes,
        &options.line_ranges,
        &options.override_config,
        &plugins_scope,
      )
      .await?
    };

    Ok(match formatted {
      Some(bytes) => FormatTextResult::Formatted(bytes),
      None => FormatTextResult::Unchanged,
    })
  }

  pub async fn output_file_paths(&self, options: OutputFilePathsOptions, base_resolve_options: &ResolveOptions) -> Result<Vec<PathBuf>, DprintError> {
    let mut resolve_options = base_resolve_options.clone();
    resolve_options.allow_skipping_paths = true;
    resolve_options.include_patterns = options.patterns.include_patterns.clone();

    let scopes = resolve_plugins_scope_and_paths_for_options(
      &resolve_options,
      &options.patterns,
      &self.environment,
      &self.plugin_resolver,
      ResolvePluginsScopeAndPathsOptions { skip_traversal: false },
    )
    .await?;
    self.maybe_allow_process_plugins_of_scopes(&resolve_options, &scopes).await;

    Ok(scopes.iter().flat_map(|x| x.file_paths_by_plugins.all_file_paths()).cloned().collect())
  }

  pub async fn output_resolved_config(
    &self,
    options: OutputResolvedConfigOptions,
    base_resolve_options: &ResolveOptions,
  ) -> Result<ResolvedConfigOutput, DprintError> {
    let config = Rc::new(resolve_config(base_resolve_options, self.plugin_resolver.downloader()).await?);
    let plugins_scope = resolve_plugins_scope(config.clone(), &self.environment, &self.plugin_resolver).await?;
    plugins_scope.ensure_no_global_config_diagnostics()?;
    self.maybe_allow_process_plugins_of_config(base_resolve_options, &config).await;

    let included_plugin_names = options.file_path.as_ref().map(|file_path| {
      let file_path = self.environment.cwd().join(file_path);
      get_plugin_names_for_file_on_disk(&plugins_scope.plugin_name_maps, &file_path, &self.environment)
        .iter()
        .collect::<HashSet<_>>()
    });

    let mut plugins = IndexMap::new();
    for plugin in plugins_scope.plugins.values() {
      if let Some(included_plugin_names) = &included_plugin_names
        && !included_plugin_names.contains(plugin.name())
      {
        continue;
      }
      let config_key = plugin.info().config_key.clone();
      let initialized = match plugin.get_or_create_checking_config_diagnostics(&self.environment).await? {
        GetPluginResult::HadDiagnostics(diagnostics) => {
          return Err(DprintError::message(
            DprintErrorKind::Other,
            format!("Plugin had {} diagnostic(s)", diagnostics.len()),
          ));
        }
        GetPluginResult::Success(plugin) => plugin,
      };
      let text = initialized.resolved_config().await?;
      let pretty_text = pretty_print_json_text(&text)?;
      plugins.insert(config_key, pretty_text);
    }

    Ok(ResolvedConfigOutput { plugins })
  }

  pub async fn output_format_times(
    &self,
    options: OutputFormatTimesOptions,
    base_resolve_options: &ResolveOptions,
  ) -> Result<Vec<FileFormatTime>, DprintError> {
    let mut resolve_options = base_resolve_options.clone();
    resolve_options.allow_no_files = options.allow_no_files;
    resolve_options.allow_skipping_paths = options.allow_no_files;
    resolve_options.include_patterns = options.patterns.include_patterns.clone();

    let scopes = resolve_plugins_scope_and_paths_for_options(
      &resolve_options,
      &options.patterns,
      &self.environment,
      &self.plugin_resolver,
      ResolvePluginsScopeAndPathsOptions { skip_traversal: false },
    )
    .await?;
    scopes.ensure_valid(&resolve_options)?;
    self.maybe_allow_process_plugins_of_scopes(&resolve_options, &scopes).await;

    let durations: Arc<Mutex<Vec<FileFormatTime>>> = Arc::new(Mutex::new(Vec::new()));
    for scope_and_paths in scopes.into_iter() {
      run_parallelized(scope_and_paths, &self.environment, None, EnsureStableFormat(false), Default::default(), {
        let durations = durations.clone();
        move |file_path, _, _, start_instant, _| {
          durations.lock().push(FileFormatTime {
            file_path: file_path.to_path_buf(),
            duration: start_instant.elapsed(),
          });
          Ok(())
        }
      })
      .await?;
    }

    let mut result = std::mem::take(&mut *durations.lock());
    result.sort_by_key(|item| item.duration.as_millis());
    Ok(result)
  }

  pub async fn incremental_state(&self, base_resolve_options: &ResolveOptions) -> Result<IncrementalState, DprintError> {
    let scopes = resolve_plugins_scope_and_paths_for_options(
      base_resolve_options,
      &FilePatternArgs::default(),
      &self.environment,
      &self.plugin_resolver,
      ResolvePluginsScopeAndPathsOptions { skip_traversal: false },
    )
    .await?;
    self.maybe_allow_process_plugins_of_scopes(base_resolve_options, &scopes).await;

    let cwd = self.environment.cwd();
    let mut configs = Vec::new();
    for scope_and_paths in scopes.iter() {
      let scope = &scope_and_paths.scope;
      let Some(config) = scope.config.as_ref() else {
        continue;
      };
      scope.ensure_valid(base_resolve_options)?;
      configs.push(ConfigIncrementalState {
        path: display_config_source(&config.source, &cwd),
        hash: format!("{:016x}", scope.plugins_hash()),
        plugins: scope
          .plugins
          .values()
          .map(|plugin| PluginIncrementalState {
            name: plugin.name().to_string(),
            version: plugin.info().version.to_string(),
          })
          .collect(),
      });
    }

    configs.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(IncrementalState { configs })
  }

  pub async fn licenses(&self, base_resolve_options: &ResolveOptions) -> Result<LicensesInfo, DprintError> {
    let dprint_license = include_str!("../../LICENSE").to_string();
    let mut plugins = Vec::new();
    for plugin in get_plugins_scope_for_options(base_resolve_options, &self.environment, &self.plugin_resolver)
      .await?
      .plugins
      .values()
    {
      let initialized = plugin.initialize().await?;
      plugins.push(PluginLicense {
        name: plugin.name().to_string(),
        text: initialized.license_text().await?,
      });
    }
    Ok(LicensesInfo { dprint_license, plugins })
  }

  pub async fn editor_info(&self, base_resolve_options: &ResolveOptions) -> Result<EditorInfo, DprintError> {
    let scope = get_plugins_scope_for_options(base_resolve_options, &self.environment, &self.plugin_resolver).await?;
    scope.ensure_no_global_config_diagnostics()?;

    let mut plugins = Vec::new();
    for plugin in scope.plugins.values() {
      let initialized = plugin.initialize().await?;
      let file_matching = initialized.file_matching_info().await?;
      plugins.push(EditorPluginInfo {
        name: plugin.info().name.to_string(),
        version: plugin.info().version.to_string(),
        config_key: plugin.info().config_key.to_string(),
        file_extensions: file_matching.file_extensions,
        file_names: file_matching.file_names,
        config_schema_url: if plugin.info().config_schema_url.trim().is_empty() {
          None
        } else {
          Some(plugin.info().config_schema_url.trim().to_string())
        },
        help_url: plugin.info().help_url.trim().to_string(),
        update_url: plugin.info().update_url.clone(),
      });
    }

    Ok(EditorInfo {
      schema_version: 5,
      cli_version: self.environment.cli_version(),
      config_schema_url: "https://dprint.dev/schemas/v0.json".to_string(),
      plugins,
    })
  }

  pub fn clear_cache(&self) -> Result<PathBuf, DprintError> {
    let cache_dir = self.environment.get_cache_dir();
    let killed_count = self.environment.kill_dprint_processes_using_cache_dir(is_lsp_args);
    log_debug!(self.environment, "Killed {} dprint language server processes.", killed_count);
    remove_cache_dir_killing_processes(&self.environment, &cache_dir)?;
    Ok(cache_dir.into_path_buf())
  }

  pub async fn install_plugins(&self, options: InstallPluginsOptions, base_resolve_options: &ResolveOptions) -> Result<InstallPluginsSummary, DprintError> {
    let plugins = if options.recursive && base_resolve_options.config_discovery(&self.environment).traverse_descendants() {
      let scopes = resolve_plugins_scope_and_paths_for_options(
        base_resolve_options,
        &FilePatternArgs::default(),
        &self.environment,
        &self.plugin_resolver,
        ResolvePluginsScopeAndPathsOptions { skip_traversal: false },
      )
      .await?;
      self.maybe_allow_process_plugins_of_scopes(base_resolve_options, &scopes).await;
      scopes
        .iter()
        .flat_map(|scope| scope.scope.plugins.values())
        .map(|plugin| plugin.plugin.clone())
        .collect::<Vec<_>>()
    } else {
      let config = resolve_config(base_resolve_options, self.plugin_resolver.downloader()).await?;
      let mut resolved = if self.plugin_resolver.overrides_config_plugins() {
        self.plugin_resolver.resolve_direct_plugins().await.map_err(ResolvePluginsError::from)?
      } else {
        let mut plugins = self
          .plugin_resolver
          .resolve_plugins(config.plugins.clone())
          .await
          .map_err(ResolvePluginsError::from)?;
        if self.plugin_resolver.has_direct_plugins() {
          plugins.extend(self.plugin_resolver.resolve_direct_plugins().await.map_err(ResolvePluginsError::from)?);
        }
        plugins
      };
      self.maybe_allow_process_plugins_of_config(base_resolve_options, &config).await;
      resolved.shrink_to_fit();
      resolved
    };

    let mut seen_plugins = HashSet::new();
    let mut installed = Vec::new();
    for plugin in &plugins {
      let info = plugin.info();
      if seen_plugins.insert((info.name.clone(), info.version.clone())) {
        installed.push(InstalledPlugin {
          name: info.name.clone(),
          version: info.version.clone(),
          was_set_up: plugin.was_set_up(),
        });
      }
    }

    Ok(InstallPluginsSummary { plugins: installed })
  }

  pub async fn shutdown(&self) {
    self.plugin_resolver.clear_and_shutdown_initialized().await;
  }

  #[cfg_attr(not(feature = "cli"), allow(clippy::unused_async))]
  async fn maybe_allow_process_plugins_of_scopes(&self, _options: &ResolveOptions, _scopes: &PluginsScopeAndPathsCollection<TEnvironment>) {
    #[cfg(feature = "cli")]
    if self.record_editor_approvals && !_options.has_explicit_plugins() {
      for config in _scopes.iter().filter_map(|scope| scope.scope.config.as_ref()) {
        crate::commands::allow_process_plugins_in_editors_for_config(&self.environment, config, &self.plugin_resolver).await;
      }
    }
  }

  #[cfg_attr(not(feature = "cli"), allow(clippy::unused_async))]
  async fn maybe_allow_process_plugins_of_config(&self, _options: &ResolveOptions, _config: &crate::configuration::ResolvedConfig) {
    #[cfg(feature = "cli")]
    if self.record_editor_approvals && !_options.has_explicit_plugins() {
      crate::commands::allow_process_plugins_in_editors_for_config(&self.environment, _config, &self.plugin_resolver).await;
    }
  }
}

fn resolve_line_ranges_by_path<TEnvironment: Environment>(
  line_ranges: &[FileLineRanges],
  scopes: &PluginsScopeAndPathsCollection<TEnvironment>,
  environment: &TEnvironment,
) -> Result<LineRangesByPath, DprintError> {
  let mut result = LineRangesByPath::new();
  let mut ranges_without_path = Vec::<LineRange>::new();
  for line_range in line_ranges {
    match &line_range.path {
      Some(path_text) => {
        let path = environment.cwd().join(path_text);
        let path = match environment.canonicalize(&path) {
          Ok(path) => path.into_path_buf(),
          Err(_) if crate::utils::is_pattern(path_text) => {
            return Err(DprintError::message(
              DprintErrorKind::InvalidArgument,
              format!("Lines can only be specified for a file path, but '{}' is a glob.", path_text),
            ));
          }
          Err(_) => path,
        };
        result.entry(path).or_default().extend(&line_range.ranges);
      }
      None => ranges_without_path.extend(&line_range.ranges),
    }
  }
  ensure_no_line_ranges_for_directory(&result, scopes)?;

  if !ranges_without_path.is_empty() {
    let mut file_paths = scopes.iter().flat_map(|s| s.file_paths_by_plugins.all_file_paths());
    if let Some(file_path) = file_paths.next() {
      let remaining_count = file_paths.count();
      if remaining_count > 0 {
        return Err(DprintError::message(
          DprintErrorKind::InvalidArgument,
          format!(
            "A --lines flag without a file path can only be used when formatting a single file, but {} files were found. \
            Specify the file each range is for (ex. --lines path/to/file.ts:10-20).",
            remaining_count + 1
          ),
        ));
      }
      result.entry(file_path.clone()).or_default().extend(ranges_without_path);
    }
  }

  Ok(result)
}

fn ensure_no_line_ranges_for_directory<TEnvironment: Environment>(
  line_ranges: &LineRangesByPath,
  scopes: &PluginsScopeAndPathsCollection<TEnvironment>,
) -> Result<(), DprintError> {
  if line_ranges.is_empty() {
    return Ok(());
  }
  let all_file_paths = || scopes.iter().flat_map(|s| s.file_paths_by_plugins.all_file_paths());
  let mut paths_not_found = line_ranges.keys().map(|p| p.as_path()).collect::<HashSet<_>>();
  for file_path in all_file_paths() {
    paths_not_found.remove(file_path.as_path());
  }
  if paths_not_found.is_empty() {
    return Ok(());
  }
  for file_path in all_file_paths() {
    if let Some(dir_path) = file_path.ancestors().skip(1).find(|ancestor| paths_not_found.contains(ancestor)) {
      return Err(DprintError::message(
        DprintErrorKind::InvalidArgument,
        format!("Lines can only be specified for a file path, but '{}' is a directory.", dir_path.display()),
      ));
    }
  }
  Ok(())
}

async fn format_line_ranges<TEnvironment: Environment>(
  file_path: &Path,
  file_bytes: &[u8],
  line_ranges: &[LineRange],
  override_config: &ConfigKeyMap,
  plugins_scope: &Rc<PluginsScope<TEnvironment>>,
) -> Result<Option<Vec<u8>>, FormatError> {
  let mut formatted_bytes: Option<Vec<u8>> = None;
  // go from the last range to the first so formatting a range
  // doesn't shift the lines of the ranges that are still to be formatted
  for line_range in merge_line_ranges(line_ranges).into_iter().rev() {
    let current_bytes = formatted_bytes.as_deref().unwrap_or(file_bytes);
    let Some(range) = get_line_range_byte_range(current_bytes, line_range) else {
      continue;
    };
    let result = plugins_scope
      .format(HostFormatRequest {
        file_path: file_path.to_path_buf(),
        file_bytes: current_bytes.to_vec(),
        range: Some(range),
        override_config: override_config.clone(),
        token: Arc::new(NullCancellationToken),
      })
      .await?;
    if let Some(new_bytes) = result {
      formatted_bytes = Some(new_bytes);
    }
  }
  Ok(formatted_bytes)
}

fn is_lsp_args(args: &[String]) -> bool {
  #[cfg(feature = "cli")]
  {
    crate::arg_parser::create_cli_parser(crate::arg_parser::CliArgParserKind::Default)
      .try_get_matches_from(args)
      .is_ok_and(|matches| matches.subcommand_name() == Some("lsp"))
  }
  #[cfg(not(feature = "cli"))]
  {
    // fallback when clap is not compiled in: skip executable and leading flags
    let mut iter = args.iter().skip(1);
    while let Some(arg) = iter.next() {
      if arg == "lsp" {
        return true;
      }
      if matches!(arg.as_str(), "-c" | "--config" | "--config-discovery" | "--log-level" | "-L") {
        let _ = iter.next();
      } else if !arg.starts_with('-') {
        return false;
      }
    }
    false
  }
}

fn remove_cache_dir_killing_processes(environment: &impl Environment, cache_dir: &CanonicalizedPathBuf) -> std::io::Result<()> {
  let mut err = match environment.remove_dir_all(cache_dir) {
    Ok(()) => return Ok(()),
    Err(err) => err,
  };
  let retries = std::cmp::max(1, environment.kill_processes_using_dir(cache_dir) * 2);
  for _ in 0..retries {
    match environment.remove_dir_all(cache_dir) {
      Ok(()) => return Ok(()),
      Err(e) => {
        log_debug!(
          environment,
          "Failed deleting cache directory. Killing running processes and retrying. {}",
          error_to_string(&e)
        );
        err = e;
        environment.kill_processes_using_dir(cache_dir);
      }
    }
  }
  Err(err)
}

fn display_config_source(source: &PathSource, cwd: &CanonicalizedPathBuf) -> String {
  match source {
    PathSource::Local(local) => get_relative_path(cwd, &local.path).unwrap_or_else(|| local.path.to_string_lossy().replace('\\', "/")),
    PathSource::Remote(_) | PathSource::Npm(_) => source.to_string(),
  }
}

pub(crate) fn get_relative_path(base: &CanonicalizedPathBuf, path: &CanonicalizedPathBuf) -> Option<String> {
  use std::path::Component;

  let mut base_components = base.as_ref().components().peekable();
  let mut path_components = path.as_ref().components().peekable();

  while let (Some(base_component), Some(path_component)) = (base_components.peek(), path_components.peek()) {
    if base_component != path_component {
      break;
    }
    base_components.next();
    path_components.next();
  }

  let mut parts = Vec::new();
  for base_component in base_components {
    match base_component {
      Component::Prefix(_) | Component::RootDir => return None,
      Component::Normal(_) => parts.push(".."),
      Component::CurDir | Component::ParentDir => {}
    }
  }
  for path_component in path_components {
    match path_component {
      Component::Normal(part) => parts.push(part.to_str()?),
      Component::Prefix(_) | Component::RootDir | Component::CurDir | Component::ParentDir => return None,
    }
  }

  Some(parts.join("/"))
}
