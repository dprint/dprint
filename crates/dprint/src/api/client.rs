use std::cell::Cell;
use std::collections::HashMap;
use std::ffi::OsString;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::thread::JoinHandle;

use dprint_core::async_runtime::DropGuardAction;
use tokio::sync::Notify;
use tokio::sync::mpsc;
use tokio::sync::oneshot;

use crate::env_settings::EnvSettings;
use crate::environment::Environment;
use crate::environment::RealEnvironment;
use crate::environment::RealEnvironmentOptions;
use crate::options::ConfigDiscovery;
use crate::options::ReloadArg;
use crate::options::ResolveOptions;
use crate::plugins::CustomPlugin;
use crate::plugins::CustomPlugins;
use crate::plugins::PluginCache;
use crate::plugins::PluginResolver;
use crate::plugins::PluginResolverOptions;
use crate::plugins::WASM_PLUGIN_THREAD_STACK_SIZE;
use crate::utils::Downloader;
use crate::utils::LogLevel;
use crate::utils::OutputSink;

use super::engine::DprintEngine;
use super::error::DprintError;
use super::error::DprintErrorKind;
use super::types::*;

/// Builder for configuring a [`Dprint`] (sync) or [`AsyncDprint`] (async) instance.
#[derive(Clone)]
pub struct DprintBuilder {
  cwd: Option<PathBuf>,
  cache_dir: Option<PathBuf>,
  config: Option<String>,
  config_discovery: Option<ConfigDiscovery>,
  plugins: Vec<String>,
  reload: ReloadArg,
  log_level: LogLevel,
  output_sink: Option<Arc<dyn OutputSink>>,
  env_vars: HashMap<OsString, OsString>,
  custom_plugins: CustomPlugins,
}

impl Default for DprintBuilder {
  fn default() -> Self {
    Self::new()
  }
}

impl DprintBuilder {
  /// Creates a new builder with sensible defaults for library usage.
  pub fn new() -> Self {
    Self {
      cwd: None,
      cache_dir: None,
      config: None,
      config_discovery: None,
      plugins: Vec::new(),
      reload: ReloadArg::default(),
      log_level: LogLevel::Warn,
      output_sink: None,
      env_vars: HashMap::new(),
      custom_plugins: CustomPlugins::default(),
    }
  }

  /// Sets the working directory used for config discovery and relative paths.
  /// Defaults to the current process working directory.
  pub fn cwd(mut self, path: impl Into<PathBuf>) -> Self {
    self.cwd = Some(path.into());
    self
  }

  /// Overrides the plugin/HTTP cache directory.
  /// Defaults to `DPRINT_CACHE_DIR` or the system cache directory.
  pub fn cache_dir(mut self, path: impl Into<PathBuf>) -> Self {
    self.cache_dir = Some(path.into());
    self
  }

  /// Sets an explicit configuration file path, URL, or `npm:` specifier (equivalent to `--config`).
  pub fn config(mut self, path_or_url: impl Into<String>) -> Self {
    self.config = Some(path_or_url.into());
    self
  }

  /// Controls how configuration files are discovered (equivalent to `--config-discovery`).
  pub fn config_discovery(mut self, mode: ConfigDiscovery) -> Self {
    self.config_discovery = Some(mode);
    self
  }

  /// Overrides the plugins list with explicit URLs, paths, or `npm:` specifiers (equivalent to `--plugins`).
  pub fn plugins<I, S>(mut self, plugins: I) -> Self
  where
    I: IntoIterator<Item = S>,
    S: Into<String>,
  {
    self.plugins = plugins.into_iter().map(Into::into).collect();
    self
  }

  /// Controls whether remote configs and/or plugins are re-fetched instead of using cached copies.
  pub fn reload(mut self, reload: ReloadArg) -> Self {
    self.reload = reload;
    self
  }

  /// Sets the log level. Defaults to [`LogLevel::Warn`].
  pub fn log_level(mut self, level: LogLevel) -> Self {
    self.log_level = level;
    self
  }

  /// Routes log output and progress notifications to a custom sink instead of stderr.
  pub fn output_sink(mut self, sink: Arc<dyn OutputSink>) -> Self {
    self.output_sink = Some(sink);
    self
  }

