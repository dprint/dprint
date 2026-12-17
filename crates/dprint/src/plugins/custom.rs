use std::cell::RefCell;
use std::collections::HashMap;
use std::io;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;

use dprint_core::async_runtime::async_trait;
use dprint_core::configuration::ConfigurationDiagnostic;
use dprint_core::formatting::ArenaPool;
use dprint_core::plugins::AsyncPluginHandler;
use dprint_core::plugins::CheckConfigUpdatesMessage;
use dprint_core::plugins::ConfigChange;
use dprint_core::plugins::FileMatchingInfo;
use dprint_core::plugins::FormatConfigId;
use dprint_core::plugins::FormatError;
use dprint_core::plugins::FormatRequest;
use dprint_core::plugins::FormatResult;
use dprint_core::plugins::HostFormatRequest;
use dprint_core::plugins::PluginResolveConfigurationResult;
use dprint_core::plugins::SyncFormatRequest;
use dprint_core::plugins::SyncHostFormatRequest;
use dprint_core::plugins::SyncPluginHandler;
use parking_lot::Mutex;
use serde::Serialize;

use super::CompilationResult;
use super::FormatConfig;
use super::InitializedPlugin;
use super::InitializedPluginFormatRequest;
use super::Plugin;
use super::PluginSourceReference;
use super::ReceivedPluginInfo;
use super::implementations::CreateWasmPluginError;
use super::implementations::WasmModuleCreator;
use super::implementations::WasmPlugin;
use crate::environment::Environment;
use crate::utils::PathSource;

/// A plugin supplied directly from Rust code, either as pre-loaded WebAssembly
/// bytes or as an in-process Rust plugin handler.
#[derive(Clone)]
pub struct CustomPlugin {
  inner: CustomPluginInner,
}

#[derive(Clone)]
enum CustomPluginInner {
  Wasm(Arc<CustomWasmPluginData>),
  Native(Arc<dyn Plugin>),
}

impl std::fmt::Debug for CustomPlugin {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    match &self.inner {
      CustomPluginInner::Wasm(data) => f.debug_struct("CustomPlugin::Wasm").field("bytes_len", &data.wasm_bytes.len()).finish(),
      CustomPluginInner::Native(plugin) => f
        .debug_struct("CustomPlugin::Native")
        .field("name", &plugin.info().name)
        .field("version", &plugin.info().version)
        .finish(),
    }
  }
}

impl CustomPlugin {
  /// Creates a plugin from raw `.wasm` module bytes (for example embedded with
  /// `include_bytes!`). The module is compiled lazily on first use and cached
  /// across clones.
  pub fn from_wasm_bytes(bytes: impl Into<Vec<u8>>) -> Self {
    Self {
      inner: CustomPluginInner::Wasm(Arc::new(CustomWasmPluginData {
        wasm_bytes: bytes.into(),
        compiled: Mutex::new(None),
      })),
    }
  }

  /// Creates a plugin by reading raw `.wasm` module bytes from a file on disk.
  #[allow(clippy::disallowed_methods)]
  pub fn from_wasm_file(path: impl AsRef<Path>) -> io::Result<Self> {
    let bytes = std::fs::read(path)?;
    Ok(Self::from_wasm_bytes(bytes))
  }

  /// Creates an in-process plugin from a single [`SyncPluginHandler`] instance.
  ///
  /// Formatting calls are serialized through a mutex on this instance. For full
  /// parallel formatting across threads, use [`Self::from_sync_handler_factory`].
  pub fn from_sync_handler<TConfig, THandler>(mut handler: THandler) -> Self
  where
    TConfig: Clone + Serialize + Send + Sync + 'static,
    THandler: SyncPluginHandler<TConfig> + Send + 'static,
  {
    let info = ReceivedPluginInfo::from(handler.plugin_info());
    let pool = SyncHandlerPool::Single(Arc::new(Mutex::new(SyncHandlerSlot::new(handler))));
    Self {
      inner: CustomPluginInner::Native(Arc::new(SyncHandlerPlugin { info, pool })),
    }
  }