  /// Sets an environment variable override for this dprint instance without
  /// modifying the process environment.
  pub fn env_var(mut self, key: impl Into<OsString>, value: impl Into<OsString>) -> Self {
    self.env_vars.insert(key.into(), value.into());
    self
  }

  /// Sets multiple environment variable overrides for this dprint instance.
  pub fn env_vars<I, K, V>(mut self, vars: I) -> Self
  where
    I: IntoIterator<Item = (K, V)>,
    K: Into<OsString>,
    V: Into<OsString>,
  {
    for (k, v) in vars {
      self.env_vars.insert(k.into(), v.into());
    }
    self
  }

  /// Registers a bundled or in-process plugin for a specific config specifier
  /// (URL, `npm:` specifier, or file path). When a configuration file lists
  /// that specifier in its `"plugins"` array, dprint uses this plugin directly
  /// without fetching from the network or disk cache.
  pub fn register_plugin(mut self, specifier: impl Into<String>, plugin: CustomPlugin) -> Self {
    self.custom_plugins.register(specifier.into(), plugin);
    self
  }

  /// Adds a bundled or in-process plugin directly to every resolved scope.
  /// Works both with a configuration file (picking up that plugin's config key)
  /// and without any configuration file on disk.
  pub fn add_plugin(mut self, plugin: CustomPlugin) -> Self {
    self.custom_plugins.add_direct(plugin);
    self
  }

  /// Replaces the `"plugins"` list of any discovered configuration file with
  /// the provided bundled or in-process plugins while still applying the
  /// configuration file's formatting settings, `includes`, and `excludes`.
  pub fn override_plugins<I>(mut self, plugins: I) -> Self
  where
    I: IntoIterator<Item = CustomPlugin>,
  {
    self.custom_plugins.set_override_config_plugins(plugins.into_iter().collect());
    self
  }

  /// Builds a synchronous [`Dprint`] client backed by a dedicated runtime thread.
  pub fn build(self) -> Result<Dprint, DprintError> {
    let worker = WorkerHandle::spawn(self)?;
    Ok(Dprint { worker: Arc::new(worker) })
  }

  /// Builds an asynchronous, [`Send`] + [`Sync`] [`AsyncDprint`] client backed
  /// by a dedicated runtime thread.
  pub fn build_async(self) -> Result<AsyncDprint, DprintError> {
    let worker = WorkerHandle::spawn(self)?;
    Ok(AsyncDprint { worker: Arc::new(worker) })
  }
}

/// Synchronous programmatic client matching the dprint CLI.
///
/// Cloning a `Dprint` handle shares the same underlying worker runtime and
/// in-memory plugin cache. Dropping the last handle shuts down all initialized
/// plugins cleanly.
#[derive(Clone)]
pub struct Dprint {
  worker: Arc<WorkerHandle>,
}

impl Dprint {
  /// Returns a [`DprintBuilder`] for configuring a new instance.
  pub fn builder() -> DprintBuilder {
    DprintBuilder::new()
  }

  /// Creates a `Dprint` instance with default settings in the current working directory.
  pub fn new() -> Result<Self, DprintError> {
    Self::builder().build()
  }

  /// Converts this synchronous client into an [`AsyncDprint`] sharing the same worker.
  pub fn into_async(self) -> AsyncDprint {
    AsyncDprint { worker: self.worker }
  }

  /// Returns an [`AsyncDprint`] sharing the same underlying worker.
  pub fn as_async(&self) -> AsyncDprint {
    AsyncDprint { worker: self.worker.clone() }
  }

  /// Formats files on disk (equivalent to `dprint fmt`).
  pub fn format(&self, options: FormatOptions) -> Result<FormatSummary, DprintError> {
    self.worker.call_sync(|reply| WorkerRequest::Format(options, reply))
  }

  /// Checks whether files on disk are formatted without modifying them (equivalent to `dprint check`).
  pub fn check(&self, options: CheckOptions) -> Result<CheckSummary, DprintError> {
    self.worker.call_sync(|reply| WorkerRequest::Check(options, reply))
  }

  /// Formats in-memory bytes or text for a file path (equivalent to `dprint fmt --stdin <path>`).
  pub fn format_text(&self, options: FormatTextOptions) -> Result<FormatTextResult, DprintError> {
    self.worker.call_sync(|reply| WorkerRequest::FormatText(options, reply))
  }

  /// Lists the file paths that dprint would format (equivalent to `dprint output-file-paths`).
  pub fn output_file_paths(&self, options: OutputFilePathsOptions) -> Result<Vec<PathBuf>, DprintError> {
    self.worker.call_sync(|reply| WorkerRequest::OutputFilePaths(options, reply))
  }

  /// Resolves plugin configurations (equivalent to `dprint output-resolved-config`).
  pub fn output_resolved_config(&self, options: OutputResolvedConfigOptions) -> Result<ResolvedConfigOutput, DprintError> {
    self.worker.call_sync(|reply| WorkerRequest::OutputResolvedConfig(options, reply))
  }

  /// Formats files in memory and reports per-file formatting durations (equivalent to `dprint output-format-times`).
  pub fn output_format_times(&self, options: OutputFormatTimesOptions) -> Result<Vec<FileFormatTime>, DprintError> {
    self.worker.call_sync(|reply| WorkerRequest::OutputFormatTimes(options, reply))
  }

  /// Returns the incremental cache invalidation state across discovered configs (equivalent to `dprint incremental-state`).
  pub fn incremental_state(&self) -> Result<IncrementalState, DprintError> {
    self.worker.call_sync(WorkerRequest::IncrementalState)
  }

  /// Returns license texts for dprint and all configured plugins (equivalent to `dprint license`).
  pub fn licenses(&self) -> Result<LicensesInfo, DprintError> {
    self.worker.call_sync(WorkerRequest::Licenses)
  }

  /// Returns editor integration metadata (equivalent to `dprint editor-info`).
  pub fn editor_info(&self) -> Result<EditorInfo, DprintError> {
    self.worker.call_sync(WorkerRequest::EditorInfo)
  }

  /// Clears the dprint plugin/HTTP cache directory (equivalent to `dprint clear-cache`).
  pub fn clear_cache(&self) -> Result<PathBuf, DprintError> {
    self.worker.call_sync(WorkerRequest::ClearCache)
  }

  /// Downloads and sets up configured plugins into the cache (equivalent to `dprint install`).
  pub fn install_plugins(&self, options: InstallPluginsOptions) -> Result<InstallPluginsSummary, DprintError> {
    self.worker.call_sync(|reply| WorkerRequest::InstallPlugins(options, reply))
  }

  /// Shuts down all currently initialized plugins while keeping the client usable.
  pub fn shutdown(&self) {
    let _ = self.worker.call_sync_unit(WorkerRequest::Shutdown);
  }
}

/// Asynchronous, [`Send`] + [`Sync`] programmatic client matching the dprint CLI.
///
/// Safe to use from any async runtime (including multi-threaded tokio). All
/// futures returned by `AsyncDprint` are [`Send`].
#[derive(Clone)]
pub struct AsyncDprint {
  worker: Arc<WorkerHandle>,
}

impl AsyncDprint {
  /// Returns a [`DprintBuilder`] for configuring a new instance.
  pub fn builder() -> DprintBuilder {
    DprintBuilder::new()
  }

  /// Creates an `AsyncDprint` instance with default settings in the current working directory.
  pub fn new() -> Result<Self, DprintError> {
    Self::builder().build_async()
  }

  /// Converts this async client into a synchronous [`Dprint`] sharing the same worker.
  pub fn into_sync(self) -> Dprint {
    Dprint { worker: self.worker }
  }

  /// Returns a synchronous [`Dprint`] sharing the same underlying worker.
  pub fn as_sync(&self) -> Dprint {
    Dprint { worker: self.worker.clone() }
  }

  /// Formats files on disk (equivalent to `dprint fmt`).
  pub async fn format(&self, options: FormatOptions) -> Result<FormatSummary, DprintError> {
    self.worker.call_async(|reply| WorkerRequest::Format(options, reply)).await
  }

  /// Checks whether files on disk are formatted without modifying them (equivalent to `dprint check`).
  pub async fn check(&self, options: CheckOptions) -> Result<CheckSummary, DprintError> {
    self.worker.call_async(|reply| WorkerRequest::Check(options, reply)).await
  }