  /// Creates an in-process plugin from a factory producing [`SyncPluginHandler`]
  /// instances, enabling parallel formatting across threads.
  pub fn from_sync_handler_factory<TConfig, THandler, TFactory>(factory: TFactory) -> Self
  where
    TConfig: Clone + Serialize + Send + Sync + 'static,
    THandler: SyncPluginHandler<TConfig> + Send + 'static,
    TFactory: Fn() -> THandler + Send + Sync + 'static,
  {
    let mut initial = factory();
    let info = ReceivedPluginInfo::from(initial.plugin_info());
    let idle = Arc::new(Mutex::new(vec![SyncHandlerSlot::new(initial)]));
    let pool = SyncHandlerPool::Factory {
      factory: Arc::new(factory),
      idle,
    };
    Self {
      inner: CustomPluginInner::Native(Arc::new(SyncHandlerPlugin { info, pool })),
    }
  }

  /// Creates an in-process plugin from an [`AsyncPluginHandler`].
  pub fn from_async_handler<THandler>(handler: THandler) -> Self
  where
    THandler: AsyncPluginHandler + Send + Sync + 'static,
  {
    let info = ReceivedPluginInfo::from(handler.plugin_info());
    Self {
      inner: CustomPluginInner::Native(Arc::new(AsyncHandlerPlugin {
        info,
        handler: Arc::new(handler),
      })),
    }
  }

  pub(crate) async fn instantiate<TEnvironment: Environment>(
    &self,
    environment: TEnvironment,
    wasm_module_creator: &WasmModuleCreator,
  ) -> Result<Box<dyn Plugin>, CreateWasmPluginError> {
    match &self.inner {
      CustomPluginInner::Wasm(data) => {
        let data = data.clone();
        let wasm_module_creator = wasm_module_creator.clone();
        let env_clone = environment.clone();
        let (module, plugin_info) = dprint_core::async_runtime::spawn_blocking(move || -> Result<_, CreateWasmPluginError> {
          let compiled = {
            let mut guard = data.compiled.lock();
            if let Some(existing) = guard.as_ref() {
              existing.clone()
            } else {
              let compiled = env_clone.compile_wasm(&data.wasm_bytes)?;
              *guard = Some(compiled.clone());
              compiled
            }
          };
          let module = wasm_module_creator.create_from_serialized(&compiled.bytes)?;
          Ok((module, compiled.plugin_info))
        })
        .await??;
        Ok(Box::new(WasmPlugin::new(module, plugin_info, environment)))
      }
      CustomPluginInner::Native(plugin) => Ok(Box::new(SharedNativePlugin(plugin.clone()))),
    }
  }
}

/// Registry of custom plugins attached to a [`super::PluginResolver`].
#[derive(Clone, Default)]
pub(crate) struct CustomPlugins {
  registered: Vec<(String, CustomPlugin)>,
  direct: Vec<CustomPlugin>,
  override_config_plugins: bool,
}

impl CustomPlugins {
  pub fn register(&mut self, specifier: String, plugin: CustomPlugin) {
    if let Some((_, existing)) = self.registered.iter_mut().find(|(s, _)| s == &specifier) {
      *existing = plugin;
    } else {
      self.registered.push((specifier, plugin));
    }
  }

  pub fn add_direct(&mut self, plugin: CustomPlugin) {
    self.direct.push(plugin);
  }

  pub fn set_override_config_plugins(&mut self, plugins: Vec<CustomPlugin>) {
    self.direct = plugins;
    self.override_config_plugins = true;
  }

  pub fn has_direct(&self) -> bool {
    !self.direct.is_empty()
  }

  pub fn direct(&self) -> &[CustomPlugin] {
    &self.direct
  }

  pub fn overrides_config_plugins(&self) -> bool {
    self.override_config_plugins
  }

  pub fn find_registered(&self, plugin_ref: &PluginSourceReference) -> Option<&CustomPlugin> {
    let full = plugin_ref.to_full_string();
    let display = plugin_ref.display();
    for (specifier, plugin) in &self.registered {
      if specifier == &full || specifier == &display {
        return Some(plugin);
      }
      match &plugin_ref.path_source {
        PathSource::Remote(remote) => {
          if let Ok(parsed) = url::Url::parse(specifier)
            && parsed == remote.url
          {
            return Some(plugin);
          }
        }
        PathSource::Local(local) => {
          if Path::new(specifier) == local.path.as_ref() {
            return Some(plugin);
          }
        }
        PathSource::Npm(_) => {}
      }
    }
    None
  }
}