  /// Formats in-memory bytes or text for a file path (equivalent to `dprint fmt --stdin <path>`).
  pub async fn format_text(&self, options: FormatTextOptions) -> Result<FormatTextResult, DprintError> {
    self.worker.call_async(|reply| WorkerRequest::FormatText(options, reply)).await
  }

  /// Lists the file paths that dprint would format (equivalent to `dprint output-file-paths`).
  pub async fn output_file_paths(&self, options: OutputFilePathsOptions) -> Result<Vec<PathBuf>, DprintError> {
    self.worker.call_async(|reply| WorkerRequest::OutputFilePaths(options, reply)).await
  }

  /// Resolves plugin configurations (equivalent to `dprint output-resolved-config`).
  pub async fn output_resolved_config(&self, options: OutputResolvedConfigOptions) -> Result<ResolvedConfigOutput, DprintError> {
    self.worker.call_async(|reply| WorkerRequest::OutputResolvedConfig(options, reply)).await
  }

  /// Formats files in memory and reports per-file formatting durations (equivalent to `dprint output-format-times`).
  pub async fn output_format_times(&self, options: OutputFormatTimesOptions) -> Result<Vec<FileFormatTime>, DprintError> {
    self.worker.call_async(|reply| WorkerRequest::OutputFormatTimes(options, reply)).await
  }

  /// Returns the incremental cache invalidation state across discovered configs (equivalent to `dprint incremental-state`).
  pub async fn incremental_state(&self) -> Result<IncrementalState, DprintError> {
    self.worker.call_async(WorkerRequest::IncrementalState).await
  }

  /// Returns license texts for dprint and all configured plugins (equivalent to `dprint license`).
  pub async fn licenses(&self) -> Result<LicensesInfo, DprintError> {
    self.worker.call_async(WorkerRequest::Licenses).await
  }

  /// Returns editor integration metadata (equivalent to `dprint editor-info`).
  pub async fn editor_info(&self) -> Result<EditorInfo, DprintError> {
    self.worker.call_async(WorkerRequest::EditorInfo).await
  }

  /// Clears the dprint plugin/HTTP cache directory (equivalent to `dprint clear-cache`).
  pub async fn clear_cache(&self) -> Result<PathBuf, DprintError> {
    self.worker.call_async(WorkerRequest::ClearCache).await
  }

  /// Downloads and sets up configured plugins into the cache (equivalent to `dprint install`).
  pub async fn install_plugins(&self, options: InstallPluginsOptions) -> Result<InstallPluginsSummary, DprintError> {
    self.worker.call_async(|reply| WorkerRequest::InstallPlugins(options, reply)).await
  }

  /// Shuts down all currently initialized plugins while keeping the client usable.
  pub async fn shutdown(&self) {
    let _ = self.worker.call_async_unit(WorkerRequest::Shutdown).await;
  }
}

enum Reply<T> {
  Sync(std::sync::mpsc::SyncSender<T>),
  Async(oneshot::Sender<T>),
}

impl<T> Reply<T> {
  fn send(self, value: T) {
    match self {
      Self::Sync(tx) => {
        let _ = tx.send(value);
      }
      Self::Async(tx) => {
        let _ = tx.send(value);
      }
    }
  }
}

enum WorkerRequest {
  Format(FormatOptions, Reply<Result<FormatSummary, DprintError>>),
  Check(CheckOptions, Reply<Result<CheckSummary, DprintError>>),
  FormatText(FormatTextOptions, Reply<Result<FormatTextResult, DprintError>>),
  OutputFilePaths(OutputFilePathsOptions, Reply<Result<Vec<PathBuf>, DprintError>>),
  OutputResolvedConfig(OutputResolvedConfigOptions, Reply<Result<ResolvedConfigOutput, DprintError>>),
  OutputFormatTimes(OutputFormatTimesOptions, Reply<Result<Vec<FileFormatTime>, DprintError>>),
  IncrementalState(Reply<Result<IncrementalState, DprintError>>),
  Licenses(Reply<Result<LicensesInfo, DprintError>>),
  EditorInfo(Reply<Result<EditorInfo, DprintError>>),
  ClearCache(Reply<Result<PathBuf, DprintError>>),
  InstallPlugins(InstallPluginsOptions, Reply<Result<InstallPluginsSummary, DprintError>>),
  Shutdown(Reply<()>),
}

struct WorkerHandle {
  sender: Option<mpsc::UnboundedSender<WorkerRequest>>,
  thread: Option<JoinHandle<()>>,
}

impl WorkerHandle {
  fn spawn(builder: DprintBuilder) -> Result<Self, DprintError> {
    let (tx, mut rx) = mpsc::unbounded_channel::<WorkerRequest>();
    let (init_tx, init_rx) = std::sync::mpsc::sync_channel::<Result<(), DprintError>>(1);

    let thread = std::thread::Builder::new().name("dprint-worker".to_string()).spawn(move || {
      let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .thread_stack_size(WASM_PLUGIN_THREAD_STACK_SIZE)
        .build()
      {
        Ok(rt) => rt,
        Err(err) => {
          let _ = init_tx.send(Err(DprintError::from(err)));
          return;
        }
      };

      rt.block_on(async move {
        let (engine, resolve_options) = match init_engine(builder) {
          Ok(initialized) => {
            let _ = init_tx.send(Ok(()));
            initialized
          }
          Err(err) => {
            let _ = init_tx.send(Err(err));
            return;
          }
        };

        let engine = Rc::new(engine);
        let resolve_options = Rc::new(resolve_options);
        let active_tasks = Rc::new(Cell::new(0usize));
        let idle_notify = Rc::new(Notify::new());

        while let Some(request) = rx.recv().await {
          match request {
            WorkerRequest::Shutdown(reply) => {
              while active_tasks.get() > 0 {
                idle_notify.notified().await;
              }
              engine.shutdown().await;
              reply.send(());
            }
            other => {
              active_tasks.set(active_tasks.get() + 1);
              let engine = engine.clone();
              let resolve_options = resolve_options.clone();
              let active_tasks = active_tasks.clone();
              let idle_notify = idle_notify.clone();
              dprint_core::async_runtime::spawn(async move {
                let _guard = DropGuardAction::new(move || {
                  let remaining = active_tasks.get().saturating_sub(1);
                  active_tasks.set(remaining);
                  if remaining == 0 {
                    idle_notify.notify_waiters();
                  }
                });
                handle_request(&engine, &resolve_options, other).await;
              });
            }
          }
        }

        while active_tasks.get() > 0 {
          idle_notify.notified().await;
        }
        engine.shutdown().await;
      });
    })?;

    match init_rx.recv() {
      Ok(Ok(())) => Ok(Self {
        sender: Some(tx),
        thread: Some(thread),
      }),
      Ok(Err(err)) => {
        let _ = thread.join();
        Err(err)
      }
      Err(_) => {
        let _ = thread.join();
        Err(DprintError::message(
          DprintErrorKind::Other,
          "dprint worker thread terminated during initialization.",
        ))
      }
    }
  }

  fn call_sync<T>(&self, make_req: impl FnOnce(Reply<Result<T, DprintError>>) -> WorkerRequest) -> Result<T, DprintError> {
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    self
      .sender
      .as_ref()
      .ok_or_else(|| DprintError::message(DprintErrorKind::Other, "dprint worker is shut down."))?
      .send(make_req(Reply::Sync(tx)))
      .map_err(|_| DprintError::message(DprintErrorKind::Other, "dprint worker stopped unexpectedly."))?;
    rx.recv()
      .map_err(|_| DprintError::message(DprintErrorKind::Other, "dprint worker dropped response channel."))?
  }

  fn call_sync_unit(&self, make_req: impl FnOnce(Reply<()>) -> WorkerRequest) -> Result<(), DprintError> {
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    self
      .sender
      .as_ref()
      .ok_or_else(|| DprintError::message(DprintErrorKind::Other, "dprint worker is shut down."))?
      .send(make_req(Reply::Sync(tx)))
      .map_err(|_| DprintError::message(DprintErrorKind::Other, "dprint worker stopped unexpectedly."))?;
    rx.recv()
      .map_err(|_| DprintError::message(DprintErrorKind::Other, "dprint worker dropped response channel."))
  }