struct CustomWasmPluginData {
  wasm_bytes: Vec<u8>,
  compiled: Mutex<Option<CompilationResult>>,
}

struct SharedNativePlugin(Arc<dyn Plugin>);

#[async_trait(?Send)]
impl Plugin for SharedNativePlugin {
  fn info(&self) -> &ReceivedPluginInfo {
    self.0.info()
  }

  async fn initialize(&self) -> Result<Rc<dyn InitializedPlugin>, FormatError> {
    self.0.initialize().await
  }

  fn is_process_plugin(&self) -> bool {
    self.0.is_process_plugin()
  }
}

struct SyncHandlerSlot<TConfig: Clone + Serialize, THandler> {
  handler: THandler,
  arena_pool: ArenaPool,
  configs: HashMap<FormatConfigId, PluginResolveConfigurationResult<TConfig>>,
}

impl<TConfig: Clone + Serialize, THandler> SyncHandlerSlot<TConfig, THandler> {
  fn new(handler: THandler) -> Self {
    Self {
      handler,
      arena_pool: ArenaPool::default(),
      configs: HashMap::new(),
    }
  }
}

impl<TConfig, THandler> SyncHandlerSlot<TConfig, THandler>
where
  TConfig: Clone + Serialize + Send + Sync + 'static,
  THandler: SyncPluginHandler<TConfig> + Send + 'static,
{
  fn resolve_cached(&mut self, config: &FormatConfig) -> &PluginResolveConfigurationResult<TConfig> {
    self
      .configs
      .entry(config.id)
      .or_insert_with(|| self.handler.resolve_config(config.plugin.clone(), &config.global))
  }
}

enum SyncHandlerPool<TConfig: Clone + Serialize, THandler> {
  Single(Arc<Mutex<SyncHandlerSlot<TConfig, THandler>>>),
  Factory {
    factory: Arc<dyn Fn() -> THandler + Send + Sync>,
    idle: Arc<Mutex<Vec<SyncHandlerSlot<TConfig, THandler>>>>,
  },
}

impl<TConfig: Clone + Serialize, THandler> Clone for SyncHandlerPool<TConfig, THandler> {
  fn clone(&self) -> Self {
    match self {
      Self::Single(slot) => Self::Single(slot.clone()),
      Self::Factory { factory, idle } => Self::Factory {
        factory: factory.clone(),
        idle: idle.clone(),
      },
    }
  }
}

impl<TConfig, THandler> SyncHandlerPool<TConfig, THandler>
where
  TConfig: Clone + Serialize + Send + Sync + 'static,
  THandler: SyncPluginHandler<TConfig> + Send + 'static,
{
  fn with_slot<R>(&self, f: impl FnOnce(&mut SyncHandlerSlot<TConfig, THandler>) -> R) -> R {
    match self {
      Self::Single(slot) => {
        let mut guard = slot.lock();
        f(&mut guard)
      }
      Self::Factory { factory, idle } => {
        let mut slot = idle.lock().pop().unwrap_or_else(|| SyncHandlerSlot::new(factory()));
        let result = f(&mut slot);
        idle.lock().push(slot);
        result
      }
    }
  }
}

struct SyncHandlerPlugin<TConfig: Clone + Serialize, THandler> {
  info: ReceivedPluginInfo,
  pool: SyncHandlerPool<TConfig, THandler>,
}

#[async_trait(?Send)]
impl<TConfig, THandler> Plugin for SyncHandlerPlugin<TConfig, THandler>
where
  TConfig: Clone + Serialize + Send + Sync + 'static,
  THandler: SyncPluginHandler<TConfig> + Send + 'static,
{
  fn info(&self) -> &ReceivedPluginInfo {
    &self.info
  }

  async fn initialize(&self) -> Result<Rc<dyn InitializedPlugin>, FormatError> {
    Ok(Rc::new(InitializedSyncHandlerPlugin { pool: self.pool.clone() }))
  }

  fn is_process_plugin(&self) -> bool {
    false
  }
}

struct InitializedSyncHandlerPlugin<TConfig: Clone + Serialize, THandler> {
  pool: SyncHandlerPool<TConfig, THandler>,
}

#[async_trait(?Send)]
impl<TConfig, THandler> InitializedPlugin for InitializedSyncHandlerPlugin<TConfig, THandler>
where
  TConfig: Clone + Serialize + Send + Sync + 'static,
  THandler: SyncPluginHandler<TConfig> + Send + 'static,
{
  async fn license_text(&self) -> Result<String, FormatError> {
    let pool = self.pool.clone();
    dprint_core::async_runtime::spawn_blocking(move || pool.with_slot(|slot| slot.handler.license_text()))
      .await
      .map_err(FormatError::from)
  }

  async fn resolved_config(&self, config: Arc<FormatConfig>) -> Result<String, FormatError> {
    let pool = self.pool.clone();
    dprint_core::async_runtime::spawn_blocking(move || {
      pool.with_slot(|slot| {
        let resolved = slot.resolve_cached(&config);
        serde_json::to_string(&resolved.config).map_err(FormatError::from)
      })
    })
    .await?
  }

  async fn file_matching_info(&self, config: Arc<FormatConfig>) -> Result<FileMatchingInfo, FormatError> {
    let pool = self.pool.clone();
    dprint_core::async_runtime::spawn_blocking(move || pool.with_slot(|slot| slot.resolve_cached(&config).file_matching.clone()))
      .await
      .map_err(FormatError::from)
  }

  async fn config_diagnostics(&self, config: Arc<FormatConfig>) -> Result<Vec<ConfigurationDiagnostic>, FormatError> {
    let pool = self.pool.clone();
    dprint_core::async_runtime::spawn_blocking(move || pool.with_slot(|slot| slot.resolve_cached(&config).diagnostics.clone()))
      .await
      .map_err(FormatError::from)
  }

  async fn check_config_updates(&self, message: CheckConfigUpdatesMessage) -> Result<Vec<ConfigChange>, FormatError> {
    let pool = self.pool.clone();
    dprint_core::async_runtime::spawn_blocking(move || pool.with_slot(|slot| slot.handler.check_config_updates(message))).await?
  }

  async fn format_text(&self, format_request: InitializedPluginFormatRequest) -> FormatResult {
    let pool = self.pool.clone();
    let InitializedPluginFormatRequest {
      file_path,
      file_text,
      range,
      config,
      override_config,
      on_host_format,
      token,
    } = format_request;

    type HostFormatMsg = (HostFormatRequest, std::sync::mpsc::SyncSender<FormatResult>);
    let (host_tx, mut host_rx) = tokio::sync::mpsc::unbounded_channel::<HostFormatMsg>();

    let blocking_handle = dprint_core::async_runtime::spawn_blocking(move || {
      pool.with_slot(|slot| {
        let override_resolved = if override_config.is_empty() {
          None
        } else {
          let mut merged = config.plugin.clone();
          for (key, value) in override_config {
            merged.insert(key, value);
          }
          Some(slot.handler.resolve_config(merged, &config.global))
        };
        let resolved_config = match &override_resolved {
          Some(resolved) => &resolved.config,
          None => {
            if !slot.configs.contains_key(&config.id) {
              let resolved = slot.handler.resolve_config(config.plugin.clone(), &config.global);
              slot.configs.insert(config.id, resolved);
            }
            &slot.configs.get(&config.id).unwrap().config
          }
        };

        let request = SyncFormatRequest {
          file_path: &file_path,
          file_bytes: (*file_text).clone(),
          config_id: config.id,
          config: resolved_config,
          range,
          token: token.as_ref(),
          arena_pool: &slot.arena_pool,
        };
        slot.handler.format(request, |host_req: SyncHostFormatRequest| {
          let (reply_tx, reply_rx) = std::sync::mpsc::sync_channel(1);
          host_tx
            .send((
              HostFormatRequest {
                file_path: host_req.file_path.to_path_buf(),
                file_bytes: host_req.file_bytes.to_vec(),
                range: host_req.range,
                override_config: host_req.override_config.clone(),
                token: token.clone(),
              },
              reply_tx,
            ))
            .map_err(|_| FormatError::new("Host format channel closed."))?;
          reply_rx.recv().map_err(|_| FormatError::new("Host format reply channel closed."))?
        })
      })
    });

    while let Some((host_req, reply_tx)) = host_rx.recv().await {
      let result = (on_host_format)(host_req).await;
      let _ = reply_tx.send(result);
    }

    blocking_handle.await?
  }

  async fn shutdown(&self) {}
}