  async fn call_async<T>(&self, make_req: impl FnOnce(Reply<Result<T, DprintError>>) -> WorkerRequest) -> Result<T, DprintError> {
    let (tx, rx) = oneshot::channel();
    self
      .sender
      .as_ref()
      .ok_or_else(|| DprintError::message(DprintErrorKind::Other, "dprint worker is shut down."))?
      .send(make_req(Reply::Async(tx)))
      .map_err(|_| DprintError::message(DprintErrorKind::Other, "dprint worker stopped unexpectedly."))?;
    rx.await
      .map_err(|_| DprintError::message(DprintErrorKind::Other, "dprint worker dropped response channel."))?
  }

  async fn call_async_unit(&self, make_req: impl FnOnce(Reply<()>) -> WorkerRequest) -> Result<(), DprintError> {
    let (tx, rx) = oneshot::channel();
    self
      .sender
      .as_ref()
      .ok_or_else(|| DprintError::message(DprintErrorKind::Other, "dprint worker is shut down."))?
      .send(make_req(Reply::Async(tx)))
      .map_err(|_| DprintError::message(DprintErrorKind::Other, "dprint worker stopped unexpectedly."))?;
    rx.await
      .map_err(|_| DprintError::message(DprintErrorKind::Other, "dprint worker dropped response channel."))
  }
}

impl Drop for WorkerHandle {
  fn drop(&mut self) {
    drop(self.sender.take());
    if let Some(thread) = self.thread.take() {
      let _ = thread.join();
    }
  }
}

fn init_engine(builder: DprintBuilder) -> Result<(DprintEngine<RealEnvironment>, ResolveOptions), DprintError> {
  let environment = RealEnvironment::new(RealEnvironmentOptions {
    log_level: builder.log_level,
    is_stdout_machine_readable: false,
    closed_stdout_exit_code: None,
    cwd: builder.cwd,
    cache_dir: builder.cache_dir,
    env_vars: if builder.env_vars.is_empty() { None } else { Some(builder.env_vars) },
    non_interactive: true,
    output_sink: builder.output_sink,
  })?;
  let env_settings = Arc::new(EnvSettings::new(|name| environment.env_var(name)));
  let auto_install = env_settings.auto_install.value;
  let has_direct_plugins = builder.custom_plugins.has_direct();

  let plugin_cache = PluginCache::new(Downloader::new(environment.clone(), env_settings.clone()));
  let plugin_resolver = Rc::new(PluginResolver::new(
    environment.clone(),
    plugin_cache,
    PluginResolverOptions {
      reload_plugins: builder.reload.plugins,
      auto_install: auto_install.plugins,
      custom_plugins: builder.custom_plugins,
    },
  ));

  let mut resolve_options = ResolveOptions::new(env_settings);
  resolve_options.config = builder.config;
  resolve_options.plugins = builder.plugins;
  resolve_options.reload = builder.reload;
  resolve_options.config_discovery = builder.config_discovery;
  resolve_options.has_direct_plugins = has_direct_plugins;

  Ok((DprintEngine::new(environment, plugin_resolver), resolve_options))
}

async fn handle_request(engine: &DprintEngine<RealEnvironment>, resolve_options: &ResolveOptions, request: WorkerRequest) {
  match request {
    WorkerRequest::Format(options, reply) => reply.send(engine.format(options, resolve_options).await),
    WorkerRequest::Check(options, reply) => reply.send(engine.check(options, resolve_options).await),
    WorkerRequest::FormatText(options, reply) => reply.send(engine.format_text(options, resolve_options).await),
    WorkerRequest::OutputFilePaths(options, reply) => reply.send(engine.output_file_paths(options, resolve_options).await),
    WorkerRequest::OutputResolvedConfig(options, reply) => reply.send(engine.output_resolved_config(options, resolve_options).await),
    WorkerRequest::OutputFormatTimes(options, reply) => reply.send(engine.output_format_times(options, resolve_options).await),
    WorkerRequest::IncrementalState(reply) => reply.send(engine.incremental_state(resolve_options).await),
    WorkerRequest::Licenses(reply) => reply.send(engine.licenses(resolve_options).await),
    WorkerRequest::EditorInfo(reply) => reply.send(engine.editor_info(resolve_options).await),
    WorkerRequest::ClearCache(reply) => reply.send(engine.clear_cache()),
    WorkerRequest::InstallPlugins(options, reply) => reply.send(engine.install_plugins(options, resolve_options).await),
    WorkerRequest::Shutdown(reply) => {
      engine.shutdown().await;
      reply.send(());
    }
  }
}