struct AsyncHandlerPlugin<THandler: AsyncPluginHandler + Send + Sync + 'static> {
  info: ReceivedPluginInfo,
  handler: Arc<THandler>,
}

#[async_trait(?Send)]
impl<THandler: AsyncPluginHandler + Send + Sync + 'static> Plugin for AsyncHandlerPlugin<THandler> {
  fn info(&self) -> &ReceivedPluginInfo {
    &self.info
  }

  async fn initialize(&self) -> Result<Rc<dyn InitializedPlugin>, FormatError> {
    Ok(Rc::new(InitializedAsyncHandlerPlugin {
      handler: self.handler.clone(),
      configs: RefCell::new(HashMap::new()),
    }))
  }

  fn is_process_plugin(&self) -> bool {
    false
  }
}

struct InitializedAsyncHandlerPlugin<THandler: AsyncPluginHandler + 'static> {
  handler: Arc<THandler>,
  configs: RefCell<HashMap<FormatConfigId, Rc<PluginResolveConfigurationResult<THandler::Configuration>>>>,
}

impl<THandler: AsyncPluginHandler + 'static> InitializedAsyncHandlerPlugin<THandler> {
  async fn resolve_cached(&self, config: &FormatConfig) -> Rc<PluginResolveConfigurationResult<THandler::Configuration>> {
    if let Some(existing) = self.configs.borrow().get(&config.id).cloned() {
      return existing;
    }
    let resolved = Rc::new(self.handler.resolve_config(config.plugin.clone(), config.global.clone()).await);
    self.configs.borrow_mut().insert(config.id, resolved.clone());
    resolved
  }
}

#[async_trait(?Send)]
impl<THandler: AsyncPluginHandler + 'static> InitializedPlugin for InitializedAsyncHandlerPlugin<THandler> {
  async fn license_text(&self) -> Result<String, FormatError> {
    Ok(self.handler.license_text())
  }

  async fn resolved_config(&self, config: Arc<FormatConfig>) -> Result<String, FormatError> {
    let resolved = self.resolve_cached(&config).await;
    serde_json::to_string(&resolved.config).map_err(FormatError::from)
  }

  async fn file_matching_info(&self, config: Arc<FormatConfig>) -> Result<FileMatchingInfo, FormatError> {
    Ok(self.resolve_cached(&config).await.file_matching.clone())
  }

  async fn config_diagnostics(&self, config: Arc<FormatConfig>) -> Result<Vec<ConfigurationDiagnostic>, FormatError> {
    Ok(self.resolve_cached(&config).await.diagnostics.clone())
  }

  async fn check_config_updates(&self, message: CheckConfigUpdatesMessage) -> Result<Vec<ConfigChange>, FormatError> {
    self.handler.check_config_updates(message).await
  }

  async fn format_text(&self, format_request: InitializedPluginFormatRequest) -> FormatResult {
    let resolved_config = if format_request.override_config.is_empty() {
      Arc::new(self.resolve_cached(&format_request.config).await.config.clone())
    } else {
      let mut merged = format_request.config.plugin.clone();
      for (key, value) in format_request.override_config {
        merged.insert(key, value);
      }
      Arc::new(self.handler.resolve_config(merged, format_request.config.global.clone()).await.config)
    };
    let on_host_format = format_request.on_host_format;
    self
      .handler
      .format(
        FormatRequest {
          file_path: format_request.file_path,
          file_bytes: (*format_request.file_text).clone(),
          config_id: format_request.config.id,
          config: resolved_config,
          range: format_request.range,
          token: format_request.token,
        },
        move |req| (on_host_format)(req),
      )
      .await
  }

  async fn shutdown(&self) {}
}
